//! The process groups, temp paths and accessibility switches this process owns.
//!
//! The exit path cannot always run `session_stop`: the engine thread may be busy with a long
//! tool. Another thread then calls [`Registry::close`] and [`Registry::terminate_all`], so
//! everything a session creates is recorded here the moment it exists. The KWin of a live
//! session and any pre-existing process are never recorded, so they are never signalled.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{CString, OsStr, OsString, c_char};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf, absolute};
use std::process::{ChildStdout, Command};
use std::ptr;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, WaitOptions, kill_process_group, setsid,
    test_kill_process_group, waitid, waitpid,
};

use crate::error::{Error, Result};
use crate::mounts::unmount_services;
use crate::pyfmt::{repr_list, repr_str};
use crate::remove::remove_tree;
use crate::session::AccessibilityClaim;
use crate::supervisor::SERVICE_DIR_PREFIX;

/// Time between SIGTERM and SIGKILL for launched apps, shared across all of them.
pub const TERM_GRACE: Duration = Duration::from_secs(3);
/// Time to wait for a group to disappear after SIGKILL.
pub const KILL_GRACE: Duration = Duration::from_secs(2);

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const REMOVE_ATTEMPTS: u32 = 3;
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(300);

static REGISTRY: LazyLock<Arc<Registry>> = LazyLock::new(|| Arc::new(Registry::new()));

/// The registry of this process.
pub fn registry() -> &'static Arc<Registry> {
    &REGISTRY
}

/// The path of the file this process runs. It stays valid when an upgrade replaces or removes that
/// file, and always is this version.
const OWN_PROGRAM: &str = "/proc/self/exe";

/// This program with a hidden subcommand of its own.
pub fn own_command(subcommand: &str) -> Command {
    let mut command = Command::new(OWN_PROGRAM);
    command.arg0(env!("CARGO_PKG_NAME")).arg(subcommand);
    command
}

/// Give `command` its standard streams and no other descriptor that whoever started this process
/// left open: a child that outlives us would hold on to it.
pub fn close_descriptors(command: &mut Command) -> &mut Command {
    let close = || {
        // Closed by the exec and not at once, because a failing exec is reported through one.
        let flags = libc::CLOSE_RANGE_CLOEXEC;
        // SAFETY: the system call takes no pointers.
        match unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, flags) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    };
    // SAFETY: a plain system call is async-signal-safe, and it changes only the child's table.
    unsafe { command.pre_exec(close) }
}

/// Refuse a sleep that would never end, at the limit of Python's `time.sleep` and with its words.
pub fn check_sleep(duration: Duration) -> Result<()> {
    if i64::try_from(duration.as_nanos()).is_err() {
        return Err(Error::invalid("timestamp out of range for platform time_t"));
    }
    Ok(())
}

/// The directory for temporary files: the first one in which a file can be written, in the order
/// of Python's `tempfile.gettempdir()`. The choice stands for the life of this process.
pub fn temp_dir() -> Result<&'static Path> {
    static CHOSEN: OnceLock<PathBuf> = OnceLock::new();
    if let Some(chosen) = CHOSEN.get() {
        return Ok(chosen);
    }
    let found = usable_temp_dir()?;
    Ok(CHOSEN.get_or_init(|| found))
}

/// Like [`temp_dir`], but chosen anew, for files that need not be with the others: the directory
/// of this process may have become full.
pub fn usable_temp_dir() -> Result<PathBuf> {
    first_usable(temp_dir_candidates(|name| env::var_os(name)))
}

fn temp_dir_candidates(variable: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let configured = ["TMPDIR", "TEMP", "TMP"].into_iter().filter_map(variable);
    let fixed = ["/tmp", "/var/tmp", "/usr/tmp", "."].map(OsString::from);
    configured
        .filter(|value| !value.is_empty())
        .chain(fixed)
        // Fails for a relative path below a working directory that is gone.
        .filter_map(|directory| absolute(directory).ok())
        .collect()
}

