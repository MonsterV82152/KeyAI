//! Unix-socket single-instance guard.
//!
//! The first KeyAI process binds the socket and listens for one-line commands
//! ("toggle", "show", "quit", ...) from later invocations, which detect the
//! running instance and forward their request instead of starting a second
//! GUI. Stale sockets left behind by a crash are reclaimed automatically.
//!
//! Unix-only: the module is compiled out on other platforms.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::error::{KeyAiError, Result};

/// Maximum bytes read from a single command connection.
const MAX_COMMAND_BYTES: u64 = 4096;
/// How long a connected client has to send its command line.
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Poll interval of the non-blocking accept loop.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Outcome of [`Instance::acquire`].
pub enum Instance {
    /// This process owns the socket and receives commands.
    First(FirstInstance),
    /// Another process owns the socket; commands can be sent to it.
    Second(SecondInstance),
}

impl Instance {
    /// Try to become the first instance at `socket_path`.
    ///
    /// If the path is in use, probe it: a live listener means we are second;
    /// a dead (stale) socket file is removed and we bind again.
    pub fn acquire(socket_path: &Path) -> Result<Instance> {
        if let Some(parent) = socket_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        match UnixListener::bind(socket_path) {
            Ok(listener) => Ok(Instance::First(FirstInstance::start(
                socket_path.to_path_buf(),
                listener,
            )?)),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                match UnixStream::connect(socket_path) {
                    Ok(probe) => {
                        // Live listener: we are second. The probe connection
                        // is closed immediately; commands open fresh ones.
                        drop(probe);
                        Ok(Instance::Second(SecondInstance {
                            socket_path: socket_path.to_path_buf(),
                        }))
                    }
                    Err(_) => {
                        // Stale socket: reclaim and rebind once. If another
                        // process wins the race, the bind error propagates.
                        fs::remove_file(socket_path)?;
                        let listener = UnixListener::bind(socket_path).map_err(|e| {
                            KeyAiError::Instance(format!(
                                "failed to bind {}: {e}",
                                socket_path.display()
                            ))
                        })?;
                        Ok(Instance::First(FirstInstance::start(
                            socket_path.to_path_buf(),
                            listener,
                        )?))
                    }
                }
            }
            Err(e) => Err(KeyAiError::Instance(format!(
                "failed to bind {}: {e}",
                socket_path.display()
            ))),
        }
    }

    pub fn is_first(&self) -> bool {
        matches!(self, Instance::First(_))
    }

    pub fn is_second(&self) -> bool {
        matches!(self, Instance::Second(_))
    }
}

