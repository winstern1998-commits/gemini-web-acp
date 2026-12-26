use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Cross-process exclusive OS kernel file lock (`LockFileEx` on Windows / `flock` on Unix)
/// backed by `std::fs::File::try_lock()`.
///
/// Crash-safe by design: the OS kernel automatically releases the lock if the holding process
/// exits or crashes, and the lock file is never unlinked (eliminating TOCTOU unlink races).
#[derive(Debug)]
pub struct FileLock {
    _file: File,
    path: PathBuf,
}

impl FileLock {
    pub fn acquire(path: impl Into<PathBuf>, timeout: Duration) -> Result<Self, String> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed to create lock directory '{}': {}",
                    parent.display(),
                    e
                )
            })?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .map_err(|e| format!("Failed to open lock file '{}': {}", path.display(), e))?;

        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file, path }),
                Err(TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "Timed out after {:?} waiting for OS lock '{}'",
                            timeout,
                            path.display()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(TryLockError::Error(e)) => {
                    return Err(format!(
                        "Failed to acquire OS lock '{}': {}",
                        path.display(),
                        e
                    ));
                }
            }
        }
    }

    pub fn try_acquire(path: impl Into<PathBuf>) -> Result<Option<Self>, String> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed to create lock directory '{}': {}",
                    parent.display(),
                    e
                )
            })?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)
            .map_err(|e| format!("Failed to open lock file '{}': {}", path.display(), e))?;

        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file, path })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(format!(
                "Failed to acquire OS lock '{}': {}",
                path.display(),
                e
            )),
        }
    }

    /// Non-blocking probe reporting whether an OS lock is currently held on `path`.
    /// Never creates the lock file if it does not already exist.
    pub fn is_locked(path: &Path) -> bool {
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(f) => f,
            Err(_) => return false,
        };
        match file.try_lock() {
            Ok(()) => false,
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(_)) => false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Atomically replace `dst` with `tmp` using `std::fs::rename` (backed by `MoveFileExW`
/// with `MOVEFILE_REPLACE_EXISTING` on Windows). Never deletes `dst` before renaming;
/// retries briefly on transient Windows `PermissionDenied` sharing violations, and removes
/// `tmp` if all attempts fail so `dst` remains intact.
pub fn atomic_replace_file(tmp: &Path, dst: &Path) -> Result<(), String> {
    let mut last_err = None;
    for attempt in 0..10u32 {
        match fs::rename(tmp, dst) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::PermissionDenied && attempt < 9 => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(20 * u64::from(attempt + 1)));
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    let _ = fs::remove_file(tmp);
    Err(format!(
        "Failed to atomically replace '{}' with '{}': {}",
        dst.display(),
        tmp.display(),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}