fn first_usable(candidates: Vec<PathBuf>) -> Result<PathBuf> {
    let is_usable = |directory: &PathBuf| {
        tempfile::NamedTempFile::new_in(directory)
            .and_then(|mut file| file.write_all(b"blat"))
            .is_ok()
    };
    match candidates.iter().position(is_usable) {
        Some(index) => Ok(candidates.into_iter().nth(index).expect("the index is in range")),
        None => Err(Error::Runtime(format!(
            "No usable temporary directory found in {}",
            repr_list(
                &candidates.iter().map(|path| path.display().to_string()).collect::<Vec<_>>()
            )
        ))),
    }
}

/// A spawned process that leads its own session and process group.
#[derive(Debug)]
pub struct Child {
    pid: Pid,
    pub stdout: Option<ChildStdout>,
    /// Set once the leader is reaped.
    exit_code: Option<i32>,
}

impl Child {
    pub fn pid(&self) -> i64 {
        i64::from(self.pid.as_raw_pid())
    }
}

/// A program to execute the way Python's `subprocess` does. [`Command`] uses `execvp`, which gives
/// a file that the kernel does not recognize, such as a script without `#!`, to `/bin/sh`.
pub struct Exec {
    /// Where the program may be, in the order to try.
    paths: Vec<CString>,
    argv: CStringArray,
    envp: CStringArray,
}

impl Exec {
    /// `program` without a slash is searched in the `PATH` of `vars`.
    pub fn new(
        program: &str,
        argv: &[String],
        vars: &BTreeMap<OsString, OsString>,
    ) -> io::Result<Self> {
        let paths = if program.contains('/') {
            vec![CString::new(program)?]
        } else {
            let path =
                vars.get(OsStr::new("PATH")).map_or(OsStr::new("/bin:/usr/bin"), |path| path);
            env::split_paths(path)
                .map(|dir| CString::new(dir.join(program).into_os_string().into_vec()))
                .collect::<Result<_, _>>()?
        };
        let argv = argv.iter().map(|arg| CString::new(arg.as_str()));
        let envp = vars
            .iter()
            .map(|(name, value)| CString::new([name.as_bytes(), b"=", value.as_bytes()].concat()));
        Ok(Self {
            paths,
            argv: CStringArray::new(argv.collect::<Result<_, _>>()?),
            envp: CStringArray::new(envp.collect::<Result<_, _>>()?),
        })
    }

    /// Replace this process. Returns only on failure, with the first error that says more than
    /// that there is no such file. Async-signal-safe.
    fn run(&self) -> io::Error {
        let mut error = io::Error::from_raw_os_error(libc::ENOENT);
        for path in &self.paths {
            // SAFETY: the path is a C string, and both arrays are null-terminated.
            unsafe { libc::execve(path.as_ptr(), self.argv.as_ptr(), self.envp.as_ptr()) };
            if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
                error = io::Error::last_os_error();
            }
        }
        error
    }
}

/// A null-terminated array of C strings.
struct CStringArray {
    pointers: Vec<*const c_char>,
    _strings: Vec<CString>,
}

// SAFETY: the pointers lead to the strings next to them, which nothing changes.
unsafe impl Send for CStringArray {}
// SAFETY: as above.
unsafe impl Sync for CStringArray {}

impl CStringArray {
    fn new(strings: Vec<CString>) -> Self {
        let pointers = strings.iter().map(|text| text.as_ptr()).chain([ptr::null()]).collect();
        Self { pointers, _strings: strings }
    }

    fn as_ptr(&self) -> *const *const c_char {
        self.pointers.as_ptr()
    }
}

