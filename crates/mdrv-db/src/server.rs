//! Admin REST + SSE + console serving for `mdrv-db daemon run`.
//!
//! Contract:
//!   POST /login {token}            -> HttpOnly SameSite=Strict session cookie
//!   POST /logout                   -> clears the session
//!   GET  /api/status               -> fleet snapshot (per-slug state + backups)
//!   GET  /api/slugs/{slug}/backups -> recovery dir listing + manifest summaries
//!   GET  /api/slugs/{slug}/report  -> offline report dump (409 when owner runs)
//!   POST /api/slugs/{slug}/backup  -> run one job now (backup->verify->checkpoint)
//!   POST /api/slugs/{slug}/prune   -> retention prune now (retention + keep)
//!   GET  /api/version              -> binary version (authed)
//!   GET  /healthz                  -> liveness probe (no auth)
//!   GET  /api/events               -> SSE: job.started / job.finished / status
//!                                    (the stream ends with a `stopping` event)
//!   PATCH /api/slugs/{slug}/meta  -> set title/description/labels (config edit)
//!   PATCH /api/fleet/order        -> move a slug up/down (config edit)
//!
//! Auth: `MDRV_DB_ADMIN_TOKEN`; when unset a token is generated and printed
//! once. All routes except POST /login require the session cookie.

use crate::daemon::{self, Job, State as JobState};
use axum::extract::{Path as ReqPath, Query, State as AxState};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio_stream::wrappers::{BroadcastStream, IntervalStream};
use tokio_stream::StreamExt;

static CONSOLE: include_dir::Dir = include_dir::include_dir!("$CARGO_MANIFEST_DIR/console-dist");

const COOKIE: &str = "mdrv_db_session";

/// A session lives as long as its cookie: seven days from login, with no
/// sliding renewal (the cookie's Max-Age says the same).
const SESSION_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// The stop sequence publishes two events on purpose: the first reaches
/// every open console, the second only wakes the streams (see `events`).
const STOPPING_EVENT: &str = r#"{"type":"stopping"}"#;
const STOP_WAKE_EVENT: &str = r#"{"type":"stopping.wake"}"#;

pub(crate) struct App {
    jobs: RwLock<Vec<Job>>,
    config_path: PathBuf,
    token: String,
    /// session id -> created ms. Entries expire after `SESSION_TTL_MS`
    /// (checked when used, swept at the next login).
    sessions: Mutex<HashMap<String, i64>>,
    events: tokio::sync::broadcast::Sender<String>,
    states: Mutex<HashMap<String, JobState>>,
    /// slugs with an in-flight scheduled job (prevents re-fire every tick
    /// while the blocking job runs)
    running: Mutex<HashSet<String>>,
    console: Option<PathBuf>,
    /// Flips to true when the stop signal arrives; every event stream ends
    /// with it, so an open console tab cannot hold the server open.
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    #[allow(dead_code)]
    lock: std::fs::File,
}

/// The first of ctrl-c (SIGINT) and SIGTERM.
async fn stop_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            // no signal stream here (a restricted container): ctrl-c remains
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

/// Slugs whose cron job should run now: cron'd, not already in flight, and
/// either never run under this daemon (first-run bootstrap — a missing
/// state must not silence a job forever) or past its next_run_ms. A job
/// whose schedule ran out has no next run and is never due again.
fn due_jobs(
    jobs: &[Job],
    states: &HashMap<String, JobState>,
    running: &HashSet<String>,
    now: i64,
) -> Vec<Job> {
    jobs.iter()
        .filter(|j| j.cron.is_some())
        .filter(|j| !running.contains(&j.slug))
        .filter(|j| match states.get(&j.slug) {
            Some(s) => s.next_run_ms.is_some_and(|next| now >= next),
            None => true,
        })
        .cloned()
        .collect()
}