/// The owning side: accepts command connections on a background thread.
pub struct FirstInstance {
    socket_path: PathBuf,
    commands: Receiver<String>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl FirstInstance {
    fn start(socket_path: PathBuf, listener: UnixListener) -> Result<Self> {
        // Restrict the socket to the current user as soon as it exists.
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let (tx, rx) = mpsc::channel::<String>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let accept_thread = thread::Builder::new()
            .name("keyai-instance".to_string())
            .spawn(move || accept_loop(listener, tx, thread_shutdown))
            .map_err(|e| KeyAiError::Instance(format!("failed to spawn accept thread: {e}")))?;

        Ok(Self {
            socket_path,
            commands: rx,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    /// The command channel; use `recv`, `try_recv`, or `recv_timeout` on it.
    pub fn commands(&self) -> &Receiver<String> {
        &self.commands
    }

    /// Block until a command arrives. `None` once the listener has stopped.
    pub fn recv_command(&self) -> Option<String> {
        self.commands.recv().ok()
    }

    /// Non-blocking command poll.
    pub fn try_recv_command(&self) -> Option<String> {
        self.commands.try_recv().ok()
    }
}

impl Drop for FirstInstance {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        // Remove the socket so the next launch is not treated as stale.
        let _ = fs::remove_file(&self.socket_path);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

fn accept_loop(listener: UnixListener, tx: Sender<String>, shutdown: Arc<AtomicBool>) {
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_read_timeout(Some(CLIENT_READ_TIMEOUT));
                // Bounded read: one line, at most MAX_COMMAND_BYTES.
                let mut reader = BufReader::new(stream).take(MAX_COMMAND_BYTES);
                let mut line = String::new();
                if let Ok(n) = reader.read_line(&mut line) {
                    if n > 0 {
                        let cmd = line.trim();
                        if !cmd.is_empty() {
                            let _ = tx.send(cmd.to_string());
                        }
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(_) => break,
        }
    }
}

/// The forwarding side: a client of the running instance.
///
/// Each command opens a fresh connection, mirroring how separate CLI
/// invocations talk to the first instance (one command per connection).
pub struct SecondInstance {
    socket_path: PathBuf,
}

impl SecondInstance {
    /// Send a one-line command (e.g. "toggle", "show", "quit") to the first
    /// instance. Rejects empty commands and embedded newlines.
    pub fn send_command(&mut self, cmd: &str) -> Result<()> {
        let cmd = cmd.trim();
        if cmd.is_empty() || cmd.contains(['\n', '\r']) {
            return Err(KeyAiError::Instance(
                "command must be a non-empty single line".to_string(),
            ));
        }
        let mut stream = UnixStream::connect(&self.socket_path).map_err(|e| {
            KeyAiError::Instance(format!(
                "failed to connect to {}: {e}",
                self.socket_path.display()
            ))
        })?;
        writeln!(stream, "{cmd}")
            .and_then(|()| stream.flush())
            .map_err(|e| KeyAiError::Instance(format!("failed to send command: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_then_second_forwards_command() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("keyai.sock");

        let first = Instance::acquire(&sock).unwrap();
        assert!(first.is_first());
        let Instance::First(owner) = &first else {
            panic!("expected first instance");
        };

        let mut second = Instance::acquire(&sock).unwrap();
        assert!(second.is_second());
        let client = match &mut second {
            Instance::Second(client) => client,
            Instance::First(_) => panic!("expected second instance"),
        };
        client.send_command("toggle").unwrap();
        assert_eq!(
            owner
                .commands()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            "toggle"
        );
        client.send_command("quit").unwrap();
        assert_eq!(
            owner
                .commands()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            "quit"
        );
    }

    #[test]
    fn socket_permissions_are_0600() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("keyai.sock");
        let _first = Instance::acquire(&sock).unwrap();
        let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn stale_socket_file_is_reclaimed() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("keyai.sock");
        // A leftover regular file (e.g. from a crashed process) is stale.
        fs::write(&sock, b"stale").unwrap();
        let instance = Instance::acquire(&sock).unwrap();
        assert!(instance.is_first());
    }

    #[test]
    fn stale_socket_from_dead_listener_is_reclaimed() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("keyai.sock");
        // Bind and drop without cleanup: the file remains, nobody listens.
        {
            let _listener = UnixListener::bind(&sock).unwrap();
        }
        assert!(sock.exists());
        let instance = Instance::acquire(&sock).unwrap();
        assert!(instance.is_first());
    }

    #[test]
    fn drop_removes_socket_and_stops_listener() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("keyai.sock");
        let first = Instance::acquire(&sock).unwrap();
        assert!(sock.exists());
        drop(first);
        assert!(!sock.exists());
        // A fresh acquire after cleanup becomes first again.
        let again = Instance::acquire(&sock).unwrap();
        assert!(again.is_first());
    }

    #[test]
    fn send_command_rejects_bad_input() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("keyai.sock");
        let _first = Instance::acquire(&sock).unwrap();
        let mut second = Instance::acquire(&sock).unwrap();
        let client = match &mut second {
            Instance::Second(client) => client,
            Instance::First(_) => panic!("expected second instance"),
        };
        assert!(client.send_command("").is_err());
        assert!(client.send_command("two\nlines").is_err());
    }
}
