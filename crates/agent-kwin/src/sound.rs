//! The private sound server of a virtual session: PipeWire, WirePlumber and pipewire-pulse.
//!
//! Apps of a session must neither play on the user's speakers nor listen to them or change saved
//! volumes, so the session always points them at this server ([`set_vars`]), even when it could
//! not start: no sound is better than the host's. Screencasts go through PipeWire as well, and
//! need KWin, the portal and the app on the same server.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use tokio::time::{sleep, timeout};

use crate::deps;
use crate::supervisor::{RUNTIME_DIR_VARIABLE, child_command, running, terminate};

/// Sockets below the service directory. They exist exactly while their server is usable.
const PIPEWIRE_SOCKET: &str = "pipewire-0";
const MANAGER_SOCKET: &str = "pipewire-0-manager";
const PULSE_SOCKET: &str = "pulse/native";

/// Variables that name the host's servers, devices or configuration.
const HOST_PREFIXES: [&str; 3] = ["PIPEWIRE_", "PULSE_", "WIREPLUMBER_"];

const START_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const TERM_GRACE: Duration = Duration::from_millis(400);
const KILL_GRACE: Duration = Duration::from_millis(200);

/// Complete configurations, not additions to the distribution's: those may load modules that
/// reach the network or other sound servers.
const PIPEWIRE_CONFIG: &str = r#"
context.properties = { core.daemon = true, core.name = pipewire-0, support.dbus = false }
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    audio.adapt.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-session-manager }
]
context.objects = [
    { factory = spa-node-factory, args = {
        factory.name = support.node.driver
        node.name = Dummy-Driver
        node.group = pipewire.dummy
        priority.driver = 20000
    } }
    { factory = adapter, args = {
        factory.name = support.null-audio-sink
        node.name = agent-kwin
        node.description = "agent-kwin null sink"
        media.class = Audio/Sink
        audio.position = [ FL FR ]
        monitor.channel-volumes = true
        monitor.passthrough = true
        object.linger = true
    } }
]
"#;
const PULSE_CONFIG: &str = r#"
context.properties = { support.dbus = false }
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-protocol-pulse }
]
pulse.properties = { server.address = [ "unix:native" ] }
"#;
const WIREPLUMBER_CONFIG: &str = r"
wireplumber.profiles = {
    main = {
        monitor.alsa = disabled
        monitor.alsa-midi = disabled
        monitor.bluez = disabled
        monitor.bluez-midi = disabled
        monitor.libcamera = disabled
        monitor.v4l2 = disabled
    }
}
";

/// Point a program of the session at the server in `service_dir`, and at nothing of the host's.
pub fn set_vars(vars: &mut BTreeMap<OsString, OsString>, service_dir: &Path) {
    let of_host = |name: &OsStr| {
        let name = name.as_encoded_bytes();
        HOST_PREFIXES.iter().any(|prefix| name.starts_with(prefix.as_bytes()))
    };
    vars.retain(|name, _| !of_host(name));
    vars.insert("PIPEWIRE_REMOTE".into(), service_dir.join(PIPEWIRE_SOCKET).into());
    let mut pulse = OsString::from("unix:");
    pulse.push(service_dir.join(PULSE_SOCKET));
    vars.insert("PULSE_SERVER".into(), pulse);
}

/// Which servers were usable once the session had started.
#[derive(Debug, Default)]
pub struct Available {
    pipewire: bool,
    pulse: bool,
}

impl Available {
    pub fn now(service_dir: &Path) -> Self {
        let exists = |socket| service_dir.join(socket).exists();
        // In the reverse order of their removal.
        let pulse = exists(PULSE_SOCKET);
        Self { pipewire: exists(PIPEWIRE_SOCKET), pulse }
    }

    /// A warning when a server that was usable no longer is.
    pub fn loss(&self, service_dir: &Path) -> Option<&'static str> {
        let now = Self::now(service_dir);
        if self.pipewire && !now.pipewire {
            Some(
                "sound and screencasts are no longer available in this session: \
                 its PipeWire or WirePlumber stopped",
            )
        } else if self.pulse && !now.pulse {
            Some(
                "sound is no longer available to PulseAudio apps in this session: \
                 its pipewire-pulse stopped",
            )
        } else {
            None
        }
    }
}

