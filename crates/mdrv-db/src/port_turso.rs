//! Synchronous Turso data port (optional `turso` feature).
//!
//! Ported from the crate that held the napi binding before the engine
//! was split out (same logic, no napi). Gated behind the
//! optional `turso` feature so embedders that bring their own
//! [`DataPort`] never compile a SQL engine. Holding the port takes the
//! turso file lock, so the owning app must not have the DB open elsewhere.
//!
//! The connection is replaceable. An I/O failure inside a transaction (a
//! disk that ran full) can leave turso owing a rollback it cannot run:
//! from then on every call on that connection starts with "cannot
//! rollback - no transaction is active", and nothing in turso's public
//! API clears that. So the port drops such a connection and opens the
//! database again: right away when a call meets the owed rollback at
//! its entry, otherwise at the next call. While the slot is closed the
//! turso file lock is free, and an open that fails (the disk is still
//! full) is only an error for the calls that tried.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::port::{DataPort, QueryOut, Stmt};
use crate::PortValue;

/// How the database is opened. Kept as a hook: every reopen goes
/// through the same door, and a test hands in failing I/O through it.
type DbBuilder = Box<dyn Fn(&str) -> turso::Builder + Send + Sync>;

/// What the port holds right now.
enum Slot {
    Open(turso::Connection),
    /// The last connection was dropped (it could not be trusted any
    /// more). The next call opens the database again.
    Closed,
}

/// Why a call stopped, and what may follow.
enum Refusal {
    /// Turso refused before anything of the call ran: the rollback it
    /// still owes from an earlier failure. Nothing happened, so the call
    /// is made once more on a new connection.
    Entry(turso::Error),
    /// There is no connection and the database would not open. Nothing
    /// runs until a later call can open it.
    Open(String),
    /// A statement of ours, its rollback or its commit failed. The call
    /// is answered with this and is never made again.
    Inside(String),
}

impl Refusal {
    /// Sort an error raised where turso acts before our statement does:
    /// either the rollback it owes, or the statement's own failure.
    fn at_entry(e: turso::Error) -> Self {
        if owed_rollback_fails(&e) {
            Refusal::Entry(e)
        } else {
            Refusal::Inside(e.to_string())
        }
    }

    /// The same for a call with no transaction of its own. An I/O error
    /// there spends the connection as well: nothing it cached is trusted
    /// after one, rollback or not.
    fn autocommit(e: turso::Error, spent: &mut Option<String>) -> Self {
        if is_io_error(&e) {
            *spent = Some(e.to_string());
        }
        Refusal::at_entry(e)
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Entry(e) => write!(f, "the connection owed a rollback: {e}"),
            Refusal::Open(e) => write!(f, "no connection, opening the database again failed: {e}"),
            Refusal::Inside(e) => write!(f, "{e}"),
        }
    }
}

/// The text of a transaction turso cannot end on this connection: it
/// believes one is open ("cannot start a transaction within a
/// transaction") or it rolls one back that is gone ("cannot rollback -
/// no transaction is active"). The text is all turso shows for it: its
/// SDK keeps these as a plain string.
fn owed_rollback_fails(e: &turso::Error) -> bool {
    match e {
        turso::Error::Error(s) => {
            s.contains("no transaction is active") || s.contains("within a transaction")
        }
        _ => false,
    }
}

fn is_io_error(e: &turso::Error) -> bool {
    matches!(e, turso::Error::IoError(..))
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s
    } else {
        "(no message)"
    }
}

pub struct TursoPort {
    rt: tokio::runtime::Runtime,
    db_path: PathBuf,
    builder: DbBuilder,
    slot: Mutex<Slot>,
    reopens: AtomicU64,
    last_reopen: Mutex<Option<String>>,
}

impl TursoPort {
    pub fn open(db_path: PathBuf) -> Result<Self, String> {
        Self::open_with(db_path, Box::new(turso::Builder::new_local))
    }

    fn open_with(db_path: PathBuf, builder: DbBuilder) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let port = TursoPort {
            rt,
            db_path,
            builder,
            slot: Mutex::new(Slot::Closed),
            reopens: AtomicU64::new(0),
            last_reopen: Mutex::new(None),
        };
        // The first open is not a reopen: when it fails there is nothing
        // to heal and the caller gets turso's words.
        let mut slot = port.lock_slot();
        port.connect(&mut slot)
            .map_err(|e: turso::Error| e.to_string())?;
        drop(slot);
        Ok(port)
    }

    /// The slot, whatever an earlier panic did. `call` catches the panics
    /// inside it, so a poisoned lock can only come from a panic elsewhere,
    /// and the slot still says whether there is a connection.
    fn lock_slot(&self) -> MutexGuard<'_, Slot> {
        self.slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Open the database and connect. Everything a connection needs is
    /// done here, because every reopen comes through here too.
    fn connect(&self, slot: &mut Slot) -> Result<(), turso::Error> {
        self.rt.block_on(async {
            let path = self.db_path.display().to_string();
            let db = (self.builder)(&path).build().await?;
            let mut conn: turso::Connection = db.connect()?;
            use turso::transaction::TransactionBehavior;
            conn.set_transaction_behavior(TransactionBehavior::Immediate);
            // No PRAGMAs are set here: the engine's defaults are kept,
            // journal mode included (it is WAL). Transactions run
            // Immediate, which is what the envelope relies on.
            *slot = Slot::Open(conn);
            Ok(())
        })
    }

    /// Drop the connection: nothing more can be trusted from it. The
    /// reason is kept for the reopen that follows.
    fn spend(&self, slot: &mut Slot, reason: String) {
        *slot = Slot::Closed;
        *self.last_reopen.lock().unwrap_or_else(|p| p.into_inner()) = Some(reason);
    }

    /// Drop the connection for the rollback turso still owes: nothing
    /// clears that but a new one.
    fn reopen(&self, slot: &mut Slot, owed: &turso::Error) {
        self.spend(slot, format!("turso owes a rollback: {owed}"))
    }

    /// Make one call on a connection, opening the database first when
    /// there is none. A call turso refuses at its entry is made once more
    /// on a new connection (nothing of it had run, so once is still
    /// once); any other refusal is the call's answer. A panic inside
    /// turso is an answer too: the connection is dropped and the next
    /// call opens the database again.
    fn call<T>(&self, mut f: impl FnMut(&mut Slot) -> Result<T, Refusal>) -> Result<T, String> {
        let mut slot = self.lock_slot();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // A closed slot opens here, and that counts as a reopen. An
            // open that fails leaves it closed: the next call tries once
            // more, so the port heals by itself when whatever kept the
            // database from opening (a full disk, a lock) is gone.
            let run = |slot: &mut Slot, f: &mut dyn FnMut(&mut Slot) -> Result<T, Refusal>| {
                if matches!(*slot, Slot::Closed) {
                    self.connect(slot)
                        .map_err(|e| Refusal::Open(e.to_string()))?;
                    self.reopens.fetch_add(1, Ordering::SeqCst);
                }
                f(slot)
            };
            match run(&mut slot, &mut f) {
                Err(Refusal::Entry(e)) => {
                    self.reopen(&mut slot, &e);
                    run(&mut slot, &mut f).map_err(|again| match again {
                        Refusal::Entry(again) => Refusal::Inside(format!(
                            "{e}; a fresh connection refused the same way: {again}"
                        )),
                        Refusal::Open(open) => Refusal::Open(format!("{e}; and then: {open}")),
                        other => other,
                    })
                }
                other => other,
            }
        }));
        match outcome {
            Ok(Ok(out)) => Ok(out),
            Ok(Err(refused)) => Err(refused.to_string()),
            Err(payload) => {
                let text = panic_text(payload.as_ref());
                self.spend(&mut slot, format!("connection panicked: {text}"));
                Err(format!(
                    "the port connection panicked: {text}; it was dropped, the next call opens the database again"
                ))
            }
        }
    }
}

fn to_turso_params(params: &[PortValue]) -> Result<Vec<turso::Value>, String> {
    params
        .iter()
        .map(|v| match v {
            PortValue::Null => Ok(turso::Value::Null),
            PortValue::Int(i) => Ok(turso::Value::Integer(*i)),
            PortValue::Real(f) => Ok(turso::Value::Real(*f)),
            PortValue::Text(s) => Ok(turso::Value::Text(s.clone())),
            PortValue::Blob(b) => Ok(turso::Value::Blob(b.clone())),
            PortValue::Lsn => Err("unresolved PortValue::Lsn reached the port".into()),
        })
        .collect()
}

fn from_turso_value(v: turso::Value) -> PortValue {
    match v {
        turso::Value::Null => PortValue::Null,
        turso::Value::Integer(i) => PortValue::Int(i),
        turso::Value::Real(f) => PortValue::Real(f),
        turso::Value::Text(s) => PortValue::Text(s),
        turso::Value::Blob(b) => PortValue::Blob(b),
    }
}