/// Thread-safe record of owned resources.
///
/// A pid is in `leaders` if and only if it is an unreaped child of this process. While it is,
/// the kernel keeps the pid, which is also the group id, reserved, so a signal to the group can
/// never reach an unrelated group that recycled the number. A leader is therefore reaped only
/// once its group has no live member left, and always under the lock.
#[derive(Debug)]
pub struct Registry {
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    closed: bool,
    leaders: Vec<Pid>,
    temp_paths: Vec<PathBuf>,
    /// Of the sessions that need their desktop's accessibility switch on.
    accessibility_claims: Vec<AccessibilityClaim>,
}

impl Registry {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                closed: false,
                leaders: Vec::new(),
                temp_paths: Vec::new(),
                accessibility_claims: Vec::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Accept no spawn, temp path or accessibility claim from here on.
    ///
    /// Each of them holds the lock from start to registration, so this observes them as either
    /// complete or not started.
    pub fn close(&self) {
        self.lock().closed = true;
    }

    /// Spawn `command` in a new session and record it as an owned group leader.
    pub fn spawn(&self, command: &mut Command) -> Result<Child> {
        self.spawn_with(command, None)
    }

    /// Like [`Self::spawn`], but run `exec` with its arguments and environment. `command` gives
    /// the standard streams, and the name of the program for errors.
    pub fn spawn_exec(&self, command: &mut Command, exec: Exec) -> Result<Child> {
        self.spawn_with(command, Some(exec))
    }

    fn spawn_with(&self, command: &mut Command, exec: Option<Exec>) -> Result<Child> {
        // SAFETY: setsid is async-signal-safe and touches no memory shared with the parent.
        unsafe {
            close_descriptors(command).pre_exec(|| {
                setsid()?;
                Ok(())
            });
        }
        // Last, because nothing registered after it runs.
        if let Some(exec) = exec {
            // SAFETY: execve is async-signal-safe, and everything it needs exists already.
            unsafe { command.pre_exec(move || Err(exec.run())) };
        }
        let mut state = self.lock();
        if state.closed {
            return Err(Error::runtime(
                "the process registry is closed; refusing to spawn a new process",
            ));
        }
        let mut child =
            command.spawn().map_err(|error| os_error(&error, Path::new(command.get_program())))?;
        let pid = Pid::from_child(&child);
        state.leaders.push(pid);
        Ok(Child { pid, stdout: child.stdout.take(), exit_code: None })
    }

    /// Record a temp dir (or file) for `terminate_all` to remove.
    ///
    /// After `close()` nothing would remove it any more, so it is removed here and refused.
    pub fn register_temp_dir(&self, path: &Path) -> Result<()> {
        {
            let mut state = self.lock();
            if !state.closed {
                if !state.temp_paths.iter().any(|known| known == path) {
                    state.temp_paths.push(path.to_owned());
                }
                return Ok(());
            }
        }
        // Outside the lock, because the removal sleeps between retries.
        remove_trees(&[path.to_owned()]);
        Err(Error::runtime("the process registry is closed; refusing to register a temp dir"))
    }

    /// Remove temp paths and forget them. One that cannot be removed stays registered, so the
    /// exit path tries again; the result has a warning for each of those.
    pub fn remove_temp_paths(&self, paths: &[PathBuf]) -> Vec<String> {
        let left = remove_trees(paths);
        self.lock()
            .temp_paths
            .retain(|known| !paths.contains(known) || left.iter().any(|(path, _)| path == known));
        left.into_iter().map(|(_, warning)| warning).collect()
    }

    /// Record a claim for [`Self::release_accessibility`].
    pub fn claim_accessibility(&self, claim: AccessibilityClaim) -> Result<()> {
        let mut state = self.lock();
        if state.closed {
            claim.release();
            return Err(Error::runtime(
                "the process registry is closed; refusing to claim accessibility",
            ));
        }
        state.accessibility_claims.push(claim);
        Ok(())
    }