/// `n` random bytes as hex, from the operating system's random source
/// (every platform; there is no weaker fallback on purpose: without a
/// random source there is no session id worth issuing).
fn urandom_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).expect("OS random source");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn cookie_of(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        // exact name match: a prefix strip would let `mdrv_db_session2`
        // (or an attacker-chosen lookalike) satisfy the auth check
        if let Some((name, v)) = part.split_once('=') {
            if name == COOKIE {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn authed(app: &App, headers: &HeaderMap) -> bool {
    let Some(sid) = cookie_of(headers) else {
        return false;
    };
    let Ok(mut m) = app.sessions.lock() else {
        return false;
    };
    match m.get(&sid).copied() {
        Some(created) if session_alive(created, mdrv_db::now_ms()) => true,
        Some(_) => {
            m.remove(&sid); // expired: forget it here and now
            false
        }
        None => false,
    }
}

/// Is a session created at `created_ms` still valid at `now_ms`?
fn session_alive(created_ms: i64, now_ms: i64) -> bool {
    now_ms.saturating_sub(created_ms) <= SESSION_TTL_MS
}

/// Equality of two digests without a data-dependent branch: the login
/// token compare must not leak the token byte by byte through timing.
fn digests_equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn content_type(p: &str) -> &'static str {
    match p.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "map" => "application/json",
        _ => "application/octet-stream",
    }
}

/// Resolve a console-relative path inside the `--console` override dir.
/// Both sides are canonicalized: a lexical `starts_with` is defeated by
/// dot-segment requests (`--path-as-is /../../etc/passwd`) that resolve
/// outside the served directory. Returns None unless the file exists
/// inside the dir after symlink/dot-segment resolution.
fn safe_console_path(dir: &std::path::Path, rel: &str) -> Option<std::path::PathBuf> {
    let canon_dir = std::fs::canonicalize(dir).ok()?;
    let p = std::fs::canonicalize(dir.join(rel)).ok()?;
    (p.is_file() && p.starts_with(&canon_dir)).then_some(p)
}

async fn console_asset(app: Arc<App>, path: &str) -> Response {
    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if let Some(dir) = &app.console {
        if let Some(p) = safe_console_path(dir, rel) {
            if let Ok(bytes) = std::fs::read(&p) {
                return (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, content_type(rel))],
                    bytes,
                )
                    .into_response();
            }
        }
    }
    if let Some(f) = CONSOLE.get_file(rel) {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, content_type(rel))],
            f.contents().to_vec(),
        )
            .into_response();
    }
    // SPA fallback: unknown non-asset paths get the shell.
    if !rel.contains('.') {
        if let Some(f) = CONSOLE.get_file("index.html") {
            return (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                f.contents().to_vec(),
            )
                .into_response();
        }
    }
    (StatusCode::NOT_FOUND, "not found").into_response()
}

async fn index(AxState(app): AxState<Arc<App>>) -> Response {
    console_asset(app, "/").await
}

async fn fallback(AxState(app): AxState<Arc<App>>, req: axum::extract::Request) -> Response {
    console_asset(app, req.uri().path()).await
}

async fn login(AxState(app): AxState<Arc<App>>, Json(body): Json<serde_json::Value>) -> Response {
    let given = body.get("token").and_then(|v| v.as_str()).unwrap_or("");
    let a = blake3::hash(given.as_bytes());
    let b = blake3::hash(app.token.as_bytes());
    if !digests_equal(a.as_bytes(), b.as_bytes()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "bad token"})),
        )
            .into_response();
    }
    let sid = urandom_hex(32);
    let now = mdrv_db::now_ms();
    if app
        .sessions
        .lock()
        .map(|mut m| {
            m.retain(|_, created| session_alive(*created, now));
            m.insert(sid.clone(), now)
        })
        .is_err()
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, "session store").into_response();
    }
    let mut resp = Json(json!({"ok": true})).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        format!("{COOKIE}={sid}; HttpOnly; SameSite=Strict; Path=/; Max-Age=604800")
            .parse()
            .expect("cookie name and session id are server-generated ASCII"),
    );
    resp
}

async fn logout(AxState(app): AxState<Arc<App>>, headers: HeaderMap) -> Response {
    if let Some(s) = cookie_of(&headers) {
        if let Ok(mut m) = app.sessions.lock() {
            m.remove(&s);
        }
    }
    let mut resp = Json(json!({"ok": true})).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        format!("{COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
            .parse()
            .expect("cookie name is a compile-time constant"),
    );
    resp
}

