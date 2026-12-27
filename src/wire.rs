use std::{
    io::{self, IoSlice, Write},
    os::fd::{AsRawFd, BorrowedFd, RawFd},
    time::{Duration, Instant},
};

const SMALL: usize = 16 * 1024;
/// Ends a connection that never sends a newline before it exhausts memory.
const LONGEST: usize = 256 * 1024 * 1024;
const SOCKET_BUFFER: libc::c_int = 64 * 1024;

/// Splits a byte stream into newline-delimited messages without rescanning or copying large ones.
#[derive(Default)]
pub struct Lines {
    buffer: Vec<u8>,
    start: usize,
    scanned: usize,
}

impl Lines {
    /// Reads once from `fd`. Returns 0 at end of file.
    pub fn fill(&mut self, fd: BorrowedFd) -> io::Result<usize> {
        self.receive(|pointer, length| unsafe { libc::read(fd.as_raw_fd(), pointer, length) })
    }

    /// Like [`Lines::fill`] for a socket, but fails with `WouldBlock` when no bytes wait.
    pub fn fill_waiting(&mut self, socket: BorrowedFd) -> io::Result<usize> {
        self.receive(|pointer, length| unsafe {
            libc::recv(socket.as_raw_fd(), pointer, length, libc::MSG_DONTWAIT)
        })
    }

    fn receive(&mut self, read: impl Fn(*mut libc::c_void, usize) -> isize) -> io::Result<usize> {
        if self.start > 0 {
            self.buffer.drain(..self.start);
            self.scanned -= self.start;
            self.start = 0;
        }
        if self.buffer.len() > LONGEST {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Reads fill the whole buffer before it doubles.
        if self.buffer.len() == self.buffer.capacity() {
            self.buffer.reserve_exact(self.buffer.len().max(SMALL));
        }
        let spare = self.buffer.spare_capacity_mut();
        loop {
            let count = read(spare.as_mut_ptr().cast(), spare.len());
            if count >= 0 {
                let count = count as usize;
                // SAFETY: the kernel initialized `count` bytes of the spare capacity.
                unsafe { self.buffer.set_len(self.buffer.len() + count) };
                return Ok(count);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// Moves the next complete line, without its newline, into `line`.
    pub fn pop(&mut self, line: &mut Vec<u8>) -> bool {
        let Some(offset) = memchr::memchr(b'\n', &self.buffer[self.scanned..]) else {
            self.scanned = self.buffer.len();
            return false;
        };
        let end = self.scanned + offset;
        line.clear();
        if self.start == 0 && end + 1 == self.buffer.len() && end > SMALL {
            self.buffer.pop();
            std::mem::swap(&mut self.buffer, line);
        } else {
            line.extend_from_slice(&self.buffer[self.start..end]);
        }
        self.start = end + 1;
        self.scanned = self.start;
        if self.start >= self.buffer.len() {
            self.buffer.clear();
            self.buffer.shrink_to(SMALL);
            self.start = 0;
            self.scanned = 0;
        }
        true
    }

    /// Complete lines that contain `text` and wait behind the current one.
    pub fn waiting(&self, text: &[u8]) -> impl Iterator<Item = &[u8]> {
        let waiting = &self.buffer[self.start..];
        // One search over everything keeps a long pipeline cheap.
        let found = memchr::memmem::find(waiting, text).is_some();
        waiting[..if found { waiting.len() } else { 0 }]
            .split_inclusive(|byte| *byte == b'\n')
            .filter(|line| line.ends_with(b"\n"))
    }
}

/// Waits for events and returns them in order, or `None` when `deadline` passes.
pub fn poll<const N: usize>(
    interests: [(RawFd, i16); N],
    deadline: Option<Instant>,
) -> io::Result<Option<[i16; N]>> {
    let mut fds = interests.map(|(fd, events)| libc::pollfd {
        fd,
        events,
        revents: 0,
    });
    loop {
        let timeout = deadline.map_or(-1, |at| {
            let left = at.saturating_duration_since(Instant::now());
            left.saturating_add(Duration::from_micros(999))
                .as_millis()
                .min(i32::MAX as u128) as i32
        });
        match unsafe { libc::poll(fds.as_mut_ptr(), N as libc::nfds_t, timeout) } {
            0 => return Ok(None),
            count if count > 0 => return Ok(Some(fds.map(|fd| fd.revents))),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// Empties a reused buffer and gives back the memory of a large message.
pub fn recycle(line: &mut Vec<u8>) {
    line.clear();
    line.shrink_to(SMALL);
}

/// Writes all parts with as few system calls as the socket allows and without joining them first.
pub fn write_parts<const N: usize>(mut to: impl Write, parts: [&[u8]; N]) -> io::Result<()> {
    let mut slices = parts.map(IoSlice::new);
    let mut slices = &mut slices[..];
    IoSlice::advance_slices(&mut slices, 0);
    while !slices.is_empty() {
        match to.write_vectored(slices) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => IoSlice::advance_slices(&mut slices, count),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Whether the other side is gone completely. A side that only finished sending still counts as present.
pub fn hung_up(fd: BorrowedFd) -> bool {
    let events = poll([(fd.as_raw_fd(), libc::POLLOUT)], Some(Instant::now()));
    matches!(events, Ok(Some([event])) if event & (libc::POLLHUP | libc::POLLERR) != 0)
}

/// Grows the 8 KB default buffers of a Unix socket, which split large results into many wakeups.
pub fn widen(socket: BorrowedFd) {
    let size: libc::c_int = SOCKET_BUFFER;
    for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        // SAFETY: the option value is a live c_int of the stated size.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&raw const size).cast(),
                size_of_val(&size) as libc::socklen_t,
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{fd::AsFd, unix::net::UnixStream};

    #[test]
    fn lines_survive_any_chunk_boundary() {
        let (mut writer, reader) = UnixStream::pair().unwrap();
        let mut lines = Lines::default();
        let mut line = Vec::new();
        let mut seen = Vec::new();
        for chunk in ["a", "b\nc\n\nd", "e\n", "f\n"] {
            writer.write_all(chunk.as_bytes()).unwrap();
            lines.fill(reader.as_fd()).unwrap();
            while lines.pop(&mut line) {
                seen.push(String::from_utf8(line.clone()).unwrap());
            }
        }
        assert_eq!(seen, ["ab", "c", "", "de", "f"]);
    }
}
