//! Backup = checkpoint cycle: persist → VACUUM INTO → journal snapshot →
//! blob pin → blob copies → manifest → checkpoint.
//!
//! Three properties a plain copy of the data dir cannot give:
//!
//! * **A consistent journal.** The keyspaces are copied key by key, each
//!   through an LSM snapshot, into a fresh database. Copying the files of
//!   a live LSM instead races the compaction that rewrites and drops them.
//! * **A short lock.** The write lock is held for the port snapshot, the
//!   journal copy and one `link()` per blob. The blob bytes move after the
//!   lock is released; a hard link pins each blob's inode meanwhile, and
//!   is then replaced by an independent copy.
//! * **Atomic publish.** Everything is built in a sibling `.partial` dir
//!   and renamed into place only once `manifest.json` is written and
//!   fsynced. A failed backup leaves nothing behind, so a backup dir only
//!   ever exists complete.
//!
//! A backup is only *usable* once it is published; checkpoint/prune of the
//! live journal happens after that.
//!
//! Restore is intentionally manual: stop the owning process, replace the
//! data dir, start. Fjall replays its journal tail at open; mdrv-db
//! recovery replays committed WAL above the restored port watermark.

use crate::blob::{hex, sync_dir, BlobStore};
use crate::engine::{open_keyspace, Engine, KEYSPACES};
use crate::MdrvDbError;
use fjall::{Database, PersistMode};
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Keys copied per batch while a keyspace is snapshotted (bounds the
/// memory a huge journal needs).
const SNAPSHOT_BATCH: usize = 8192;
/// One read while a file is copied or hashed (blobs may exceed RAM).
const CHUNK: usize = 1 << 20;

#[derive(Debug)]
pub struct BackupOutcome {
    pub manifest: serde_json::Value,
}

/// One file of the backup, as the manifest lists it.
struct FileDigest {
    path: String,
    blake3: String,
    bytes: u64,
}

pub fn run(engine: &Engine, dest: impl AsRef<Path>) -> Result<BackupOutcome, MdrvDbError> {
    let dest = dest.as_ref();
    let (tmp, parent) = partial_dir_for(dest)?;
    // A leftover of an earlier run that died mid-backup. Never a backup.
    match fs::remove_dir_all(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    fs::create_dir_all(&tmp)?;
    crate::private::dir(&tmp)?; // a backup is data: owner-only
    fs::create_dir_all(tmp.join("blobs"))?;
    // Removes the partial dir on every early return and on unwind.
    let mut work = Partial(Some(tmp.clone()));
    let mut buf = vec![0u8; CHUNK];

    // ---- under the write lock: no execute(), no checkpoint -------------
    // In-process writers queue here; cross-process writers are already
    // excluded by the engine locks (a daemon-side backup only runs when
    // the owner is stopped).
    let (ceiling, mut digests, blobs, blob_mode) = {
        let _write = engine
            .write_mu
            .lock()
            .map_err(|_| MdrvDbError::Usage("engine write lock poisoned".into()))?;

        // flush + fsync the envelope
        engine.db.persist(PersistMode::SyncAll)?;

        // Everything above the ceiling is not in the backup and must stay
        // replay-able in the live envelope.
        let ceiling = engine.applied.load(std::sync::atomic::Ordering::SeqCst);

        // port snapshot (single quotes doubled: VACUUM INTO takes a literal)
        let sql_path = tmp.join("app.db");
        let lit = sql_path.display().to_string().replace('\'', "''");
        engine
            .port
            .exec(&format!("VACUUM INTO '{lit}'"))
            .map_err(MdrvDbError::Port)?;
        drop_wal_sidecar(&sql_path)?;

        snapshot_journal(engine, &tmp.join("fjall"))?;

        let mut digests = Vec::new();
        let (blobs, blob_mode) =
            pin_blobs(&engine.blobs, &tmp, &mut buf, &mut digests).map_err(MdrvDbError::Io)?;
        (ceiling, digests, blobs, blob_mode)
    };
    // ---- lock released ----------------------------------------------------

    let mut copied = HashSet::with_capacity(digests.len());
    for d in &digests {
        copied.insert(d.path.clone());
    }
    materialize_blobs(&tmp, &copied, &mut buf, &mut digests).map_err(MdrvDbError::Io)?;
    collect_tree(&tmp.join("fjall"), &tmp, &mut buf, &mut digests).map_err(MdrvDbError::Io)?;
    fs::File::open(tmp.join("app.db"))
        .and_then(|f| f.sync_all())
        .map_err(MdrvDbError::Io)?;
    let (blake3, bytes) = digest_file(&tmp.join("app.db"), &mut buf).map_err(MdrvDbError::Io)?;
    digests.push(FileDigest {
        path: "app.db".into(),
        blake3,
        bytes,
    });

    // Everything the backup will contain is on disk before it can be seen.
    sync_tree(&tmp.join("fjall"), true).map_err(MdrvDbError::Io)?;
    sync_tree(&tmp.join("blobs"), false).map_err(MdrvDbError::Io)?;

    digests.sort_by(|a, b| a.path.cmp(&b.path));
    let files: Vec<serde_json::Value> = digests
        .iter()
        .map(|d| json!({ "path": d.path, "bytes": d.bytes, "blake3": d.blake3 }))
        .collect();
    let manifest = json!({
        "name": engine.name,
        "applied_lsn": ceiling,
        "created_at": crate::now_ms(),
        "entry_schema": crate::ENTRY_SCHEMA,
        "engine_version": env!("CARGO_PKG_VERSION"),
        "files": files,
    });
    write_synced(tmp.join("manifest.json"), manifest.to_string().as_bytes())?;
    sync_dir(&tmp).map_err(MdrvDbError::Io)?;

    fs::rename(&tmp, dest).map_err(|e| match e.kind() {
        io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists => MdrvDbError::Usage(
            format!("destination exists and is not empty: {}", dest.display()),
        ),
        _ => e.into(),
    })?;
    work.0 = None; // published
    sync_dir(&parent).map_err(MdrvDbError::Io)?;

    // Checkpoint to the ceiling: part of the backup cycle so no window
    // exists where a newer write could be pruned before any artifact
    // captured it. Reached only once the backup is published; a failure
    // here costs journal space, not the backup, so it is reported, not
    // returned.
    let (checkpointed, checkpoint_error) = match engine.checkpoint_upto(ceiling, false) {
        Ok(n) => (json!(n), json!(null)),
        Err(e) => {
            // The backup is published: a report that cannot be written
            // must not turn it into a failure.
            let _ = engine.report(
                2,
                "backup.checkpoint_failed",
                Some(json!({ "error": e.to_string() })),
            );
            (json!(null), json!(e.to_string()))
        }
    };
    let _ = engine.report(
        1,
        "backup.run",
        Some(json!({
            "dest": dest.display().to_string(),
            "ceiling": ceiling,
            "checkpointed": checkpointed,
            "checkpoint_error": checkpoint_error,
            "blobs": blobs,
            "blob_mode": blob_mode,
            "files": files.len(),
        })),
    );
    Ok(BackupOutcome { manifest })
}

/// Removes the partial dir when dropped, unless the backup was published.
struct Partial(Option<PathBuf>);

impl Drop for Partial {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = fs::remove_dir_all(p);
        }
    }
}