/// The running servers.
#[derive(Default)]
pub struct Sound {
    /// PipeWire and WirePlumber: neither is of use without the other.
    core: Vec<Child>,
    pulse: Option<Child>,
}

impl Sound {
    /// Start the servers in `dir`; what is unavailable is the returned warning.
    pub async fn start(&mut self, dir: &Path, bus_address: &str) -> Option<String> {
        let started = async {
            self.start_core(dir, bus_address).await?;
            Ok(self.start_pulse(dir, bus_address).await)
        };
        let result = timeout(START_TIMEOUT, started).await;
        let reason = match result.unwrap_or_else(|_| Err("timed out".to_owned())) {
            Ok(Ok(())) => return None,
            Ok(Err(reason)) => {
                self.stop_pulse(dir).await;
                return Some(format!(
                    "sound is unavailable to PulseAudio apps in this session: {reason}"
                ));
            }
            Err(reason) => reason,
        };
        self.stop(dir).await;
        Some(format!("sound and screencasts are unavailable in this session: {reason}"))
    }

    /// Withdraw the servers when one they need has died, so that apps fail instead of waiting.
    pub async fn check(&mut self, dir: &Path) {
        if self.core.iter_mut().any(|child| !running(child)) {
            eprintln!("PipeWire or WirePlumber exited; the session has no sound any more");
            self.stop(dir).await;
        } else if self.pulse.as_mut().is_some_and(|child| !running(child)) {
            eprintln!("pipewire-pulse exited; PulseAudio apps have no sound any more");
            self.stop_pulse(dir).await;
        }
    }

    pub fn children(&mut self) -> impl Iterator<Item = &mut Child> {
        self.core.iter_mut().chain(&mut self.pulse)
    }

    async fn start_core(&mut self, dir: &Path, bus_address: &str) -> Result<(), String> {
        for program in ["pipewire", "wireplumber", "wpctl"] {
            require(program)?;
        }
        write_configs(dir).map_err(|error| format!("cannot write its configuration: {error}"))?;

        self.core.push(spawn(command("pipewire", dir, bus_address))?);
        // The clients give up when they cannot connect.
        wait_for_socket(dir, PIPEWIRE_SOCKET, &mut self.core[0], "pipewire").await?;
        wait_for_socket(dir, MANAGER_SOCKET, &mut self.core[0], "pipewire").await?;

        let mut wireplumber = command("wireplumber", dir, bus_address);
        // WirePlumber 0.4 ignores our configuration and would open the sound cards. It does not
        // know this option either, and exits.
        wireplumber.arg("--profile=main");
        self.core.push(spawn(wireplumber)?);
        // WirePlumber is ready once it chose the default sink; a stream that comes earlier may
        // stay silent. Unlike get-volume, inspect fails while there is none.
        loop {
            let mut probe = command("wpctl", dir, bus_address);
            probe.args(["inspect", "@DEFAULT_AUDIO_SINK@"]);
            if succeeds(probe).await? {
                return Ok(());
            }
            for (child, name) in self.core.iter_mut().zip(["pipewire", "wireplumber"]) {
                if !running(child) {
                    return Err(format!("{name} exited during startup"));
                }
            }
            sleep(POLL_INTERVAL).await;
        }
    }

    async fn start_pulse(&mut self, dir: &Path, bus_address: &str) -> Result<(), String> {
        require("pipewire-pulse")?;
        let child = self.pulse.insert(spawn(command("pipewire-pulse", dir, bus_address))?);
        wait_for_socket(dir, PULSE_SOCKET, child, "pipewire-pulse").await
    }

    async fn stop(&mut self, dir: &Path) {
        // Before the PulseAudio socket, so that the loss of both is not taken for that of one.
        for socket in [PIPEWIRE_SOCKET, MANAGER_SOCKET] {
            let _ = fs::remove_file(dir.join(socket));
        }
        self.stop_pulse(dir).await;
        terminate(self.core.iter_mut(), TERM_GRACE, KILL_GRACE).await;
        self.core.retain_mut(running);
    }

    async fn stop_pulse(&mut self, dir: &Path) {
        terminate(self.pulse.iter_mut(), TERM_GRACE, KILL_GRACE).await;
        self.pulse.take_if(|child| !running(child));
        let _ = fs::remove_file(dir.join(PULSE_SOCKET));
    }
}