    /// Turn on the accessibility switch of a desktop that [`Self::claim_accessibility`] recorded.
    pub fn switch_accessibility_on(&self, dbus_address: &str) -> Result<()> {
        // The lock is held across the call, so an exit that starts meanwhile waits for it.
        let mut state = self.lock();
        let mut claims = state.accessibility_claims.iter_mut();
        // The exit released it.
        let Some(claim) = claims.find(|claim| claim.dbus_address() == dbus_address) else {
            return Err(Error::runtime(
                "the process registry is closed; refusing to switch accessibility on",
            ));
        };
        claim.switch_on()
    }

    /// Give up the claim on a desktop's accessibility switch, if there is one. The last one turns
    /// the switch back off if a claim turned it on; best-effort, once.
    ///
    /// Must not run on an async runtime's thread, like everything that uses the D-Bus client.
    pub fn release_accessibility(&self, dbus_address: &str) {
        // The lock is held across the call, so an exit that starts meanwhile waits for it.
        let mut state = self.lock();
        let claims = &mut state.accessibility_claims;
        let index = claims.iter().position(|claim| claim.dbus_address() == dbus_address);
        if let Some(index) = index {
            claims.swap_remove(index).release();
        }
    }

    /// The exit code of a leader (negative signal number if killed), or `None` while it runs.
    ///
    /// The leader is reaped only when no live process is left in its group: until then it stays
    /// registered, so its descendants can still be stopped.
    pub fn poll(&self, child: &mut Child) -> Option<i32> {
        if child.exit_code.is_some() {
            return child.exit_code;
        }
        let mut state = self.lock();
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        let code = match waitid(WaitId::Pid(child.pid), options) {
            Ok(Some(status)) => {
                let code = status
                    .exit_status()
                    .or_else(|| status.terminating_signal().map(|signal| -signal))
                    .unwrap_or(0);
                if any_group_alive(&[child.pid]) {
                    return Some(code);
                }
                let _ = waitpid(Some(child.pid), WaitOptions::NOHANG);
                code
            }
            // Reaped behind our back (SIGCHLD ignored by whoever started us): the status is
            // lost and the group is no longer provably ours.
            Err(Errno::CHILD) => 0,
            Ok(None) | Err(_) => return None,
        };
        state.leaders.retain(|leader| *leader != child.pid);
        child.exit_code = Some(code);
        Some(code)
    }