fn entry_json(j: &Job, states: &Mutex<HashMap<String, JobState>>) -> serde_json::Value {
    let states = states.lock().ok();
    let st = states
        .as_ref()
        .and_then(|m| m.get(&j.slug))
        .cloned()
        .or_else(|| daemon::load_state(j));
    let (last_run_ms, last_result, detail, next_run_ms, last_backup, applied_lsn) = match st {
        Some(s) => (
            Some(s.last_run_ms),
            s.last_result,
            s.detail,
            s.next_run_ms,
            s.last_backup,
            s.applied_lsn,
        ),
        None => (None, "never".into(), String::new(), None, None, None),
    };
    json!({
        "slug": j.slug,
        "name": j.name,
        "title": j.title,
        "description": j.description,
        "labels": j.labels,
        "data_dir": j.data_dir.display().to_string(),
        "cron": j.cron,
        "retention_days": j.retention_days,
        "initialized": j.data_dir.join("live/fjall").is_dir(),
        "backups": daemon::count_backups(&j.data_dir.join("recovery")),
        "last_run_ms": last_run_ms,
        "last_result": last_result,
        "detail": detail,
        "next_run_ms": next_run_ms,
        "last_backup": last_backup,
        "applied_lsn": applied_lsn,
    })
}

fn snapshot(app: &App) -> serde_json::Value {
    let jobs = app.jobs.read().map(|g| g.clone()).unwrap_or_default();
    let slugs: Vec<serde_json::Value> = jobs.iter().map(|j| entry_json(j, &app.states)).collect();
    json!({"type": "status", "slugs": slugs})
}

async fn status(AxState(app): AxState<Arc<App>>, headers: HeaderMap) -> Response {
    if !authed(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    Json(snapshot(&app)).into_response()
}

fn job_of(app: &App, slug: &str) -> Option<Job> {
    let jobs = app.jobs.read().ok()?;
    jobs.iter().find(|j| j.slug == slug).cloned()
}

async fn backups(
    AxState(app): AxState<Arc<App>>,
    ReqPath(slug): ReqPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authed(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    let Some(j) = job_of(&app, &slug) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such slug"})),
        )
            .into_response();
    };
    let recovery = j.data_dir.join("recovery");
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&recovery) {
        let mut dirs: Vec<(i64, PathBuf)> = rd
            .flatten()
            .map(|e| e.path())
            .filter_map(|p| {
                let name = p.file_name()?.to_string_lossy().into_owned();
                daemon::backup_ts(&name)
                    .filter(|_| daemon::is_backup_dir(&p))
                    .map(|ts| (ts, p))
            })
            .collect();
        dirs.sort_by_key(|b| std::cmp::Reverse(b.0));
        for (ts, p) in dirs {
            let mut bytes = 0u64;
            let mut files = 0usize;
            let mut lsn = None;
            if let Ok(text) = std::fs::read_to_string(p.join("manifest.json")) {
                if let Ok(m) = serde_json::from_str::<serde_json::Value>(&text) {
                    lsn = m.get("applied_lsn").and_then(|v| v.as_i64());
                    if let Some(fs) = m.get("files").and_then(|v| v.as_array()) {
                        files = fs.len();
                        bytes = fs
                            .iter()
                            .filter_map(|f| f.get("bytes").and_then(|b| b.as_u64()))
                            .sum();
                    }
                }
            }
            out.push(json!({
                "name": p.file_name().map(|n| n.to_string_lossy().into_owned()),
                "ts_ms": ts,
                "bytes": bytes,
                "files": files,
                "applied_lsn": lsn,
            }));
        }
    }
    Json(json!({"type": "backups", "slug": slug, "backups": out})).into_response()
}