impl DataPort for TursoPort {
    fn exec_tx(&self, stmts: &[Stmt]) -> Result<u64, String> {
        self.call(|slot| {
            let Slot::Open(conn) = slot else {
                unreachable!("call() opens the slot first")
            };
            // Set when the connection is to be dropped, with the reason.
            let mut spent = None;
            let out = self.rt.block_on(async {
                let tx = match conn.transaction().await {
                    Ok(tx) => tx,
                    Err(e) => {
                        if is_io_error(&e) {
                            spent = Some(format!("begin failed: {e}"));
                        }
                        return Err(Refusal::at_entry(e));
                    }
                };
                let mut total = 0u64;
                for (i, s) in stmts.iter().enumerate() {
                    let params = to_turso_params(&s.params).map_err(Refusal::Inside)?;
                    match tx.execute(&s.sql, params).await {
                        Ok(n) => total += n,
                        Err(e) => {
                            // Roll back explicitly, so the connection never
                            // holds a transaction it forgot about. Turso ends
                            // the transaction itself on an I/O error, which
                            // makes this rollback fail: the connection is
                            // spent then. It is spent after any I/O error,
                            // a rollback that worked or not.
                            let rolled_back = tx.rollback().await.is_ok();
                            if !rolled_back || is_io_error(&e) {
                                spent = Some(format!(
                                    "statement {}/{} failed: {e}",
                                    i + 1,
                                    stmts.len()
                                ));
                            }
                            return Err(Refusal::Inside(format!(
                                "statement {}/{} failed: {e}; sql: {}",
                                i + 1,
                                stmts.len(),
                                crate::port::sql_head(&s.sql)
                            )));
                        }
                    }
                }
                // A commit that fails leaves the connection owing a
                // rollback (turso keeps the transaction marked open), so
                // the connection is spent whatever the failure was. The
                // engine settles whether the commit landed from the
                // port's own watermark, read on the next connection.
                match tx.commit().await {
                    Ok(()) => Ok(total),
                    Err(e) => {
                        spent = Some(format!("commit failed: {e}"));
                        Err(Refusal::Inside(e.to_string()))
                    }
                }
            });
            if let Some(reason) = spent {
                self.spend(slot, reason);
            }
            out
        })
    }

    fn exec(&self, sql: &str) -> Result<u64, String> {
        self.call(|slot| {
            let Slot::Open(conn) = slot else {
                unreachable!("call() opens the slot first")
            };
            let mut spent = None;
            let out = self.rt.block_on(async {
                conn.execute(sql, ())
                    .await
                    .map_err(|e| Refusal::autocommit(e, &mut spent))
            });
            if let Some(reason) = spent {
                self.spend(slot, format!("execute failed: {reason}"));
            }
            out
        })
    }

    fn query(&self, sql: &str, params: &[PortValue]) -> Result<QueryOut, String> {
        self.call(|slot| {
            let Slot::Open(conn) = slot else {
                unreachable!("call() opens the slot first")
            };
            let mut spent = None;
            let out = self.rt.block_on(async {
                let params = to_turso_params(params).map_err(Refusal::Inside)?;
                let mut rows = match conn.query(sql, params).await {
                    Ok(rows) => rows,
                    Err(e) => return Err(Refusal::autocommit(e, &mut spent)),
                };
                // Rows knows its columns from the prepared statement, so
                // names are available even when the result set is empty.
                let names = rows.column_names();
                let mut out = Vec::new();
                let stepped = loop {
                    match rows.next().await {
                        Ok(Some(row)) => {
                            let n = row.column_count();
                            let mut r = Vec::with_capacity(n);
                            for i in 0..n {
                                let v = row
                                    .get_value(i)
                                    .map_err(|e| Refusal::Inside(e.to_string()))?;
                                r.push(from_turso_value(v));
                            }
                            out.push(r);
                        }
                        Ok(None) => break Ok(()),
                        Err(e) => break Err(Refusal::autocommit(e, &mut spent)),
                    }
                };
                stepped?;
                Ok(QueryOut { names, rows: out })
            });
            if let Some(reason) = spent {
                self.spend(slot, format!("query failed: {reason}"));
            }
            out
        })
    }

    fn integrity_check(&self) -> Result<String, String> {
        self.call(|slot| {
            let Slot::Open(conn) = slot else {
                unreachable!("call() opens the slot first")
            };
            let mut spent = None;
            let out = self.rt.block_on(async {
                let mut rows = match conn.query("PRAGMA integrity_check", ()).await {
                    Ok(rows) => rows,
                    Err(e) => return Err(Refusal::autocommit(e, &mut spent)),
                };
                match rows.next().await {
                    Ok(Some(row)) => match row.get_value(0) {
                        Ok(turso::Value::Text(s)) => Ok(s),
                        Ok(_) => Ok::<String, Refusal>("unknown".into()),
                        Err(e) => Err(Refusal::Inside(e.to_string())),
                    },
                    Ok(None) => Ok("unknown".into()),
                    Err(e) => Err(Refusal::autocommit(e, &mut spent)),
                }
            });
            if let Some(reason) = spent {
                self.spend(slot, format!("integrity_check failed: {reason}"));
            }
            out
        })
    }

    fn reopens(&self) -> u64 {
        self.reopens.load(Ordering::SeqCst)
    }