    /// Wait up to `timeout` for a leader to exit.
    pub fn wait(&self, child: &mut Child, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            let code = self.poll(child);
            if code.is_some() || Instant::now() >= deadline {
                return code;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Stop the whole group of every child in one shared escalation, then reap the leaders.
    pub fn terminate(&self, children: &mut [&mut Child], term: Duration, kill: Duration) {
        let pids: Vec<Pid> = children.iter().map(|child| child.pid).collect();
        self.escalate(&pids, term, kill);
        for child in children {
            self.wait(child, KILL_GRACE);
        }
    }

    /// SIGTERM every group, wait once for all of them, SIGKILL the survivors, wait once more.
    fn escalate(&self, leaders: &[Pid], term: Duration, kill: Duration) {
        for (signal, grace) in [(Signal::TERM, term), (Signal::KILL, kill)] {
            let (guard, owned) = self.owned(leaders);
            for pid in owned {
                // The group may be gone already.
                let _ = kill_process_group(pid, signal);
            }
            drop(guard);
            let deadline = Instant::now() + grace;
            loop {
                let owned = self.owned(leaders).1;
                if !any_group_alive(&owned) {
                    return;
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(POLL_INTERVAL);
            }
        }
    }

    /// The still owned ones of `leaders`. The guard keeps them owned: hold it while signalling.
    fn owned(&self, leaders: &[Pid]) -> (MutexGuard<'_, State>, Vec<Pid>) {
        let state = self.lock();
        let owned = leaders.iter().copied().filter(|pid| state.leaders.contains(pid)).collect();
        (state, owned)
    }

    /// Stop every owned group, release accessibility claims and remove temp paths.
    ///
    /// For the exit path, after `close()`. The engine thread may still own the `Child` handles,
    /// so the leaders are left for the exit of this process to reap. Returns a warning for each
    /// temp path that stays.
    pub fn terminate_all(&self) -> Vec<String> {
        let leaders = self.lock().leaders.clone();
        self.escalate(&leaders, TERM_GRACE, KILL_GRACE);
        {
            let mut state = self.lock();
            state.accessibility_claims.drain(..).for_each(AccessibilityClaim::release);
        }
        let paths = self.lock().temp_paths.clone();
        self.remove_temp_paths(&paths)
    }

    #[cfg(test)]
    pub(crate) fn temp_paths(&self) -> Vec<PathBuf> {
        self.lock().temp_paths.clone()
    }
}

/// The text Python's `str(OSError)` gives, e.g. `[Errno 2] No such file or directory: 'foo'`.
pub(crate) fn os_error(error: &io::Error, path: &Path) -> Error {
    let text = error.to_string();
    let path = repr_str(&path.to_string_lossy());
    Error::Runtime(match error.raw_os_error() {
        Some(code) => {
            let reason = text.strip_suffix(&format!(" (os error {code})")).unwrap_or(&text);
            format!("[Errno {code}] {reason}: {path}")
        }
        None => format!("{text}: {path}"),
    })
}

/// Whether any of the process groups has a live member.
///
/// Signal 0 also succeeds for zombies, which persist when orphans are reparented to a PID 1
/// that never reaps (a container entrypoint), so the members are confirmed through /proc.
pub(crate) fn any_group_alive(groups: &[Pid]) -> bool {
    let candidates: Vec<i32> = groups
        .iter()
        .filter(|group| test_kill_process_group(**group).is_ok())
        .map(|group| group.as_raw_pid())
        .collect();
    if candidates.is_empty() {
        return false;
    }
    let Ok(entries) = fs::read_dir("/proc") else {
        // Without procfs zombies cannot be told apart, so assume alive.
        return true;
    };
    entries.flatten().any(|entry| {
        entry.file_name().as_encoded_bytes().iter().all(u8::is_ascii_digit)
            // A process may exit between the listing and the read.
            && fs::read(entry.path().join("stat"))
                .is_ok_and(|stat| is_live_member(&stat, &candidates))
    })
}

/// Whether a `/proc/<pid>/stat` line is of a non-zombie process in one of `groups`.
fn is_live_member(stat: &[u8], groups: &[i32]) -> bool {
    // The command name may hold spaces, parentheses and any bytes; the fields after its last
    // ")" are: state ppid pgrp ...
    let Some(end) = stat.iter().rposition(|byte| *byte == b')') else { return false };
    let Ok(fields) = std::str::from_utf8(&stat[end + 1..]) else { return false };
    let mut fields = fields.split_ascii_whitespace();
    let live = fields.next().is_some_and(|state| !matches!(state, "Z" | "X"));
    live && fields
        .nth(1)
        .and_then(|group| group.parse().ok())
        .is_some_and(|group: i32| groups.contains(&group))
}

/// Remove temp paths, retrying while stragglers finish writing. The retries are shared, so the
/// time does not grow with the number of paths that stay. Returns those, each with a warning.
fn remove_trees(paths: &[PathBuf]) -> Vec<(PathBuf, String)> {
    let remove = |path: &PathBuf| {
        let name = path.file_name().unwrap_or_default().as_encoded_bytes();
        if name.starts_with(SERVICE_DIR_PREFIX.as_bytes()) {
            unmount_services(path);
        }
        remove_tree(path).err().map(|obstacle| (path.clone(), obstacle.warning(path)))
    };
    let mut left: Vec<_> = paths.iter().filter_map(remove).collect();
    for _ in 1..REMOVE_ATTEMPTS {
        if left.is_empty() {
            break;
        }
        thread::sleep(REMOVE_RETRY_DELAY);
        left = left.iter().filter_map(|(path, _)| remove(path)).collect();
    }
    left
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::slice;

    use super::*;

    #[test]
    fn stat_lines_are_parsed_after_the_command_name() {
        let cases: [(&[u8], bool); 6] = [
            (b"12 (sh) S 1 40 40 0", true),
            (b"12 (a) Z 9 (b) S 1 40 40 0", true),
            (b"12 (\xff\xfe) R 1 40 40 0", true),
            (b"12 (sh) Z 1 40 40 0", false),
            (b"12 (sh) S 40 41 40 0", false),
            (b"", false),
        ];
        for (stat, expected) in cases {
            assert_eq!(is_live_member(stat, &[40]), expected, "{}", stat.escape_ascii());
        }
    }

    #[test]
    fn a_closed_registry_refuses_and_leaks_nothing() {
        let registry = Registry::new();
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("late");
        fs::create_dir(&dir).unwrap();
        registry.close();

        assert!(registry.spawn(&mut Command::new("true")).is_err());
        assert!(registry.register_temp_dir(&dir).is_err());
        assert!(!dir.exists());
    }

    #[test]
    fn a_path_that_stays_costs_no_other_and_is_tried_again() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let registry = Registry::new();
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("parent");
        let (stuck, other) = (parent.join("stuck"), root.path().join("other"));
        for dir in [&stuck, &other] {
            fs::create_dir_all(dir).unwrap();
            registry.register_temp_dir(dir).unwrap();
        }
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();

        let warnings = registry.remove_temp_paths(&[stuck.clone(), other.clone()]);

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&*stuck.to_string_lossy()), "{warnings:?}");
        assert!(!other.exists());
        assert_eq!(registry.temp_paths(), slice::from_ref(&stuck));
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        registry.close();
        assert!(registry.terminate_all().is_empty());
        assert!(!stuck.exists());
    }

