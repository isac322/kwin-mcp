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
use std::vec;

use rustix::fs::{
    AtFlags, CWD, Dir, DirEntry, Mode, OFlags, ResolveFlags, StatxFlags, chmod, fchmod, fstat,
    openat, openat2, statx, unlinkat,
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

/// How many of the deepest directories a removal keeps open.
const OPEN_LEVELS: usize = 32;

/// A directory that is being emptied.
struct Level {
    name: CString,
    /// `None` while the directory is set aside; the deepest level is always open.
    dir: Option<Dir>,
    /// Which directory it is and what was left to read when it was first set aside.
    rest: Option<(Identity, vec::IntoIter<Result<DirEntry, Errno>>)>,
}

impl Level {
    fn fd(&self) -> BorrowedFd<'_> {
        let dir = self.dir.as_ref().expect("the deepest level is open");
        dir.fd().expect("a Dir always has a descriptor")
    }

    fn next(&mut self) -> Option<Result<DirEntry, Errno>> {
        match &mut self.rest {
            Some((_, entries)) => entries.next(),
            None => self.dir.as_mut()?.next(),
        }
    }

    /// Close the directory until the removal is back from the levels below it.
    fn set_aside(&mut self) {
        if self.rest.is_none() {
            // A directory that could not be recognized later stays open.
            let Ok(identity) = Identity::of(self.fd()) else { return };
            let Some(dir) = &mut self.dir else { return };
            self.rest = Some((identity, dir.collect::<Vec<_>>().into_iter()));
        }
        self.dir = None;
    }

    /// Open the directory again if it was set aside, as the parent of `child`.
    ///
    /// Another process may have moved `child`, and its parent is then a directory outside the
    /// tree. So nothing is changed before the parent proves to be the one that was set aside.
    fn resume(&mut self, child: BorrowedFd<'_>) -> Result<(), Errno> {
        let (None, Some((identity, _))) = (&self.dir, &self.rest) else { return Ok(()) };
        let parent = open_unchanged(child, c"..", OFlags::RDONLY)?;
        if Identity::of(parent.as_fd())? != *identity {
            return Err(Errno::STALE);
        }
        self.dir = Some(Dir::new(parent)?);
        Ok(())
    }
}

/// What tells a directory from every other one. The time of its creation is part of it because a
/// filesystem may give the inode number of a deleted directory to a new one.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    device: (u32, u32),
    inode: u64,
    created: (i64, u32),
}

impl Identity {
    fn of(dir: BorrowedFd<'_>) -> Result<Self, Errno> {
        let fields = StatxFlags::INO | StatxFlags::BTIME;
        let stat = statx(dir, c"", AtFlags::EMPTY_PATH, fields)?;
        if !StatxFlags::from_bits_retain(stat.stx_mask).contains(fields) {
            return Err(Errno::OPNOTSUPP);
        }
        Ok(Self {
            device: (stat.stx_dev_major, stat.stx_dev_minor),
            inode: stat.stx_ino,
            created: (stat.stx_btime.tv_sec, stat.stx_btime.tv_nsec),
        })
    }
}

