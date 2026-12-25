//! Blocking D-Bus client over zbus, for the engine's plain (non-async) threads.
//!
//! Each [`Bus`] owns a small tokio runtime, so it must not be used from inside another one.

use std::future::Future;
use std::time::Duration;

use tokio::runtime::{Builder, Runtime};
use zbus::{Connection, DynamicType, Message};

/// A failed exchange. `Remote` keeps the D-Bus error name for callers that report it.
#[derive(Debug, Clone)]
pub enum BusError {
    Timeout(Duration),
    Remote { name: String, message: String },
    Local(String),
}

impl std::fmt::Display for BusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout(after) => write!(f, "timed out after {} s", after.as_secs_f64()),
            Self::Remote { name, message } => write!(f, "{name}: {message}"),
            Self::Local(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for BusError {}

impl From<zbus::Error> for BusError {
    fn from(error: zbus::Error) -> Self {
        match error {
            zbus::Error::MethodError(name, message, _) => {
                Self::Remote { name: name.to_string(), message: message.unwrap_or_default() }
            }
            // Error replies with a standard org.freedesktop.DBus.Error name.
            zbus::Error::FDO(error) => Self::Remote {
                name: zbus::DBusError::name(&*error).to_string(),
                message: zbus::DBusError::description(&*error).unwrap_or_default().to_owned(),
            },
            other => Self::Local(other.to_string()),
        }
    }
}

pub struct Bus {
    connection: Connection,
    // Dropped after `connection`, whose tasks run on it.
    runtime: Runtime,
}

impl Bus {
    /// Connect to `address`, or to the session bus of the environment when it is empty.
    pub fn connect(address: &str, timeout: Duration) -> Result<Self, BusError> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("agent-kwin-dbus")
            .enable_all()
            .build()
            .map_err(|error| BusError::Local(error.to_string()))?;
        let connection = runtime.block_on(async {
            let builder = if address.is_empty() {
                zbus::connection::Builder::session()
            } else {
                zbus::connection::Builder::address(address)
            };
            bounded(timeout, async { Ok(builder.build().await?) }).await
        })?;
        Ok(Self { connection, runtime })
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Run any zbus future on this bus's runtime, bounded by `timeout`.
    pub fn block_on<T>(
        &self,
        timeout: Duration,
        future: impl Future<Output = Result<T, BusError>>,
    ) -> Result<T, BusError> {
        self.runtime.block_on(bounded(timeout, future))
    }

    /// Call one method and wait for its reply; an empty `interface` is omitted.
    pub fn call<B: serde::Serialize + DynamicType>(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
        timeout: Duration,
    ) -> Result<Message, BusError> {
        let interface = (!interface.is_empty()).then_some(interface);
        self.block_on(timeout, async {
            Ok(self
                .connection
                .call_method(Some(destination), path, interface, method, body)
                .await?)
        })
    }
}

async fn bounded<T>(
    timeout: Duration,
    future: impl Future<Output = Result<T, BusError>>,
) -> Result<T, BusError> {
    tokio::time::timeout(timeout, future).await.unwrap_or(Err(BusError::Timeout(timeout)))
}

#[cfg(test)]
pub(crate) mod test_bus {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    /// A message bus of its own for one test, stopped when dropped.
    pub(crate) struct PrivateBus {
        daemon: Child,
        pub(crate) address: String,
    }

    impl PrivateBus {
        pub(crate) fn start() -> Self {
            let mut daemon = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("start dbus-daemon");
            let mut address = String::new();
            let stdout = daemon.stdout.take().expect("piped");
            BufReader::new(stdout).read_line(&mut address).expect("read the bus address");
            Self { daemon, address: address.trim().to_owned() }
        }

        pub(crate) fn stop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            self.stop();
        }
    }
}
