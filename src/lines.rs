//! Reads whole lines from a pipe, with a timeout.

use std::io::{Error, Result};
use std::os::fd::RawFd;
use std::time::{Duration, Instant};

pub enum Line {
    Text(Vec<u8>),
    Closed,
    TimedOut,
    Other(RawFd),
}

/// The timeout for `poll`, no deadline means an endless wait.
pub fn wait_ms(deadline: Option<Instant>) -> i32 {
    let Some(deadline) = deadline else { return -1 };
    let left = deadline.saturating_duration_since(Instant::now());
    // Rounded up, or the last millisecond becomes a busy loop.
    left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32
}

pub struct LineReader {
    pipe: RawFd,
    buffer: Vec<u8>,
}

impl LineReader {
    pub fn new(pipe: RawFd) -> Self {
        Self { pipe, buffer: Vec::new() }
    }

    /// The wait also ends when one of `others` has something to read.
    pub fn read(&mut self, timeout: Option<Duration>, others: &[RawFd]) -> Result<Line> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let mut searched = 0;
        loop {
            if let Some(end) = self.buffer[searched..].iter().position(|byte| *byte == b'\n') {
                let rest = self.buffer.split_off(searched + end + 1);
                return Ok(Line::Text(std::mem::replace(&mut self.buffer, rest)));
            }
            searched = self.buffer.len();

            let mut polls = vec![libc::pollfd { fd: self.pipe, events: libc::POLLIN, revents: 0 }];
            for fd in others {
                polls.push(libc::pollfd { fd: *fd, events: libc::POLLIN, revents: 0 });
            }
            let count = polls.len() as libc::nfds_t;
            match unsafe { libc::poll(polls.as_mut_ptr(), count, wait_ms(deadline)) } {
                -1 => return Err(Error::last_os_error()),
                0 => return Ok(Line::TimedOut),
                _ => {}
            }
            if let Some(other) = polls[1..].iter().find(|poll| poll.revents != 0) {
                return Ok(Line::Other(other.fd));
            }

            let mut chunk = [0u8; 65536];
            match unsafe { libc::read(self.pipe, chunk.as_mut_ptr().cast(), chunk.len()) } {
                -1 => return Err(Error::last_os_error()),
                0 => return Ok(Line::Closed),
                size => self.buffer.extend_from_slice(&chunk[..size as usize]),
            }
        }
    }
}