    #[test]
    fn a_missing_program_reads_like_python() {
        let error = Registry::new().spawn(&mut Command::new("agent-kwin-no-such")).unwrap_err();
        assert_eq!(error.to_string(), "[Errno 2] No such file or directory: 'agent-kwin-no-such'");
    }

    #[test]
    fn temporary_files_go_where_python_puts_them() {
        let candidates = |set: &[(&str, &str)]| {
            temp_dir_candidates(|name| {
                let value = set.iter().find(|(known, _)| *known == name);
                value.map(|(_, value)| value.into())
            })
        };
        let here = env::current_dir().unwrap();
        let fixed = ["/tmp".into(), "/var/tmp".into(), "/usr/tmp".into(), here.clone()];
        assert_eq!(candidates(&[]), fixed);
        let set = candidates(&[("TMP", "/c"), ("TEMP", ""), ("TMPDIR", "a")]);
        assert_eq!(set, [&[here.join("a"), "/c".into()][..], &fixed].concat());

        let root = tempfile::tempdir().unwrap();
        let [missing, file, good, late] =
            ["missing", "file", "good", "late"].map(|name| root.path().join(name));
        fs::write(&file, "").unwrap();
        fs::create_dir(&good).unwrap();
        fs::create_dir(&late).unwrap();
        let found = first_usable(vec![missing.clone(), file, good.clone(), late]);
        assert_eq!(found.as_ref(), Ok(&good));
        assert_eq!(fs::read_dir(&good).unwrap().count(), 0);
        let error = first_usable(vec![missing.clone()]).unwrap_err().to_string();
        assert_eq!(
            error,
            format!("No usable temporary directory found in ['{}']", missing.display())
        );
    }

