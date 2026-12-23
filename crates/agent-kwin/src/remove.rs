//! Removal of the temporary trees of a session, which applications wrote to.
//!
//! An application can mount something in its home, and the mount can outlive it. Deleting
//! through a mount would destroy files that are not the session's, so nothing here crosses one.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use rustix::fs::{
    AtFlags, CWD, Dir, Mode, OFlags, ResolveFlags, chmod, fchmod, fstat, openat, openat2, unlinkat,
};
use rustix::io::Errno;

use crate::process::os_error;
use crate::pyfmt::repr_str;

pub(crate) const MOUNTINFO: &str = "/proc/self/mountinfo";

/// The first entry that kept a tree from being removed; `XDEV` means that it is a mount point.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Obstacle {
    path: PathBuf,
    error: Errno,
}

impl Obstacle {
    fn new(path: &Path, error: &io::Error) -> Self {
        Self { path: path.to_owned(), error: Errno::from_io_error(error).unwrap_or(Errno::IO) }
    }

    /// What the user has to know about `tree`, which this obstacle left behind.
    pub(crate) fn warning(&self, tree: &Path) -> String {
        let tree = tree.display();
        if self.error == Errno::XDEV {
            let mount = repr_str(&self.path.to_string_lossy());
            return format!(
                "Cannot remove {tree}: {mount} is a mount point, and deleting through it would \
                 delete the mounted files. Unmount it, then delete {tree}."
            );
        }
        let why = os_error(&self.error.into(), &self.path);
        format!("Cannot remove all of {tree}: {why}. Delete what is left by hand.")
    }
}

/// Remove a directory tree, file or symlink; one that is already gone counts as removed.
///
/// A tree with a mount at or below its root is left alone. Otherwise as much as possible goes.
pub(crate) fn remove_tree(path: &Path) -> Result<(), Obstacle> {
    remove_unless_mounted(path, Path::new(MOUNTINFO))
}

fn remove_unless_mounted(path: &Path, mountinfo: &Path) -> Result<(), Obstacle> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(Obstacle { path: path.to_owned(), error: Errno::INVAL });
    };
    // The mount table has resolved paths. The last component is not resolved: a symlink there
    // is itself what goes.
    let parent = match fs::canonicalize(parent) {
        Ok(parent) => parent,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Obstacle::new(parent, &error)),
    };
    let target = parent.join(name);
    // Before anything touches the target, which hangs if it is the mount of a dead server.
    let mounts = fs::read(mountinfo).map_err(|error| Obstacle::new(mountinfo, &error))?;
    if let Some(mount) = mount_within(&mounts, &target) {
        return Err(Obstacle { path: mount, error: Errno::XDEV });
    }
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let handle = openat(CWD, &parent, flags, Mode::empty())
        .map_err(|error| Obstacle { path: parent.clone(), error })?;
    let name = CString::new(name.as_bytes()).expect("a path that was opened has no NUL");
    remove_beneath(handle.as_fd(), &parent, &name)
}

/// The first mount point at or below `target` in a `/proc/<pid>/mountinfo`.
///
/// The device numbers would not do: a bind mount can have the device of what it covers.
fn mount_within(mountinfo: &[u8], target: &Path) -> Option<PathBuf> {
    mountinfo
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.split(|byte| *byte == b' ').nth(4))
        .map(unescape)
        .find(|mount| mount.starts_with(target))
}

/// Undo the kernel's `\ooo` escapes for blanks and backslashes.
pub(crate) fn unescape(field: &[u8]) -> PathBuf {
    let mut bytes = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&first, tail)) = rest.split_first() {
        if let (b'\\', [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', after @ ..]) =
            (first, tail)
        {
            bytes.push((a - b'0') << 6 | (b - b'0') << 3 | (c - b'0'));
            rest = after;
        } else {
            bytes.push(first);
            rest = tail;
        }
    }
    OsString::from_vec(bytes).into()
}

/// A directory that is being emptied.
struct Level {
    name: CString,
    dir: Dir,
}

impl Level {
    fn fd(&self) -> BorrowedFd<'_> {
        self.dir.fd().expect("a Dir always has a descriptor")
    }
}

/// Where a removal is: the open directories from the root of the tree down.
///
/// Every step is relative to an open directory, so a path component that is swapped meanwhile
/// leads nowhere else. The levels are on the heap: an application decides how deep they go.
struct Removal<'a> {
    parent: BorrowedFd<'a>,
    parent_path: &'a Path,
    levels: Vec<Level>,
    obstacle: Option<Obstacle>,
}

