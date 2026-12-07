use anyhow::{anyhow, bail, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| anyhow!("Invalid local file path"))?;
    fs::create_dir_all(directory).map_err(|_| anyhow!("Cannot create local file directory"))?;
    let permissions = if private {
        None
    } else {
        fs::metadata(path)
            .ok()
            .map(|metadata| metadata.permissions())
    };
    if permissions
        .as_ref()
        .is_some_and(|permissions| permissions.readonly())
    {
        bail!("The local file is read-only");
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary = PathBuf::from(temporary);
    let mut created = false;
    let result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        created = true;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() && created {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(|_| anyhow!("Cannot atomically write local file"))
}