    #[test]
    fn a_child_gets_only_its_standard_streams() {
        // As a client leaves it: inherited by every child that nobody protects from it.
        let left_open = fs::File::open("/dev/null").unwrap();
        rustix::io::fcntl_setfd(&left_open, rustix::io::FdFlags::empty()).unwrap();
        let mut command = Command::new("sh");
        // The shell lists its own descriptors without opening one.
        command.args(["-c", "for fd in /proc/$$/fd/*; do [ -e $fd ] && echo ${fd##*/}; done"]);
        let output = close_descriptors(&mut command).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "0\n1\n2\n");
    }

    #[test]
    fn close_waits_for_a_spawn_in_progress() {
        let registry = Registry::new();
        let (gate, mut release) = io::pipe().unwrap();
        let (mut started, entered) = io::pipe().unwrap();
        let mut command = Command::new("true");
        // SAFETY: only reads and writes pipes, which is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                (&entered).write_all(b"x")?;
                (&gate).read_exact(&mut [0])
            });
        }
        thread::scope(|scope| {
            let spawn = scope.spawn(|| registry.spawn(&mut command).unwrap());
            started.read_exact(&mut [0]).unwrap();
            let close = scope.spawn(|| registry.close());
            thread::sleep(Duration::from_millis(300));
            let closed_early = close.is_finished();
            release.write_all(b"x").unwrap();
            let mut child = spawn.join().unwrap();
            close.join().unwrap();

            assert!(!closed_early, "close() did not wait for the spawn");
            assert_eq!(registry.lock().leaders, [child.pid]);
            assert_eq!(registry.wait(&mut child, KILL_GRACE), Some(0));
        });
    }

    #[test]
    fn programs_are_found_and_refused_like_python() {
        let root = tempfile::tempdir().unwrap();
        // The shell writes the files: one that this process has open for writing may be inherited
        // by the child of another test, and could not be executed then.
        let script = r##"cd "$0" && mkdir plain good empty && touch file &&
            echo 'exit 7' > plain/tool && printf '#!/bin/sh\nexit $(($1 + $CODE))\n' > good/tool &&
            cp plain/tool plain/only && chmod +x */*"##;
        assert!(
            Command::new("sh").args(["-c", script]).arg(root.path()).status().unwrap().success()
        );
        let dir = |name: &str| root.path().join(name).display().to_string();
        let run = |program: &str, path: &[&str]| {
            let path = path.iter().map(|name| dir(name)).collect::<Vec<_>>().join(":");
            let vars = [("PATH", path.as_str()), ("CODE", "2")];
            let vars = vars.map(|(name, value)| (name.into(), value.into())).into();
            let argv = [program, "3"].map(str::to_owned);
            let registry = Registry::new();
            registry
                .spawn_exec(&mut Command::new(program), Exec::new(program, &argv, &vars).unwrap())
                .map(|mut child| registry.wait(&mut child, KILL_GRACE))
                .map_err(|error| error.to_string())
        };

        assert_eq!(run("tool", &["empty", "good"]), Ok(Some(5)));
        assert_eq!(run(&dir("good/tool"), &[]), Ok(Some(5)));
        // A later directory may still have a program that runs.
        assert_eq!(run("tool", &["plain", "good"]), Ok(Some(5)));

        let exec_format = |name: &str| Err(format!("[Errno 8] Exec format error: '{name}'"));
        assert_eq!(run("only", &["plain", "good"]), exec_format("only"));
        assert_eq!(run(&dir("plain/only"), &[]), exec_format(&dir("plain/only")));
        let missing = Err("[Errno 2] No such file or directory: 'tool'".to_owned());
        assert_eq!(run("tool", &["file", "empty"]), missing);
        assert_eq!(run("", &["good"]), Err("[Errno 13] Permission denied: ''".to_owned()));
    }

    #[test]
    fn a_reaped_leader_is_not_a_target_of_the_exit() {
        let registry = Registry::new();
        let mut child = registry.spawn(&mut Command::new("true")).unwrap();
        assert_eq!(registry.owned(&[child.pid]).1, [child.pid]);

        assert_eq!(registry.wait(&mut child, KILL_GRACE), Some(0));

        // Its number may name an unrelated group from here on.
        assert!(registry.owned(&[child.pid]).1.is_empty());
        assert!(registry.lock().leaders.is_empty());
    }
}
