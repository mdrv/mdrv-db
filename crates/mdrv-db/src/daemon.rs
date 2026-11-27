//! Fleet daemon: scheduled backups + retention for every `[db.*]` entry
//! in the fleet config (`mdrv-db daemon`).
//!
//! Increment 2 adds the admin REST + SSE + embedded console:
//! Each tick the run loop checks every job's next-due time (cron under
//! `[db.<slug>.backup]`); when due, one job runs:
//!
//!   try open engine → backup → verify backup → checkpoint → prune
//!   recovery dirs older than retention_days (newest always kept) →
//!   write daemon-state.json
//!
//! A held fjall lock (owning app process running) is a clean *skip*,
//! not an error — the daemon shares the box with app processes and
//! simply retries at the next cron occurrence.

use crate::engine_open::open_engine;
use crate::server;
use croner::errors::CronError;
use croner::Cron;
use jiff::ZonedDateTime;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Clone)]
pub(crate) struct Job {
    pub(crate) slug: String,
    pub(crate) data_dir: PathBuf,
    pub(crate) name: Option<String>,
    pub(crate) cron: Option<String>,
    pub(crate) retention_days: Option<i64>,
    pub(crate) keep: Option<usize>,
    pub(crate) min_free: Option<u64>,
    pub(crate) title: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) labels: Option<Vec<String>>,
    pub(crate) order: Option<i64>,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct State {
    pub(crate) slug: String,
    pub(crate) last_run_ms: i64,
    pub(crate) last_result: String,
    pub(crate) detail: String,
    /// `None` once the schedule has no occurrence left: the job then never
    /// comes due again.
    pub(crate) next_run_ms: Option<i64>,
    pub(crate) last_backup: Option<String>,
    pub(crate) applied_lsn: Option<i64>,
}

fn load_fleet() -> Result<(PathBuf, toml::Value), String> {
    let path = crate::config::default_path()
        .ok_or_else(|| "no config path (set $MDRV_DB_CONFIG or $HOME)".to_string())?;
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let cfg: toml::Value = toml::from_str(&text)
        .map_err(|e| format!("TOML parse error in {}: {e}", path.display()))?;
    Ok((path, cfg))
}

fn jobs(cfg: &toml::Value) -> Vec<Job> {
    let mut out = Vec::new();
    let Some(dbs) = cfg.get("db").and_then(|v| v.as_table()) else {
        return out;
    };
    let data_root = cfg
        .get("sched")
        .and_then(|s| s.get("data_root"))
        .and_then(|v| v.as_str())
        .map(PathBuf::from);
    for (slug, t) in dbs {
        let Some(t) = t.as_table() else { continue };
        let data_dir = t
            .get("data_dir")
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
            .or_else(|| data_root.as_ref().map(|r| r.join(slug)))
            .unwrap_or_else(|| crate::config::default_data_dir(slug));
        let name = t.get("name").and_then(|v| v.as_str()).map(String::from);
        let title = t.get("title").and_then(|v| v.as_str()).map(String::from);
        let description = t
            .get("description")
            .and_then(|v| v.as_str())
            .map(String::from);
        let labels = t.get("labels").and_then(|v| v.as_array()).map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect::<Vec<_>>()
        });
        let order = t.get("order").and_then(|v| v.as_integer());
        let (cron, retention_days, keep, min_free) = match t.get("backup") {
            Some(b) => (
                b.get("cron").and_then(|v| v.as_str()).map(String::from),
                b.get("retention_days").and_then(|v| v.as_integer()),
                b.get("keep")
                    .and_then(|v| v.as_integer())
                    .map(|v| v.max(0) as usize),
                b.get("min_free").and_then(|v| {
                    v.as_str()
                        .and_then(parse_size)
                        .or_else(|| v.as_integer().map(|i| i.max(0) as u64))
                }),
            ),
            None => (None, None, None, None),
        };
        out.push(Job {
            slug: slug.clone(),
            data_dir,
            name,
            cron,
            retention_days,
            keep,
            min_free,
            title,
            description,
            labels,
            order,
        });
    }
    // Display order: explicit `order = N` first (ascending), then the
    // rest alphabetically. toml::Table iteration is B-tree order, so
    // physical file order is not a usable ranking.
    out.sort_by(|a, b| {
        let ka = (a.order.unwrap_or(i64::MAX), a.slug.as_str());
        let kb = (b.order.unwrap_or(i64::MAX), b.slug.as_str());
        ka.cmp(&kb)
    });
    out
}