/// Remove the entry `name` of the directory `parent`, whose path is only for messages.
fn remove_beneath(parent: BorrowedFd<'_>, parent_path: &Path, name: &CStr) -> Result<(), Obstacle> {
    let mut removal = Removal { parent, parent_path, levels: Vec::new(), obstacle: None };
    removal.remove(name);
    while let Some(level) = removal.levels.last_mut() {
        match level.dir.next() {
            Some(Ok(entry)) => {
                let name = entry.file_name();
                if name != c"." && name != c".." {
                    removal.remove(name);
                }
            }
            Some(Err(error)) => removal.note(c"", error),
            None => {
                let Some(Level { name, dir }) = removal.levels.pop() else { break };
                drop(dir);
                if let Err(error) = unlinkat(removal.current(), &name, AtFlags::REMOVEDIR) {
                    removal.note(&name, error);
                }
            }
        }
    }
    removal.obstacle.map_or(Ok(()), Err)
}

impl Removal<'_> {
    fn current(&self) -> BorrowedFd<'_> {
        self.levels.last().map_or(self.parent, Level::fd)
    }

    /// Remove an entry of the current directory, or enter it if it is a directory.
    fn remove(&mut self, name: &CStr) {
        let Err(refused) = unlinkat(self.current(), name, AtFlags::empty()) else { return };
        // Not only on ISDIR: without write permission here that says no more than ACCESS, and
        // the contents of a directory can still go.
        match open_dir(self.current(), name).and_then(Dir::new) {
            Ok(dir) => self.levels.push(Level { name: name.to_owned(), dir }),
            Err(Errno::NOTDIR | Errno::LOOP) => self.note(name, refused),
            // An empty directory of another user can go although it cannot be opened.
            Err(error) if error == Errno::XDEV || self.remove_empty(name).is_err() => {
                self.note(name, error);
            }
            Err(_) => {}
        }
    }

    fn remove_empty(&self, name: &CStr) -> Result<(), Errno> {
        unlinkat(self.current(), name, AtFlags::REMOVEDIR)
    }

    /// Remember the first failure: the later ones are mostly parents that are not empty for it.
    fn note(&mut self, name: &CStr, error: Errno) {
        // Somebody else removed it.
        if error == Errno::NOENT || self.obstacle.is_some() {
            return;
        }
        let names = self.levels.iter().map(|level| level.name.as_c_str()).chain([name]);
        let mut path = self.parent_path.to_owned();
        path.extend(
            names.filter(|name| !name.is_empty()).map(|name| OsStr::from_bytes(name.to_bytes())),
        );
        self.obstacle = Some(Obstacle { path, error });
    }
}

