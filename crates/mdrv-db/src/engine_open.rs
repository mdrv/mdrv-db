//! CLI engine-open helper. The TursoPort implementation itself lives in
//! the lib behind the optional `turso` feature (the bin target requires
//! that feature); only the CLI-specific open-with-hints wrapper is here.

use std::path::Path;

use mdrv_db::{live_dir, Engine, EngineConfig, MdrvDbError, TursoPort};

/// Open the engine for CLI ops. Fails with a hint when the fjall lock is
/// held (owner running) or the dir is not an mdrv database.
pub fn open_engine(
    root: &Path,
    name: &str,
    fsync_each_write: bool,
    allow_create: bool,
) -> Result<Engine, String> {
    open_engine_with(
        root,
        name,
        allow_create,
        EngineConfig {
            fsync_each_write,
            ..Default::default()
        },
    )
}

/// `open_engine` with a full config (the repair verb passes a skip list).
pub fn open_engine_with(
    root: &Path,
    name: &str,
    allow_create: bool,
    cfg: EngineConfig,
) -> Result<Engine, String> {
    // the dir above live/ holds recovery/ (backups): owner-only as well
    let _ = mdrv_db::private::dir(root);
    let live = live_dir(root);
    let fjall_dir = live.join("fjall");
    if !fjall_dir.is_dir() {
        if allow_create {
            std::fs::create_dir_all(&fjall_dir)
                .map_err(|e| format!("cannot create {fjall_dir:?}: {e}"))?;
        } else {
            return Err(format!(
                "{:?} does not exist — not an mdrv database (or never initialized)",
                fjall_dir
            ));
        }
    }
    let port = Box::new(TursoPort::open(live.join("app.db"))?);
    Engine::open(&live, name, port, cfg).map_err(|e| match e {
        // a verdict about the data: the message already says what to do
        MdrvDbError::Corrupt(_) | MdrvDbError::Port(_) | MdrvDbError::Codec(_) => {
            format!("engine open failed: {e}")
        }
        _ => format!("engine open failed: {e} (owner running? wrong --name?)"),
    })
}