/// One job's schedule: a cron expression, or one of the common aliases
/// (hourly, daily at 03:00, weekly on Sunday at 03:00, monthly on the 1st
/// at 03:00).
///
/// An expression has the usual five fields (minute, hour, day of month,
/// month, weekday), or six with seconds first, or seven with a year last.
/// It follows cron itself:
///
/// - weekdays count `0` = Sunday to `6` = Saturday; `7` is Sunday too and
///   `1` is Monday;
/// - when both the day of month and the weekday are restricted, a day
///   matching either fires (`0 0 1 * mon` is the first of the month and
///   every Monday; `+mon` asks for both on one day);
/// - `@hourly`, `@daily`, `@weekly`, `@monthly` and `@yearly` are nicknames.
///
/// Times are the daemon's local time. Across a daylight-saving change a job
/// with a single time of day (such as `0 30 2 * * *`) runs at the first
/// valid second after a spring-forward gap, and once, at its first pass,
/// when its time occurs twice in autumn. A job with a step, range or list
/// in its seconds, minutes or hours skips the times that do not exist and
/// runs at every time that occurs twice.
fn parse_sched(expr: &str) -> Result<Cron, String> {
    let lower = expr.trim().to_ascii_lowercase();
    let norm = match lower.as_str() {
        "hourly" => "0 * * * *",
        "daily" => "0 3 * * *",
        "weekly" => "0 3 * * sun",
        "monthly" => "0 3 1 * *",
        e => e,
    };
    norm.parse().map_err(|e| format!("bad cron '{expr}': {e}"))
}

/// The first match strictly after `from`, in the time zone of `from`.
fn next_zoned(expr: &str, from: &ZonedDateTime) -> Result<ZonedDateTime, String> {
    let sched = parse_sched(expr)?;
    sched
        .find_next_occurrence(from, false)
        .map_err(|e| match e {
            CronError::TimeSearchLimitExceeded => format!("cron '{expr}' never fires"),
            e => format!("cron '{expr}': {e}"),
        })
}

/// The first match strictly after `from`, as Unix milliseconds.
fn next_after(expr: &str, from: &ZonedDateTime) -> Result<i64, String> {
    next_zoned(expr, from).map(|z| z.timestamp().as_millisecond())
}

///
/// What a run stores as the next due time, and the note to add to the run's
/// detail when the schedule has run out: its last occurrence is in the past
/// (a year was given and has passed), so the job never comes due again.
/// Startup rejects an expression that cannot fire at all.
fn after_run(cron: Option<&str>, now: &ZonedDateTime) -> (Option<i64>, Option<&'static str>) {
    match cron.map(|c| next_after(c, now)) {
        Some(Ok(ms)) => (Some(ms), None),
        Some(Err(_)) => (None, Some("schedule has no further occurrence")),
        None => (None, None),
    }
}

