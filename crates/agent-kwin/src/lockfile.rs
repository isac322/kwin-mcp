//! Locks between processes: `flock` on a file in the runtime directory.
//!
//! The kernel releases a lock when its process dies. The last holder unlinks the file while it
//! still has the lock alone, so a lock counts only if the path still names the locked file.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;

/// Time between two attempts to get a lock.
pub const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// A lock that one holder has alone. Dropping it removes the file.
#[derive(Debug)]
pub struct ExclusiveLock {
    file: File,
    path: PathBuf,
}

impl ExclusiveLock {
    /// One attempt; `None` while someone else has the lock.
    pub fn try_new(path: PathBuf) -> io::Result<Option<Self>> {
        let file = try_lock(&path, FlockOperation::NonBlockingLockExclusive)?;
        Ok(file.map(|file| Self { file, path }))
    }

    /// Whether any holder since the file was created called [`SharedLock::mark`].
    pub fn is_marked(&self) -> bool {
        self.file.metadata().is_ok_and(|file| file.len() > 0)
    }
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// A lock that several holders share. The file stays when it is dropped; to leave, call
/// [`Self::into_exclusive`].
#[derive(Debug)]
pub struct SharedLock {
    file: File,
    path: PathBuf,
}

impl SharedLock {
    /// One attempt; `None` while someone has the lock alone.
    pub fn try_new(path: PathBuf) -> io::Result<Option<Self>> {
        let file = try_lock(&path, FlockOperation::NonBlockingLockShared)?;
        Ok(file.map(|file| Self { file, path }))
    }

    /// Leave a mark for the last holder.
    pub fn mark(&self) -> io::Result<()> {
        (&self.file).write_all(b"1")
    }

    /// Leave; the last holder gets the lock alone. Of several that leave at once, one is the last:
    /// the kernel drops the shared lock first, even if the attempt then fails.
    pub fn into_exclusive(self) -> Option<ExclusiveLock> {
        flock(&self.file, FlockOperation::NonBlockingLockExclusive).ok()?;
        Some(ExclusiveLock { file: self.file, path: self.path })
    }
}

fn try_lock(path: &Path, operation: FlockOperation) -> io::Result<Option<File>> {
    loop {
        // The standard library adds O_CLOEXEC.
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        match flock(&file, operation) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let locked = file.metadata()?;
        match fs::symlink_metadata(path) {
            Ok(named) if (named.dev(), named.ino()) == (locked.dev(), locked.ino()) => {
                return Ok(Some(file));
            }
            // The last holder removed the file between the open and the lock.
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::thread;

    use super::*;

    fn exclusive(path: &Path) -> Option<ExclusiveLock> {
        ExclusiveLock::try_new(path.to_owned()).unwrap()
    }

    fn shared(path: &Path) -> Option<SharedLock> {
        SharedLock::try_new(path.to_owned()).unwrap()
    }

    #[test]
    fn an_exclusive_lock_excludes_until_it_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let held = exclusive(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(exclusive(&path).is_none());
        assert!(shared(&path).is_none());

        drop(held);

        assert!(!path.exists());
        assert!(exclusive(&path).is_some());
    }

    #[test]
    fn only_the_last_of_the_sharing_holders_gets_the_lock_and_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let (first, second) = (shared(&path).unwrap(), shared(&path).unwrap());
        assert!(exclusive(&path).is_none());
        first.mark().unwrap();

        assert!(first.into_exclusive().is_none());
        assert!(path.exists());
        let last = second.into_exclusive().unwrap();
        assert!(last.is_marked());
        assert!(shared(&path).is_none());
        drop(last);

        assert!(!path.exists());
        assert!(!shared(&path).unwrap().into_exclusive().unwrap().is_marked());
    }

    /// As after SIGKILL: the kernel closes the file, and nothing else happens.
    #[test]
    fn a_holder_that_dies_leaves_its_mark_to_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let (killed, other) = (shared(&path).unwrap(), shared(&path).unwrap());
        killed.mark().unwrap();
        drop(killed);
        assert!(other.into_exclusive().unwrap().is_marked());
    }

    /// Every release removes the file while the other threads open and lock it.
    #[test]
    fn a_file_removed_by_its_last_holder_never_locks_two() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        // The number of sharing holders, or -1 for one that has the lock alone.
        let holders = AtomicI32::new(0);
        thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    for _ in 0..2000 {
                        if let Some(lock) = exclusive(&path) {
                            assert_eq!(holders.swap(-1, Ordering::SeqCst), 0);
                            holders.store(0, Ordering::SeqCst);
                            drop(lock);
                        }
                    }
                });
                scope.spawn(|| {
                    for _ in 0..2000 {
                        if let Some(lock) = shared(&path) {
                            assert!(holders.fetch_add(1, Ordering::SeqCst) >= 0);
                            holders.fetch_sub(1, Ordering::SeqCst);
                            drop(lock.into_exclusive());
                        }
                    }
                });
            }
        });
        // Whoever left last removed it.
        assert!(!path.exists());
    }

    #[test]
    fn a_symlink_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (path, target) = (dir.path().join("lock"), dir.path().join("target"));
        symlink(&target, &path).unwrap();
        assert!(ExclusiveLock::try_new(path).is_err());
        assert!(!target.exists());
    }
}
