//! One running MCP server with all the processes it started.

use std::io::{Error, ErrorKind, Result, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::lines::{LineReader, wait_ms};

pub const STOP_TIMEOUT: Duration = Duration::from_secs(3);

fn unblock_signals() -> Result<()> {
    let mut none: libc::sigset_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut())
    };
    if result == -1 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

pub struct Server {
    group: i32,
    signals: RawFd,
    stdin: Mutex<Option<ChildStdin>>,
    is_stopped: Mutex<bool>,
}

pub struct ServerOutput {
    pub reader: LineReader,
    pub exit: JoinHandle<Option<ExitStatus>>,
    // Keeps the pipe open while the reader uses its number.
    _stdout: ChildStdout,
}

impl Server {
    pub fn start(command: &[String], signals: RawFd) -> Result<(Arc<Self>, ServerOutput)> {
        let mut launch = Command::new(&command[0]);
        launch.args(&command[1..]).stdin(Stdio::piped()).stdout(Stdio::piped()).process_group(0);
        // The proxy blocks SIGTERM for itself, a child inherits that and ignores the stop.
        unsafe { launch.pre_exec(unblock_signals) };
        let mut child = launch.spawn()?;
        let stdout = child.stdout.take().expect("stdout is piped");
        let server = Arc::new(Self {
            group: child.id() as i32,
            signals,
            stdin: Mutex::new(child.stdin.take()),
            is_stopped: Mutex::new(false),
        });
        let dying_server = Arc::clone(&server);
        let exit = thread::spawn(move || {
            let status = child.wait().ok();
            // A helper it left behind would keep stdout open.
            dying_server.stop(STOP_TIMEOUT);
            status
        });
        let reader = LineReader::new(stdout.as_raw_fd());
        Ok((server, ServerOutput { reader, exit, _stdout: stdout }))
    }

    /// Stops waiting for a busy server on a signal (`Interrupted`) or the deadline (`TimedOut`).
    pub fn send(&self, line: &[u8], deadline: Option<Instant>) -> Result<()> {
        let mut stdin = self.stdin.lock().unwrap();
        let Some(stdin) = stdin.as_mut() else { return Err(ErrorKind::BrokenPipe.into()) };
        // A pipe that is ready takes this many bytes without waiting.
        for chunk in line.chunks(libc::PIPE_BUF) {
            let mut polls = [
                libc::pollfd { fd: stdin.as_raw_fd(), events: libc::POLLOUT, revents: 0 },
                libc::pollfd { fd: self.signals, events: libc::POLLIN, revents: 0 },
            ];
            match unsafe { libc::poll(polls.as_mut_ptr(), 2, wait_ms(deadline)) } {
                -1 => return Err(Error::last_os_error()),
                0 => return Err(ErrorKind::TimedOut.into()),
                _ => {}
            }
            if polls[1].revents != 0 {
                return Err(ErrorKind::Interrupted.into());
            }
            stdin.write_all(chunk)?;
        }
        Ok(())
    }

    /// npx and uvx start the real server as a child, so the whole group has to go.
    pub fn stop(&self, timeout: Duration) {
        // A send that hangs holds this lock, the kill below ends it.
        if let Ok(mut stdin) = self.stdin.try_lock() {
            stdin.take();
        }
        let mut is_stopped = self.is_stopped.lock().unwrap();
        if *is_stopped {
            return;
        }
        *is_stopped = true;
        unsafe { libc::killpg(self.group, libc::SIGTERM) };
        let deadline = Instant::now() + timeout;
        while unsafe { libc::killpg(self.group, 0) } == 0 {
            if Instant::now() > deadline {
                unsafe { libc::killpg(self.group, libc::SIGKILL) };
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}