pub(crate) fn ts(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .ok()
        .map(|t| {
            t.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "?".into())
}

/// Backup dirs are `<ms>-offline` / `<ms>-daemon` / `<ms>-migrate`; the
/// leading digits are the creation timestamp. The suffix is whitelisted so
/// a user directory like `123-notes/` is never counted as a backup.
pub(crate) fn backup_ts(name: &str) -> Option<i64> {
    let digits: String = name.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() == name.len() {
        return None;
    }
    let suffix = &name[digits.len()..];
    if !matches!(suffix, "-offline" | "-daemon" | "-migrate") {
        return None;
    }
    digits.parse().ok()
}

/// Default minimum free space on the backup volume (1 GiB);
/// `min_free = 0` disables the guard.
const DEFAULT_MIN_FREE: u64 = 1 << 30;

/// Parse `"10G"`, `"500M"`, `"16K"`, `"64B"` or a bare byte count.
fn parse_size(s: &str) -> Option<u64> {
    let t = s.trim();
    let (num, mult) = match t.chars().last()? {
        'K' | 'k' => (&t[..t.len() - 1], 1024u64),
        'M' | 'm' => (&t[..t.len() - 1], 1024 * 1024),
        'G' | 'g' => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        'B' | 'b' => (&t[..t.len() - 1], 1),
        _ => (t, 1),
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .map(|n| n.saturating_mul(mult))
}

fn fmt_bytes(n: u64) -> String {
    let g = n as f64 / (1 << 30) as f64;
    if g >= 1.0 {
        return format!("{g:.1}G");
    }
    format!("{:.0}M", n as f64 / (1 << 20) as f64)
}

/// Pre-flight disk guard (daemon-managed jobs only): free space on the
/// volume holding `recovery/` must be >= floor, else the job is skipped.
/// A failed space probe skips the job too — running a backup without
/// knowing the free space is how disks fill silently. `min_free = 0`
/// disables the guard entirely (probe included).
fn disk_guard(j: &Job) -> Option<String> {
    let floor = j.min_free.unwrap_or(DEFAULT_MIN_FREE);
    if floor == 0 {
        return None;
    }
    let target = j.data_dir.join("recovery");
    let probe = if target.is_dir() {
        target
    } else {
        j.data_dir.clone()
    };
    let avail = fs4::available_space(&probe)
        .map_err(|e| format!("cannot probe free space of {}: {e}", probe.display()))
        .ok()?;
    if avail < floor {
        Some(format!(
            "insufficient free: {} < {} (min_free)",
            fmt_bytes(avail),
            fmt_bytes(floor)
        ))
    } else {
        None
    }
}

/// A backup dir is one that carries its manifest: `backup::run` renames a
/// finished backup into place only once the manifest is written, so a dir
/// without one is not a backup (never finished, or not ours).
pub(crate) fn is_backup_dir(p: &Path) -> bool {
    p.join("manifest.json").is_file()
}

/// Delete expired backup dirs, always keeping the newest, and remove
/// stale partial dirs. Returns (kept, removed, partial dirs removed).
pub(crate) fn prune_backups(
    recovery: &Path,
    retention_days: Option<i64>,
    keep: Option<usize>,
) -> Result<(usize, usize, usize), String> {
    let partials = sweep_partials(recovery);
    let mut dirs: Vec<(i64, PathBuf)> = Vec::new();
    for e in std::fs::read_dir(recovery)
        .map_err(|e| e.to_string())?
        .flatten()
    {
        let p = e.path();
        // Only what count_backups counts. A dir named like a backup but
        // without its manifest is not ours to delete: the operator decides.
        if p.is_dir() && is_backup_dir(&p) {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if let Some(ts) = backup_ts(name) {
                    dirs.push((ts, p));
                }
            }
        }
    }
    if dirs.is_empty() {
        return Ok((0, 0, partials));
    }
    dirs.sort_by_key(|(ts, _)| *ts);
    let cutoff = retention_days.map(|d| mdrv_db::now_ms() - d.saturating_mul(86_400_000));
    // keep=N caps the number of retained backups; without it, retention_days
    // alone governs (everything unexpired stays).
    let deletable_keep = match keep {
        Some(k) => dirs.len().saturating_sub(k.max(1)),
        None => 0,
    };
    let mut removed = 0usize;
    for (i, (ts, p)) in dirs.iter().enumerate() {
        // Union of the two deletion rules; the newest dir is always exempt.
        let expired = cutoff.is_some_and(|c| *ts < c) && i + 1 < dirs.len();
        let excess = i < deletable_keep;
        if expired || excess {
            std::fs::remove_dir_all(p).map_err(|e| format!("prune {}: {e}", p.display()))?;
            removed += 1;
        }
    }
    Ok((dirs.len() - removed, removed, partials))
}

/// Age at which prune removes the partial dir of a backup that never
/// finished.
const PARTIAL_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;

/// Remove partial dirs of backups that died mid-way (`.<name>.partial`,
/// see `backup::run`) once they have not changed for a day. A young one
/// is left alone: it may be a backup in progress. A backup is built to
/// survive that too: losing its dir only makes it fail, cleanly.
fn sweep_partials(recovery: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(recovery) else {
        return 0;
    };
    let now = mdrv_db::now_ms();
    let mut removed = 0;
    for e in rd.flatten() {
        let p = e.path();
        let partial = p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.') && n.ends_with(".partial"));
        if !partial || !p.is_dir() {
            continue;
        }
        let changed_ms = std::fs::metadata(&p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if now - changed_ms >= PARTIAL_MAX_AGE_MS && std::fs::remove_dir_all(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

pub(crate) fn count_backups(recovery: &Path) -> usize {
    std::fs::read_dir(recovery)
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    e.path().is_dir()
                        && e.file_name().to_str().and_then(backup_ts).is_some()
                        && is_backup_dir(&e.path())
                })
                .count()
        })
        .unwrap_or(0)
}

type JobOut = (String, String, Option<i64>, Option<String>);

/// (result, detail, applied_lsn, backup dir) — result is
/// ok | skipped | error | not_initialized.
fn run_job(j: &Job) -> JobOut {
    if !j.data_dir.join("live/fjall").is_dir() {
        return (
            "not_initialized".into(),
            "no live/fjall — run `mdrv-db init` first".into(),
            None,
            None,
        );
    }
    let name = crate::resolve_name(&j.data_dir, &j.name);
    let mut engine = match open_engine(&j.data_dir, &name, true, false) {
        Ok(e) => e,
        Err(e) => return ("skipped".into(), e, None, None),
    };
    let dest = j
        .data_dir
        .join("recovery")
        .join(format!("{}-daemon", mdrv_db::now_ms()));
    let dest_str = dest.display().to_string();
    let mut lsn = None;
    let step = mdrv_db::backup::run(&engine, &dest)
        .map_err(|e| e.to_string())
        .and_then(|b| {
            lsn = b.manifest.get("applied_lsn").and_then(|v| v.as_i64());
            mdrv_db::verify::run_backup(&dest).map_err(|e| e.to_string())
        })
        .and_then(|v| {
            if v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false) {
                let l = lsn.map(|x| x.to_string()).unwrap_or_else(|| "?".into());
                // backup::run already checkpointed to its ceiling; this is a
                // ceiling-honoring no-op kept as belt-and-braces
                engine
                    .checkpoint_upto(lsn.map(|x| x as u64).unwrap_or(0), false)
                    .map_err(|e| e.to_string())
                    .map(|n| format!("backup → {dest_str} (lsn {l}, verified, checkpoint {n})"))
            } else {
                Err(format!("backup verify FAILED: {v}"))
            }
        });
    let close_err = engine.close().err();
    match (step, close_err) {
        (Ok(d), None) => ("ok".into(), d, lsn, Some(dest_str)),
        (Ok(d), Some(e)) => (
            "error".into(),
            format!("{d}; close: {e}"),
            lsn,
            Some(dest_str),
        ),
        (Err(e), _) => ("error".into(), e, None, None),
    }
}

