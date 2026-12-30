use anyhow::{Context, Result, ensure};
use std::io::{ErrorKind, Write};
use std::path::Path;
pub mod intake;
pub mod library;
pub mod likes;
mod opus;
pub mod tags;

/// Atomic replacement in the same directory. Identical state must not wake
/// watchers or turn an idle check into a NAS write.
pub fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(meta.is_file(), "not a regular file: {}", path.display());
            if meta.len() == bytes.len() as u64 && std::fs::read(path)? == bytes {
                return Ok(());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let dir = path.parent().context("missing parent directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    if path.extension().is_some_and(|ext| ext == "m3u") {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A CIFS mount can expose a fixed readable mode for all files.
            if tmp.as_file().metadata()?.permissions().mode() & 0o044 != 0o044 {
                tmp.as_file()
                    .set_permissions(std::fs::Permissions::from_mode(0o644))?;
            }
        }
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    #[cfg(unix)]
    if path.extension().is_none_or(|ext| ext != "m3u") {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub mod google;
pub mod http;
pub mod music;
