//! The FUSE mounts that a session's own services leave in their runtime directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::process::close_descriptors;
use crate::remove::{MOUNTINFO, unescape};

/// Name and filesystem type of each mount: xdg-document-portal's and gvfsd-fuse's.
const SERVICE_MOUNTS: [(&str, &[u8]); 2] = [("doc", b"fuse.portal"), ("gvfs", b"fuse.gvfsd-fuse")];
const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(5);

/// Unmount what the session's document portal and gvfs mounted in `dir`.
///
/// They do it themselves unless they were killed. A mount that stays would lead the removal of
/// `dir` into the user's documents or a remote share. Anything else mounted there is not ours.
pub fn unmount_services(dir: &Path) {
    // The mount table has resolved paths. `dir` itself is not resolved: if it was replaced by a
    // symlink, the mounts it leads to are the host's.
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else { return };
    let (Ok(parent), Ok(table)) = (parent.canonicalize(), fs::read(MOUNTINFO)) else {
        return;
    };
    for mount in service_mounts(&table, &parent.join(name)) {
        // Lazily, because an app that outlived the session may still use it.
        let child = close_descriptors(&mut Command::new("fusermount3"))
            .args(["-u", "-z", "--"])
            .arg(&mount)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                eprintln!("agent-kwin: cannot unmount {}: {error}", mount.display());
                continue;
            }
        };
        let deadline = Instant::now() + UNMOUNT_TIMEOUT;
        while matches!(child.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn service_mounts(table: &[u8], dir: &Path) -> Vec<PathBuf> {
    let mounts = table.split(|byte| *byte == b'\n').filter_map(|line| {
        // "ID PARENT DEV ROOT MOUNT_POINT OPTIONS [TAG...] - TYPE SOURCE OPTIONS"
        let mut fields = line.split(|byte| *byte == b' ');
        let point = unescape(fields.nth(4)?);
        let kind = fields.skip_while(|field| *field != b"-").nth(1)?;
        let ours = SERVICE_MOUNTS.iter().any(|(name, of)| *of == kind && point == dir.join(name));
        ours.then_some(point)
    });
    mounts.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_mounts_of_the_sessions_services_are_ours() {
        let table = b"\
1 2 0:1 / /run/a\\040b.run/doc rw shared:1 - fuse.portal portal rw
2 2 0:2 / /run/a\\040b.run/gvfs rw - fuse.gvfsd-fuse gvfsd-fuse rw
3 2 0:3 / /run/doc rw - fuse.portal portal rw
4 2 0:4 / /run/a\\040b.run/gvfs rw - fuse.sshfs host: rw
5 2 0:5 / /run/a\\040b.run/doc/by-app rw - fuse.portal portal rw
6 2 0:6 / /run/a\\040b.run/share rw - fuse.portal portal rw
";
        let found = service_mounts(table, Path::new("/run/a b.run"));
        assert_eq!(found, [Path::new("/run/a b.run/doc"), Path::new("/run/a b.run/gvfs")]);
    }
}
