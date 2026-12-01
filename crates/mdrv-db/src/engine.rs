//! The engine: WAL-first write path, status lifecycle, recovery-on-open,
//! checkpoint/prune. One engine owns one data dir (fjall + blobs + port).

use crate::blob::{BlobStore, BlobUpload};
use crate::entry::{
    Op, PortValue, ReportEntry, SqlKind, TxEntry, ENTRY_SCHEMA, MARK_ABORTED, MARK_COMMITTED,
    MARK_LEN, MARK_PENDING,
};
use crate::now_ms;
use crate::port::{safe_ident, sql_head, DataPort, Stmt};
use fjall::compaction::Fifo;
use fjall::{Database, Keyspace, KeyspaceCreateOptions, PersistMode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use thiserror::Error;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MdrvDbError {
    #[error("fjall: {0}")]
    Fjall(#[from] fjall::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("codec: {0}")]
    Codec(#[from] postcard::Error),
    #[error("data port: {0}")]
    Port(String),
    #[error("usage: {0}")]
    Usage(String),
    #[error("corrupt: {0}")]
    Corrupt(String),
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct EngineConfig {
    /// fsync the journal between intent and apply (WAL-first, full strength).
    /// false = group-commit style durability (OS buffers; still crash-safe,
    /// not power-loss-safe). Configurable per DB — default true.
    pub fsync_each_write: bool,
    /// WAL entries (by LSN) that recovery must never replay: each one is
    /// marked Aborted at open. For an operator repairing a poison entry
    /// (`mdrv-db repair --skip-lsn`); it is a decision to lose that entry.
    /// The default is empty: recovery halts on the first problem.
    #[serde(default)]
    pub skip_lsns: Vec<u64>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            fsync_each_write: true,
            skip_lsns: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MutateRequest {
    pub actor: String,
    pub ops: Vec<Op>,
    #[serde(default)]
    pub idem_key: Option<String>,
    /// Optional response digest cached for idempotent replays.
    #[serde(default)]
    pub response: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecuteOutcome {
    pub lsn: u64,
    pub rows_changed: u64,
    pub replayed_from_cache: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecoveryReport {
    pub applied_before: u64,
    pub replayed: u64,
    pub skipped_pending: u64,
    pub skipped_aborted: u64,
    pub wall_ms: i64,
    /// lifecycle records finished by this open (crash between apply and mark)
    #[serde(default)]
    pub completed: u64,
    /// idempotency records dropped at open (past TTL or malformed)
    #[serde(default)]
    pub idem_expired: u64,
    /// expiry-index entries created at open (dirs written before the index)
    #[serde(default)]
    pub idem_indexed: u64,
    /// WAL entries (LSNs, ascending) marked Aborted because
    /// `EngineConfig::skip_lsns` listed them: an operator's repair
    #[serde(default)]
    pub skipped_by_operator: Vec<u64>,
    /// entries in `EngineConfig::skip_lsns` that were not waiting above the
    /// watermark (already applied, or no such LSN): nothing was done to them
    #[serde(default)]
    pub skip_unmatched: Vec<u64>,
}

pub struct Engine {
    pub(crate) db: Database,
    pub(crate) wal: Keyspace,
    pub(crate) marks: Keyspace,
    pub(crate) idem: Keyspace,
    /// Expiry index for `idem`: key = [journal ts ms, order-preserving][idem
    /// key], value empty. Sorted by time, so the TTL sweep reads only the
    /// expired prefix instead of sampling the keyspace.
    pub(crate) idem_exp: Keyspace,
    pub(crate) report: Keyspace,
    pub(crate) meta: Keyspace,
    pub(crate) port: Box<dyn DataPort>,
    pub blobs: BlobStore,
    pub(crate) root: PathBuf,
    pub(crate) name: String,
    pub(crate) cfg: EngineConfig,
    pub(crate) applied: AtomicU64,
    pub(crate) report_seq: AtomicU64,
    idem_sweeps: AtomicU64,
    upload_seq: AtomicU64,
    /// The port's reopen count as this engine last saw it, and when it
    /// last wrote a `port.reopen` entry (`note_port_reopens`).
    port_reopens_seen: AtomicU64,
    port_reopen_ts: AtomicI64,
    /// Serializes the journal -> apply -> mark pipeline. `execute` takes
    /// `&self`, so cross-thread callers would otherwise race the
    /// read-modify-use LSN allocation into duplicate WAL keys.
    pub(crate) write_mu: std::sync::Mutex<()>,
    pub(crate) open: bool,
    /// What recovery did at this open (set once, right after `recover`).
    pub(crate) recovery: std::sync::OnceLock<RecoveryReport>,
}

const META_APPLIED: &str = "applied_lsn"; // mirror of port watermark (info only)
const META_CHECKPOINT: &str = "checkpoint_lsn";
const META_NAME: &str = "db_name";
/// set once every idem record has an expiry-index entry
const META_IDEM_INDEX: &str = "idem_indexed";
// idempotency-cache records older than this are pruneable garbage (weak delete)
const IDEM_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const IDEM_SWEEP_MASK: u64 = 255; // every 256 executes
/// A disk that stays full reopens the port behind every refused write;
/// the report gets the first and then one entry per this many ms.
const PORT_REOPEN_REPORT_EVERY_MS: i64 = 60_000;
/// Deletions per sweep: twice what 256 executes can add, so the sweep always
/// out-runs arrivals whatever the keys look like.
const IDEM_SWEEP_BUDGET: usize = 512;
/// idem record = [state][lsn be8][journal ts ms be8][response...]
const IDEM_REC_LEN: usize = 17;

/// idem record bytes (see `IDEM_REC_LEN`).
pub(crate) fn idem_rec(state: u8, lsn: u64, ts_ms: i64, response: &[u8]) -> Vec<u8> {
    let mut rec = Vec::with_capacity(IDEM_REC_LEN + response.len());
    rec.push(state);
    rec.extend_from_slice(&lsn.to_be_bytes());
    rec.extend_from_slice(&ts_ms.to_be_bytes());
    rec.extend_from_slice(response);
    rec
}

/// LSN encoded in a WAL / marks key.
fn key_lsn(k: &[u8]) -> u64 {
    u64::from_be_bytes(k[..8].try_into().expect("8-byte key"))
}

/// Journal timestamp carried by an idem record; None for a malformed one.
pub(crate) fn idem_rec_ts(rec: &[u8]) -> Option<i64> {
    rec.get(9..IDEM_REC_LEN)
        .map(|b| i64::from_be_bytes(b.try_into().expect("8-byte ts")))
}

/// Expiry-index key: time first, then the idem key. The sign flip keeps the
/// unsigned byte order equal to the signed ms order.
pub(crate) fn idem_exp_key(ts_ms: i64, key: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(8 + key.len());
    k.extend_from_slice(&(ts_ms as u64 ^ (1u64 << 63)).to_be_bytes());
    k.extend_from_slice(key);
    k
}

/// Timestamp encoded in an expiry-index key.
fn idem_exp_key_ts(k: &[u8]) -> i64 {
    i64::from_be_bytes(k[..8].try_into().expect("8-byte ts")) ^ (1i64 << 63)
}

/// Every keyspace of the journal. A backup snapshots them in this order,
/// so a keyspace added here is carried by backups without further change.
pub(crate) const KEYSPACES: [&str; 6] = ["wal", "marks", "idem", "idem_exp", "report", "meta"];

/// Create options of one keyspace. The report is a sampled log: it keeps
/// at most ~64 MB of the newest entries (FIFO compaction), so it cannot
/// grow without bound on a busy engine.
fn keyspace_options(name: &str) -> KeyspaceCreateOptions {
    if name == "report" {
        KeyspaceCreateOptions::default()
            .compaction_strategy(std::sync::Arc::new(Fifo::new(64_000_000, Some(2_592_000))))
    } else {
        KeyspaceCreateOptions::default()
    }
}

/// Open (or create) a keyspace with the options every engine and every
/// backup snapshot of this crate uses.
pub(crate) fn open_keyspace(db: &Database, name: &str) -> Result<Keyspace, MdrvDbError> {
    let ks = db.keyspace(name, || keyspace_options(name))?;
    Ok(ks)
}

impl Engine {
    /// Open (or create) a data dir, then run recovery-on-open.
    /// `name` guards against path mix-ups (meta.db_name must match).
    pub fn open(
        root: impl AsRef<Path>,
        name: &str,
        port: Box<dyn DataPort>,
        cfg: EngineConfig,
    ) -> Result<Engine, MdrvDbError> {
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(&root)?;
        // Owner-only from now on. A directory we cannot narrow (not ours) is
        // reported at the end of open, once the report keyspace exists.
        let perms = crate::private::dir(&root);
        let fjall_dir = root.join("fjall");

        let db = Database::builder(&fjall_dir).open()?;
        let wal = open_keyspace(&db, "wal")?;
        let marks = open_keyspace(&db, "marks")?;
        let idem = open_keyspace(&db, "idem")?;
        let idem_exp = open_keyspace(&db, "idem_exp")?;
        let report = open_keyspace(&db, "report")?;
        let meta = open_keyspace(&db, "meta")?;

        // name guard
        match meta.get(META_NAME)? {
            Some(prev) => {
                let s = String::from_utf8_lossy(&prev).into_owned();
                if s != name {
                    return Err(MdrvDbError::Usage(format!(
                        "data dir belongs to {s:?}, refusing to open as {name:?}"
                    )));
                }
            }
            None => {
                let mut b = db.batch();
                b.insert(&meta, META_NAME, name);
                b.insert(&meta, "entry_schema", ENTRY_SCHEMA.to_string());
                b.commit()?;
            }
        }

        // port housekeeping: fence table + watermark
        port.exec("CREATE TABLE IF NOT EXISTS _mdrv (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            .map_err(MdrvDbError::Port)?;
        port.exec("INSERT OR IGNORE INTO _mdrv (key, value) VALUES ('applied_lsn', '0')")
            .map_err(MdrvDbError::Port)?;
        let applied = read_applied(port.as_ref())?;

        let blobs = BlobStore::open(root.join("blobs"))?;

        let engine = Engine {
            db,
            wal,
            marks,
            idem,
            idem_exp,
            report,
            meta,
            port,
            blobs,
            root,
            name: name.to_string(),
            cfg,
            applied: AtomicU64::new(applied),
            report_seq: AtomicU64::new(0),
            idem_sweeps: AtomicU64::new(0),
            upload_seq: AtomicU64::new(0),
            port_reopens_seen: AtomicU64::new(0),
            port_reopen_ts: AtomicI64::new(0),
            write_mu: std::sync::Mutex::new(()),
            open: true,
            recovery: std::sync::OnceLock::new(),
        };

        if let Err(e) = perms {
            // level 2: the data is readable by other accounts on this machine
            let _ = engine.report(
                2,
                "dir.not_private",
                Some(serde_json::json!({
                    "path": engine.root.display().to_string(),
                    "error": e.to_string(),
                    "hint": "chmod 700 the data dir",
                })),
            );
        }
        let rec = engine.recover()?;
        let _ = engine.recovery.set(rec.clone());
        engine.sweep_staging_guarded();
        engine.report(
            1,
            "engine.open",
            Some(json!({ "name": engine.name, "recovery": rec })),
        )?;
        Ok(engine)
    }

    // -- write path ----------------------------------------------------------

    /// WAL-first mutation: journal intent (+fsync) → apply (one tx) → mark.
    pub fn execute(&self, req: MutateRequest) -> Result<ExecuteOutcome, MdrvDbError> {
        if req.ops.is_empty() {
            return Err(MdrvDbError::Usage("empty ops".into()));
        }

        // Serialize the journal -> apply -> mark pipeline (see write_mu).
        let _write = self
            .write_mu
            .lock()
            .map_err(|_| MdrvDbError::Usage("engine write lock poisoned".into()))?;

        self.note_port_reopens();

        // idempotency replay. Only a Completed record inside its TTL is
        // replayed. Anything else (Aborted, a failed attempt still marked
        // Processing, expired, malformed) re-executes and replaces the
        // record; `idem_prev` carries the old one so its index entry goes
        // away in the same atomic batch.
        let mut idem_prev = None;
        if let Some(key) = &req.idem_key {
            if let Some(v) = self.idem.get(key.as_bytes())? {
                match (v.first().copied(), idem_rec_ts(&v)) {
                    (_, None) => {
                        // junk under a real idempotency key: replace it
                        let _ = self.report(
                            2,
                            "idem.record.dropped",
                            Some(json!({ "reason": "malformed" })),
                        );
                    }
                    (Some(2), Some(ts)) if ts >= now_ms() - IDEM_TTL_MS => {
                        let resp = String::from_utf8_lossy(&v[IDEM_REC_LEN..]).into_owned();
                        return Ok(ExecuteOutcome {
                            lsn: u64::from_be_bytes(v[1..9].try_into().unwrap_or([0; 8])),
                            rows_changed: 0,
                            replayed_from_cache: true,
                            response: Some(resp),
                        });
                    }
                    (Some(2), Some(_)) => {
                        // the key is past its TTL: its window has closed
                        let _ = self.report(1, "idem.replay.expired", Some(json!({})));
                    }
                    _ => {} // Processing / Aborted: the earlier attempt failed
                }
                idem_prev = Some(v);
            }
        }

        // validate + stage blobs (fsync) BEFORE journaling the intent
        for op in &req.ops {
            let hash_hex = match op {
                Op::BlobPut { hash_hex } | Op::BlobDrop { hash_hex } => hash_hex,
                _ => continue,
            };
            if !BlobStore::valid_hash(hash_hex) {
                return Err(MdrvDbError::Usage(format!(
                    "invalid blob hash {hash_hex:?}"
                )));
            }
            // bytes were staged via put_blob(); nothing to do here —
            // the staging file IS the durable pre-commit copy.
            if let Op::BlobPut { .. } = op {
                if !self.blobs.staging_path(hash_hex).is_file()
                    && !self.blobs.final_path(hash_hex).is_file()
                {
                    return Err(MdrvDbError::Usage(format!(
                        "blob {hash_hex} was never staged"
                    )));
                }
            }
        }

        let lsn = self.next_lsn();
        let entry = TxEntry {
            v: ENTRY_SCHEMA,
            lsn,
            issued_at: now_ms(),
            actor: req.actor,
            ops: req.ops,
        };
        let entry_bytes = postcard::to_allocvec(&entry)?;
        let hash8 = blake3::hash(&entry_bytes);

        // 1. journal intent (atomic across keyspaces)
        let mut b = self.db.batch();
        b.insert(&self.wal, lsn.to_be_bytes(), entry_bytes.as_slice());
        let mut mark_pending = Vec::with_capacity(MARK_LEN);
        mark_pending.push(MARK_PENDING);
        mark_pending.extend_from_slice(&hash8.as_bytes()[..8]);
        b.insert(&self.marks, lsn.to_be_bytes(), mark_pending.as_slice());
        if let Some(key) = &req.idem_key {
            // One timestamp for every state this record goes through: the
            // expiry-index key embeds it, so it must never move.
            b.insert(
                &self.idem,
                key.as_bytes(),
                idem_rec(1, lsn, entry.issued_at, &[]),
            );
            b.insert(
                &self.idem_exp,
                idem_exp_key(entry.issued_at, key.as_bytes()),
                Vec::<u8>::new(),
            );
            // the record being replaced (failed attempt, expired, malformed).
            // A retry in the same millisecond lands on the same index key,
            // which the insert above already owns: a remove after it would
            // win and leave the new record unindexed.
            if let Some(old_ts) = idem_prev.as_deref().and_then(idem_rec_ts) {
                if old_ts != entry.issued_at {
                    b.remove(&self.idem_exp, idem_exp_key(old_ts, key.as_bytes()));
                }
            }
        }
        b.commit()?;

        // 2. make the intent power-loss durable BEFORE touching data
        if self.cfg.fsync_each_write {
            self.db.persist(PersistMode::SyncData)?;
        }
        crate::fault::abort_if(crate::fault::Point::AfterPersist);

        // 3. apply (single port transaction; watermark bumps inside it).
        // A port transaction that reports failure can still be in the
        // database: `commit_landed` reads the port's watermark and says.
        let applied = match self.apply(&entry) {
            Ok(rows) => Ok(rows),
            Err(e) => match self.commit_landed(&entry, &e) {
                Ok(true) => {
                    let _ = self.report(
                        2,
                        "port.commit.landed",
                        Some(json!({ "lsn": lsn, "error": e.to_string() })),
                    );
                    Ok(0)
                }
                Ok(false) => Err(e),
                Err(unreadable) => {
                    let _ = self.report(
                        3,
                        "port.watermark.unreadable",
                        Some(json!({
                            "lsn": lsn,
                            "error": e.to_string(),
                            "watermark": unreadable.to_string(),
                        })),
                    );
                    Err(e)
                }
            },
        };
        match applied {
            Ok(rows) => {
                // 4. promote blobs (post-commit). A missing copy means the
                // content vanished between the stage check and here (only
                // a concurrent sidecar delete can do that in this boot):
                // the tx is already committed, so record it, do not fail.
                for op in &entry.ops {
                    if let Op::BlobPut { hash_hex } = op {
                        if !self.blobs.promote(hash_hex)? {
                            self.record_missing_blob(lsn, hash_hex, "execute");
                        }
                    }
                }
                crate::fault::abort_if(crate::fault::Point::AfterApply);
                // 5. mark committed + complete idem
                let mut b = self.db.batch();
                let mut mark_committed = Vec::with_capacity(MARK_LEN);
                mark_committed.push(MARK_COMMITTED);
                mark_committed.extend_from_slice(&hash8.as_bytes()[..8]);
                b.insert(&self.marks, lsn.to_be_bytes(), mark_committed.as_slice());
                if let Some(key) = &req.idem_key {
                    // Same ts as the Processing record, so the index entry
                    // written above stays valid and needs no rewrite.
                    let resp = req.response.as_deref().unwrap_or_default();
                    b.insert(
                        &self.idem,
                        key.as_bytes(),
                        idem_rec(2, lsn, entry.issued_at, resp.as_bytes()),
                    );
                }
                b.commit()?;
                self.applied.store(lsn, Ordering::SeqCst);
                // 5b. committed BlobDrops delete only here — the abort path
                // must never destroy content an idempotent retry needs.
                for op in &entry.ops {
                    if let Op::BlobDrop { hash_hex } = op {
                        if let Err(e) = self.blobs.drop_blob(hash_hex) {
                            // committed: the tx cannot roll back, and an
                            // error here would read as "the drop failed".
                            // The leftover file is an orphan; record why.
                            let _ = self.report(
                                2,
                                "blob.drop.failed",
                                Some(
                                    json!({ "lsn": lsn, "hash": hash_hex, "error": e.to_string() }),
                                ),
                            );
                        }
                    }
                }
                // 6. opportunistic idempotency-cache expiry (bounded)
                if self.idem_sweeps.fetch_add(1, Ordering::SeqCst) & IDEM_SWEEP_MASK == 0 {
                    self.idem_sweep(now_ms());
                }
                Ok(ExecuteOutcome {
                    lsn,
                    rows_changed: rows,
                    replayed_from_cache: false,
                    response: None,
                })
            }
            Err(e) => {
                // aborted ops never replay
                let mut b = self.db.batch();
                let mut mark_aborted = Vec::with_capacity(MARK_LEN);
                mark_aborted.push(MARK_ABORTED);
                mark_aborted.extend_from_slice(&hash8.as_bytes()[..8]);
                b.insert(&self.marks, lsn.to_be_bytes(), mark_aborted.as_slice());
                // terminal Aborted for the idem record too (same batch), so
                // recovery stops re-deciding it on every open
                if let Some(key) = &req.idem_key {
                    b.insert(
                        &self.idem,
                        key.as_bytes(),
                        idem_rec(3, lsn, entry.issued_at, &[]),
                    );
                }
                b.commit()?;
                // aborted ops never replay; their staged blobs stay for the
                // guarded staging sweep (delete-on-abort destroyed data).
                Err(e)
            }
        }
    }

    fn apply(&self, entry: &TxEntry) -> Result<u64, MdrvDbError> {
        let mut stmts: Vec<Stmt> = Vec::with_capacity(entry.ops.len() + 1);
        for op in &entry.ops {
            match op {
                Op::Sql {
                    kind,
                    table,
                    pk_col,
                    columns,
                    values,
                    pk,
                } => {
                    stmts.push(op_to_stmt(
                        *kind, table, pk_col, columns, values, pk, entry.lsn,
                    )?);
                }
                Op::BlobPut { .. } => {} // handled post-commit
                Op::BlobDrop { hash_hex } => {
                    // tombstone the blob reference; sweep happens in verify()
                    let _ = hash_hex;
                }
            }
        }
        stmts.push(Stmt {
            sql: "UPDATE _mdrv SET value = ? WHERE key = 'applied_lsn'".into(),
            params: vec![PortValue::Text(entry.lsn.to_string())],
        });
        let n = self.port.exec_tx(&stmts).map_err(MdrvDbError::Port)?;
        Ok(n)
    }

    /// Whether a port transaction that reported failure is in the
    /// database anyway. A commit can fail after it is durable (turso
    /// checkpoints once the commit is on disk, and an abort there comes
    /// back as a failed commit). The port has reopened by then, so its
    /// watermark is readable and settles it: the entry's own LSN there
    /// means it landed. `Ok(false)` when it did not; `Err` when the
    /// watermark cannot be read.
    fn commit_landed(&self, entry: &TxEntry, e: &MdrvDbError) -> Result<bool, MdrvDbError> {
        if !matches!(e, MdrvDbError::Port(_)) {
            return Ok(false);
        }
        Ok(read_applied(&*self.port)? == entry.lsn)
    }

    /// A report entry for a port that reopened the database since this
    /// was last looked: the first reopen, then at most one entry per
    /// `PORT_REOPEN_REPORT_EVERY_MS`. `status` always has the count and
    /// the latest reason. Best effort: on the full disk that usually
    /// causes the reopens the report cannot be written either.
    fn note_port_reopens(&self) {
        let reopens = self.port.reopens();
        if reopens == self.port_reopens_seen.load(Ordering::Relaxed) {
            return;
        }
        let now = now_ms();
        let last = self.port_reopen_ts.load(Ordering::Relaxed);
        // The swap makes the limit hold under concurrency too (reads do
        // not take the write lock): one caller wins the window.
        let won = now - last >= PORT_REOPEN_REPORT_EVERY_MS
            && self
                .port_reopen_ts
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok();
        if won {
            let _ = self.report(
                2,
                "port.reopen",
                Some(json!({
                    "reopens": reopens,
                    "reason": self.port.last_reopen_reason(),
                })),
            );
        }
        self.port_reopens_seen.store(reopens, Ordering::Relaxed);
    }

    /// A journaled BlobPut whose content is nowhere on disk (neither a
    /// staged nor a final copy). The transaction is already committed, so
    /// the bytes cannot be recovered; the honest move is a loud, durable
    /// record (verify keeps flagging the missing blob while the WAL entry
    /// lives). Never fails the caller: that would brick the open for a
    /// loss that already happened.
    fn record_missing_blob(&self, lsn: u64, hash_hex: &str, stage: &str) {
        let _ = self.report(
            3,
            "blob.promote.missing",
            Some(json!({ "lsn": lsn, "hash": hash_hex, "stage": stage })),
        );
    }

    /// Stage bytes for a future execute() carrying Op::BlobPut{hash}.
    pub fn put_blob(&self, bytes: &[u8]) -> Result<(String, u64), MdrvDbError> {
        let hash = BlobStore::hash(bytes);
        self.blobs.stage(&hash, bytes)?;
        Ok((hash, bytes.len() as u64))
    }

    /// Begin a streaming blob upload (arbitrary size; chunks never fully
    /// buffered). Feed the returned handle, then `blob_upload_finish`.
    /// The resulting blob is unreferenced until an `execute` carries its
    /// `BlobPut` op — unreferenced blobs are reported (not deleted) by
    /// verify, and removed with `BlobDrop`.
    pub fn blob_upload_begin(&self) -> Result<BlobUpload, MdrvDbError> {
        let id = format!(
            "{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0),
            self.upload_seq.fetch_add(1, Ordering::SeqCst)
        );
        self.blobs.upload_begin(&id).map_err(MdrvDbError::from)
    }

    /// Finish a streaming upload: returns (hash_hex, bytes_written).
    pub fn blob_upload_finish(&self, up: BlobUpload) -> Result<(String, u64), MdrvDbError> {
        up.finish(&self.blobs).map_err(MdrvDbError::from)
    }

    /// Final (committed) blob path by hash, if present.
    pub fn blob_path(&self, hash_hex: &str) -> Option<std::path::PathBuf> {
        if !BlobStore::valid_hash(hash_hex) {
            return None;
        }
        let p = self.blobs.final_path(hash_hex);
        p.is_file().then_some(p)
    }

    /// Dumb delete of a blob: remove the committed file (and any staged
    /// copy). Sidecar method — no journal entry, no tombstone; journaled
    /// removal is `Op::BlobDrop` via execute(). Returns true when a blob
    /// existed (committed or staged), false when absent.
    pub fn delete_blob(&self, hash_hex: &str) -> Result<bool, MdrvDbError> {
        if !BlobStore::valid_hash(hash_hex) {
            return Err(MdrvDbError::Usage(format!(
                "invalid blob hash {hash_hex:?}"
            )));
        }
        let existed = self.blobs.final_path(hash_hex).is_file()
            || self.blobs.staging_path(hash_hex).is_file();
        self.blobs.drop_blob(hash_hex)?;
        Ok(existed)
    }

    /// Bounded TTL sweep of the idempotency cache, driven by the expiry
    /// index: reads the oldest index entries up to the cutoff, so the cost
    /// is O(expired) and every record is reachable whatever its key looks
    /// like. Weak deletes: consumed-once records. An index entry whose
    /// timestamp no longer matches its record describes a record that a
    /// re-execution replaced: drop the entry, keep the record.
    /// Returns (records pruned, stale index entries dropped).
    pub(crate) fn idem_sweep(&self, now_ms: i64) -> (usize, usize) {
        let cutoff = idem_exp_key(now_ms - IDEM_TTL_MS, &[]);
        let mut b = self.db.batch();
        let (mut pruned, mut stale) = (0usize, 0usize);
        for kv in self.idem_exp.range::<Vec<u8>, _>(..cutoff) {
            if pruned + stale >= IDEM_SWEEP_BUDGET {
                break;
            }
            let Ok((k, _)) = kv.into_inner() else {
                continue;
            };
            if k.len() < 8 {
                b.remove(&self.idem_exp, k.as_slice());
                stale += 1;
                continue;
            }
            let ts = idem_exp_key_ts(&k);
            match self.idem.get(&k[8..]) {
                // the entry describes the live record, and it is expired
                Ok(Some(rec)) if idem_rec_ts(&rec) == Some(ts) => {
                    b.remove_weak(&self.idem, &k[8..]);
                    b.remove(&self.idem_exp, k.as_slice());
                    pruned += 1;
                }
                Ok(_) => {
                    b.remove(&self.idem_exp, k.as_slice());
                    stale += 1;
                }
                Err(_) => break, // I/O trouble: stop, retry on a later sweep
            }
        }
        if pruned + stale > 0 && b.commit().is_ok() && pruned > 0 {
            let _ = self.report(
                20,
                "idem.prune",
                Some(json!({ "pruned": pruned, "stale": stale })),
            );
        }
        (pruned, stale)
    }

    /// Read-only SELECT path: one statement, `SELECT` or `VALUES`, bare or
    /// behind a `WITH` clause (see `querygate`). The port cannot tell a
    /// read from a write, so this gate is the enforcement.
    pub fn query(
        &self,
        sql: &str,
        params: Vec<PortValue>,
    ) -> Result<serde_json::Value, MdrvDbError> {
        crate::querygate::check(sql).map_err(MdrvDbError::Usage)?;
        // The report entry for a reopen is written from reads too: on a
        // disk that stays full no write succeeds, and the first call
        // after a refused write is often a read.
        self.note_port_reopens();
        let out = self.port.query(sql, &params).map_err(MdrvDbError::Port)?;
        // Named-row objects: {col: value}. Zero rows => zero objects
        // (names are unknowable then; callers treat [] as "no rows").
        let rows: Vec<serde_json::Value> = out
            .rows
            .iter()
            .map(|r| {
                let mut obj = serde_json::Map::new();
                for (i, v) in r.iter().enumerate() {
                    if let Some(name) = out.names.get(i) {
                        obj.insert(name.clone(), v.to_json());
                    }
                }
                serde_json::Value::Object(obj)
            })
            .collect();
        Ok(serde_json::Value::Array(rows))
    }

    /// Trusted DDL/migrations (called by the owning app at boot, not replayed).
    pub fn bootstrap(&self, statements: &[String]) -> Result<(), MdrvDbError> {
        let total = statements.len();
        for (i, s) in statements.iter().enumerate() {
            self.port.exec(s).map_err(|e| {
                // Terse parser errors ("incomplete input", no offset) force
                // callers with a multi-statement schema batch to bisect by
                // hand — tag the failing statement and an SQL head instead.
                MdrvDbError::Usage(format!(
                    "bootstrap statement {}/{} failed: {e}; sql: {}",
                    i + 1,
                    total,
                    sql_head(s)
                ))
            })?;
        }
        Ok(())
    }

    // -- recovery ------------------------------------------------------------

    fn recover(&self) -> Result<RecoveryReport, MdrvDbError> {
        let started = std::time::Instant::now();
        let applied_before = self.applied.load(Ordering::SeqCst);
        let from = applied_before.saturating_add(1);
        let (mut replayed, mut pending, mut aborted, mut completed) = (0u64, 0u64, 0u64, 0u64);

        // collect committed + journaled intents above the watermark; replay
        // both (a PENDING entry above the watermark never reached the port,
        // so applying it is safe and closes the silent-pending-forever hole)
        //
        // An operator's skip list beats everything for the entries it
        // names: they are marked Aborted before anyone decodes or replays
        // them. Anything not listed still halts the open on the first
        // problem, and the error names the LSN and the way out.
        let mut skip_unmatched: Vec<u64> = self.cfg.skip_lsns.clone();
        let mut skipped_by_operator: Vec<u64> = Vec::new();
        let mut batch: Vec<TxEntry> = Vec::new();
        // every unreadable entry, collected so one repair round sees them all
        let mut problems: Vec<String> = Vec::new();
        for kv in self.wal.range(from.to_be_bytes()..=u64::MAX.to_be_bytes()) {
            let (k, v) = kv.into_inner()?;
            let lsn = key_lsn(&k);
            let mark = self.marks.get(&k)?;
            let status = mark.as_ref().and_then(|m| m.first().copied()).unwrap_or(0);
            if let Some(i) = skip_unmatched.iter().position(|s| *s == lsn) {
                skip_unmatched.remove(i);
                if status != MARK_ABORTED {
                    self.abort_forever(&k, &v, mark.as_ref().map(|m| &m[..]))?;
                    let _ = self.report(3, "recovery.skipped", Some(json!({ "lsn": lsn })));
                    skipped_by_operator.push(lsn);
                    continue;
                }
                // already Aborted (an earlier repair): nothing left to do
            }
            match status {
                MARK_COMMITTED | MARK_PENDING => match postcard::from_bytes::<TxEntry>(&v) {
                    Ok(entry) => {
                        batch.push(entry);
                        if status == MARK_PENDING {
                            pending += 1;
                        }
                    }
                    Err(e) => problems.push(format!(
                        "lsn {lsn}: cannot decode WAL entry: {e}. \
                             Skip it explicitly if it is beyond saving: \
                             mdrv-db repair --skip-lsn {lsn}"
                    )),
                },
                MARK_ABORTED => aborted += 1,
                _ => problems.push(format!(
                    "lsn {lsn}: unknown mark {status}. \
                     Skip the entry explicitly: mdrv-db repair --skip-lsn {lsn}"
                )),
            }
        }
        if !problems.is_empty() {
            return Err(MdrvDbError::Corrupt(problems.join("\n")));
        }
        // a listed entry below the watermark that is already Aborted was
        // handled by an earlier repair: the request is satisfied
        if !skip_unmatched.is_empty() {
            let mut satisfied = Vec::new();
            for lsn in &skip_unmatched {
                if *lsn <= applied_before {
                    let status = self
                        .marks
                        .get(lsn.to_be_bytes())?
                        .and_then(|m| m.first().copied());
                    if status == Some(MARK_ABORTED) {
                        satisfied.push(*lsn);
                    }
                }
            }
            skip_unmatched.retain(|lsn| !satisfied.contains(lsn));
        }

        // finish entries the port already applied but whose lifecycle
        // records the crash cut short (mark + idem + blob promotion)
        for kv in self.wal.range(..=applied_before.to_be_bytes()) {
            let (k, v) = kv.into_inner()?;
            let mark = self.marks.get(&k)?;
            if mark.as_ref().and_then(|m| m.first()) != Some(&MARK_PENDING) {
                continue;
            }
            let entry: TxEntry = postcard::from_bytes(&v).map_err(|e| {
                MdrvDbError::Corrupt(format!(
                    "lsn {}: cannot decode WAL entry (lifecycle record still pending): {e}",
                    key_lsn(&k)
                ))
            })?;
            let hash8 = mark.as_ref().map(|m| m[1..].to_vec()).unwrap_or_default();
            let mut b = self.db.batch();
            let mut mark_committed = Vec::with_capacity(MARK_LEN);
            mark_committed.push(MARK_COMMITTED);
            mark_committed.extend_from_slice(&hash8);
            b.insert(&self.marks, k.as_slice(), mark_committed.as_slice());
            b.commit()?;
            self.promote_blobs(&entry, "recovery.finish")?;
            completed += 1;
        }

        // replay in LSN order, grouped transactions
        const GROUP: usize = 500;
        for group in batch.chunks(GROUP) {
            if self.apply_group(group).is_err() {
                // The group failed as one transaction. Replay it entry by
                // entry to name the poison one; the entries ahead of it
                // land and carry the watermark, so the next open resumes
                // exactly at the failure.
                let mut poison: Option<MdrvDbError> = None;
                for entry in group {
                    match self.apply_entry(entry) {
                        Ok(()) => self.applied.store(entry.lsn, Ordering::SeqCst),
                        Err(e) => {
                            let _ = self.report(
                                3,
                                "recovery.failed",
                                Some(json!({ "lsn": entry.lsn, "error": e.to_string() })),
                            );
                            poison = Some(MdrvDbError::Corrupt(format!(
                                "lsn {}: replay failed: {e}. Fix the cause, or skip \
                                 this entry explicitly: mdrv-db repair --skip-lsn {}",
                                entry.lsn, entry.lsn
                            )));
                            break;
                        }
                    }
                }
                if let Some(e) = poison {
                    return Err(e);
                }
                // every entry applied alone: the group failure was not one
                // entry's fault (a transient port error). Count the group as
                // replayed and carry on.
            }
            let last = group.last().expect("non-empty group").lsn;
            self.applied.store(last, Ordering::SeqCst);
            replayed += group.len() as u64;
        }
        // keep fjall mirror in sync (info only)
        let applied_after = self.applied.load(Ordering::SeqCst);
        let mut b = self.db.batch();
        b.insert(&self.meta, META_APPLIED, applied_after.to_string());
        b.commit()?;

        // Idempotency records, one pass over the keyspace:
        //  - malformed or past the TTL: drop (record + index entry)
        //  - Processing (crash window): finish as Completed, or terminal
        //    Aborted (state 3) so a retry re-executes but recovery stops
        //    re-deciding the record's fate on every open. The journal-time
        //    ts is kept: the expiry index is keyed by it.
        //  - every surviving record is indexed, unless this dir already
        //    carries a complete index (dirs written before the index
        //    existed do not)
        let indexed_before = self.meta.get(META_IDEM_INDEX)?.is_some();
        let ttl_floor = now_ms() - IDEM_TTL_MS;
        let (mut idem_expired, mut idem_indexed) = (0u64, 0u64);
        let mut b2 = self.db.batch();
        for kv in self.idem.range::<Vec<u8>, _>(..) {
            let (k, v) = kv.into_inner()?;
            let Some(ts) = idem_rec_ts(&v) else {
                // corrupt junk: weak-delete, consumed-once garbage
                b2.remove_weak(&self.idem, k.as_slice());
                idem_expired += 1;
                continue;
            };
            if ts < ttl_floor {
                b2.remove_weak(&self.idem, k.as_slice());
                b2.remove(&self.idem_exp, idem_exp_key(ts, &k));
                idem_expired += 1;
                continue;
            }
            if !indexed_before {
                let exp_key = idem_exp_key(ts, &k);
                if self.idem_exp.get(exp_key.as_slice())?.is_none() {
                    b2.insert(&self.idem_exp, exp_key, Vec::<u8>::new());
                    idem_indexed += 1;
                }
            }
            if v.first() != Some(&1u8) {
                continue;
            }
            let lsn = u64::from_be_bytes(v[1..9].try_into().expect("8-byte slice"));
            let fate = self
                .marks
                .get(lsn.to_be_bytes())?
                .and_then(|m| m.first().copied());
            let state = match fate {
                Some(MARK_ABORTED) => 3u8,
                _ => 2u8,
            };
            if lsn <= applied_after || state == 3 {
                b2.insert(&self.idem, k.as_slice(), idem_rec(state, lsn, ts, &[]));
            }
        }
        if !indexed_before {
            b2.insert(&self.meta, META_IDEM_INDEX, "1");
        }
        b2.commit()?;

        Ok(RecoveryReport {
            applied_before,
            replayed,
            skipped_pending: pending,
            skipped_aborted: aborted,
            wall_ms: started.elapsed().as_millis() as i64,
            completed,
            idem_expired,
            idem_indexed,
            skipped_by_operator,
            skip_unmatched,
        })
    }

    /// Mark a WAL entry Aborted for good (an operator's skip). Keeps the
    /// entry hash the existing mark carries; a missing or mangled mark gets
    /// one derived from the entry bytes, without decoding them.
    fn abort_forever(
        &self,
        key: &[u8],
        entry: &[u8],
        mark: Option<&[u8]>,
    ) -> Result<(), MdrvDbError> {
        let mut m = Vec::with_capacity(MARK_LEN);
        m.push(MARK_ABORTED);
        match mark.filter(|m| m.len() == MARK_LEN) {
            Some(existing) => m.extend_from_slice(&existing[1..]),
            None => m.extend_from_slice(&blake3::hash(entry).as_bytes()[..8]),
        }
        self.marks.insert(key.to_vec(), m)?;
        Ok(())
    }

    /// Remove staging leftovers no live WAL entry references and older than
    /// an hour. Runs AFTER recover() (which promotes referenced copies) so a
    /// crash in the apply -> promote gap cannot lose the only durable copy.
    fn sweep_staging_guarded(&self) {
        let mut referenced: std::collections::HashSet<String> = Default::default();
        for kv in self.wal.range::<[u8; 8], _>(..) {
            let Ok((_, v)) = kv.into_inner() else {
                continue;
            };
            if let Ok(entry) = postcard::from_bytes::<TxEntry>(&v) {
                for op in &entry.ops {
                    if let Op::BlobPut { hash_hex } = op {
                        referenced.insert(hash_hex.clone());
                    }
                }
            }
        }
        const STAGING_KEEP_MS: i64 = 60 * 60 * 1000;
        let cutoff = now_ms() - STAGING_KEEP_MS;
        let Ok(rd) = std::fs::read_dir(self.blobs.staging_dir()) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if referenced.contains(&name) {
                continue;
            }
            // mtime older than the cutoff: not referenced by any WAL entry
            // and past the crash-window grace period — safe to remove.
            let stale = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .map(|ms| ms <= cutoff)
                .unwrap_or(false);
            if stale {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    /// Statements of one journaled entry (no watermark fence). A translation
    /// failure names the LSN: by now the entry comes from the journal, not
    /// from a caller who could be told.
    fn entry_stmts(&self, entry: &TxEntry) -> Result<Vec<Stmt>, MdrvDbError> {
        let mut stmts = Vec::new();
        for op in &entry.ops {
            if let Op::Sql {
                kind,
                table,
                pk_col,
                columns,
                values,
                pk,
            } = op
            {
                stmts.push(
                    op_to_stmt(*kind, table, pk_col, columns, values, pk, entry.lsn).map_err(
                        |e| {
                            MdrvDbError::Corrupt(format!(
                                "lsn {}: cannot translate the journaled op: {e}",
                                entry.lsn
                            ))
                        },
                    )?,
                );
            }
        }
        Ok(stmts)
    }

    /// One entry's transaction: its statements, the watermark fence, then
    /// blob promotion.
    fn apply_entry(&self, entry: &TxEntry) -> Result<(), MdrvDbError> {
        let mut stmts = self.entry_stmts(entry)?;
        stmts.push(Stmt {
            sql: "UPDATE _mdrv SET value = ? WHERE key = 'applied_lsn'".into(),
            params: vec![PortValue::Text(entry.lsn.to_string())],
        });
        self.port.exec_tx(&stmts).map_err(MdrvDbError::Port)?;
        self.promote_blobs(entry, "recovery.replay")
    }

    /// Re-promote the blobs a journaled entry references; a missing one is
    /// reported (level 3), not fatal.
    fn promote_blobs(&self, entry: &TxEntry, stage: &str) -> Result<(), MdrvDbError> {
        for op in &entry.ops {
            if let Op::BlobPut { hash_hex } = op {
                if !self.blobs.promote(hash_hex)? {
                    self.record_missing_blob(entry.lsn, hash_hex, stage);
                }
            }
        }
        Ok(())
    }

    fn apply_group(&self, group: &[TxEntry]) -> Result<(), MdrvDbError> {
        let mut stmts = Vec::new();
        for entry in group {
            stmts.extend(self.entry_stmts(entry)?);
        }
        let last_lsn = group.last().expect("non-empty group").lsn;
        stmts.push(Stmt {
            sql: "UPDATE _mdrv SET value = ? WHERE key = 'applied_lsn'".into(),
            params: vec![PortValue::Text(last_lsn.to_string())],
        });
        self.port.exec_tx(&stmts).map_err(MdrvDbError::Port)?;
        for entry in group {
            self.promote_blobs(entry, "recovery.replay")?;
        }
        Ok(())
    }

    // -- checkpoint / prune ----------------------------------------------------

    /// Prune WAL+marks up to the applied watermark. Call only after a
    /// successful backup of turso+blobs (see backup::run).
    pub fn checkpoint(&self, compact: bool) -> Result<u64, MdrvDbError> {
        let applied = self.applied.load(Ordering::SeqCst);
        self.checkpoint_upto(applied, compact)
    }

    /// Prune WAL+marks up to `min(max_lsn, live watermark)`. Backup flows
    /// pass the LSN their artifacts actually captured so a concurrent
    /// writer's newer entries stay replay-able from the primary envelope.
    /// Pruned keys are strictly below any LSN a writer can allocate past
    /// `upto`. Runs under the write lock all the same: a backup snapshots
    /// the keyspaces one after another, and a prune landing between two of
    /// those passes would hand it a WAL entry without its mark.
    pub fn checkpoint_upto(&self, max_lsn: u64, compact: bool) -> Result<u64, MdrvDbError> {
        let _write = self
            .write_mu
            .lock()
            .map_err(|_| MdrvDbError::Usage("engine write lock poisoned".into()))?;
        let upto = self.applied.load(Ordering::SeqCst).min(max_lsn);
        if upto == 0 {
            return Ok(0);
        }
        let mut b = self.db.batch();
        for kv in self.wal.range(..=upto.to_be_bytes()) {
            let (k, _) = kv.into_inner()?;
            b.remove_weak(&self.wal, k.as_slice());
            b.remove_weak(&self.marks, k.as_slice());
        }
        b.insert(&self.meta, META_CHECKPOINT, upto.to_string());
        b.commit()?;
        if compact {
            self.wal.major_compact()?;
        }
        Ok(upto)
    }

    // -- report ---------------------------------------------------------------

    pub fn report(
        &self,
        level: u8,
        event: &str,
        data: Option<serde_json::Value>,
    ) -> Result<(), MdrvDbError> {
        let e = ReportEntry {
            v: 1,
            ts_ms: now_ms(),
            level,
            event: event.into(),
            data_json: data.unwrap_or(serde_json::Value::Null).to_string(),
        };
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&e.ts_ms.to_be_bytes());
        key[8..].copy_from_slice(&self.report_seq.fetch_add(1, Ordering::SeqCst).to_be_bytes());
        let bytes = postcard::to_allocvec(&e)?;
        self.report.insert(key, bytes.as_slice())?;
        Ok(())
    }

    /// Export report entries (after `since_ms`) as JSON lines.
    pub fn report_export(
        &self,
        since_ms: i64,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, MdrvDbError> {
        let since_ms = since_ms.max(0); // negatives sort above real keys
        let mut from = [0u8; 16];
        from[..8].copy_from_slice(&since_ms.to_be_bytes());
        let mut out = Vec::new();
        for kv in self.report.range(from..) {
            if out.len() >= limit {
                break;
            }
            let (_, v) = kv.into_inner()?;
            let e: ReportEntry = postcard::from_bytes(&v)?;
            out.push(json!({ "ts_ms": e.ts_ms, "level": e.level, "event": e.event, "data": serde_json::from_str::<serde_json::Value>(&e.data_json).unwrap_or(serde_json::Value::Null) }));
        }
        Ok(out)
    }

    // -- status / close ---------------------------------------------------------

    pub fn status(&self) -> serde_json::Value {
        json!({
            "name": self.name,
            "open": self.open,
            "applied_lsn": self.applied.load(Ordering::SeqCst),
            "checkpoint_lsn": self.meta.get(META_CHECKPOINT).ok().flatten()
                .map(|v| String::from_utf8_lossy(&v).parse::<u64>().unwrap_or(0)).unwrap_or(0),
            "entry_schema": ENTRY_SCHEMA,
            "wal_disk_space": self.wal.disk_space(),
            "fsync_each_write": self.cfg.fsync_each_write,
            "port_reopens": self.port.reopens(),
            "port_last_reopen": self.port.last_reopen_reason(),
            "root": self.root.display().to_string(),
        })
    }

    /// What recovery did when this engine was opened.
    pub fn recovery_report(&self) -> Option<&RecoveryReport> {
        self.recovery.get()
    }

    /// Public flush+fsync (close-equivalent; Drop also attempts this).
    pub fn persist_sync_all(&self) -> Result<(), MdrvDbError> {
        self.db.persist(PersistMode::SyncAll)?;
        Ok(())
    }

    pub fn close(&mut self) -> Result<(), MdrvDbError> {
        if self.open {
            self.db.persist(PersistMode::SyncAll)?;
            self.open = false;
        }
        Ok(())
    }

    // -- helpers -----------------------------------------------------------------

    fn next_lsn(&self) -> u64 {
        let floor = self.applied.load(Ordering::SeqCst);
        let last = self
            .wal
            .last_key_value()
            .map(|g| match g.into_inner() {
                Ok((k, _)) => u64::from_be_bytes(k[..8].try_into().unwrap_or([0; 8])),
                Err(_) => 0,
            })
            .unwrap_or(0);
        last.max(floor).saturating_add(1)
    }
}

fn op_to_stmt(
    kind: SqlKind,
    table: &str,
    pk_col: &str,
    columns: &[String],
    values: &[PortValue],
    pk: &PortValue,
    lsn: u64,
) -> Result<Stmt, MdrvDbError> {
    let table = safe_ident(table).map_err(MdrvDbError::Usage)?;
    let pk_col = safe_ident(pk_col).map_err(MdrvDbError::Usage)?;
    for c in columns {
        safe_ident(c).map_err(MdrvDbError::Usage)?;
    }
    if columns.len() != values.len() {
        return Err(MdrvDbError::Usage("columns/values length mismatch".into()));
    }
    // resolve the Lsn placeholder to the entry's LSN (deterministic replay:
    // journaled value is the marker, resolution happens at stmt-build time)
    let resolve = |v: &PortValue| match v {
        PortValue::Lsn => PortValue::Int(lsn as i64),
        other => other.clone(),
    };
    let (sql, params): (String, Vec<PortValue>);
    match kind {
        SqlKind::Insert => {
            let cols = columns
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(",");
            let qs = vec!["?"; columns.len()].join(",");
            sql = format!("INSERT OR IGNORE INTO {table} ({cols}) VALUES ({qs})");
            params = values.iter().map(resolve).collect();
        }
        SqlKind::Upsert => {
            let cols = columns
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(",");
            let qs = vec!["?"; columns.len()].join(",");
            sql = format!("INSERT OR REPLACE INTO {table} ({cols}) VALUES ({qs})");
            params = values.iter().map(resolve).collect();
        }
        SqlKind::Update => {
            if columns.is_empty() {
                return Err(MdrvDbError::Usage("Update with no columns".into()));
            }
            let sets = columns
                .iter()
                .map(|c| format!("\"{c}\" = ?"))
                .collect::<Vec<_>>()
                .join(",");
            let mut p: Vec<PortValue> = values.iter().map(resolve).collect();
            p.push(resolve(pk));
            sql = format!("UPDATE {table} SET {sets} WHERE \"{pk_col}\" = ?");
            params = p;
        }
        SqlKind::Delete => {
            sql = format!("DELETE FROM {table} WHERE \"{pk_col}\" = ?");
            params = vec![resolve(pk)];
        }
    }
    Ok(Stmt { sql, params })
}

fn read_applied(port: &dyn DataPort) -> Result<u64, MdrvDbError> {
    let out = port
        .query("SELECT value FROM _mdrv WHERE key = 'applied_lsn'", &[])
        .map_err(MdrvDbError::Port)?;
    match out.rows.first().and_then(|r| r.first()) {
        Some(PortValue::Text(s)) => s
            .parse()
            .map_err(|_| MdrvDbError::Corrupt("bad applied_lsn".into())),
        Some(other) => Err(MdrvDbError::Corrupt(format!(
            "applied_lsn is not text: {other:?}"
        ))),
        None => Err(MdrvDbError::Corrupt(
            "applied_lsn row missing — envelope tampered?".into(),
        )),
    }
}