async fn report(
    AxState(app): AxState<Arc<App>>,
    ReqPath(slug): ReqPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !authed(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    let Some(j) = job_of(&app, &slug) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such slug"})),
        )
            .into_response();
    };
    let limit: usize = q
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(500)
        .clamp(1, 10_000);
    let dir = j.data_dir.clone();
    let name = j.name.clone();
    let opened = tokio::task::spawn_blocking(move || {
        let n = crate::resolve_name(&dir, &name);
        crate::engine_open::open_engine(&dir, &n, false, false).map(|mut e| {
            let out = e.report_export(0, limit);
            let _ = e.close();
            out
        })
    })
    .await
    .map_err(|e| e.to_string());
    // spawn_blocking returns join > open_engine > report_export nesting:
    // open errors live at level 2 (Ok(Err)), export errors at level 3.
    match opened {
        Ok(Ok(Ok(lines))) => {
            Json(json!({"type": "report", "slug": slug, "entries": lines})).into_response()
        }
        Ok(Err(e)) => (
            StatusCode::CONFLICT,
            Json(json!({"error": e, "hint": "database in use (owner running?)"})),
        )
            .into_response(),
        Ok(Ok(Err(e))) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("report task failed: {e}")})),
        )
            .into_response(),
    }
}

async fn backup_now(
    AxState(app): AxState<Arc<App>>,
    ReqPath(slug): ReqPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authed(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    let Some(j) = job_of(&app, &slug) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such slug"})),
        )
            .into_response();
    };
    if !j.data_dir.join("live").is_dir() || !j.data_dir.join("recovery").is_dir() {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "not an mdrv-db init skeleton (live/ + recovery/ missing)",
                "hint": "run `mdrv-db init <data_dir>`, or back up this database from its owner process",
            })),
        )
            .into_response();
    }
    publish_started(&app, &slug);
    let j2 = j.clone();
    let st = tokio::task::spawn_blocking(move || daemon::execute(&j2))
        .await
        .map_err(|e| e.to_string());
    let st = match st {
        Ok(s) => s,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response()
        }
    };
    publish(&app, &st);
    Json(json!({"type": "job.finished", "state": st})).into_response()
}

async fn prune(
    AxState(app): AxState<Arc<App>>,
    ReqPath(slug): ReqPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authed(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    let Some(j) = job_of(&app, &slug) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such slug"})),
        )
            .into_response();
    };
    if !j.data_dir.join("recovery").is_dir() {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "no recovery/ directory — nothing to prune",
                "hint": "run `mdrv-db init <data_dir>` first",
            })),
        )
            .into_response();
    }
    let recovery = j.data_dir.join("recovery");
    let retention = j.retention_days;
    let keep = j.keep;
    let pruned =
        tokio::task::spawn_blocking(move || daemon::prune_backups(&recovery, retention, keep))
            .await;
    match pruned {
        Ok(Ok((kept, removed, partials))) => Json(
            json!({"type": "prune", "slug": slug, "kept": kept, "removed": removed, "partials": partials}),
        )
        .into_response(),
        Ok(Err(e)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// Body validation: `null` (or empty string / empty array) removes the
/// key; strings are trimmed and length-capped; labels are capped in
/// count and length.
fn meta_str(v: &serde_json::Value, field: &str, max: usize) -> Result<Option<String>, String> {
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Ok(None)
            } else if t.len() > max {
                Err(format!("{field} too long (max {max} chars)"))
            } else {
                Ok(Some(t.to_string()))
            }
        }
        _ => Err(format!("{field} must be a string or null")),
    }
}

fn meta_labels(v: &serde_json::Value) -> Result<Option<Vec<String>>, String> {
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Array(a) => {
            let mut out = Vec::new();
            for item in a {
                let s = item
                    .as_str()
                    .ok_or_else(|| "labels must be strings".to_string())?
                    .trim()
                    .to_string();
                if s.is_empty() {
                    continue;
                }
                if s.len() > 32 {
                    return Err("label too long (max 32 chars)".into());
                }
                out.push(s);
            }
            if out.len() > 8 {
                return Err("too many labels (max 8)".into());
            }
            if out.is_empty() {
                Ok(None)
            } else {
                Ok(Some(out))
            }
        }
        _ => Err("labels must be an array of strings or null".into()),
    }
}

/// Parsed PATCH body: (title, description, labels); None removes a key.
type MetaPatch = (Option<String>, Option<String>, Option<Vec<String>>);