/// Open a directory for emptying it. Neither follows a symlink nor enters a mount, not even one
/// that came after the look at the mount table: that fails with `XDEV`.
fn open_dir(parent: BorrowedFd<'_>, name: &CStr) -> Result<OwnedFd, Errno> {
    let open = |flags| {
        openat2(
            parent,
            name,
            flags | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS,
        )
    };
    let dir = match open(OFlags::RDONLY) {
        Err(Errno::ACCESS) => {
            // Only a path descriptor opens an unreadable directory, and fchmod refuses those.
            let handle = open(OFlags::PATH)?;
            chmod(format!("/proc/self/fd/{}", handle.as_raw_fd()), Mode::RWXU)?;
            open(OFlags::RDONLY)?
        }
        opened => opened?,
    };
    // Deleting entries takes write and search permission as well.
    if !Mode::from_raw_mode(fstat(&dir)?.st_mode).contains(Mode::RWXU) {
        // Not ours to change if it fails; then the entries tell why they stay.
        let _ = fchmod(&dir, Mode::RWXU);
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        path.metadata().unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn locked_directories_go_and_outward_links_keep_their_target() {
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("file"), "keep").unwrap();
        set_mode(&outside, 0o555);
        let tree = root.path().join("tree");
        for (dir, locked) in [("a/b", 0o555), ("c/d", 0), ("e/f", 0o444), ("g", 0o300)] {
            let dir = tree.join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("file"), "x").unwrap();
            symlink(&outside, dir.join("link")).unwrap();
            set_mode(&dir, locked);
        }
        set_mode(&tree.join("c"), 0);
        set_mode(&tree, 0o500);

        assert_eq!(remove_tree(&tree), Ok(()));

        assert!(!tree.exists());
        // A root that is a symlink, a file or nothing at all.
        symlink(&outside, &tree).unwrap();
        assert_eq!(remove_tree(&tree), Ok(()));
        assert!(tree.symlink_metadata().is_err());
        fs::write(&tree, "x").unwrap();
        assert_eq!(remove_tree(&tree), Ok(()));
        assert_eq!(remove_tree(&tree), Ok(()));
        assert_eq!(remove_tree(&tree.join("no/such")), Ok(()));
        assert_eq!(fs::read_to_string(outside.join("file")).unwrap(), "keep");
        assert_eq!(mode(&outside), 0o555);
        set_mode(&outside, 0o700);
    }

    #[test]
    fn a_tree_with_a_mount_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().canonicalize().unwrap();
        let tree = root.path().join("tree");
        fs::create_dir_all(tree.join("a mount")).unwrap();
        fs::write(tree.join("a mount/file"), "keep").unwrap();
        // The table names the resolved path, whatever path the removal is given.
        let alias = root.path().join("alias");
        symlink(&real, &alias).unwrap();
        let mountinfo = root.path().join("mountinfo");
        let refused = |mount: &str| {
            let escaped = real.join(mount).display().to_string().replace(' ', r"\040");
            let table = format!(
                "28 1 0:25 / / rw,relatime shared:1 - ext4 /dev/root rw\n\
                 99 28 0:25 /home/me {escaped} rw,relatime - ext4 /dev/root rw\n"
            );
            fs::write(&mountinfo, table).unwrap();
            remove_unless_mounted(&alias.join("tree"), &mountinfo)
        };

        for mount in ["tree", "tree/a mount"] {
            let obstacle = refused(mount).unwrap_err();
            assert_eq!(obstacle, Obstacle { path: real.join(mount), error: Errno::XDEV });
            assert!(obstacle.warning(&tree).contains("Unmount it"));
            assert!(tree.join("a mount/file").exists(), "{mount}");
        }
        // Without the table nothing is known about mounts.
        let missing = remove_unless_mounted(&tree, &root.path().join("missing"));
        assert_eq!(missing.unwrap_err().error, Errno::NOENT);
        assert!(tree.join("a mount/file").exists());
        // A neighbour with the same prefix is no reason to refuse.
        assert_eq!(refused("tree-2"), Ok(()));
        assert!(!tree.exists());
    }

    #[test]
    fn mount_points_are_unescaped() {
        let cases: [(&[u8], &[u8]); 5] = [
            (br"/a\040b\011c\012d\134e", b"/a b\tc\nd\\e"),
            (br"/a\134040", br"/a\040"),
            (br"/a\04", br"/a\04"),
            (br"/a\999", br"/a\999"),
            (b"/\xff", b"/\xff"),
        ];
        for (field, expected) in cases {
            assert_eq!(unescape(field).as_os_str().as_bytes(), expected);
        }
    }

    /// The defence against a mount that the table did not show yet.
    #[test]
    fn the_traversal_does_not_enter_a_mount() {
        let root = openat(CWD, "/", OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).unwrap();
        assert_eq!(open_dir(root.as_fd(), c"proc").unwrap_err(), Errno::XDEV);
    }

    #[test]
    fn a_root_that_cannot_go_is_emptied_and_named() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().canonicalize().unwrap().join("parent");
        let tree = parent.join("tree");
        fs::create_dir_all(tree.join("a/b")).unwrap();
        fs::write(tree.join("a/b/file"), "x").unwrap();
        // The parent is not part of the tree, so its mode is not changed, and the root stays.
        set_mode(&parent, 0o555);

        let result = remove_tree(&tree);

        assert_eq!(mode(&parent), 0o555);
        set_mode(&parent, 0o700);
        if rustix::process::geteuid().is_root() {
            return;
        }
        let obstacle = result.unwrap_err();
        assert_eq!(obstacle, Obstacle { path: tree.clone(), error: Errno::ACCESS });
        assert_eq!(fs::read_dir(&tree).unwrap().count(), 0);
        let name = tree.display();
        assert_eq!(
            obstacle.warning(&tree),
            format!(
                "Cannot remove all of {name}: [Errno 13] Permission denied: '{name}'. \
                 Delete what is left by hand."
            )
        );
    }
}
