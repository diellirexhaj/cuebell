//! Where the service keeps its files, and the address it listens on.

use std::{fs, path::PathBuf};

use anyhow::{Context, Result};

/// `~/.cuebell`, or `CUEBELL_HOME`.
pub fn dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("CUEBELL_HOME").filter(|d| !d.is_empty()) {
        Some(dir) => std::path::absolute(dir)?,
        None => std::env::home_dir().context("there is no home folder")?.join(".cuebell"),
    };
    if !dir.is_dir() {
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        // Log lines and window titles can be private
        #[cfg(unix)]
        fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    }
    Ok(dir)
}

/// Every home folder has a service of its own.
#[cfg(windows)]
pub fn address() -> Result<String> {
    let dir = dir()?.to_string_lossy().to_lowercase();
    // FNV-1a. It only has to give the same name every time
    let hash =
        dir.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    Ok(format!(r"\\.\pipe\cuebell-{hash:016x}"))
}

#[cfg(unix)]
pub fn address() -> Result<PathBuf> {
    Ok(dir()?.join("service.sock"))
}