/// Fleet-config edit: title/description/labels for one slug. Writes the
/// config file via toml_edit (comments preserved), swaps the in-memory
/// job, and publishes a `meta` SSE event.
async fn meta(
    AxState(app): AxState<Arc<App>>,
    ReqPath(slug): ReqPath<String>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !authed(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    if job_of(&app, &slug).is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such slug"})),
        )
            .into_response();
    }
    let (Some(tv), Some(dv), Some(lv)) = (
        body.get("title"),
        body.get("description"),
        body.get("labels"),
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "meta body must include title, description, labels"})),
        )
            .into_response();
    };
    let parsed: Result<MetaPatch, String> = (|| {
        Ok((
            meta_str(tv, "title", 120)?,
            meta_str(dv, "description", 400)?,
            meta_labels(lv)?,
        ))
    })();
    let (title, description, labels) = match parsed {
        Ok(x) => x,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response();
        }
    };
    if let Err(e) = crate::config::set_slug_meta(
        &app.config_path,
        &slug,
        title.as_deref(),
        description.as_deref(),
        labels.as_deref(),
    ) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
    }
    if let Ok(mut jobs) = app.jobs.write() {
        if let Some(slot) = jobs.iter_mut().find(|x| x.slug == slug) {
            slot.title = title.clone();
            slot.description = description.clone();
            slot.labels = labels.clone();
        }
    }
    let updated = match job_of(&app, &slug) {
        Some(j) => entry_json(&j, &app.states),
        None => json!({"slug": slug}),
    };
    let _ = app.events.send(
        json!({"type": "meta", "slug": slug, "title": title, "description": description, "labels": labels})
            .to_string(),
    );
    Json(json!({"type": "meta", "slug": slug, "entry": updated})).into_response()
}

/// Move one slug up/down in the fleet display order. Ranks are rewritten
/// densely (order = 0..n) into the fleet config; the in-memory job list is
/// swapped to match and a full status frame is broadcast.
async fn reorder(
    AxState(app): AxState<Arc<App>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if !authed(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    let slug = body.get("slug").and_then(|v| v.as_str()).unwrap_or("");
    let direction = body.get("direction").and_then(|v| v.as_str()).unwrap_or("");
    if slug.is_empty() || !matches!(direction, "up" | "down") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "body must be {slug, direction: up|down}"})),
        )
            .into_response();
    }
    let mut seq: Vec<String> = app
        .jobs
        .read()
        .map(|g| g.iter().map(|j| j.slug.clone()).collect())
        .unwrap_or_default();
    let Some(idx) = seq.iter().position(|s| s == slug) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no such slug"})),
        )
            .into_response();
    };
    let target = match direction {
        "up" if idx > 0 => Some(idx - 1),
        "down" if idx + 1 < seq.len() => Some(idx + 1),
        _ => None,
    };
    if let Some(t) = target {
        seq.swap(idx, t);
        let ranks: Vec<(String, i64)> = seq
            .iter()
            .enumerate()
            .map(|(i, s)| (s.clone(), i as i64))
            .collect();
        if let Err(e) = crate::config::set_slug_orders(&app.config_path, &ranks) {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
        }
        if let Ok(mut jobs) = app.jobs.write() {
            jobs.swap(idx, t);
        }
        let _ = app.events.send(snapshot(&app).to_string());
    }
    Json(json!({"type": "order", "slugs": seq})).into_response()
}

async fn healthz() -> Response {
    Json(json!({"ok": true})).into_response()
}