fn save_state(j: &Job, st: &State) {
    if let Ok(text) = serde_json::to_string_pretty(st) {
        let _ =
            mdrv_db::private::write_synced(&j.data_dir.join("daemon-state.json"), text.as_bytes());
    }
}

pub(crate) fn load_state(j: &Job) -> Option<State> {
    let text = std::fs::read_to_string(j.data_dir.join("daemon-state.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// Run one job now (used by --once and by the loop when due), then
/// retention-prune and persist the state file.
pub(crate) fn execute(j: &Job) -> State {
    let started = mdrv_db::now_ms();
    let (result, detail, lsn, backup) = match disk_guard(j) {
        Some(msg) => ("skipped".into(), msg, None, None),
        None => run_job(j),
    };
    let mut detail = detail;
    if j.retention_days.is_some() || j.keep.is_some() {
        if let Ok((kept, removed, partials)) =
            prune_backups(&j.data_dir.join("recovery"), j.retention_days, j.keep)
        {
            if removed > 0 {
                detail = format!("{detail}; pruned {removed} old backup(s), kept {kept}");
            }
            if partials > 0 {
                detail = format!("{detail}; removed {partials} unfinished backup dir(s)");
            }
        }
    }
    let (next_run_ms, schedule_note) = after_run(j.cron.as_deref(), &ZonedDateTime::now());
    if let Some(note) = schedule_note {
        detail = format!("{detail}; {note}");
    }
    let st = State {
        slug: j.slug.clone(),
        last_run_ms: started,
        last_result: result,
        detail,
        next_run_ms,
        last_backup: backup,
        applied_lsn: lsn,
    };
    save_state(j, &st);
    st
}

fn validate(js: &[Job]) -> Result<(), String> {
    for j in js {
        if let Some(c) = &j.cron {
            // Parsed, and asked for a next run: a schedule that can never
            // fire is a config error, not a job that sleeps forever.
            next_zoned(c, &ZonedDateTime::now()).map_err(|e| format!("[{}] {e}", j.slug))?;
        }
    }
    Ok(())
}

pub fn run(
    slug: Option<&str>,
    once: bool,
    interval_secs: u64,
    bind: Option<String>,
    port: Option<u16>,
    console: Option<PathBuf>,
) -> ExitCode {
    let (cfg_path, cfg) = match load_fleet() {
        Ok(x) => x,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    let mut js: Vec<Job> = jobs(&cfg);
    if let Some(f) = slug {
        js.retain(|j| j.slug == f);
        if js.is_empty() {
            eprintln!("no fleet entry '{f}' in {}", cfg_path.display());
            return ExitCode::from(1);
        }
    }
    if let Err(e) = validate(&js) {
        eprintln!("{e}");
        return ExitCode::from(1);
    }
    let sched: Vec<&Job> = js.iter().filter(|j| j.cron.is_some()).collect();
    if js.is_empty() {
        println!(
            "no [db.*] entries in {} — nothing to serve",
            cfg_path.display()
        );
        return ExitCode::SUCCESS;
    }
    if sched.is_empty() {
        println!(
            "no [db.*.backup] cron entries — serving admin REST/console without scheduled backups"
        );
    }
    if once {
        let mut errors = 0usize;
        for j in &sched {
            let st = execute(j);
            println!("[{}] {} {}", j.slug, st.last_result, st.detail);
            if st.last_result == "error" {
                errors += 1;
            }
        }
        return if errors > 0 {
            ExitCode::from(1)
        } else {
            ExitCode::SUCCESS
        };
    }
    // Server mode: scheduler loop + admin REST + SSE + console.
    let data_root = cfg
        .get("sched")
        .and_then(|s| s.get("data_root"))
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .unwrap_or_else(crate::config::default_data_root);
    // [daemon] host/port in the fleet config are the defaults; flags win.
    let daemon_cfg = cfg.get("daemon");
    let bind = bind.or_else(|| {
        daemon_cfg
            .and_then(|d| d.get("host"))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    });
    let port = port.or_else(|| {
        daemon_cfg
            .and_then(|d| d.get("port"))
            .and_then(|v| v.as_integer())
            .map(|p| p as u16)
    });
    match server::serve(server::Opts {
        bind,
        port,
        console,
        interval_secs,
        jobs: js,
        config_path: cfg_path,
        data_root,
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(1)
        }
    }
}

pub fn status(slug: Option<&str>, json: bool) -> ExitCode {
    let (cfg_path, cfg) = match load_fleet() {
        Ok(x) => x,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    let mut js: Vec<Job> = jobs(&cfg);
    if let Some(f) = slug {
        js.retain(|j| j.slug == f);
        if js.is_empty() {
            eprintln!("no fleet entry '{f}' in {}", cfg_path.display());
            return ExitCode::from(1);
        }
    }
    if let Err(e) = validate(&js) {
        eprintln!("{e}");
        return ExitCode::from(1);
    }
    if js.is_empty() {
        println!("(no [db.*] entries) [{cfg_path:?}]");
        return ExitCode::SUCCESS;
    }
    if json {
        let rows: Vec<serde_json::Value> = js
            .iter()
            .map(|j| {
                let st = load_state(j);
                serde_json::json!({
                    "slug": j.slug,
                    "name": j.name,
                    "data_dir": j.data_dir.display().to_string(),
                    "cron": j.cron,
                    "initialized": j.data_dir.join("live/fjall").is_dir(),
                    "backups": count_backups(&j.data_dir.join("recovery")),
                    "last_run_ms": st.as_ref().map(|s| s.last_run_ms),
                    "last_result": st
                        .as_ref()
                        .map(|s| s.last_result.clone())
                        .unwrap_or_else(|| "never".into()),
                    "detail": st.as_ref().map(|s| s.detail.clone()).unwrap_or_default(),
                    "next_run_ms": st.as_ref().and_then(|s| s.next_run_ms),
                    "applied_lsn": st.as_ref().and_then(|s| s.applied_lsn),
                    "last_backup": st.as_ref().and_then(|s| s.last_backup.clone()),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
        );
        return ExitCode::SUCCESS;
    }
    println!(
        "{:<18} {:<16} {:<20} {:<20} {:>7}  detail",
        "slug", "result", "last", "next", "backups"
    );
    for j in &js {
        let (result, last, next, detail) = match load_state(j) {
            Some(s) => {
                let mut d = s.detail;
                if let Some(b) = s.last_backup {
                    let base = Path::new(&b)
                        .file_name()
                        .map(|x| x.to_string_lossy().into_owned())
                        .unwrap_or(b);
                    d = format!("{d} [{base}]");
                }
                if let Some(l) = s.applied_lsn {
                    d = format!("{d} lsn={l}");
                }
                (
                    s.last_result,
                    ts(s.last_run_ms),
                    s.next_run_ms.map_or_else(|| "never".into(), ts),
                    d,
                )
            }
            None => ("never".into(), "-".into(), "-".into(), String::new()),
        };
        let backups = count_backups(&j.data_dir.join("recovery"));
        println!(
            "{:<18} {result:<16} {last:<20} {next:<20} {backups:>7}  {detail}",
            j.slug
        );
    }
    ExitCode::SUCCESS
}

/// The systemd user unit. SIGTERM is handled by the daemon (it stops
/// scheduling and lets a running job finish), so the stop only needs a
/// generous timeout, not a different signal.
fn unit_text(exe: &Path) -> String {
    format!(
        "[Unit]\nDescription=mdrv-db fleet daemon (scheduled backups)\nAfter=local-fs.target\n\n\
         [Service]\nExecStart=\"{}\" daemon run\nRestart=on-failure\nRestartSec=10\n\
         KillMode=mixed\nTimeoutStopSec=120\nNoNewPrivileges=yes\nPrivateTmp=yes\n\n\
         [Install]\nWantedBy=default.target\n",
        exe.display()
    )
}

pub fn install() -> ExitCode {
    if !cfg!(target_os = "linux") {
        eprintln!("`daemon install` writes a systemd user unit, which is Linux-only;");
        eprintln!("elsewhere run `mdrv-db daemon run` from your service manager.");
        return ExitCode::from(2);
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("cannot resolve executable path: {e}");
            return ExitCode::from(1);
        }
    };
    let Some(config_dir) = crate::config::config_home() else {
        eprintln!("cannot resolve config dir: no XDG_CONFIG_HOME/HOME/APPDATA");
        return ExitCode::from(1);
    };
    let dir = config_dir.join("systemd/user");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("cannot create {dir:?}: {e}");
        return ExitCode::from(1);
    }
    let unit = unit_text(&exe);
    let path = dir.join("mdrv-db.service");
    match std::fs::write(&path, unit) {
        Ok(_) => {
            println!("unit written: {}", path.display());
            println!("enable with:  systemctl --user daemon-reload");
            println!("              systemctl --user enable --now mdrv-db");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("cannot write {path:?}: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_ts_accepts_only_backup_suffixes() {
        assert_eq!(backup_ts("1730000000000-daemon"), Some(1730000000000));
        assert_eq!(backup_ts("1730000000000-offline"), Some(1730000000000));
        assert_eq!(backup_ts("1730000000000-migrate"), Some(1730000000000));
        // user dirs that merely start with digits must never count
        assert_eq!(backup_ts("123-notes"), None);
        assert_eq!(backup_ts("999"), None);
        assert_eq!(backup_ts("not-a-backup"), None);
        assert_eq!(backup_ts("123-backup"), None);
    }
    #[test]
    fn unit_stops_gently_and_is_hardened() {
        let u = unit_text(Path::new("/opt/mdrv-db/bin/mdrv-db"));
        assert!(u.starts_with("[Unit]\n"), "a unit file");
        for want in [
            "ExecStart=\"/opt/mdrv-db/bin/mdrv-db\" daemon run",
            "KillMode=mixed",
            "TimeoutStopSec=120",
            "NoNewPrivileges=yes",
            "PrivateTmp=yes",
            "WantedBy=default.target",
        ] {
            assert!(u.contains(want), "the unit lacks {want:?}");
        }
        // the daemon handles SIGTERM itself: the default stop signal is right
        assert!(!u.contains("KillSignal="));
    }

    fn job(slug: &str, cron: Option<&str>) -> Job {
        Job {
            slug: slug.into(),
            data_dir: PathBuf::from(slug),
            name: None,
            cron: cron.map(String::from),
            retention_days: None,
            keep: None,
            min_free: None,
            title: None,
            description: None,
            labels: None,
            order: None,
        }
    }

    /// A wall-clock time in a zone with daylight-saving changes, so the
    /// schedule tests give the same answer on every machine.
    fn at(iso_utc: &str) -> ZonedDateTime {
        iso_utc
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::get("Europe/Berlin").unwrap())
    }

    /// The first run after `from`, as local wall-clock time with its offset.
    fn next(expr: &str, from: &ZonedDateTime) -> String {
        next_zoned(expr, from)
            .map(|z| z.strftime("%Y-%m-%d %H:%M:%S %z").to_string())
            .unwrap_or_else(|e| format!("ERR {e}"))
    }

    #[test]
    fn schedule_aliases_and_field_counts() {
        // a Friday, 01:00 CET
        let fri = at("2026-11-27T00:00:00Z");
        for (expr, want) in [
            ("hourly", "2026-11-27 02:00:00 +0100"),
            ("daily", "2026-11-27 03:00:00 +0100"),
            ("weekly", "2026-11-29 03:00:00 +0100"),
            ("monthly", "2026-12-01 03:00:00 +0100"),
            (" DAILY ", "2026-11-27 03:00:00 +0100"),
            ("@daily", "2026-11-28 00:00:00 +0100"),
            // five fields start at the minute, six at the second,
            // seven end in a year
            ("30 2 * * *", "2026-11-27 02:30:00 +0100"),
            ("0 30 2 * * *", "2026-11-27 02:30:00 +0100"),
            ("0 30 2 * * * 2026", "2026-11-27 02:30:00 +0100"),
        ] {
            assert_eq!(next(expr, &fri), want, "{expr}");
        }
        // a year that has passed leaves nothing to run
        assert_eq!(
            next("0 30 2 * * * 2025", &fri),
            "ERR cron '0 30 2 * * * 2025' never fires"
        );
    }

    #[test]
    fn schedule_weekdays_count_from_sunday() {
        let fri = at("2026-11-27T00:00:00Z");
        for (expr, want) in [
            ("0 3 * * 6", "2026-11-28 03:00:00 +0100"), // Saturday
            ("0 3 * * 0", "2026-11-29 03:00:00 +0100"), // Sunday
            ("0 3 * * 7", "2026-11-29 03:00:00 +0100"), // Sunday too
            ("0 3 * * 1", "2026-11-30 03:00:00 +0100"), // Monday
            ("0 3 * * mon", "2026-11-30 03:00:00 +0100"),
        ] {
            assert_eq!(next(expr, &fri), want, "{expr}");
        }
    }

    #[test]
    fn schedule_day_of_month_and_weekday() {
        // a Sunday
        let sun = at("2026-11-01T00:00:00Z");
        // a day matching either one fires ...
        assert_eq!(next("0 3 1 * mon", &sun), "2026-11-01 03:00:00 +0100");
        // ... unless `+` asks for both on one day (Feb 1st 2027 is a Monday)
        assert_eq!(next("0 3 1 * +mon", &sun), "2027-02-01 03:00:00 +0100");
    }

    #[test]
    fn schedule_across_daylight_saving_changes() {
        // spring forward in Europe/Berlin: 02:00 becomes 03:00 on 2027-03-28
        let before_gap = at("2027-03-28T00:00:00Z");
        // a job with one time of day runs at the first valid second after it
        assert_eq!(
            next("0 30 2 * * *", &before_gap),
            "2027-03-28 03:00:00 +0200"
        );
        // on a day that does not match the day after the gap it is skipped
        assert_eq!(
            next("0 30 2 27 * *", &before_gap),
            "2027-04-27 02:30:00 +0200"
        );
        // fall back: 03:00 becomes 02:00 on 2027-10-31
        let first_pass = at("2027-10-31T00:00:00Z");
        assert_eq!(
            next("0 30 2 * * *", &first_pass),
            "2027-10-31 02:30:00 +0200"
        );
        // its time occurs twice and it runs once: next is the next day
        let just_ran = at("2027-10-31T00:30:05Z");
        assert_eq!(next("0 30 2 * * *", &just_ran), "2027-11-01 02:30:00 +0100");
        // a job with a step runs at every time that occurs twice
        assert_eq!(next("*/30 * * * *", &just_ran), "2027-10-31 02:00:00 +0100");
    }

    #[test]
    fn schedule_errors_name_the_expression() {
        let fri = at("2026-11-27T00:00:00Z");
        for (expr, want) in [
            ("not a cron", "bad cron 'not a cron': "),
            ("", "bad cron '': "),
            ("0 3 * * 8", "bad cron '0 3 * * 8': "),
        ] {
            assert!(
                next_zoned(expr, &fri).unwrap_err().starts_with(want),
                "{expr:?}"
            );
        }
        // February 31st never exists
        assert_eq!(
            next("0 0 31 2 *", &fri),
            "ERR cron '0 0 31 2 *' never fires"
        );
        // so the daemon refuses it at startup, naming the slug
        let js = [job("a", Some("0 0 31 2 *")), job("b", None)];
        assert_eq!(
            validate(&js).unwrap_err(),
            "[a] cron '0 0 31 2 *' never fires"
        );
        assert!(validate(&[job("a", Some("daily")), job("b", None)]).is_ok());
    }

    #[test]
    fn a_schedule_that_ran_out_does_not_become_daily() {
        let fri = at("2026-11-27T00:00:00Z");
        let daily = at("2026-11-27T02:00:00Z").timestamp().as_millisecond();
        assert_eq!(after_run(Some("daily"), &fri), (Some(daily), None));
        assert_eq!(after_run(None, &fri), (None, None));
        let (next_run_ms, note) = after_run(Some("0 30 2 * * * 2025"), &fri);
        assert_eq!(next_run_ms, None);
        assert_eq!(note, Some("schedule has no further occurrence"));
        // the state file keeps "never" apart from a time
        let state = |next_run_ms: &str| {
            format!(
                r#"{{"slug":"a","last_run_ms":1,"last_result":"ok","detail":"","next_run_ms":{next_run_ms}}}"#
            )
        };
        let st: State = serde_json::from_str(&state("null")).unwrap();
        assert_eq!(st.next_run_ms, None);
        let st: State = serde_json::from_str(&state("5")).unwrap();
        assert_eq!(st.next_run_ms, Some(5));
        assert_eq!(
            serde_json::to_value(State {
                next_run_ms: None,
                ..st.clone()
            })
            .unwrap()["next_run_ms"],
            serde_json::Value::Null
        );
    }
}