    fn last_reopen_reason(&self) -> Option<String> {
        self.last_reopen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::TursoPort;
    use crate::port::DataPort as _;
    use crate::{Engine, EngineConfig, MutateRequest, Op, PortValue, SqlKind};
    use std::sync::Arc;

    #[test]
    fn turso_port_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mdrv-db-turso-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let port = TursoPort::open(dir.join("app.db")).expect("open port");
        let mut e = Engine::open(
            &dir,
            "upperadd-test",
            Box::new(port),
            EngineConfig::default(),
        )
        .expect("open engine");
        e.bootstrap(&["CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT NOT NULL)".into()])
            .expect("bootstrap");
        let out = e
            .execute(MutateRequest {
                actor: "test".into(),
                ops: vec![Op::Sql {
                    kind: SqlKind::Upsert,
                    table: "t".into(),
                    pk_col: "id".into(),
                    columns: vec!["id".into(), "v".into()],
                    values: vec![PortValue::Int(1), PortValue::Text("hello".into())],
                    pk: PortValue::Int(1),
                }],
                idem_key: None,
                response: None,
            })
            .expect("execute");
        assert_eq!(out.lsn, 1);
        // turso counts INSERT OR REPLACE as 2 (delete + insert)
        assert!(out.rows_changed >= 1);
        let rows = e
            .query("SELECT v FROM t WHERE id = ?", vec![PortValue::Int(1)])
            .expect("query");
        assert_eq!(rows[0]["v"], serde_json::json!("hello"));
        e.close().expect("close");
        // reopen fresh: integrity_check lives on the port, not the engine
        let p = TursoPort::open(dir.join("app.db")).expect("reopen port");
        assert_eq!(p.integrity_check().expect("integrity_check"), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bootstrap_error_context() {
        let dir = std::env::temp_dir().join(format!("mdrv-db-boot-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let port = TursoPort::open(dir.join("app.db")).expect("open port");
        let mut e = Engine::open(&dir, "boot-ctx", Box::new(port), EngineConfig::default())
            .expect("open engine");
        let err = e
            .bootstrap(&[
                "CREATE TABLE ok (id INTEGER PRIMARY KEY)".into(),
                "CREATE TABLE broken (id TEXT".into(),
            ])
            .expect_err("bad sql must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("bootstrap statement 2/2"),
            "no statement index: {msg}"
        );
        assert!(msg.contains("CREATE TABLE broken"), "no sql head: {msg}");
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fresh(name: &str) -> (std::path::PathBuf, Engine) {
        let dir = std::env::temp_dir().join(format!("mdrv-db-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let port = TursoPort::open(dir.join("app.db")).expect("open port");
        let e =
            Engine::open(&dir, name, Box::new(port), EngineConfig::default()).expect("open engine");
        e.bootstrap(&["CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT NOT NULL)".into()])
            .expect("bootstrap");
        (dir, e)
    }

    fn sql_upsert(id: i64) -> Op {
        Op::Sql {
            kind: SqlKind::Upsert,
            table: "t".into(),
            pk_col: "id".into(),
            columns: vec!["id".into(), "v".into()],
            values: vec![PortValue::Int(id), PortValue::Text("x".into())],
            pk: PortValue::Int(id),
        }
    }

    /// Regression (audit A-F1): concurrent execute() callers share one
    /// &self Engine; LSN allocation must not hand out duplicates.
    #[test]
    fn concurrent_execute_allocates_unique_lsns() {
        let (dir, e) = fresh("lsn-race");
        let e = std::sync::Arc::new(e);
        let mut handles = Vec::new();
        for t in 0..8 {
            let e = e.clone();
            handles.push(std::thread::spawn(move || {
                let mut lsns = Vec::new();
                for i in 0..8 {
                    let out = e
                        .execute(MutateRequest {
                            actor: format!("t{t}"),
                            ops: vec![sql_upsert(t * 100 + i)],
                            idem_key: None,
                            response: None,
                        })
                        .expect("execute");
                    lsns.push(out.lsn);
                }
                lsns
            }));
        }
        let mut all = Vec::new();
        for h in handles {
            all.extend(h.join().expect("join"));
        }
        all.sort_unstable();
        let n = all.len();
        all.dedup();
        assert_eq!(all.len(), n, "duplicate LSNs allocated: {all:?}");
        Arc::into_inner(e)
            .expect("sole owner")
            .close()
            .expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (audit A-F2): an aborted transaction must not destroy
    /// blobs; a committed BlobDrop must.
    #[test]
    fn blobdrop_aborts_preserve_and_commits_delete() {
        let (dir, mut e) = fresh("blobdrop");
        let bytes = b"payload-for-audit".to_vec();
        let (hash, _) = e.put_blob(&bytes).expect("stage blob");
        assert!(e.blob_path(&hash).is_none(), "staged only, not final");
        let staging = e.blobs.staging_path(&hash);
        assert!(staging.is_file(), "staging copy must exist");

        // BlobDrop + failing SQL in one tx -> abort; blob must survive
        let res = e.execute(MutateRequest {
            actor: "test".into(),
            ops: vec![
                Op::BlobDrop {
                    hash_hex: hash.clone(),
                },
                Op::Sql {
                    kind: SqlKind::Upsert,
                    table: "no_such_table".into(),
                    pk_col: "id".into(),
                    columns: vec!["id".into()],
                    values: vec![PortValue::Int(1)],
                    pk: PortValue::Int(1),
                },
            ],
            idem_key: None,
            response: None,
        });
        assert!(res.is_err(), "tx must fail");
        assert!(staging.is_file(), "abort must not delete the staged blob");

        // committed BlobDrop deletes
        let res = e
            .execute(MutateRequest {
                actor: "test".into(),
                ops: vec![Op::BlobDrop {
                    hash_hex: hash.clone(),
                }],
                idem_key: None,
                response: None,
            })
            .expect("drop tx");
        let _ = res.lsn;
        assert!(!staging.is_file(), "commit must delete the staged blob");
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (audit A-H2): malformed blob hashes are rejected with a
    /// Usage error instead of slicing into a panic.
    #[test]
    fn invalid_blob_hash_is_usage_error() {
        let (dir, mut e) = fresh("badhash");
        for bad in ["z", "ZZ", "a", "64-chars-but-not-hex!!"] {
            let res = e.execute(MutateRequest {
                actor: "test".into(),
                ops: vec![Op::BlobDrop {
                    hash_hex: bad.into(),
                }],
                idem_key: None,
                response: None,
            });
            let err = res.expect_err("must reject");
            assert!(
                err.to_string().contains("invalid blob hash"),
                "{bad}: {err}"
            );
        }
        assert!(e.blob_path("short").is_none());
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (audit A-F4): backup captures the ceiling BEFORE the
    /// snapshot and checkpoints only up to it; manifest applied_lsn never
    /// exceeds what the artifacts contain.
    #[test]
    fn backup_ceiling_and_auto_checkpoint() {
        let (dir, mut e) = fresh("backup-ceiling");
        for i in 0..3 {
            e.execute(MutateRequest {
                actor: "test".into(),
                ops: vec![sql_upsert(i)],
                idem_key: None,
                response: None,
            })
            .expect("execute");
        }
        let applied = e.status()["applied_lsn"].as_u64().expect("lsn num");
        let bdir = dir.join("bk");
        let out = crate::backup::run(&e, &bdir).expect("backup");
        assert_eq!(out.manifest["applied_lsn"], serde_json::json!(applied));
        assert_eq!(e.status()["checkpoint_lsn"], serde_json::json!(applied));
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (audit A-L2): a tampered/NULL applied_lsn must fail the
    /// open loudly instead of silently replaying from zero.
    #[test]
    fn applied_lsn_tamper_is_corrupt() {
        let (dir, mut e) = fresh("tamper-lsn");
        e.execute(MutateRequest {
            actor: "test".into(),
            ops: vec![sql_upsert(1)],
            idem_key: None,
            response: None,
        })
        .expect("execute");
        let lsn = e.status()["applied_lsn"].as_u64().expect("lsn num");
        e.close().expect("close");
        drop(e); // release the fjall flock before reopening

        // tamper the watermark directly in the port (value is NOT NULL, so
        // the realistic tamper is non-numeric text)
        let port = TursoPort::open(dir.join("app.db")).expect("reopen port");
        port.exec("UPDATE _mdrv SET value = 'garbage' WHERE key = 'applied_lsn'")
            .expect("tamper");
        drop(port);

        let port = TursoPort::open(dir.join("app.db")).expect("reopen port");
        let err = match Engine::open(&dir, "tamper-lsn", Box::new(port), EngineConfig::default()) {
            Ok(_) => panic!("tampered watermark must refuse to open"),
            Err(e) => e,
        };
        assert!(
            err.to_string().to_lowercase().contains("applied_lsn"),
            "{err}"
        );
        let _ = lsn;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (audit C1): a journaled BlobPut whose content is gone
    /// must not brick the open and must not vanish silently: recovery
    /// records a level-3 `blob.promote.missing` entry instead.
    #[test]
    fn missing_blob_on_recovery_is_recorded() {
        let (dir, mut e) = fresh("lost-blob");
        let (hash, _) = e.put_blob(b"vanishing").expect("stage blob");
        e.execute(MutateRequest {
            actor: "test".into(),
            ops: vec![Op::BlobPut {
                hash_hex: hash.clone(),
            }],
            idem_key: None,
            response: None,
        })
        .expect("put tx");
        assert!(e.blobs.final_path(&hash).is_file(), "promoted copy exists");
        e.close().expect("close");
        drop(e); // release the fjall lock before reopening

        // the power-loss hole: content gone, journal entry intact
        std::fs::remove_file(dir.join("blobs").join(&hash[..2]).join(&hash))
            .expect("remove final copy");
        let port = TursoPort::open(dir.join("app.db")).expect("reopen port");
        port.exec("UPDATE _mdrv SET value = '0' WHERE key = 'applied_lsn'")
            .expect("rewind watermark so recovery replays the entry");
        drop(port);

        let port = TursoPort::open(dir.join("app.db")).expect("reopen port");
        let mut e = Engine::open(&dir, "lost-blob", Box::new(port), EngineConfig::default())
            .expect("a lost blob must not brick the open");
        let log = e.report_export(0, 100).expect("report");
        assert!(
            log.iter()
                .any(|x| x["event"] == "blob.promote.missing" && x["data"]["hash"] == hash.as_str()),
            "no blob.promote.missing record: {log:?}"
        );
        assert_eq!(
            crate::verify::run(&e).expect("verify")["ok"],
            serde_json::json!(false),
            "verify keeps flagging the missing blob"
        );
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- idempotency cache: TTL, expiry index, sweep -------------------------

    const TTL_MS: i64 = 24 * 60 * 60 * 1000;

    fn idem_exec(key: &str, response: &str, id: i64) -> MutateRequest {
        MutateRequest {
            actor: "test".into(),
            ops: vec![sql_upsert(id)],
            idem_key: Some(key.into()),
            response: Some(response.into()),
        }
    }

    fn idem_record(e: &Engine, key: &[u8]) -> Vec<u8> {
        e.idem.get(key).expect("get").expect("idem record").to_vec()
    }

    /// Write an idem record straight into the keyspaces, bypassing execute:
    /// how a test ages a record or mimics a dir written before the expiry
    /// index existed (`indexed = false`). Returns the planted ts.
    fn plant(e: &Engine, key: &[u8], state: u8, age_ms: i64, indexed: bool) -> i64 {
        let ts = crate::now_ms() - age_ms;
        e.idem
            .insert(key, crate::engine::idem_rec(state, 1, ts, b""))
            .expect("plant record");
        if indexed {
            e.idem_exp
                .insert(crate::engine::idem_exp_key(ts, key), Vec::<u8>::new())
                .expect("plant index entry");
        }
        ts
    }

    fn idem_count(e: &Engine) -> usize {
        e.idem.range::<Vec<u8>, _>(..).count()
    }

    fn exp_count(e: &Engine) -> usize {
        e.idem_exp.range::<Vec<u8>, _>(..).count()
    }

    fn reopen(dir: &std::path::Path, name: &str) -> Engine {
        let port = TursoPort::open(dir.join("app.db")).expect("reopen port");
        Engine::open(dir, name, Box::new(port), EngineConfig::default()).expect("reopen engine")
    }

    /// recovery report of the latest `engine.open`
    fn last_recovery(e: &Engine) -> serde_json::Value {
        let log = e.report_export(0, 100).expect("report");
        log.iter()
            .rev()
            .find(|x| x["event"] == "engine.open")
            .map(|x| x["data"]["recovery"].clone())
            .expect("engine.open entry")
    }

    /// An idem key replays inside its TTL and re-executes after it, and the
    /// record keeps one ts from Processing to Completed (the expiry index
    /// is keyed by it).
    #[test]
    fn idem_replay_stops_at_ttl() {
        let (dir, mut e) = fresh("idem-ttl");
        let first = e.execute(idem_exec("k1", "r1", 1)).expect("execute");
        assert!(!first.replayed_from_cache);
        let rec = idem_record(&e, b"k1");
        let ts = crate::engine::idem_rec_ts(&rec).expect("ts");
        assert_eq!((rec[0], &rec[17..]), (2, b"r1".as_slice()));
        assert!(
            e.idem_exp
                .get(crate::engine::idem_exp_key(ts, b"k1"))
                .expect("index")
                .is_some(),
            "the Completed record is indexed"
        );

        let again = e.execute(idem_exec("k1", "r1", 1)).expect("replay");
        assert!(again.replayed_from_cache && again.lsn == first.lsn);
        assert_eq!(again.response.as_deref(), Some("r1"));

        // 25h later: age the record and move its index entry with it
        let old = crate::engine::idem_exp_key(ts, b"k1");
        e.idem_exp.remove(&old).expect("drop index entry");
        let aged = crate::now_ms() - TTL_MS - 3_600_000;
        e.idem
            .insert(b"k1", crate::engine::idem_rec(2, first.lsn, aged, b"r1"))
            .expect("age record");
        e.idem_exp
            .insert(crate::engine::idem_exp_key(aged, b"k1"), Vec::<u8>::new())
            .expect("age index entry");

        let late = e.execute(idem_exec("k1", "r2", 2)).expect("execute");
        assert!(!late.replayed_from_cache, "a key past its TTL re-executes");
        assert!(late.lsn > first.lsn);
        let rec = idem_record(&e, b"k1");
        let now_ts = crate::engine::idem_rec_ts(&rec).expect("ts");
        assert!(now_ts > aged, "the replacement record is not aged");
        assert!(
            e.idem_exp
                .get(crate::engine::idem_exp_key(now_ts, b"k1"))
                .expect("index")
                .is_some(),
            "the replacement is indexed"
        );
        assert_eq!(exp_count(&e), 1, "the aged index entry is gone");
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sweep is driven by the expiry index, so it reaches every expired
    /// record whatever its key looks like (the old 1/256 keyspace sample
    /// never reached keys under some prefixes) and stays within budget.
    #[test]
    fn idem_sweep_covers_every_key_and_respects_budget() {
        let (dir, mut e) = fresh("idem-sweep");
        for i in 0..300u32 {
            let mut key = vec![if i % 2 == 0 { 0xff } else { 0x00 }];
            key.extend_from_slice(&i.to_be_bytes());
            plant(&e, &key, 2, TTL_MS + 10_000 + i as i64, true);
        }
        for i in 0..5u32 {
            plant(&e, format!("live-{i}").as_bytes(), 2, 1_000, true);
        }
        assert_eq!(idem_count(&e), 305);
        assert_eq!(e.idem_sweep(crate::now_ms()), (300, 0));
        assert_eq!(idem_count(&e), 5, "only the live records remain");
        assert_eq!(exp_count(&e), 5);

        for i in 0..600u32 {
            plant(&e, format!("old-{i}").as_bytes(), 2, TTL_MS + 20_000, true);
        }
        assert_eq!(e.idem_sweep(crate::now_ms()), (512, 0), "budget per sweep");
        assert_eq!(
            e.idem_sweep(crate::now_ms()),
            (88, 0),
            "next sweep drains the rest"
        );
        assert_eq!(idem_count(&e), 5);
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An index entry whose ts is not the record's describes a record that
    /// a re-execution replaced: the sweep drops the entry, keeps the record.
    #[test]
    fn idem_sweep_keeps_record_replaced_by_reexecution() {
        let (dir, mut e) = fresh("idem-stale");
        plant(&e, b"k", 2, 1_000, true);
        let stale_ts = crate::now_ms() - TTL_MS - 5_000;
        e.idem_exp
            .insert(
                crate::engine::idem_exp_key(stale_ts, b"k"),
                Vec::<u8>::new(),
            )
            .expect("stale index entry");
        assert_eq!(e.idem_sweep(crate::now_ms()), (0, 1));
        assert!(
            e.idem.get(b"k").expect("get").is_some(),
            "a live record survives a stale index entry"
        );
        assert_eq!(exp_count(&e), 1);
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Opening a dir written before the index existed indexes every record,
    /// drops the expired and malformed ones, and reports both.
    #[test]
    fn reopen_backfills_index_and_drops_expired() {
        let (dir, mut e) = fresh("idem-backfill");
        let live_ts = plant(&e, b"live", 2, 1_000, false);
        plant(&e, b"gone", 2, TTL_MS + 1, true);
        e.idem
            .insert(b"junk", vec![2, 0, 0])
            .expect("malformed record");
        // a dir written before the index existed carries neither entries
        // nor the "index complete" mark the first open already set
        e.meta.remove(b"idem_indexed").expect("drop index mark");
        e.close().expect("close");
        drop(e);

        let mut e = reopen(&dir, "idem-backfill");
        assert_eq!(idem_count(&e), 1, "expired and malformed records are gone");
        assert!(e.idem.get(b"junk").expect("get").is_none());
        assert!(
            e.idem_exp
                .get(crate::engine::idem_exp_key(live_ts, b"live"))
                .expect("index")
                .is_some(),
            "the surviving record is indexed"
        );
        assert_eq!(exp_count(&e), 1, "the expired record's index entry is gone");
        assert_eq!(
            e.meta
                .get(b"idem_indexed")
                .expect("meta")
                .map(|v| v.to_vec()),
            Some(b"1".to_vec())
        );
        let rec = last_recovery(&e);
        assert_eq!(rec["idem_expired"], serde_json::json!(2), "{rec}");
        assert_eq!(rec["idem_indexed"], serde_json::json!(1), "{rec}");

        // a complete index is not rebuilt on the next open
        e.close().expect("close");
        drop(e);
        let mut e = reopen(&dir, "idem-backfill");
        let rec = last_recovery(&e);
        assert_eq!(
            (rec["idem_expired"].clone(), rec["idem_indexed"].clone()),
            (serde_json::json!(0), serde_json::json!(0)),
            "{rec}"
        );
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed execute leaves a terminal Aborted record, so a retry
    /// re-executes instead of replaying, and the ts survives both states.
    #[test]
    fn idem_failed_attempt_is_aborted_and_retry_reexecutes() {
        let (dir, mut e) = fresh("idem-abort");
        let bad = MutateRequest {
            actor: "test".into(),
            ops: vec![Op::Sql {
                kind: SqlKind::Upsert,
                table: "no_such_table".into(),
                pk_col: "id".into(),
                columns: vec!["id".into()],
                values: vec![PortValue::Int(1)],
                pk: PortValue::Int(1),
            }],
            idem_key: Some("k".into()),
            response: None,
        };
        assert!(e.execute(bad).is_err(), "apply fails on a missing table");
        let rec = idem_record(&e, b"k");
        let ts = crate::engine::idem_rec_ts(&rec).expect("ts");
        assert_eq!(rec[0], 3, "the failed attempt is terminal Aborted");

        let ok = e.execute(idem_exec("k", "ok", 1)).expect("retry");
        assert!(
            !ok.replayed_from_cache,
            "a retry after a failure re-executes"
        );
        let rec = idem_record(&e, b"k");
        assert_eq!(rec[0], 2);
        let new_ts = crate::engine::idem_rec_ts(&rec).expect("ts");
        assert!(
            e.idem_exp
                .get(crate::engine::idem_exp_key(new_ts, b"k"))
                .expect("index")
                .is_some(),
            "the retry is indexed at its own ts"
        );
        assert!(
            e.idem_exp
                .get(crate::engine::idem_exp_key(ts, b"k"))
                .expect("index")
                .is_none(),
            "the aborted attempt's index entry is replaced"
        );
        assert_eq!(exp_count(&e), 1, "one index entry for the key");
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A retry landing in the same millisecond as the record it replaces is
    /// indexed under the same key: the old entry's removal must not shadow
    /// the insert, or the new record would never expire.
    #[test]
    fn idem_same_ms_retry_keeps_the_index_entry() {
        let (dir, mut e) = fresh("idem-same-ms");
        let mut hit = false;
        for _ in 0..200 {
            // `plant` writes behind the engine's back: drop the index entries
            // earlier tries left, so the hit iteration starts with exactly one.
            let left: Vec<Vec<u8>> = e
                .idem_exp
                .range::<Vec<u8>, _>(..)
                .map(|item| item.into_inner().expect("index item").0.to_vec())
                .collect();
            for key in left {
                e.idem_exp.remove(key).expect("remove index entry");
            }
            let ts = plant(&e, b"same", 3, 0, true);
            let out = e.execute(idem_exec("same", "ok", 1)).expect("retry");
            if crate::engine::idem_rec_ts(&idem_record(&e, b"same")) == Some(ts) {
                hit = true;
                assert!(!out.replayed_from_cache);
                assert_eq!(exp_count(&e), 1, "one entry, owned by the new record");
                assert!(
                    e.idem_exp
                        .get(crate::engine::idem_exp_key(ts, b"same"))
                        .expect("index")
                        .is_some(),
                    "the new record is indexed"
                );
                break;
            }
        }
        assert!(hit, "never landed a retry in the same millisecond");
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Recovery finishes a record left in Processing without moving its ts.
    #[test]
    fn reopen_finishes_processing_record_keeping_its_ts() {
        let (dir, mut e) = fresh("idem-finish");
        let out = e.execute(idem_exec("k", "done", 1)).expect("execute");
        let ts = crate::engine::idem_rec_ts(&idem_record(&e, b"k")).expect("ts");
        // crash window: the tx committed, the record never left Processing
        e.idem
            .insert(b"k", crate::engine::idem_rec(1, out.lsn, ts, b""))
            .expect("rewind to Processing");
        e.close().expect("close");
        drop(e);

        let mut e = reopen(&dir, "idem-finish");
        let rec = idem_record(&e, b"k");
        assert_eq!(rec[0], 2, "finished as Completed");
        assert_eq!(
            crate::engine::idem_rec_ts(&rec),
            Some(ts),
            "the journal ts is kept"
        );
        assert_eq!(exp_count(&e), 1);
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- read gate -----------------------------------------------------------

    /// The port runs whatever statement comes first in the text and drops
    /// the rest, so `Engine::query` is where a write, or a second statement
    /// riding behind a read, has to stop.
    #[test]
    fn query_gate_blocks_writes_and_stacked_statements() {
        let (dir, mut e) = fresh("query-gate");
        e.execute(MutateRequest {
            actor: "test".into(),
            ops: vec![sql_upsert(1), sql_upsert(2)],
            idem_key: None,
            response: None,
        })
        .expect("seed");

        for sql in [
            "DELETE FROM t",
            "SELECT 1; DELETE FROM t",
            "SELECT 1; -- gap\nDELETE FROM t",
            "SELECT 1; /* gap */ DELETE FROM t",
            "WITH x AS (SELECT 1) DELETE FROM t",
            "WITH old AS (SELECT * FROM t) REPLACE INTO t SELECT * FROM old",
            "selectx from t",
            "PRAGMA journal_mode = OFF",
            "SELECT 'unterminated",
        ] {
            let err = e.query(sql, vec![]).expect_err(sql);
            assert!(
                matches!(err, crate::MdrvDbError::Usage(_)),
                "{sql:?}: {err}"
            );
        }
        let n = e
            .query("SELECT COUNT(*) AS n FROM t", vec![])
            .expect("count")[0]["n"]
            .clone();
        assert_eq!(n, serde_json::json!(2), "nothing got through the gate");

        // reads the old gate turned away
        let rows = e
            .query("SELECT ';' AS s", vec![])
            .expect("semicolon in a literal");
        assert_eq!(rows[0]["s"], serde_json::json!(";"));
        let rows = e
            .query("WITH x AS (SELECT 1 AS a) SELECT a FROM x;", vec![])
            .expect("with");
        assert_eq!(rows[0]["a"], serde_json::json!(1));
        let rows = e
            .query("-- lead comment\nSELECT id FROM t ORDER BY id", vec![])
            .expect("lead comment");
        assert_eq!(rows.as_array().expect("rows").len(), 2);
        let rows = e
            .query(
                "SELECT v FROM t WHERE id = ?; -- trailing",
                vec![PortValue::Int(2)],
            )
            .expect("params");
        assert_eq!(rows.as_array().expect("rows").len(), 1);
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------------------------------------------------------------------
    // recovery errors name the LSN; an operator skip (repair --skip-lsn) is
    // the explicit way past a poison entry
    // ---------------------------------------------------------------------

    /// A request with no idempotency key that upserts one row of `t`.
    fn plain(id: i64) -> MutateRequest {
        MutateRequest {
            actor: "test".into(),
            ops: vec![sql_upsert(id)],
            idem_key: None,
            response: None,
        }
    }

    /// Put the journaled entries back in play (watermark to 0) and drop a
    /// table, so the entries must replay and the ones on that table cannot.
    fn break_replay(dir: &std::path::Path, table: &str) {
        let port = TursoPort::open(dir.join("app.db")).expect("port");
        port.exec(&format!("DROP TABLE {table}"))
            .expect("drop table");
        port.exec("UPDATE _mdrv SET value = '0' WHERE key = 'applied_lsn'")
            .expect("rewind watermark");
        drop(port);
    }

    fn open_skipping(
        dir: &std::path::Path,
        name: &str,
        lsns: Vec<u64>,
    ) -> Result<Engine, crate::MdrvDbError> {
        let port = TursoPort::open(dir.join("app.db")).expect("port");
        Engine::open(
            dir,
            name,
            Box::new(port),
            EngineConfig {
                skip_lsns: lsns,
                ..Default::default()
            },
        )
    }

    fn mark_of(e: &Engine, lsn: u64) -> Option<u8> {
        e.marks
            .get(lsn.to_be_bytes())
            .expect("mark read")
            .map(|m| m[0])
    }

    #[test]
    fn replay_failure_names_the_poison_entry_and_a_skip_opens() {
        let (dir, mut e) = fresh("poison-replay");
        e.bootstrap(&["CREATE TABLE gone (id INTEGER PRIMARY KEY, v TEXT NOT NULL)".into()])
            .expect("create gone");
        let mut on_gone = plain(2);
        if let Some(Op::Sql { table, .. }) = on_gone.ops.first_mut() {
            *table = "gone".into();
        }
        for req in [plain(1), on_gone, plain(3)] {
            e.execute(req).expect("execute");
        }
        assert_eq!(e.status()["applied_lsn"], serde_json::json!(3));
        e.close().expect("close");
        drop(e);

        break_replay(&dir, "gone");

        // default: halt, naming the entry and the way out
        for _ in 0..2 {
            let msg = open_skipping(&dir, "poison-replay", Vec::new())
                .err()
                .expect("open must fail")
                .to_string();
            assert!(msg.contains("lsn 2: replay failed"), "{msg}");
            assert!(msg.contains("mdrv-db repair --skip-lsn 2"), "{msg}");
        }

        // the entry ahead of the poison one landed during the first failed
        // open: the watermark sits at 1, so only entries 2 and 3 are in play
        let mut e = open_skipping(&dir, "poison-replay", vec![2, 99]).expect("open with skip");
        let rec = e.recovery_report().expect("recovery report").clone();
        assert_eq!(rec.applied_before, 1, "the watermark moved past entry 1");
        assert_eq!(rec.skipped_by_operator, vec![2]);
        assert_eq!(rec.skip_unmatched, vec![99]);
        assert_eq!(rec.replayed, 1, "entry 3 replays");
        assert_eq!(e.status()["applied_lsn"], serde_json::json!(3));
        assert_eq!(mark_of(&e, 2), Some(crate::entry::MARK_ABORTED));
        let skipped: Vec<u64> = e
            .report_export(0, 10_000)
            .expect("report")
            .iter()
            .filter(|x| x["event"] == "recovery.skipped")
            .filter_map(|x| x["data"]["lsn"].as_u64())
            .collect();
        assert_eq!(skipped, vec![2]);
        assert_eq!(
            e.query("SELECT id FROM t ORDER BY id", Vec::new())
                .expect("rows")
                .as_array()
                .expect("array")
                .len(),
            2
        );
        e.close().expect("close");
        drop(e);

        // the same repair again: nothing left to skip, and nothing refused
        let mut e = open_skipping(&dir, "poison-replay", vec![2]).expect("reopen");
        let rec = e.recovery_report().expect("recovery report").clone();
        assert!(rec.skipped_by_operator.is_empty());
        assert!(rec.skip_unmatched.is_empty());
        // an applied entry is refused, never un-applied
        assert_eq!(mark_of(&e, 3), Some(crate::entry::MARK_COMMITTED));
        e.close().expect("close");
        drop(e);
        let mut e = open_skipping(&dir, "poison-replay", vec![3]).expect("reopen");
        let rec = e.recovery_report().expect("recovery report").clone();
        assert!(rec.skipped_by_operator.is_empty());
        assert_eq!(rec.skip_unmatched, vec![3]);
        e.close().expect("close");
        drop(e);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_entries_are_all_named_and_skippable() {
        let (dir, mut e) = fresh("poison-decode");
        e.execute(plain(1)).expect("execute");
        // bytes that are no TxEntry at all, and a well-formed entry whose
        // lifecycle record is missing
        e.wal
            .insert(2u64.to_be_bytes().to_vec(), vec![0xFF, 0xFF])
            .expect("plant junk");
        let mut pending = vec![crate::entry::MARK_PENDING];
        pending.extend_from_slice(&[7u8; 8]);
        e.marks
            .insert(2u64.to_be_bytes().to_vec(), pending)
            .expect("mark junk pending");
        let unmarked = postcard::to_allocvec(&crate::TxEntry {
            v: crate::ENTRY_SCHEMA,
            lsn: 3,
            issued_at: 0,
            actor: "test".into(),
            ops: vec![sql_upsert(3)],
        })
        .expect("encode");
        e.wal
            .insert(3u64.to_be_bytes().to_vec(), unmarked)
            .expect("plant unmarked");
        e.close().expect("close");
        drop(e);

        // one open reports both, each with its own way out
        let msg = open_skipping(&dir, "poison-decode", Vec::new())
            .err()
            .expect("open must fail")
            .to_string();
        assert!(msg.contains("lsn 2: cannot decode WAL entry"), "{msg}");
        assert!(msg.contains("mdrv-db repair --skip-lsn 2"), "{msg}");
        assert!(msg.contains("lsn 3: unknown mark 0"), "{msg}");
        assert!(msg.contains("mdrv-db repair --skip-lsn 3"), "{msg}");

        let mut e = open_skipping(&dir, "poison-decode", vec![2, 3]).expect("open with skips");
        let rec = e.recovery_report().expect("recovery report").clone();
        assert_eq!(rec.skipped_by_operator, vec![2, 3]);
        assert!(rec.skip_unmatched.is_empty());
        assert_eq!(rec.replayed, 0);
        // the junk entry got a well-formed Aborted record without being read
        let mark = e
            .marks
            .get(2u64.to_be_bytes())
            .expect("mark read")
            .expect("mark present")
            .to_vec();
        assert_eq!(mark.len(), crate::entry::MARK_LEN);
        assert_eq!(mark[0], crate::entry::MARK_ABORTED);
        // and the engine carries on from the next LSN
        let out = e.execute(plain(9)).expect("execute after repair");
        assert_eq!(out.lsn, 4);
        e.close().expect("close");
        drop(e);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- backup: logical journal snapshot, pinned blobs, atomic publish ----

    /// Three rows (the second one with an idempotency key) and one
    /// promoted blob; returns the blob hash.
    fn seed_for_backup(e: &Engine) -> String {
        for i in 0..3 {
            let req = if i == 1 {
                idem_exec("k1", "r1", i)
            } else {
                plain(i)
            };
            e.execute(req).expect("execute");
        }
        let (hash, _) = e.put_blob(b"hello blob").expect("put_blob");
        assert!(e.blobs.promote(&hash).expect("promote"));
        hash
    }

    fn key_count(ks: &fjall::Keyspace) -> usize {
        ks.iter().count()
    }

    /// Sorted entry names of a directory.
    fn names_in(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn copy_tree(src: &std::path::Path, dst: &std::path::Path) {
        std::fs::create_dir_all(dst).expect("mkdir");
        for e in std::fs::read_dir(src).expect("read_dir") {
            let e = e.expect("entry");
            if e.file_type().expect("type").is_dir() {
                copy_tree(&e.path(), &dst.join(e.file_name()));
            } else {
                std::fs::copy(e.path(), dst.join(e.file_name())).expect("copy");
            }
        }
    }

    #[test]
    fn backup_is_a_logical_snapshot_that_restores() {
        let (dir, mut e) = fresh("backup-snapshot");
        let hash = seed_for_backup(&e);
        let applied = e.status()["applied_lsn"].as_u64().expect("lsn num");
        let before = [
            key_count(&e.wal),
            key_count(&e.marks),
            key_count(&e.idem),
            key_count(&e.idem_exp),
            key_count(&e.report),
            key_count(&e.meta),
        ];
        assert_eq!(
            before[..4],
            [3, 3, 1, 1],
            "three entries, one idempotency record"
        );

        let recovery = dir.join("recovery");
        let dest = recovery.join("7-offline");
        let out = crate::backup::run(&e, &dest).expect("backup");
        assert_eq!(out.manifest["applied_lsn"], serde_json::json!(applied));
        assert_eq!(
            names_in(&recovery),
            ["7-offline"],
            "published by rename, no partial dir left beside it"
        );
        assert_eq!(
            names_in(&dest),
            ["app.db", "blobs", "fjall", "manifest.json"]
        );
        assert_eq!(names_in(&dest.join("blobs")), [hash[..2].to_string()]);
        let mut paths: Vec<&str> = out.manifest["files"]
            .as_array()
            .expect("files")
            .iter()
            .map(|f| f["path"].as_str().expect("path"))
            .collect();
        paths.sort();
        assert_eq!(paths.first(), Some(&"app.db"));
        let blob_rel = format!("blobs/{}/{}", &hash[..2], hash);
        assert!(paths.contains(&blob_rel.as_str()), "the blob is listed");
        assert!(
            paths.iter().any(|p| p.starts_with("fjall/")),
            "the journal is listed"
        );
        assert!(
            !paths.iter().any(|p| p.contains(".staging")),
            "staging is never part of a backup"
        );

        // the backup's blob is a file of its own, not the live one
        let backup_blob = dest.join(&blob_rel);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            assert_eq!(
                std::fs::metadata(&backup_blob).expect("blob").nlink(),
                1,
                "no inode shared with the live store"
            );
        }
        assert_eq!(
            crate::verify::run_backup(&dest).expect("verify")["ok"],
            serde_json::json!(true)
        );

        // the journal copy is complete: every keyspace, every live key
        let snap = fjall::Database::builder(dest.join("fjall"))
            .open()
            .expect("open the snapshot");
        for (i, name) in crate::engine::KEYSPACES.iter().enumerate() {
            let ks = snap
                .keyspace(name, fjall::KeyspaceCreateOptions::default)
                .expect("keyspace");
            assert_eq!(key_count(&ks), before[i], "keyspace {name}");
        }
        drop(snap);

        // restore: the backup opens as an engine and carries the rows,
        // with the live blob gone
        let restored = dir.join("restored/live");
        copy_tree(&dest, &restored);
        std::fs::remove_file(e.blob_path(&hash).expect("live blob")).expect("remove live blob");
        let mut r = reopen(&restored, "backup-snapshot");
        assert_eq!(
            r.recovery_report().expect("recovery").replayed,
            0,
            "the port snapshot sits at the watermark"
        );
        let rows = r
            .query("SELECT id FROM t ORDER BY id", Vec::new())
            .expect("query");
        assert_eq!(rows.as_array().expect("rows").len(), 3);
        let got = std::fs::read(r.blob_path(&hash).expect("restored blob")).expect("read blob");
        assert_eq!(got, b"hello blob");
        let again = r.execute(idem_exec("k1", "r1", 1)).expect("execute");
        assert!(
            again.replayed_from_cache,
            "the idempotency cache travelled along"
        );

        r.close().expect("close");
        drop(r);
        e.close().expect("close");
        drop(e);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_refuses_a_destination_that_is_not_empty() {
        let (dir, mut e) = fresh("backup-dest");
        e.execute(plain(1)).expect("execute");

        let full = dir.join("full");
        std::fs::create_dir_all(&full).expect("mkdir");
        std::fs::write(full.join("keep.txt"), "keep").expect("write");
        let err = crate::backup::run(&e, &full).expect_err("a non-empty dir is refused");
        assert!(matches!(err, crate::MdrvDbError::Usage(_)), "{err}");
        assert!(err.to_string().contains("not empty"), "{err}");
        assert_eq!(
            std::fs::read_to_string(full.join("keep.txt")).expect("read"),
            "keep"
        );

        let file = dir.join("in-the-way");
        std::fs::write(&file, b"x").expect("write");
        assert!(matches!(
            crate::backup::run(&e, &file),
            Err(crate::MdrvDbError::Usage(_))
        ));
        assert_eq!(std::fs::read(&file).expect("read"), b"x");

        let partials: Vec<String> = names_in(&dir)
            .into_iter()
            .filter(|n| n.ends_with(".partial"))
            .collect();
        assert_eq!(
            partials,
            Vec::<String>::new(),
            "nothing built beside a refused destination"
        );

        let empty = dir.join("empty");
        std::fs::create_dir_all(&empty).expect("mkdir");
        crate::backup::run(&e, &empty).expect("an empty dir is the destination");
        assert!(empty.join("manifest.json").is_file());

        e.close().expect("close");
        drop(e);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A port whose `VACUUM INTO` fails: the first step of a backup.
    struct NoVacuum(TursoPort);

    impl crate::port::DataPort for NoVacuum {
        fn exec_tx(&self, stmts: &[crate::port::Stmt]) -> Result<u64, String> {
            self.0.exec_tx(stmts)
        }
        fn exec(&self, sql: &str) -> Result<u64, String> {
            if sql.starts_with("VACUUM") {
                return Err("vacuum refused".into());
            }
            self.0.exec(sql)
        }
        fn query(&self, sql: &str, params: &[PortValue]) -> Result<crate::port::QueryOut, String> {
            self.0.query(sql, params)
        }
        fn integrity_check(&self) -> Result<String, String> {
            self.0.integrity_check()
        }
    }

    #[test]
    fn failed_backup_leaves_nothing_behind_and_the_engine_lives_on() {
        let dir = std::env::temp_dir().join(format!("mdrv-db-backup-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let port = TursoPort::open(dir.join("app.db")).expect("port");
        let mut e = Engine::open(
            &dir,
            "backup-fail",
            Box::new(NoVacuum(port)),
            EngineConfig::default(),
        )
        .expect("open");
        e.bootstrap(&["CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT NOT NULL)".into()])
            .expect("bootstrap");
        e.execute(plain(1)).expect("execute");

        let recovery = dir.join("recovery");
        let dest = recovery.join("1-offline");
        let err = crate::backup::run(&e, &dest).expect_err("the backup must fail");
        assert!(err.to_string().contains("vacuum refused"), "{err}");
        assert!(!dest.exists());
        assert_eq!(names_in(&recovery), Vec::<String>::new(), "no partial dir");

        // the lock is released with the failure
        let lsn = e.execute(plain(2)).expect("execute").lsn;
        assert_eq!(lsn, 2);
        e.close().expect("close");
        drop(e);

        // and the next attempt, on a healthy port, publishes the backup
        let mut e = reopen(&dir, "backup-fail");
        crate::backup::run(&e, &dest).expect("backup");
        assert!(dest.join("manifest.json").is_file());
        assert_eq!(names_in(&recovery), ["1-offline"]);
        e.close().expect("close");
        drop(e);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[cfg(unix)]
    #[test]
    fn engine_and_backup_dirs_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, mut e) = fresh("private-dirs");
        let mode =
            |p: &std::path::Path| std::fs::metadata(p).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700, "the engine root");
        seed_for_backup(&e);
        let dest = dir.join("recovery").join("9-offline");
        crate::backup::run(&e, &dest).expect("backup");
        assert_eq!(mode(&dest), 0o700, "the backup dir");
        assert_eq!(mode(&dest.join("manifest.json")), 0o600, "the manifest");
        e.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The port with a connection it cannot use any more. The I/O failure is
/// injected under turso (a wrapper around the platform I/O that refuses
/// writes while a switch is set), so these run everywhere CI does; the
/// real thing on a full filesystem is `disk_full` below.
#[cfg(test)]
mod heal_tests {
    use super::{Refusal, Slot, TursoPort};
    use crate::port::DataPort as _;
    use crate::{Engine, EngineConfig, MutateRequest, Op, PortValue, SqlKind, Stmt};
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::Arc;
    use turso::core::io::FileSyncType;
    use turso::core::{
        io_error, Buffer, Clock, Completion, File, MonotonicInstant, OpenFlags, WallClockInstant,
        IO,
    };

    /// What the disk does: nothing, refuse writes (full), or take
    /// them but fail to sync (full, or the device gone).
    const OK: u8 = 0;
    const NO_WRITES: u8 = 1;
    const NO_SYNC: u8 = 2;

    /// The platform I/O, with a switch for what the disk refuses.
    struct SwitchableIo {
        inner: turso::core::PlatformIO,
        fault: Arc<AtomicU8>,
    }

    impl Clock for SwitchableIo {
        fn current_time_monotonic(&self) -> MonotonicInstant {
            self.inner.current_time_monotonic()
        }
        fn current_time_wall_clock(&self) -> WallClockInstant {
            self.inner.current_time_wall_clock()
        }
    }

    impl IO for SwitchableIo {
        fn open_file(
            &self,
            path: &str,
            flags: OpenFlags,
            direct: bool,
        ) -> turso::core::Result<Arc<dyn File>> {
            let inner = self.inner.open_file(path, flags, direct)?;
            Ok(Arc::new(SwitchableFile {
                inner,
                fault: self.fault.clone(),
            }))
        }
        fn remove_file(&self, path: &str) -> turso::core::Result<()> {
            self.inner.remove_file(path)
        }
        fn supports_shared_wal_coordination(&self) -> bool {
            self.inner.supports_shared_wal_coordination()
        }
    }

    struct SwitchableFile {
        inner: Arc<dyn File>,
        fault: Arc<AtomicU8>,
    }

    impl SwitchableFile {
        /// The shape the platform I/O gives a failed write: the error
        /// right away, labelled with the operation.
        fn refuse(&self, op: &'static str) -> turso::core::Result<Completion> {
            Err(io_error(
                std::io::Error::from(std::io::ErrorKind::StorageFull),
                op,
            ))
        }
    }

    impl File for SwitchableFile {
        fn lock_file(&self, exclusive: bool) -> turso::core::Result<()> {
            self.inner.lock_file(exclusive)
        }
        fn unlock_file(&self) -> turso::core::Result<()> {
            self.inner.unlock_file()
        }
        fn pread(&self, pos: u64, c: Completion) -> turso::core::Result<Completion> {
            self.inner.pread(pos, c)
        }
        fn pwrite(
            &self,
            pos: u64,
            buffer: Arc<Buffer>,
            c: Completion,
        ) -> turso::core::Result<Completion> {
            if self.fault.load(Ordering::SeqCst) == NO_WRITES {
                return self.refuse("pwrite");
            }
            self.inner.pwrite(pos, buffer, c)
        }
        fn pwritev(
            &self,
            pos: u64,
            buffers: Vec<Arc<Buffer>>,
            c: Completion,
        ) -> turso::core::Result<Completion> {
            if self.fault.load(Ordering::SeqCst) == NO_WRITES {
                return self.refuse("pwritev");
            }
            self.inner.pwritev(pos, buffers, c)
        }
        fn sync(&self, c: Completion, sync_type: FileSyncType) -> turso::core::Result<Completion> {
            if self.fault.load(Ordering::SeqCst) != OK {
                return self.refuse("sync");
            }
            self.inner.sync(c, sync_type)
        }
        fn size(&self) -> turso::core::Result<u64> {
            self.inner.size()
        }
        fn truncate(&self, len: u64, c: Completion) -> turso::core::Result<Completion> {
            self.inner.truncate(len, c)
        }
    }

    /// A database whose disk does what `fault` says.
    fn engine_on_a_disk_that_can_fail(name: &str) -> (std::path::PathBuf, Engine, Arc<AtomicU8>) {
        let dir = std::env::temp_dir().join(format!("mdrv-db-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let fault = Arc::new(AtomicU8::new(OK));
        let switch = fault.clone();
        let port = TursoPort::open_with(
            dir.join("app.db"),
            Box::new(move |path| {
                let io = SwitchableIo {
                    inner: turso::core::PlatformIO::new().expect("the platform I/O"),
                    fault: switch.clone(),
                };
                turso::Builder::new_local(path).with_io_impl(Arc::new(io))
            }),
        )
        .expect("open port");
        let e =
            Engine::open(&dir, name, Box::new(port), EngineConfig::default()).expect("open engine");
        e.bootstrap(&["CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT NOT NULL)".into()])
            .expect("bootstrap");
        (dir, e, fault)
    }

    fn upsert(id: i64) -> MutateRequest {
        MutateRequest {
            actor: "test".into(),
            ops: vec![Op::Sql {
                kind: SqlKind::Upsert,
                table: "t".into(),
                pk_col: "id".into(),
                columns: vec!["id".into(), "v".into()],
                values: vec![PortValue::Int(id), PortValue::Text("x".into())],
                pk: PortValue::Int(id),
            }],
            idem_key: None,
            response: None,
        }
    }

    fn ids(e: &Engine) -> Vec<i64> {
        e.query("SELECT id FROM t ORDER BY id", vec![])
            .expect("query")
            .as_array()
            .expect("an array of rows")
            .iter()
            .map(|r| r["id"].as_i64().expect("integer id"))
            .collect()
    }

    /// Leave on the connection what an I/O error inside a transaction
    /// leaves: a transaction turso already ended, so its rollback fails.
    fn poison(port: &TursoPort) {
        let mut slot = port.lock_slot();
        let Slot::Open(conn) = &mut *slot else {
            unreachable!("the port has a connection")
        };
        port.rt.block_on(async {
            let tx = conn.transaction().await.expect("begin");
            tx.execute("ROLLBACK", ())
                .await
                .expect("the transaction ends");
            drop(tx);
        });
    }

    #[test]
    fn io_errors_spend_the_connection_and_the_port_heals() {
        let (dir, mut e, fail_writes) = engine_on_a_disk_that_can_fail("io-heals");
        e.execute(upsert(1))
            .expect("the write before the disk fills");
        assert_eq!(e.status()["port_reopens"], 0);
        assert!(e.status()["port_last_reopen"].is_null());

        fail_writes.store(NO_WRITES, Ordering::SeqCst);
        let first = e
            .execute(upsert(2))
            .expect_err("a write on a full disk is refused");
        let msg = first.to_string();
        assert!(
            msg.contains("I/O error"),
            "the refusal names the I/O error: {msg}"
        );
        // the engine read the port's watermark on a fresh connection
        assert_eq!(e.port.reopens(), 1);
        let status = e.status();
        assert_eq!(status["port_reopens"], 1);
        let reason = status["port_last_reopen"].as_str().expect("a reason");
        assert!(reason.contains("I/O error"), "{reason}");

        // reads work while the disk stays full, and the next write is
        // refused with the same plain words, not with a stuck connection
        assert_eq!(
            e.query("SELECT count(*) FROM t", vec![])
                .expect("a read")
                .as_array()
                .map(|a| a.len()),
            Some(1)
        );
        let second = e.execute(upsert(3)).expect_err("refused again");
        let msg = second.to_string();
        assert!(msg.contains("I/O error"), "{msg}");
        assert_eq!(e.port.reopens(), 2);
        assert_eq!(e.port.integrity_check().expect("integrity_check"), "ok");

        fail_writes.store(OK, Ordering::SeqCst);
        let out = e
            .execute(upsert(4))
            .expect("the write lands once there is room");
        assert_eq!(out.lsn, 4);
        assert_eq!(ids(&e), [1, 4]);

        let report = e.report_export(0, 100).expect("report");
        let reopened = report
            .iter()
            .filter(|x| x["event"] == "port.reopen")
            .collect::<Vec<_>>();
        assert!(
            !reopened.is_empty(),
            "the report has a port.reopen entry: {report:?}"
        );
        assert!(reopened[0]["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("I/O error"));

        // nothing replayed, nothing twice: the refused entries are aborted
        e.close().expect("close");
        drop(e);
        let port = TursoPort::open(dir.join("app.db")).expect("reopen port");
        let e2 = Engine::open(&dir, "io-heals", Box::new(port), EngineConfig::default())
            .expect("open engine");
        assert_eq!(ids(&e2), [1, 4]);
        let rec = e2.recovery_report().expect("recovery report");
        assert_eq!((rec.applied_before, rec.replayed), (4, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_connection_that_owes_a_rollback_is_replaced_and_the_call_made_once() {
        let dir = std::env::temp_dir().join(format!("mdrv-db-owed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let port = TursoPort::open(dir.join("app.db")).expect("open port");
        port.exec("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT NOT NULL)")
            .expect("ddl");
        let insert = |id: i64| Stmt {
            sql: "INSERT INTO t VALUES (?, 'x')".into(),
            params: vec![PortValue::Int(id)],
        };
        let count = |port: &TursoPort| {
            let out = port.query("SELECT count(*) FROM t", &[]).expect("query");
            out.rows[0][0].clone()
        };

        poison(&port);
        assert_eq!(port.reopens(), 0);
        // a transaction: refused at its entry, made once on a new connection
        port.exec_tx(&[insert(1)])
            .expect("the call is made on a new connection");
        assert_eq!(port.reopens(), 1);
        assert!(port
            .last_reopen_reason()
            .unwrap()
            .contains("no transaction is active"));
        // a read: the same
        poison(&port);
        assert_eq!(count(&port), PortValue::Int(1));
        assert_eq!(port.reopens(), 2);
        // an autocommit statement: the same
        poison(&port);
        port.exec("INSERT INTO t VALUES (2, 'x')").expect("exec");
        assert_eq!(port.reopens(), 3);
        assert_eq!(count(&port), PortValue::Int(2));
        assert_eq!(port.integrity_check().expect("integrity_check"), "ok");

        // a panic inside a call: answered, the connection dropped, the
        // reason kept, and the next call opens the database again
        let boom = port.call(|_| -> Result<(), Refusal> { panic!("boom") });
        let msg = boom.expect_err("a panic is an answer");
        assert!(msg.contains("panicked: boom"), "{msg}");
        assert!(matches!(*port.lock_slot(), Slot::Closed));
        assert_eq!(port.reopens(), 3, "nothing was opened yet");
        assert_eq!(
            port.last_reopen_reason().as_deref(),
            Some("connection panicked: boom")
        );
        assert_eq!(count(&port), PortValue::Int(2));
        assert_eq!(port.reopens(), 4);

        // when the database will not open, the answer names both
        poison(&port);
        std::fs::rename(dir.join("app.db"), dir.join("away.db")).expect("move the database");
        std::fs::create_dir(dir.join("app.db")).expect("a directory where the database was");
        let msg = match port.query("SELECT count(*) FROM t", &[]) {
            Ok(_) => panic!("a query on a database that will not open must fail"),
            Err(e) => e,
        };
        assert!(msg.contains("no transaction is active"), "{msg}");
        assert!(msg.contains("opening the database again failed"), "{msg}");
        assert_eq!(port.reopens(), 4, "a failed open is not a reopen");
        // and the port heals by itself once the database is back
        std::fs::remove_dir(dir.join("app.db")).expect("remove the directory");
        std::fs::rename(dir.join("away.db"), dir.join("app.db")).expect("move the database back");
        assert_eq!(count(&port), PortValue::Int(2));
        assert_eq!(port.reopens(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A commit can fail after it is durable: turso checkpoints once the
    /// commit is in the WAL and reports that failure. The port has the
    /// entry then, so the journal keeps it too instead of marking it
    /// aborted with the port one entry ahead.
    #[test]
    fn a_commit_that_reported_failure_but_landed_is_kept() {
        let (dir, mut e, fault) = engine_on_a_disk_that_can_fail("sync-fails");
        e.execute(upsert(1))
            .expect("the write before the disk fails");
        fault.store(NO_SYNC, Ordering::SeqCst);
        let out = e
            .execute(upsert(2))
            .expect("a commit that landed is a write that happened");
        assert_eq!(out.lsn, 2);
        assert_eq!(
            out.rows_changed, 0,
            "the port did not say how many rows it changed"
        );
        let status = e.status();
        assert_eq!(status["applied_lsn"], 2);
        assert_eq!(status["port_reopens"], 1);
        let reason = status["port_last_reopen"].as_str().expect("a reason");
        assert!(reason.contains("commit failed"), "{reason}");
        assert_eq!(ids(&e), [1, 2]);

        fault.store(OK, Ordering::SeqCst);
        let out = e.execute(upsert(3)).expect("the next write lands");
        assert_eq!(out.lsn, 3);
        let report = e.report_export(0, 100).expect("report");
        let landed = report
            .iter()
            .find(|x| x["event"] == "port.commit.landed")
            .expect("the report says the commit landed");
        assert_eq!(landed["data"]["lsn"], 2);
        assert_eq!(landed["level"], 2);

        // the journal agrees with the port: nothing to replay, nothing lost
        e.close().expect("close");
        drop(e);
        let port = TursoPort::open(dir.join("app.db")).expect("reopen port");
        let e2 = Engine::open(&dir, "sync-fails", Box::new(port), EngineConfig::default())
            .expect("open engine");
        assert_eq!(ids(&e2), [1, 2, 3]);
        let rec = e2.recovery_report().expect("recovery report");
        assert_eq!((rec.applied_before, rec.replayed), (3, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The disk-full case on a filesystem that really runs out of space. It
/// needs a directory on a tiny filesystem, named by
/// `MDRV_DB_TEST_DISK_FULL_DIR`. A user namespace makes one without root:
///
/// ```sh
/// unshare -Urm sh -c 'mkdir -p /tmp/mdrv-db-full && mount -t tmpfs -o size=4M tmpfs /tmp/mdrv-db-full &&
///   MDRV_DB_TEST_DISK_FULL_DIR=/tmp/mdrv-db-full cargo test -p mdrv-db --features turso disk_full -- --ignored --nocapture'
/// ```
#[cfg(all(test, unix))]
mod disk_full {
    use super::TursoPort;
    use crate::{Engine, EngineConfig, MutateRequest, Op, PortValue, SqlKind};

    fn upsert(id: i64) -> MutateRequest {
        MutateRequest {
            actor: "test".into(),
            ops: vec![Op::Sql {
                kind: SqlKind::Upsert,
                table: "t".into(),
                pk_col: "id".into(),
                columns: vec!["id".into(), "v".into()],
                values: vec![PortValue::Int(id), PortValue::Text("x".into())],
                pk: PortValue::Int(id),
            }],
            idem_key: None,
            response: None,
        }
    }

    fn open(dir: &std::path::Path, name: &str) -> Engine {
        std::fs::create_dir_all(dir).expect("mkdir");
        let port = TursoPort::open(dir.join("app.db")).expect("open port");
        let e =
            Engine::open(dir, name, Box::new(port), EngineConfig::default()).expect("open engine");
        e.bootstrap(&[
            "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, v TEXT NOT NULL)".into(),
        ])
        .expect("bootstrap");
        e
    }

    /// Write zeros into a file on `fs_root` until the filesystem refuses.
    /// The file stays open: dropping it is what gives the space back.
    fn fill(fs_root: &std::path::Path) -> (std::fs::File, std::io::ErrorKind) {
        use std::io::Write as _;
        let mut f = std::fs::File::create(fs_root.join("filler")).expect("create the filler");
        let block = vec![0u8; 64 * 1024];
        loop {
            if let Err(e) = f.write_all(&block) {
                return (f, e.kind());
            }
        }
    }

    fn ids(e: &Engine) -> Result<Vec<i64>, String> {
        e.query("SELECT id FROM t ORDER BY id", vec![])
            .map(|rows| {
                rows.as_array()
                    .expect("an array of rows")
                    .iter()
                    .map(|r| r["id"].as_i64().expect("integer id"))
                    .collect()
            })
            .map_err(|e| e.to_string())
    }

    #[test]
    #[ignore = "needs MDRV_DB_TEST_DISK_FULL_DIR on a filesystem that can run out of space"]
    fn a_full_disk_refuses_writes_and_the_port_recovers() {
        let root = std::path::PathBuf::from(
            std::env::var("MDRV_DB_TEST_DISK_FULL_DIR").expect("set MDRV_DB_TEST_DISK_FULL_DIR"),
        );
        let dir = root.join("db");
        let _ = std::fs::remove_dir_all(&dir);
        let mut e = open(&dir, "disk-full");
        e.execute(upsert(1))
            .expect("the write before the disk fills");

        let (filler, kind) = fill(&root);
        eprintln!("the filesystem is full: the filler was refused with {kind:?}");
        let t = std::time::Instant::now();
        let first = e.execute(upsert(2)).map(|o| o.lsn);
        eprintln!("write 2 on a full disk: {first:?} after {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let read = e
            .query("SELECT count(*) FROM t", vec![])
            .map(|r| r.as_array().map(|a| a.len()));
        eprintln!("a read on a full disk: {read:?} after {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let second = e.execute(upsert(3)).map(|o| o.lsn);
        eprintln!("write 3 on a full disk: {second:?} after {:?}", t.elapsed());
        let full_status = e.status();

        drop(filler);
        std::fs::remove_file(root.join("filler")).expect("remove the filler");
        let t = std::time::Instant::now();
        let third = e.execute(upsert(4)).map(|o| o.lsn);
        eprintln!("write 4 with room again: {third:?} after {:?}", t.elapsed());
        let rows = ids(&e);
        let report = e.report_export(0, 100).expect("report");
        for entry in &report {
            eprintln!(
                "report: {} {} {}",
                entry["level"], entry["event"], entry["data"]
            );
        }
        eprintln!("status while full: {full_status}");
        eprintln!("status after: {}", e.status());
        e.close().expect("close");
        drop(e);

        let e2 = open(&dir, "disk-full");
        let rows_after_reopen = ids(&e2);
        let recovery = e2.recovery_report().map(|r| (r.applied_before, r.replayed));
        eprintln!("after a reopen: rows {rows_after_reopen:?}, recovery (applied_before, replayed) {recovery:?}");

        let msg = |r: &Result<u64, crate::MdrvDbError>| r.as_ref().err().map(|e| e.to_string());
        assert!(first.is_err(), "write 2 must be refused, got {first:?}");
        for (n, m) in [("2", msg(&first)), ("3", msg(&second))] {
            let m = m.expect("refused");
            assert!(
                m.contains("I/O error"),
                "write {n}: the refusal must name the I/O error: {m}"
            );
            assert!(!m.contains("no transaction is active"), "write {n}: {m}");
        }
        assert_eq!(read.expect("a read works while the disk is full"), Some(1));
        assert_eq!(third.expect("the write lands once there is room"), 4);
        assert_eq!(rows.expect("rows"), [1, 4]);
        assert_eq!(rows_after_reopen.expect("rows after the reopen"), [1, 4]);
        assert_eq!(recovery, Some((4, 0)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