fn require(program: &str) -> Result<(), String> {
    match deps::find(program) {
        Some(_) => Ok(()),
        None => {
            Err(format!("{program} not found; install PipeWire, WirePlumber and pipewire-pulse"))
        }
    }
}

fn write_configs(dir: &Path) -> std::io::Result<()> {
    let config = dir.join("sound/config");
    let fragments = config.join("wireplumber/wireplumber.conf.d");
    fs::create_dir_all(&fragments)?;
    fs::create_dir_all(dir.join("sound/state"))?;
    fs::write(config.join("pipewire.conf"), PIPEWIRE_CONFIG)?;
    fs::write(config.join("pipewire-pulse.conf"), PULSE_CONFIG)?;
    // The name sorts after the system's fragments, which it must override.
    fs::write(fragments.join("zz-agent-kwin.conf"), WIREPLUMBER_CONFIG)
}

fn command(program: &str, dir: &Path, bus_address: &str) -> Command {
    let mut command = child_command(program);
    let config = dir.join("sound/config");
    command
        .env_remove("PIPEWIRE_REMOTE")
        .env_remove("PULSE_SERVER")
        .env("DBUS_SESSION_BUS_ADDRESS", bus_address)
        .env(RUNTIME_DIR_VARIABLE, dir)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_STATE_HOME", dir.join("sound/state"))
        .env("XDG_DATA_HOME", dir.join("sound/data"));
    if program.starts_with("pipewire") {
        // Read nothing else. WirePlumber and wpctl need the system's directories too.
        command.env("PIPEWIRE_CONFIG_DIR", config);
    }
    command
}

fn spawn(mut command: Command) -> Result<Child, String> {
    command.spawn().map_err(|error| {
        format!("cannot start {}: {error}", command.get_program().to_string_lossy())
    })
}

async fn wait_for_socket(
    dir: &Path,
    socket: &str,
    child: &mut Child,
    name: &str,
) -> Result<(), String> {
    while !dir.join(socket).exists() {
        if !running(child) {
            return Err(format!("{name} exited during startup"));
        }
        sleep(POLL_INTERVAL).await;
    }
    Ok(())
}

/// Run a short command to its end; killed when the caller's deadline drops this.
async fn succeeds(command: Command) -> Result<bool, String> {
    struct Probe(Child);
    impl Drop for Probe {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut probe = Probe(spawn(command)?);
    loop {
        match probe.0.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => sleep(POLL_INTERVAL).await,
            Err(error) => return Err(format!("cannot wait for wpctl: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_of_the_hosts_sound_reaches_the_session() {
        let mut vars: BTreeMap<OsString, OsString> = [
            ("PIPEWIRE_REMOTE", "pipewire-0"),
            ("PIPEWIRE_RUNTIME_DIR", "/run/user/7"),
            ("PULSE_SERVER", "unix:/run/user/7/pulse/native"),
            ("PULSE_SINK", "speakers"),
            ("WIREPLUMBER_CONFIG_DIR", "/etc/x"),
            ("PATH", "/usr/bin"),
        ]
        .map(|(name, value)| (name.into(), value.into()))
        .into();
        set_vars(&mut vars, Path::new("/run/s.run"));
        let expected = [
            ("PATH", "/usr/bin"),
            ("PIPEWIRE_REMOTE", "/run/s.run/pipewire-0"),
            ("PULSE_SERVER", "unix:/run/s.run/pulse/native"),
        ]
        .map(|(name, value)| (name.into(), value.into()));
        assert_eq!(vars, expected.into());
    }

    #[test]
    fn only_a_server_that_was_there_can_be_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        assert_eq!(Available::now(path).loss(path), None);

        fs::create_dir(path.join("pulse")).unwrap();
        for socket in [PIPEWIRE_SOCKET, PULSE_SOCKET] {
            fs::write(path.join(socket), "").unwrap();
        }
        let started = Available::now(path);
        assert_eq!(started.loss(path), None);
        fs::remove_file(path.join(PULSE_SOCKET)).unwrap();
        assert!(started.loss(path).unwrap().contains("PulseAudio apps"));
        fs::remove_file(path.join(PIPEWIRE_SOCKET)).unwrap();
        assert!(started.loss(path).unwrap().contains("sound and screencasts"));
    }
}