async fn version(AxState(app): AxState<Arc<App>>, headers: HeaderMap) -> Response {
    if !authed(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    Json(json!({"version": env!("CARGO_PKG_VERSION")})).into_response()
}

fn publish_started(app: &Arc<App>, slug: &str) {
    let _ = app
        .events
        .send(json!({"type": "job.started", "slug": slug, "ts_ms": mdrv_db::now_ms()}).to_string());
}

fn publish(app: &Arc<App>, st: &JobState) {
    if let Ok(mut m) = app.states.lock() {
        m.insert(st.slug.clone(), st.clone());
    }
    let _ = app.events.send(
        json!({
            "type": "job.finished",
            "slug": st.slug,
            "result": st.last_result,
            "detail": st.detail,
            "last_run_ms": st.last_run_ms,
            "next_run_ms": st.next_run_ms,
            "last_backup": st.last_backup,
        })
        .to_string(),
    );
    let _ = app.events.send(snapshot(app).to_string());
}

async fn events(AxState(app): AxState<Arc<App>>, headers: HeaderMap) -> Response {
    if !authed(&app, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    let rx = app.events.subscribe();
    let first = snapshot(&app).to_string();
    let app2 = app.clone();
    // event bodies (JSON) as strings; the heartbeat is an empty body
    let stream = BroadcastStream::new(rx).filter_map(move |x| match x {
        Ok(data) => Some(Ok::<String, std::convert::Infallible>(data)),
        Err(_) => {
            // the only recv error is Lagged: resync with a full snapshot so
            // the client cannot silently keep a stale fleet view
            Some(Ok(snapshot(&app2).to_string()))
        }
    });
    let hb = IntervalStream::new(tokio::time::interval(std::time::Duration::from_secs(15)))
        .map(|_| Ok::<String, std::convert::Infallible>(String::new()));
    let merged = tokio_stream::StreamExt::merge(stream, hb);
    let stopped = app.shutdown_tx.subscribe();
    let bodies = tokio_stream::once(Ok::<String, std::convert::Infallible>(first))
        .chain(merged)
        // The stream ends at the stop signal. The flag is only looked at
        // when a body comes by, so the stop is published as two events: the
        // `stopping` event (which passes, the client learns why the stream
        // ends) and a wake-up right behind it (which does not).
        .take_while(move |item| {
            let body: &str = item.as_deref().unwrap_or("");
            body == STOPPING_EVENT || !*stopped.borrow()
        })
        .map(|item| {
            item.map(|body| {
                if body.is_empty() {
                    Event::default().comment("ping")
                } else {
                    Event::default().data(body)
                }
            })
        });
    Sse::new(bodies)
        .keep_alive(KeepAlive::default())
        .into_response()
}

pub(crate) struct Opts {
    pub bind: Option<String>,
    pub port: Option<u16>,
    pub console: Option<PathBuf>,
    pub interval_secs: u64,
    pub jobs: Vec<Job>,
    pub config_path: PathBuf,
    pub data_root: PathBuf,
}

/// Blocking entry called from `daemon::run` (already inside no runtime).
pub(crate) fn serve(opts: Opts) -> Result<(), String> {
    // Single-instance guard on the fleet data root. Create the root first —
    // the per-OS default (~/.local/share/mdrv-db) may not exist yet.
    std::fs::create_dir_all(&opts.data_root)
        .map_err(|e| format!("cannot create data root {}: {e}", opts.data_root.display()))?;
    // fleet data lives under it: owner-only (best effort, the dir may be shared)
    let _ = mdrv_db::private::dir(&opts.data_root);
    let lock_path = opts.data_root.join(".mdrv-db-daemon.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("cannot open {}: {e}", lock_path.display()))?;
    // std file locking (Rust >= 1.89): flock on unix, LockFileEx on windows
    lock.try_lock().map_err(|_| {
        format!(
            "another mdrv-db daemon is already running (lock {})",
            lock_path.display()
        )
    })?;

    let token = match std::env::var("MDRV_DB_ADMIN_TOKEN") {
        Ok(t) if !t.is_empty() => t,
        _ => {
            let t = urandom_hex(32);
            println!("admin token (ephemeral; set MDRV_DB_ADMIN_TOKEN to pin): {t}");
            t
        }
    };

    let host = opts.bind.clone().unwrap_or_else(|| "127.0.0.1".into());
    let port = opts.port.unwrap_or(8300);

    let (tx, _) = tokio::sync::broadcast::channel::<String>(256);
    let (shutdown_tx, _) = tokio::sync::watch::channel(false);
    let stop_tx = shutdown_tx.clone();
    let states: Mutex<HashMap<String, JobState>> = Mutex::new(HashMap::new());
    // Preload persisted states so /api/status is warm before first runs.
    for j in &opts.jobs {
        if let Some(s) = daemon::load_state(j) {
            if let Ok(mut m) = states.lock() {
                m.insert(j.slug.clone(), s);
            }
        }
    }
    let app = Arc::new(App {
        jobs: RwLock::new(opts.jobs.clone()),
        config_path: opts.config_path.clone(),
        token,
        sessions: Mutex::new(HashMap::new()),
        events: tx,
        states,
        running: Mutex::new(HashSet::new()),
        console: opts.console.clone(),
        shutdown_tx,
        lock,
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;

    rt.block_on(async move {
        // Scheduler loop (same policy as the pre-REST daemon).
        let sched_app = app.clone();
        let interval = opts.interval_secs.max(1);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(interval));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let due: Vec<Job> = {
                    let states = match sched_app.states.lock() {
                        Ok(m) => m,
                        Err(_) => continue,
                    };
                    let running = match sched_app.running.lock() {
                        Ok(m) => m,
                        Err(_) => continue,
                    };
                    let jobs = match sched_app.jobs.read() {
                        Ok(g) => g.clone(),
                        Err(_) => continue,
                    };
                    due_jobs(&jobs, &states, &running, mdrv_db::now_ms())
                };
                for j in due {
                    if let Ok(mut m) = sched_app.running.lock() {
                        m.insert(j.slug.clone());
                    }
                    publish_started(&sched_app, &j.slug);
                    let app2 = sched_app.clone();
                    let slug = j.slug.clone();
                    tokio::spawn(async move {
                        let st = tokio::task::spawn_blocking(move || daemon::execute(&j)).await;
                        match st {
                            Ok(st) => {
                                println!(
                                    "{} [{}] {} {}",
                                    daemon::ts(st.last_run_ms),
                                    st.slug,
                                    st.last_result,
                                    st.detail
                                );
                                publish(&app2, &st);
                            }
                            Err(e) => {
                                // task panicked or was cancelled: log it and
                                // clear the in-flight marker so the next
                                // tick retries instead of stalling forever
                                eprintln!(
                                    "{} [{slug}] job task failed: {e}",
                                    daemon::ts(mdrv_db::now_ms())
                                );
                            }
                        }
                        if let Ok(mut m) = app2.running.lock() {
                            m.remove(&slug);
                        }
                    });
                }
            }
        });

        let router = Router::new()
            .route("/login", post(login))
            .route("/logout", post(logout))
            .route("/healthz", get(healthz))
            .route("/api/version", get(version))
            .route("/api/status", get(status))
            .route("/api/slugs/{slug}/backups", get(backups))
            .route("/api/slugs/{slug}/report", get(report))
            .route("/api/slugs/{slug}/backup", post(backup_now))
            .route("/api/slugs/{slug}/prune", post(prune))
            .route("/api/slugs/{slug}/meta", patch(meta))
            .route("/api/fleet/order", patch(reorder))
            .route("/api/events", get(events))
            .route("/", get(index))
            .fallback(fallback)
            .with_state(app.clone());

        let shutdown_app = app.clone();
        let listener = tokio::net::TcpListener::bind((host.as_str(), port))
            .await
            .map_err(|e| format!("bind {host}:{port}: {e}"))?;
        println!(
            "mdrv-db daemon: REST + console on http://{host}:{port} (SIGINT or SIGTERM stops; skipped = owner running)"
        );
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                stop_signal().await;
                eprintln!(
                    "{} stopping: no new jobs; a running job finishes first",
                    daemon::ts(mdrv_db::now_ms())
                );
                // end the event streams: an open console tab must not hold
                // the server open (the stream never ends on its own)
                let _ = stop_tx.send(true);
                let _ = shutdown_app.events.send(STOPPING_EVENT.to_string());
                let _ = shutdown_app.events.send(STOP_WAKE_EVENT.to_string());
            })
            .await
            .map_err(|e| format!("serve: {e}"))
    })?;
    // Dropping the runtime here waits for a job that is still running on
    // the blocking pool; nothing is torn down under it.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(slug: &str, cron: Option<&str>) -> Job {
        Job {
            slug: slug.into(),
            data_dir: PathBuf::from("/tmp"),
            name: None,
            cron: cron.map(|s| s.to_string()),
            retention_days: None,
            keep: None,
            min_free: None,
            title: None,
            description: None,
            labels: None,
            order: None,
        }
    }

    #[test]
    fn due_jobs_bootstraps_and_skips_inflight() {
        let jobs = vec![
            job("a", Some("0 3 * * *")),
            job("b", None),
            job("c", Some("0 4 * * *")),
        ];
        // no state at all: cron'd slugs are due (first-run bootstrap)
        let due = due_jobs(&jobs, &HashMap::new(), &HashSet::new(), 0);
        assert_eq!(
            due.iter().map(|j| j.slug.as_str()).collect::<Vec<_>>(),
            ["a", "c"]
        );
        // stale next_run_ms -> due
        let mut states = HashMap::new();
        states.insert(
            "a".to_string(),
            JobState {
                slug: "a".into(),
                last_run_ms: 0,
                last_result: "ok".into(),
                detail: String::new(),
                next_run_ms: Some(5),
                last_backup: None,
                applied_lsn: None,
            },
        );
        let due = due_jobs(&jobs, &states, &HashSet::new(), 10);
        assert_eq!(
            due.iter().map(|j| j.slug.as_str()).collect::<Vec<_>>(),
            ["a", "c"]
        );
        // future next_run_ms -> not due
        let mut states2 = states.clone();
        states2.get_mut("a").unwrap().next_run_ms = Some(100);
        let due = due_jobs(&jobs, &states2, &HashSet::new(), 10);
        assert_eq!(
            due.iter().map(|j| j.slug.as_str()).collect::<Vec<_>>(),
            ["c"]
        );
        // a schedule that ran out: no next run, never due again
        states2.get_mut("a").unwrap().next_run_ms = None;
        let due = due_jobs(&jobs, &states2, &HashSet::new(), i64::MAX);
        assert_eq!(
            due.iter().map(|j| j.slug.as_str()).collect::<Vec<_>>(),
            ["c"]
        );
        // in-flight marker silences an otherwise-due job
        let mut running = HashSet::new();
        running.insert("c".to_string());
        let due = due_jobs(&jobs, &states2, &running, 10);
        assert!(due.is_empty());
    }

    #[test]
    fn cookie_of_matches_exact_name() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            header::HeaderValue::from_static(
                "mdrv_db_session2=evil; other=1; mdrv_db_session=real",
            ),
        );
        assert_eq!(cookie_of(&h).as_deref(), Some("real"));
        let mut h2 = HeaderMap::new();
        h2.insert(header::COOKIE, header::HeaderValue::from_static("x=1"));
        assert_eq!(cookie_of(&h2), None);
    }

    #[test]
    fn safe_console_path_blocks_dot_segment_escape() {
        let dir = std::env::temp_dir().join(format!("mdrv-console-{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).expect("mkdir");
        std::fs::write(sub.join("a.html"), "x").expect("write");
        // inside: ok
        assert!(safe_console_path(&dir, "sub/a.html").is_some());
        // dot segments resolving outside: blocked
        assert!(safe_console_path(&dir, "../mdrv-console-x/secret").is_none());
        assert!(safe_console_path(&dir, "sub/../../../etc/passwd").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn session_lives_exactly_as_long_as_its_cookie() {
        const DAY: i64 = 24 * 60 * 60 * 1000;
        assert!(session_alive(0, 0));
        assert!(session_alive(0, 7 * DAY));
        assert!(!session_alive(0, 7 * DAY + 1));
        assert!(!session_alive(0, 400 * DAY));
        // a clock that moved back: not expired by that
        assert!(session_alive(1_000_000, 5));
    }

    #[test]
    fn digest_compare_is_equality() {
        let a = blake3::hash(b"token-a");
        let b = blake3::hash(b"token-b");
        let z = [0u8; 32];
        assert!(digests_equal(a.as_bytes(), a.as_bytes()));
        assert!(digests_equal(&z, &z));
        assert!(!digests_equal(a.as_bytes(), b.as_bytes()));
        // a single differing bit is enough
        let mut one_bit = *a.as_bytes();
        one_bit[31] ^= 1;
        assert!(!digests_equal(a.as_bytes(), &one_bit));
    }
}
