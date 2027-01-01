//! Durable state files: JSON read, atomic write (temp file + rename, mode
//! 0600 in a 0700 directory) and an in-process lock per path, as buzz-ui does
//! with its `writes` map.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::error::{Error, Res};

type LockMap = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>;

/// The in-process writer lock for `path`. Hold it across read-modify-write.
pub fn lock_for(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<LockMap> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.entry(path.to_path_buf()).or_default().clone()
}

/// Read and parse a JSON file; `None` when it does not exist.
pub async fn read_json(path: &Path) -> Res<Option<Value>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Write `value` atomically: temp file next to the target, then rename.
pub async fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Res<()> {
    let parent = path.parent().ok_or_else(|| Error::new("state path has no parent directory"))?;
    create_private_dir(parent).await?;
    let temporary = PathBuf::from(format!("{}.{}.tmp", path.display(), Uuid::new_v4()));
    let bytes = serde_json::to_vec(value)?;
    let written = write_private_file(&temporary, &bytes).await;
    let renamed = match written {
        Ok(()) => tokio::fs::rename(&temporary, path).await.map_err(Error::from),
        Err(error) => Err(error),
    };
    if renamed.is_err() {
        // Best effort: never leave a stray temp file behind.
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    renamed
}

async fn write_private_file(path: &Path, bytes: &[u8]) -> Res<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(bytes).await?;
    // Tokio can defer the last write error. Surface it before syncing and renaming the file.
    file.flush().await?;
    file.sync_all().await?;
    Ok(())
}

async fn create_private_dir(path: &Path) -> Res<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || create_private_dir_now(&path))
        .await
        .map_err(|error| Error::new(error.to_string()))?
        .map_err(Error::from)
}

/// Create `path` and its parents with mode 0700, blocking.
pub(crate) fn create_private_dir_now(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}
