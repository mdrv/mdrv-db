//! Owner-only permissions, so another account on the same machine cannot
//! read the database, its blobs or its backups.
//!
//! Unix: a data directory is `0700`, and the files that describe or copy
//! data (manifests, daemon state, config) are `0600`. Files created by the
//! SQL engine and by the LSM tree keep whatever mode they get; the directory
//! they sit in is what keeps them private. Windows: a no-op, ACLs are the
//! owner's business.

use std::io;
use std::path::Path;

/// Make a directory that exists `0700`. Nothing happens when it already is.
pub fn dir(path: &Path) -> io::Result<()> {
    set_mode(path, 0o700)
}

/// Make a file that exists `0600`. Nothing happens when it already is.
pub fn file(path: &Path) -> io::Result<()> {
    set_mode(path, 0o600)
}

fn set_mode(path: &Path, want: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let current = std::fs::metadata(path)?.permissions().mode() & 0o777;
        if current != want {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(want))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (path, want);
        Ok(())
    }
}

/// Create (or truncate) a file as `0600`, write `bytes` into it and fsync it.
/// An existing file that was wider gets narrowed.
pub fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // applies when this call creates the file; `file` covers the rest
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    std::io::Write::write_all(&mut f, bytes)?;
    f.sync_all()?;
    file(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn dir_and_file_are_narrowed_once_and_stay() {
        let base = std::env::temp_dir().join(format!("mdrv-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let d = base.join("data");
        std::fs::create_dir_all(&d).expect("mkdir");
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).expect("widen");
        dir(&d).expect("narrow dir");
        dir(&d).expect("second call is a no-op");
        assert_eq!(
            std::fs::metadata(&d).expect("meta").permissions().mode() & 0o777,
            0o700
        );

        let f = d.join("manifest.json");
        write_synced(&f, b"{}").expect("write");
        assert_eq!(
            std::fs::metadata(&f).expect("meta").permissions().mode() & 0o777,
            0o600
        );
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o666)).expect("widen");
        write_synced(&f, b"{\"a\":1}").expect("rewrite");
        assert_eq!(
            std::fs::metadata(&f).expect("meta").permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read(&f).expect("read"), b"{\"a\":1}");

        assert!(dir(&base.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
