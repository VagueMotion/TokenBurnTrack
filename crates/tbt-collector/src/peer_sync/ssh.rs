//! Runs the sync protocol through the system's `ssh`.

use std::io::{self, Read, Write};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use crossbeam_channel::{Receiver, RecvTimeoutError, SendTimeoutError, Sender};

use super::protocol::{Connection, run_client};
use super::{Local, clean, command};

const DEFAULT_REMOTE_COMMAND: &str = "tbt-daemon";
const OPTIONS: [&str; 6] = [
    "BatchMode=yes",
    "ConnectTimeout=10",
    "ServerAliveInterval=15",
    "ServerAliveCountMax=2",
    "ControlMaster=no",
    "ControlPath=none",
];
/// How long a failed `ssh` may take to print its reason and exit.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// Short enough that `clean` keeps the end.
const STDERR_TAIL: usize = 400;
const STDERR_LINES: usize = 3;
const NOT_FOUND: i32 = 127;

pub(super) fn sync(
    local: &Local<'_>,
    host: &str,
    remote_command: Option<&str>,
) -> anyhow::Result<()> {
    ensure!(
        !tbt_core::sandbox::in_flatpak(),
        "SSH sync does not work inside Flatpak; use a shared folder instead"
    );
    let mut cmd = command(&local.ssh_program);
    cmd.arg("-T");
    for option in OPTIONS {
        cmd.args(["-o", option]);
    }
    cmd.args(["--", host])
        .arg(remote_command.unwrap_or(DEFAULT_REMOTE_COMMAND))
        .args(["sync", "serve"]);

    let (mut process, reader, writer) = Process::spawn(cmd, local.ssh_timeout)
        .with_context(|| format!("cannot run {}", local.ssh_program.to_string_lossy()))?;
    let mut conn = Connection::new(reader, writer);
    let result = run_client(local, &mut conn);
    drop(conn);
    let Err(e) = result else {
        return Ok(());
    };
    // Only a broken connection is explained by what ssh printed.
    let Some(broken) = e.downcast_ref::<io::Error>().map(io::Error::kind) else {
        return Err(e);
    };
    let grace = if broken == io::ErrorKind::TimedOut {
        Duration::ZERO
    } else {
        EXIT_GRACE
    };
    let (status, stderr) = process.finish(grace);
    let mut message = format!("{e:#}");
    if !stderr.is_empty() {
        message = format!("{message}: {stderr}");
    }
    if status.is_some_and(|s| s.code() == Some(NOT_FOUND)) {
        message.push_str(" (set remote_command to the path of tbt-daemon on the other PC)");
    }
    Err(anyhow::Error::msg(message))
}

/// The child process. It never outlives this value.
struct Process {
    child: Child,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_closed: Receiver<()>,
}

impl Process {
    /// The pipes are moved by threads of their own, so waiting for the child always ends
    /// at the deadline, even if a process it started keeps a pipe open.
    fn spawn(
        mut cmd: std::process::Command,
        timeout: Duration,
    ) -> io::Result<(Process, PipeReader, PipeWriter)> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let deadline = Instant::now() + timeout;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());

        let (chunks, rx) = crossbeam_channel::bounded(4);
        std::thread::spawn(move || {
            read_chunks(stdout, |chunk| chunks.send(chunk.to_vec()).is_ok());
        });
        let reader = PipeReader {
            rx,
            chunk: Vec::new(),
            read: 0,
            deadline,
        };

        let (tx, chunks) = crossbeam_channel::bounded::<Vec<u8>>(4);
        std::thread::spawn(move || {
            let Some(mut stdin) = stdin else { return };
            for chunk in chunks {
                if stdin.write_all(&chunk).is_err() {
                    return;
                }
            }
        });
        let writer = PipeWriter { tx, deadline };

        let tail = Arc::new(Mutex::new(Vec::new()));
        let (closed, stderr_closed) = crossbeam_channel::bounded(0);
        let process = Process {
            child,
            stderr: tail.clone(),
            stderr_closed,
        };
        std::thread::spawn(move || {
            let _closed: Sender<()> = closed;
            read_chunks(stderr, |chunk| {
                let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                tail.extend_from_slice(chunk);
                let excess = tail.len().saturating_sub(STDERR_TAIL);
                tail.drain(..excess);
                true
            });
        });
        Ok((process, reader, writer))
    }

    /// Ends the child and returns its exit status, if it exited by itself, and the last
    /// lines it printed.
    fn finish(&mut self, grace: Duration) -> (Option<ExitStatus>, String) {
        let deadline = Instant::now() + grace;
        let status = loop {
            match self.child.try_wait() {
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(status) => break status,
                Err(_) => break None,
            }
        };
        self.end();
        let _ = self.stderr_closed.recv_timeout(Duration::from_millis(200));
        let tail = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        let text = String::from_utf8_lossy(&tail);
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let last = &lines[lines.len().saturating_sub(STDERR_LINES)..];
        (status, clean(&last.join("; ")))
    }

    fn end(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.end();
    }
}

fn read_chunks(pipe: Option<impl Read>, mut each: impl FnMut(&[u8]) -> bool) {
    let Some(mut pipe) = pipe else { return };
    let mut buf = vec![0; 64 * 1024];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if !each(&buf[..n]) {
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the sync took too long")
}

struct PipeReader {
    rx: Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    read: usize,
    deadline: Instant,
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.deadline {
            return Err(timed_out());
        }
        if self.read == self.chunk.len() {
            self.chunk = match self.rx.recv_deadline(self.deadline) {
                Ok(chunk) => chunk,
                Err(RecvTimeoutError::Timeout) => return Err(timed_out()),
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
            };
            self.read = 0;
        }
        let n = (&self.chunk[self.read..]).read(out)?;
        self.read += n;
        Ok(n)
    }
}

struct PipeWriter {
    tx: Sender<Vec<u8>>,
    deadline: Instant,
}

impl Write for PipeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if Instant::now() >= self.deadline {
            return Err(timed_out());
        }
        match self.tx.send_deadline(data.to_vec(), self.deadline) {
            Ok(()) => Ok(data.len()),
            Err(SendTimeoutError::Timeout(_)) => Err(timed_out()),
            Err(SendTimeoutError::Disconnected(_)) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the connection closed early",
            )),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
