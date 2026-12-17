//! Reading a child's stderr while it runs.

use std::io::Read;
use std::process::Child;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The most of a child's stderr that's kept, for an error message.
const KEPT: usize = 64 * 1024;

/// How long [`Drain::finish`] waits for stderr to close.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// A thread reading a child's piped stderr.
///
/// A pipe only holds so much. A child whose stderr nobody reads blocks
/// once it has written that much, and never gets to its next line of
/// stdout, which its parent is waiting for.
pub struct Drain {
    kept: Arc<Mutex<Vec<u8>>>,
    closed: Option<Receiver<()>>,
}

impl Drain {
    /// Take the piped stderr of `child` and read it until it closes,
    /// keeping its first 64 KiB.
    ///
    /// Without a piped stderr, nothing is read.
    pub fn start(child: &mut Child) -> Self {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let Some(mut stderr) = child.stderr.take() else {
            return Self { kept, closed: None };
        };
        let (done, closed) = channel();
        let thread_kept = Arc::clone(&kept);
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut kept = thread_kept.lock().unwrap();
                let room = KEPT - kept.len();
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
            let _ = done.send(());
        });
        Self {
            kept,
            closed: Some(closed),
        }
    }

    /// What the child wrote to stderr, trimmed.
    ///
    /// Call this once the child has exited. It waits up to a second for
    /// stderr to close, since a child's own child can hold it open.
    pub fn finish(&mut self) -> String {
        if let Some(closed) = self.closed.take() {
            let _ = closed.recv_timeout(CLOSE_TIMEOUT);
        }
        let kept = self.kept.lock().unwrap();
        String::from_utf8_lossy(&kept).trim().to_owned()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// A shell command that writes 300 KB to stderr, more than a pipe
    /// holds, then runs `then`.
    pub(crate) fn noisy(then: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", &format!("head -c 300000 /dev/zero >&2; {then}")]);
        command
    }

    /// Run `f` on another thread, and fail if it takes over ten seconds,
    /// as it would waiting for a child that's blocked on its stderr.
    pub(crate) fn within_ten_seconds<T: Send + 'static>(
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (done, result) = channel();
        std::thread::spawn(move || done.send(f()));
        result
            .recv_timeout(Duration::from_secs(10))
            .expect("blocked for over ten seconds")
    }

    #[test]
    fn keeps_the_start_of_a_lot_of_output() {
        let stderr = within_ten_seconds(|| {
            let mut child = Command::new("sh")
                .args(["-c", "echo first >&2; head -c 300000 /dev/zero >&2"])
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut drain = Drain::start(&mut child);
            assert!(child.wait().unwrap().success());
            drain.finish()
        });
        assert!(stderr.starts_with("first\n"), "{:?}", &stderr[..20]);
        assert_eq!(stderr.len(), 64 * 1024);
    }

    #[test]
    fn does_not_wait_long_for_stderr_held_open() {
        let stderr = within_ten_seconds(|| {
            // The background `sleep` keeps stderr open after `sh` exits.
            let mut child = Command::new("sh")
                .args(["-c", "echo said >&2; sleep 30 &"])
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut drain = Drain::start(&mut child);
            child.wait().unwrap();
            drain.finish()
        });
        assert_eq!(stderr, "said");
    }
}