/// Where a backup is built: a hidden `.<name>.partial` dir next to the
/// destination (same filesystem, so the final rename is atomic). Refuses
/// a destination that exists and is not an empty dir. Returns
/// (partial dir, parent of the destination).
fn partial_dir_for(dest: &Path) -> Result<(PathBuf, PathBuf), MdrvDbError> {
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| MdrvDbError::Usage("backup destination has no file name".into()))?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    fs::create_dir_all(&parent)?;
    match fs::symlink_metadata(dest) {
        Ok(m) => {
            let empty_dir =
                m.is_dir() && !m.file_type().is_symlink() && fs::read_dir(dest)?.next().is_none();
            if !empty_dir {
                return Err(MdrvDbError::Usage(format!(
                    "destination exists and is not empty: {}",
                    dest.display()
                )));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok((parent.join(format!(".{name}.partial")), parent))
}

/// Remove the empty WAL (and its index) the port leaves beside a finished
/// snapshot: `app.db` alone is the snapshot, and the only file restore and
/// rebuild copy. A WAL with bytes in it would hold pages that are not in
/// `app.db`, so it is refused rather than shipped or dropped.
fn drop_wal_sidecar(db: &Path) -> Result<(), MdrvDbError> {
    let wal = sidecar(db, "-wal");
    match fs::metadata(&wal) {
        Ok(m) if m.len() > 0 => {
            return Err(MdrvDbError::Corrupt(format!(
                "the port snapshot left {} bytes in {}; app.db alone would be incomplete",
                m.len(),
                wal.display()
            )))
        }
        Ok(_) => fs::remove_file(&wal)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    match fs::remove_file(sidecar(db, "-shm")) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut s = db.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Copy every keyspace of the journal, key by key, into a fresh database.
/// Each keyspace is read through an LSM snapshot, so the copy holds live
/// entries only (no tombstones, no segments a compaction may drop
/// mid-copy) and shares nothing with the live database's files.
fn snapshot_journal(engine: &Engine, dir: &Path) -> Result<(), MdrvDbError> {
    let dst = Database::builder(dir).open()?;
    for name in KEYSPACES {
        let from = open_keyspace(&engine.db, name)?;
        let to = open_keyspace(&dst, name)?;
        let mut batch = dst.batch();
        let mut pending = 0usize;
        for item in from.iter() {
            let (k, v) = item.into_inner()?;
            batch.insert(&to, k.as_slice(), v.as_slice());
            pending += 1;
            if pending == SNAPSHOT_BATCH {
                batch.commit()?;
                batch = dst.batch();
                pending = 0;
            }
        }
        if pending > 0 {
            batch.commit()?;
        }
    }
    dst.persist(PersistMode::SyncAll)?;
    drop(dst);
    Ok(())
}

/// Pin every final blob into the backup with a hard link and return
/// (blobs pinned, mode). Staged blobs are never part of a backup.
///
/// A link is one metadata operation, so a store of any size is pinned in
/// moments. Where links are impossible (another filesystem, or one without
/// hard links) every blob is copied here instead, under the lock: slower,
/// and the reason `mode` is reported. A blob deleted since the walk (a
/// concurrent BlobDrop) is skipped: there is nothing to pin. Copies made
/// here are hashed as they go and land in `digests`.
fn pin_blobs(
    store: &BlobStore,
    root: &Path,
    buf: &mut [u8],
    digests: &mut Vec<FileDigest>,
) -> io::Result<(usize, &'static str)> {
    let mut copy_all = false;
    let mut pinned = 0usize;
    let mut shard: Option<PathBuf> = None;
    for (hash, live) in store.walk_final()? {
        let dir = root.join("blobs").join(&hash[..2]);
        let target = dir.join(&hash);
        if shard.as_deref() != Some(dir.as_path()) {
            fs::create_dir_all(&dir)?;
            shard = Some(dir);
        }
        if !copy_all {
            match fs::hard_link(&live, &target) {
                Ok(()) => {
                    pinned += 1;
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => copy_all = true,
            }
        }
        let d = copy_hashed(&live, &target, buf)?;
        digests.push(FileDigest {
            path: format!("blobs/{}/{}", &hash[..2], hash),
            ..d
        });
        pinned += 1;
    }
    Ok((pinned, if copy_all { "copy" } else { "hardlink-copy" }))
}

/// Replace every pinned link with an independent copy of the same bytes,
/// hashing as it goes, so the backup no longer shares an inode with the
/// live store. Reads through the link, so it needs the live file neither
/// to exist nor to stay put. `done` names the blobs already copied under
/// the lock.
fn materialize_blobs(
    root: &Path,
    done: &HashSet<String>,
    buf: &mut [u8],
    digests: &mut Vec<FileDigest>,
) -> io::Result<()> {
    let blobs = root.join("blobs");
    let Ok(shards) = fs::read_dir(&blobs) else {
        return Ok(());
    };
    for shard in shards {
        let shard = shard?;
        if !shard.path().is_dir() {
            continue;
        }
        let Some(shard_name) = shard.file_name().into_string().ok() else {
            continue;
        };
        for f in fs::read_dir(shard.path())? {
            let f = f?;
            let name = f.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            // final blobs are `<2-hex>/<64-hex>`; anything else is not ours
            let path = format!("blobs/{shard_name}/{name}");
            if name.len() != 64 || done.contains(&path) {
                continue;
            }
            let p = f.path();
            let d = copy_hashed(&p, &p, buf)?;
            digests.push(FileDigest { path, ..d });
        }
    }
    Ok(())
}

/// Digest (blake3, first 16 bytes as hex) and size of every file under
/// `dir`, listed relative to `root`.
fn collect_tree(
    dir: &Path,
    root: &Path,
    buf: &mut [u8],
    out: &mut Vec<FileDigest>,
) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        if e.file_type()?.is_dir() {
            collect_tree(&p, root, buf, out)?;
        } else {
            let (blake3, bytes) = digest_file(&p, buf)?;
            out.push(FileDigest {
                path: p.strip_prefix(root).unwrap_or(&p).display().to_string(),
                blake3,
                bytes,
            });
        }
    }
    Ok(())
}

/// Copy `src` to `dst` in `CHUNK` slices, hashing as it goes; fsync the
/// copy before it is renamed into place.
fn copy_hashed(src: &Path, dst: &Path, buf: &mut [u8]) -> io::Result<FileDigest> {
    let tmp = dst.with_extension("copying");
    let mut from = fs::File::open(src)?;
    let mut to = fs::File::create(&tmp)?;
    let r = stream_hash(&mut from, Some(&mut to), buf).and_then(|d| {
        to.sync_all()?;
        Ok(d)
    });
    drop(to);
    drop(from);
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
        return r;
    }
    fs::rename(&tmp, dst)?;
    r
}

/// Streamed blake3 (first 16 bytes as hex) and size of a file, so the
/// manifest and the backup verify stay I/O-bound on any blob size.
pub(crate) fn digest_file(path: &Path, buf: &mut [u8]) -> io::Result<(String, u64)> {
    let mut f = fs::File::open(path)?;
    let d = stream_hash(&mut f, None, buf)?;
    Ok((d.blake3, d.bytes))
}

/// Read `from` to the end through blake3, writing every slice to `to`
/// when there is one. The path of the result is left empty.
fn stream_hash(
    from: &mut fs::File,
    mut to: Option<&mut fs::File>,
    buf: &mut [u8],
) -> io::Result<FileDigest> {
    use std::io::{Read, Write};
    let mut h = blake3::Hasher::new();
    let mut n = 0u64;
    loop {
        let k = from.read(buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        if let Some(t) = to.as_deref_mut() {
            t.write_all(&buf[..k])?;
        }
        n += k as u64;
    }
    Ok(FileDigest {
        path: String::new(),
        blake3: hex(&h.finalize().as_bytes()[..16]),
        bytes: n,
    })
}

/// Write a file, owner-only, and fsync it before anyone can read it.
fn write_synced(path: impl AsRef<Path>, bytes: &[u8]) -> Result<(), MdrvDbError> {
    Ok(crate::private::write_synced(path.as_ref(), bytes)?)
}

/// fsync every directory under `dir` (bottom-up) and, with `files`, every
/// regular file in them.
fn sync_tree(dir: &Path, files: bool) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        if e.file_type()?.is_dir() {
            sync_tree(&p, files)?;
        } else if files {
            fs::File::open(&p)?.sync_all()?;
        }
    }
    sync_dir(dir)
}

/// Hash of raw blob content (sha256, hex): the name the blob store files
/// it under.
pub fn blob_hash_of(bytes: &[u8]) -> String {
    BlobStore::hash(bytes)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;

    /// Materializing a link: the copy takes the link's place, the original
    /// keeps its bytes and its own inode, and the digest is the content's.
    #[test]
    fn copy_hashed_breaks_the_link_and_keeps_the_bytes() {
        let dir = std::env::temp_dir().join(format!("mdrv-db-copyhash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let live = dir.join("aa/live");
        let link = dir.join("bb/link");
        fs::create_dir_all(live.parent().unwrap()).unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::write(&live, b"the bytes").unwrap();
        fs::hard_link(&live, &link).unwrap();
        assert_eq!(fs::metadata(&live).unwrap().nlink(), 2);

        let mut buf = vec![0u8; CHUNK];
        let d = copy_hashed(&link, &link, &mut buf).unwrap();
        assert_eq!(d.bytes, 9);
        assert_eq!(d.blake3, hex(&blake3::hash(b"the bytes").as_bytes()[..16]));

        assert_eq!(fs::metadata(&live).unwrap().nlink(), 1);
        assert_eq!(fs::read(&live).unwrap(), b"the bytes");
        assert_eq!(fs::read(&link).unwrap(), b"the bytes");
        assert_eq!(names(&dir.join("bb")), ["link"]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
}