/// Where a removal is: the directories from the root of the tree down.
///
/// Every step is relative to an open directory, so a path component that is swapped meanwhile
/// leads nowhere else. The levels are on the heap and only the deepest [`OPEN_LEVELS`] are open:
/// an application decides how deep they go.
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
        match level.next() {
            Some(Ok(entry)) => {
                let name = entry.file_name();
                if name != c"." && name != c".." {
                    removal.remove(name);
                }
            }
            Some(Err(error)) => removal.note(c"", error),
            None => {
                let Some(level) = removal.levels.pop() else { break };
                if let Some(parent) = removal.levels.last_mut()
                    && let Err(error) = parent.resume(level.fd())
                {
                    // Not NOENT, which would pass for a directory that is already gone.
                    let error = if error == Errno::NOENT { Errno::STALE } else { error };
                    removal.note(c"", error);
                    break;
                }
                let Level { name, dir, .. } = level;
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
            Ok(dir) => {
                self.levels.push(Level { name: name.to_owned(), dir: Some(dir), rest: None });
                if let Some(index) = self.levels.len().checked_sub(OPEN_LEVELS + 1) {
                    self.levels[index].set_aside();
                }
            }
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
    let open = |flags| open_unchanged(parent, name, flags);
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

/// Like [`open_dir`], but leave the mode of the directory alone.
fn open_unchanged(dir: BorrowedFd<'_>, name: &CStr, flags: OFlags) -> Result<OwnedFd, Errno> {
    openat2(
        dir,
        name,
        flags | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS,
    )
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    use rustix::fs::{mkdirat, symlinkat};
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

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

    /// Runs again in a process of its own, because the limit is one of the whole process.
    #[test]
    fn a_tree_deeper_than_the_descriptor_limit_goes() {
        const TREE: &str = "AGENT_KWIN_TEST_DEEP_TREE";
        if let Some(tree) = std::env::var_os(TREE) {
            assert_eq!(remove_tree(Path::new(&tree)), Ok(()));
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("file"), "keep").unwrap();
        let tree = root.path().join("tree");
        fs::create_dir(&tree).unwrap();
        let mut dir = openat(CWD, &tree, OFlags::RDONLY, Mode::empty()).unwrap();
        for level in 0..3000 {
            // What comes before and after the way down in the order of the directory.
            for name in [c"a", c"y"] {
                symlinkat(&outside, &dir, name).unwrap();
            }
            for name in [c"b", c"x"] {
                mkdirat(&dir, name, Mode::RWXU).unwrap();
            }
            let below = openat(&dir, c"x", OFlags::RDONLY, Mode::empty()).unwrap();
            if level % 7 == 0 {
                fchmod(&dir, Mode::empty()).unwrap();
            }
            dir = below;
        }
        drop(dir);

        let mut again = Command::new(std::env::current_exe().unwrap());
        again.args(["--exact", "remove::tests::a_tree_deeper_than_the_descriptor_limit_goes"]);
        again.env(TREE, &tree);
        let limit = Rlimit { current: Some(64), ..getrlimit(Resource::Nofile) };
        // SAFETY: setrlimit is async-signal-safe.
        unsafe { again.pre_exec(move || Ok(setrlimit(Resource::Nofile, limit)?)) };
        let output = again.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
        assert!(!tree.exists());
        assert_eq!(fs::read_to_string(outside.join("file")).unwrap(), "keep");
    }

    #[test]
    fn a_directory_set_aside_is_resumed_only_as_itself() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        fs::create_dir_all(path.join("tree/child")).unwrap();
        fs::write(path.join("tree/file"), "x").unwrap();
        fs::create_dir(path.join("outside")).unwrap();
        let handle = openat(CWD, path, OFlags::PATH, Mode::empty()).unwrap();
        let dir = Dir::new(open_dir(handle.as_fd(), c"tree").unwrap()).unwrap();
        let child = open_dir(dir.fd().unwrap(), c"child").unwrap();
        let mut level = Level { name: c"tree".to_owned(), dir: Some(dir), rest: None };

        level.set_aside();
        assert!(level.dir.is_none());
        assert_eq!(level.resume(child.as_fd()), Ok(()));
        let mut names = Vec::new();
        while let Some(entry) = level.next() {
            names.push(entry.unwrap().file_name().to_owned());
        }
        names.sort();
        assert_eq!(names, [c".", c"..", c"child", c"file"].map(CStr::to_owned));

        level.set_aside();
        fs::rename(path.join("tree/child"), path.join("outside/child")).unwrap();
        set_mode(&path.join("outside"), 0o555);
        assert_eq!(level.resume(child.as_fd()), Err(Errno::STALE));
        assert!(level.dir.is_none());
        assert_eq!(mode(&path.join("outside")), 0o555);
        set_mode(&path.join("outside"), 0o700);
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
