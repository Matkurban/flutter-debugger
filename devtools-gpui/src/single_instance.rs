use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_channel::Receiver;
use flutter_debugger_protocol::{default_cache_dir, is_pid_alive};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SingleInstanceRecord {
    pub pid: u32,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SingleInstanceFocusCommand {
    pub action: String,
    #[serde(default)]
    pub page: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub vm_uri: Option<String>,
}

/// Manages the single-instance lock file and listener lifecycle.
/// Automatically cleans up the lock file if it still belongs to this instance.
pub struct SingleInstanceGuard {
    lock_path: PathBuf,
    pid: u32,
    port: u16,
    shutting_down: Arc<AtomicBool>,
}

impl SingleInstanceGuard {
    /// Marks the listener as shutting down, removes the lock file if it still belongs to
    /// this instance, and wakes the listener thread so it stops accepting connections.
    /// Safe to call multiple times (idempotent).
    pub fn begin_shutdown(&self) {
        let was_shutting_down = self.shutting_down.swap(true, Ordering::SeqCst);

        if let Ok(bytes) = fs::read(&self.lock_path)
            && let Ok(rec) = serde_json::from_slice::<SingleInstanceRecord>(&bytes)
            && rec.pid == self.pid
            && rec.port == self.port
        {
            let _ = fs::remove_file(&self.lock_path);
        }

        if !was_shutting_down {
            let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(50));
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.begin_shutdown();
    }
}

pub fn default_instance_lock_path() -> PathBuf {
    default_cache_dir().join("devtools-gpui.json")
}

/// Checks if a live instance is already running at `<cache>/flutter-debugger/devtools-gpui.json`.
/// If alive and reachable via TCP (and acknowledges with `"ok"`), forwards `cmd` and returns `Ok(None)`.
/// Otherwise binds a new control port, writes the lock file, and returns `Ok(Some((rx, guard)))`.
pub fn try_forward_or_bind_single_instance(
    cmd: &SingleInstanceFocusCommand,
) -> Result<Option<(Receiver<SingleInstanceFocusCommand>, SingleInstanceGuard)>, String> {
    try_forward_or_bind_with_path(&default_instance_lock_path(), cmd)
}

pub fn try_forward_or_bind_with_path(
    lock_path: &Path,
    cmd: &SingleInstanceFocusCommand,
) -> Result<Option<(Receiver<SingleInstanceFocusCommand>, SingleInstanceGuard)>, String> {
    try_forward_or_bind_inner(lock_path, cmd, false)
}

fn try_forward_or_bind_inner(
    lock_path: &Path,
    cmd: &SingleInstanceFocusCommand,
    allow_same_pid: bool,
) -> Result<Option<(Receiver<SingleInstanceFocusCommand>, SingleInstanceGuard)>, String> {
    if let Ok(bytes) = fs::read(lock_path)
        && let Ok(record) = serde_json::from_slice::<SingleInstanceRecord>(&bytes)
    {
        let pid_matches_target = allow_same_pid || record.pid != std::process::id();
        if is_pid_alive(record.pid) && pid_matches_target {
            let addr = format!("127.0.0.1:{}", record.port);
            if let Ok(addr_parsed) = addr.parse()
                && let Ok(mut stream) =
                    TcpStream::connect_timeout(&addr_parsed, Duration::from_millis(250))
            {
                let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
                let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
                let mut payload = serde_json::to_string(cmd).map_err(|e| e.to_string())?;
                payload.push('\n');
                if stream.write_all(payload.as_bytes()).is_ok() && stream.flush().is_ok() {
                    let mut reader = BufReader::new(stream);
                    let mut ack = String::new();
                    if reader.read_line(&mut ack).unwrap_or(0) > 0 && ack.trim() == "ok" {
                        return Ok(None);
                    }
                }
            }
        }
        let _ = fs::remove_file(lock_path);
    }

    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind single-instance port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?
        .port();

    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let pid = std::process::id();
    let rec = SingleInstanceRecord { pid, port };
    if let Ok(data) = serde_json::to_vec_pretty(&rec) {
        let tmp = lock_path.with_extension("json.tmp");
        if fs::write(&tmp, data).is_ok() {
            let _ = fs::rename(&tmp, lock_path);
        }
    }

    let shutting_down = Arc::new(AtomicBool::new(false));
    let shutting_down_for_thread = Arc::clone(&shutting_down);
    let (tx, rx) = async_channel::unbounded();
    std::thread::Builder::new()
        .name("devtools-single-instance".to_string())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));

                if shutting_down_for_thread.load(Ordering::SeqCst) || tx.is_closed() {
                    let mut writer = stream;
                    let _ = writer.write_all(b"closing\n");
                    let _ = writer.flush();
                    break;
                }

                let Ok(mut writer) = stream.try_clone() else {
                    continue;
                };
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if shutting_down_for_thread.load(Ordering::SeqCst) || tx.is_closed() {
                        let _ = writer.write_all(b"closing\n");
                        let _ = writer.flush();
                        break;
                    }
                    match serde_json::from_str::<SingleInstanceFocusCommand>(line.trim()) {
                        Ok(focus_cmd) => {
                            if tx.send_blocking(focus_cmd).is_ok()
                                && !shutting_down_for_thread.load(Ordering::SeqCst)
                            {
                                let _ = writer.write_all(b"ok\n");
                                let _ = writer.flush();
                            } else {
                                let _ = writer.write_all(b"err\n");
                                let _ = writer.flush();
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = writer.write_all(b"err\n");
                            let _ = writer.flush();
                        }
                    }
                } else if shutting_down_for_thread.load(Ordering::SeqCst) || tx.is_closed() {
                    break;
                }
            }
        })
        .map_err(|e| format!("spawn single-instance listener: {e}"))?;

    let guard = SingleInstanceGuard {
        lock_path: lock_path.to_path_buf(),
        pid,
        port,
        shutting_down,
    };
    Ok(Some((rx, guard)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cmd(page: &str) -> SingleInstanceFocusCommand {
        SingleInstanceFocusCommand {
            action: "focus".into(),
            page: Some(page.into()),
            project: Some("/tmp/my_app".into()),
            session_id: Some("s-123".into()),
            vm_uri: None,
        }
    }

    #[test]
    fn single_instance_forwards_with_ack_and_delivers_command() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = dir.path().join("devtools-gpui.json");

        let stale = SingleInstanceRecord {
            pid: 999_999_999,
            port: 65000,
        };
        fs::write(&lock_path, serde_json::to_vec(&stale).unwrap()).unwrap();

        let (rx, guard) = try_forward_or_bind_with_path(&lock_path, &sample_cmd("network"))
            .expect("bind ok")
            .expect("should become primary instance");

        let saved: SingleInstanceRecord =
            serde_json::from_slice(&fs::read(&lock_path).unwrap()).unwrap();
        assert_eq!(saved.pid, std::process::id());

        let forwarded = try_forward_or_bind_inner(&lock_path, &sample_cmd("inspector"), true)
            .expect("forward ok");
        assert!(
            forwarded.is_none(),
            "secondary launch should forward and receive ok ACK"
        );

        let received = rx.recv_blocking().expect("receive focus command");
        assert_eq!(received.page.as_deref(), Some("inspector"));
        assert_eq!(received.project.as_deref(), Some("/tmp/my_app"));
        assert_eq!(received.session_id.as_deref(), Some("s-123"));

        drop(guard);
        assert!(!lock_path.exists());
    }

    #[test]
    fn begin_shutdown_removes_lock_and_allows_immediate_takeover() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = dir.path().join("devtools-gpui.json");

        let (_rx1, guard1) = try_forward_or_bind_with_path(&lock_path, &sample_cmd("network"))
            .expect("bind 1 ok")
            .expect("primary 1");
        assert!(lock_path.exists());

        guard1.begin_shutdown();
        assert!(
            !lock_path.exists(),
            "begin_shutdown must remove lock file immediately"
        );

        let (_rx2, guard2) = try_forward_or_bind_inner(&lock_path, &sample_cmd("logging"), true)
            .expect("bind 2 ok")
            .expect("new instance should take over after begin_shutdown");
        assert!(lock_path.exists());

        drop(guard1);
        assert!(
            lock_path.exists(),
            "dropping old guard must not remove lock file owned by new instance"
        );
        drop(guard2);
        assert!(!lock_path.exists());
    }

    #[test]
    fn closed_receiver_fails_ack_and_new_instance_takes_over() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = dir.path().join("devtools-gpui.json");

        let (rx1, guard1) = try_forward_or_bind_with_path(&lock_path, &sample_cmd("network"))
            .expect("bind 1 ok")
            .expect("primary 1");
        let old_record: SingleInstanceRecord =
            serde_json::from_slice(&fs::read(&lock_path).unwrap()).unwrap();

        // Simulate window closed while process is still alive: rx1 is dropped.
        drop(rx1);

        let (rx2, guard2) = try_forward_or_bind_inner(&lock_path, &sample_cmd("memory"), true)
            .expect("takeover ok")
            .expect("new instance must take over when primary receiver is closed");

        let new_record: SingleInstanceRecord =
            serde_json::from_slice(&fs::read(&lock_path).unwrap()).unwrap();
        assert_ne!(new_record.port, old_record.port);

        let forwarded = try_forward_or_bind_inner(&lock_path, &sample_cmd("performance"), true)
            .expect("forward to new instance ok");
        assert!(forwarded.is_none());
        let received = rx2.recv_blocking().expect("new primary receives focus");
        assert_eq!(received.page.as_deref(), Some("performance"));

        drop(guard1);
        assert!(lock_path.exists());
        drop(guard2);
        assert!(!lock_path.exists());
    }

    #[test]
    fn begin_shutdown_is_idempotent_and_preserves_other_pid_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = dir.path().join("devtools-gpui.json");

        let (_rx, guard) = try_forward_or_bind_with_path(&lock_path, &sample_cmd("network"))
            .expect("bind ok")
            .expect("primary");

        guard.begin_shutdown();
        guard.begin_shutdown();
        assert!(!lock_path.exists());

        // Another process takes over the lock file with a different PID.
        let other = SingleInstanceRecord {
            pid: std::process::id().wrapping_add(1),
            port: 54321,
        };
        fs::write(&lock_path, serde_json::to_vec(&other).unwrap()).unwrap();

        guard.begin_shutdown();
        drop(guard);

        assert!(
            lock_path.exists(),
            "lock file belonging to another PID must not be deleted"
        );
        let remaining: SingleInstanceRecord =
            serde_json::from_slice(&fs::read(&lock_path).unwrap()).unwrap();
        assert_eq!(remaining.pid, other.pid);
        assert_eq!(remaining.port, other.port);
    }
}
