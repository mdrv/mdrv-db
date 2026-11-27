//! Content-addressed blob store: `blobs/<hex[0..2]>/<hex>` final,
//! `blobs/.staging/<hex>` pre-commit. Same bytes ⇒ same path ⇒ idempotent.

use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join(".staging"))?;
        Ok(BlobStore { root })
    }

    pub fn hash(bytes: &[u8]) -> String {
        let d = Sha256::digest(bytes);
        hex(&d)
    }

    /// Strict hash form: 64 lowercase hex chars (sha256 hex, as produced
    /// by [`BlobStore::hash`]). Guards filesystem paths in delete paths.
    pub fn valid_hash(hash_hex: &str) -> bool {
        hash_hex.len() == 64
            && hash_hex
                .as_bytes()
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    }

    /// Streamed sha256 of a file, 1 MiB at a time (blobs may exceed RAM).
    /// Returns (hex hash, total bytes read).
    pub fn hash_file(path: &Path) -> io::Result<(String, u64)> {
        hash_file_buf(path, &mut vec![0u8; 1 << 20])
    }

    pub fn final_path(&self, hash_hex: &str) -> PathBuf {
        self.root.join(&hash_hex[..2]).join(hash_hex)
    }

    pub fn staging_path(&self, hash_hex: &str) -> PathBuf {
        self.root.join(".staging").join(hash_hex)
    }

    /// The staging directory itself (for guarded sweeps).
    pub fn staging_dir(&self) -> PathBuf {
        self.root.join(".staging")
    }

    /// Write bytes to staging (fsync). If final already exists (dedup),
    /// staging is skipped entirely.
    pub fn stage(&self, hash_hex: &str, bytes: &[u8]) -> io::Result<()> {
        let final_p = self.final_path(hash_hex);
        if final_p.is_file() {
            return Ok(());
        }
        let staging_p = self.staging_path(hash_hex);
        if let Some(parent) = staging_p.parent() {
            fs::create_dir_all(parent)?;
        }
        temp_write_and_sync(&staging_p, bytes)?;
        // The file's own fsync does not make its directory entry durable
        // (POSIX needs the parent fsynced too). Without this a power cut
        // can lose the staged copy while the WAL entry, which stores only
        // the hash, survives: an acked BlobPut with its content gone.
        sync_dir(self.staging_dir())?;
        Ok(())
    }

    /// Atomic promote staging → final. Safe to call repeatedly. Returns
    /// false when there is nothing to promote AND no final copy exists:
    /// the content this hash names is missing from the store.
    pub fn promote(&self, hash_hex: &str) -> io::Result<bool> {
        let final_p = self.final_path(hash_hex);
        let staging_p = self.staging_path(hash_hex);
        if final_p.is_file() {
            let _ = fs::remove_file(&staging_p); // orphan from a crash mid-promote
            return Ok(true);
        }
        if let Some(parent) = final_p.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::rename(&staging_p, &final_p) {
            Ok(()) => match final_p.parent() {
                Some(p) => sync_dir(p).map(|_| true),
                None => Ok(true),
            },
            // No staged copy and no final copy: the bytes are gone (never
            // the dedup case, which returned above). Callers must record
            // this loudly instead of treating it as success.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Remove the committed file and any staged copy. Absent files are not
    /// an error; every other failure (permissions, I/O) is returned, and
    /// the final blob's directory is fsynced so the removal is durable.
    pub fn drop_blob(&self, hash_hex: &str) -> io::Result<()> {
        let final_p = self.final_path(hash_hex);
        let mut first_err = None;
        let mut removed_final = false;
        for p in [&final_p, &self.staging_path(hash_hex)] {
            match fs::remove_file(p) {
                Ok(()) => {
                    if p == &final_p {
                        removed_final = true;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if removed_final {
            if let Some(parent) = final_p.parent() {
                sync_dir(parent)?;
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Begin an incremental upload: chunks stream into a temp file under
    /// `.staging` while sha256 runs alongside. finish() promotes the temp
    /// file straight into the CAS path. Crash-safe: leftovers are swept
    /// at open (sweep_staging). Dedup: if the final blob already exists,
    /// finish() just discards the temp file.
    pub fn upload_begin(&self, id: &str) -> io::Result<BlobUpload> {
        let p = self.root.join(".staging").join(format!("upload-{id}"));
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::File::create(&p)?;
        Ok(BlobUpload {
            path: p,
            file,
            sha: Sha256::new(),
            written: 0,
        })
    }

    /// Remove staged files (call only before any execute() in this boot).
    pub fn sweep_staging(&self) {
        if let Ok(rd) = fs::read_dir(self.root.join(".staging")) {
            for e in rd.flatten() {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    /// Walk final blobs: yields (hash_from_filename, path). Skips staging.
    pub fn walk_final(&self) -> io::Result<Vec<(String, PathBuf)>> {
        let mut out = Vec::new();
        for e in fs::read_dir(&self.root)?.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || !e.path().is_dir() {
                continue;
            }
            for f in fs::read_dir(e.path())?.flatten() {
                if let Some(h) = f.file_name().to_str() {
                    if h.len() == 64 {
                        out.push((h.to_string(), f.path()));
                    }
                }
            }
        }
        Ok(out)
    }
}

/// [`BlobStore::hash_file`] over a caller-owned read buffer, so a sweep
/// over many blobs allocates (and zero-fills) one buffer, not one per file.
pub(crate) fn hash_file_buf(path: &Path, buf: &mut [u8]) -> io::Result<(String, u64)> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut n = 0u64;
    loop {
        let k = f.read(buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((hex(&h.finalize()), n))
}

fn temp_write_and_sync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut f = fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// fsync the directory so a just-renamed CAS entry is durable. POSIX-only
/// notion: Windows can't fsync a directory handle (`FlushFileBuffers` needs
/// GENERIC_WRITE, which `File::open` on a directory doesn't grant — every
/// promote/finish would die with "Access is denied (os error 5)"), so there
/// it is a no-op; NTFS metadata is journaled and the rename has already
/// completed by the time this runs.
pub fn sync_dir(dir: impl AsRef<Path>) -> io::Result<()> {
    #[cfg(windows)]
    {
        let _ = dir;
        Ok(())
    }
    #[cfg(not(windows))]
    fs::File::open(dir)?.sync_all()
}

/// Incremental blob upload (streaming). Feed chunks with write(); finish()
/// computes the sha256, syncs, and promotes the temp file into the CAS.
/// Abandoned uploads (abort() or process death) leave a `.staging/upload-*`
/// file that sweep_staging removes at the next open.
pub struct BlobUpload {
    path: PathBuf,
    file: fs::File,
    sha: Sha256,
    written: u64,
}

impl BlobUpload {
    pub fn write(&mut self, chunk: &[u8]) -> io::Result<()> {
        use std::io::Write;
        self.file.write_all(chunk)?;
        self.sha.update(chunk);
        self.written += chunk.len() as u64;
        Ok(())
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    /// Finalize: sync + rename temp → `blobs/<hex[0..2]>/<hash>`.
    /// Returns (hash_hex, bytes_written). Idempotent under dedup.
    pub fn finish(self, store: &BlobStore) -> io::Result<(String, u64)> {
        let Self {
            path,
            mut file,
            sha,
            written,
        } = self;
        use std::io::Write;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        let hash = hex(&sha.finalize());
        let final_p = store.final_path(&hash);
        if final_p.is_file() {
            let _ = fs::remove_file(&path);
        } else {
            if let Some(parent) = final_p.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&path, &final_p)?;
            if let Some(p) = final_p.parent() {
                sync_dir(p)?;
            }
        }
        Ok((hash, written))
    }

    /// Explicit abandon: delete the temp file now.
    pub fn abort(self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for byte in b {
        s.push_str(&format!("{byte:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> (PathBuf, BlobStore) {
        let root = std::env::temp_dir().join(format!("mdrv-blob-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let s = BlobStore::open(&root).expect("open store");
        (root, s)
    }

    /// Audit C1: promote() must distinguish "already final" from "content
    /// missing"; the old NotFound-swallow reported success for both.
    #[test]
    fn promote_reports_missing_content() {
        let (root, s) = store("promote");
        let h = BlobStore::hash(b"payload");
        assert!(
            !s.promote(&h).expect("no copy anywhere"),
            "must report missing"
        );
        s.stage(&h, b"payload").expect("stage");
        assert!(s.staging_path(&h).is_file());
        assert!(s.promote(&h).expect("promote"), "staged copy promoted");
        assert!(s.final_path(&h).is_file());
        assert!(
            s.promote(&h).expect("idempotent"),
            "final copy counts as present"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Audit L3: drop_blob surfaces real errors, tolerates absent files.
    #[test]
    fn drop_blob_tolerates_absent_and_syncs_dir() {
        let (root, s) = store("drop");
        let h = BlobStore::hash(b"gone");
        s.drop_blob(&h).expect("absent files are not an error");
        s.stage(&h, b"gone").expect("stage");
        s.promote(&h).expect("promote");
        s.drop_blob(&h).expect("drop");
        assert!(!s.final_path(&h).is_file());
        let _ = fs::remove_dir_all(&root);
    }
}
