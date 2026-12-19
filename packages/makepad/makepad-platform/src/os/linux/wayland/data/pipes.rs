//! One poller for source and destination pipes. In particular, a paste from
//! our own selection has to make progress on *both* ends at the same time.

use crate::thread::SignalToUI;
use rustix::{
    buffer::spare_capacity,
    event::{poll, PollFd, PollFlags, Timespec},
    fs::{fcntl_getfl, fcntl_setfl, OFlags},
    io::{self, Errno},
    pipe::{pipe_with, PipeFlags},
};
use smallvec::SmallVec;
use std::{
    net::Shutdown,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wayland_client::{backend::WaylandError, protocol::wl_data_offer::WlDataOffer, Connection};

pub(super) const TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_PIPES: usize = 8;

type Reply = Box<dyn FnOnce(Result<Vec<u8>, String>) + Send>;

enum Direction {
    Read { bytes: Vec<u8>, limit: usize, reply: Reply },
    Write { bytes: Arc<Vec<u8>>, offset: usize },
}

struct Pipe {
    fd: OwnedFd,
    deadline: Instant,
    direction: Direction,
}

impl Pipe {
    fn flags(&self) -> PollFlags {
        match self.direction {
            Direction::Read { .. } => PollFlags::IN,
            Direction::Write { .. } => PollFlags::OUT,
        }
    }

    // One nonblocking operation per turn keeps a busy source from starving
    // the display, another client or the shutdown notification.
    fn step(&mut self) -> io::Result<bool> {
        match &mut self.direction {
            Direction::Read { bytes, limit, .. } => {
                if bytes.len() == *limit {
                    // Distinguish an exact-size selection from a truncated one
                    // without doubling the allocation just to observe EOF.
                    return match io::read(&self.fd, &mut [0u8; 1])? {
                        0 => Ok(true),
                        _ => Err(Errno::FBIG),
                    };
                }
                bytes.reserve(4096.min(*limit - bytes.len()));
                let n = io::read(&self.fd, spare_capacity(bytes))?;
                if bytes.len() > *limit {
                    return Err(Errno::FBIG);
                }
                Ok(n == 0)
            }
            Direction::Write { bytes, offset } => {
                *offset += io::write(&self.fd, &bytes[*offset..])?;
                Ok(*offset == bytes.len())
            }
        }
    }

    fn finish(self, result: Result<(), String>) {
        drop(self.fd);
        if let Direction::Read { bytes, reply, .. } = self.direction {
            reply(result.map(|()| bytes));
        }
    }
}

pub(super) struct Pump {
    jobs: SyncSender<Pipe>,
    wake: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Pump {
    pub(super) fn new(conn: Connection) -> std::io::Result<Self> {
        let (wake, receiver) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        receiver.set_nonblocking(true)?;
        let (jobs, incoming) = mpsc::sync_channel(MAX_PIPES);
        let thread = thread::Builder::new()
            .name("wayland-data".into())
            .spawn(move || run(conn, receiver, incoming))?;
        Ok(Self { jobs, wake, thread: Some(thread) })
    }

    pub(super) fn wake(&self) {
        // EAGAIN means a wake is already pending.
        let _ = io::retry_on_intr(|| io::write(&self.wake, &[1]));
    }

    fn submit(&self, fd: OwnedFd, direction: Direction) {
        let job = Pipe { fd, direction, deadline: Instant::now() + TIMEOUT };
        match self.jobs.try_send(job) {
            Ok(()) => self.wake(),
            Err(mpsc::TrySendError::Full(job)) => {
                job.finish(Err("Too many Wayland transfers".into()))
            }
            Err(mpsc::TrySendError::Disconnected(job)) => {
                job.finish(Err("Wayland display disconnected".into()))
            }
        }
    }

    pub(super) fn receive(&self, offer: &WlDataOffer, mime: String, limit: usize, reply: Reply) {
        // Keep the source's end blocking: senders may rely on write_all.
        let pipe = pipe_with(PipeFlags::CLOEXEC).and_then(|(read, write)| {
            nonblocking(&read)?;
            Ok((read, write))
        });
        match pipe {
            Ok((read, write)) => {
                offer.receive(mime, write.as_fd());
                self.submit(read, Direction::Read { bytes: Vec::new(), limit, reply });
            }
            Err(e) => reply(Err(e.to_string())),
        }
    }

    pub(super) fn send(&self, fd: OwnedFd, bytes: Arc<Vec<u8>>) {
        if nonblocking(&fd).is_ok() {
            self.submit(fd, Direction::Write { bytes, offset: 0 });
        }
    }
}

fn nonblocking(fd: &OwnedFd) -> io::Result<()> {
    fcntl_setfl(fd, fcntl_getfl(fd)? | OFlags::NONBLOCK)
}

impl Drop for Pump {
    fn drop(&mut self) {
        let _ = self.wake.shutdown(Shutdown::Both);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(conn: Connection, wake: UnixStream, incoming: Receiver<Pipe>) {
    let mut pipes: SmallVec<[Pipe; MAX_PIPES]> = SmallVec::new();
    loop {
        // libwayland coordinates readers via prepare_read. Never dispatch
        // here: winit owns its queue, and only the UI may touch wl_surfaces.
        // Once our queue has pending events, wait for Data::drain's ack
        // instead of spinning on prepare_read or stealing winit's wake.
        let guard = conn.prepare_read();
        let mut fds: SmallVec<[PollFd<'_>; 16]> = SmallVec::new();
        fds.push(PollFd::new(&wake, PollFlags::IN));
        for pipe in &pipes {
            fds.push(PollFd::new(&pipe.fd, pipe.flags()));
        }
        if guard.is_some() {
            fds.push(PollFd::new(&conn, PollFlags::IN));
        } else {
            SignalToUI::set_ui_signal();
        }
        let timeout = pipes
            .iter()
            .map(|p| p.deadline)
            .min()
            .map(|t| Timespec::try_from(t.saturating_duration_since(Instant::now())).unwrap());
        match poll(&mut fds, timeout.as_ref()) {
            Err(Errno::INTR) => continue,
            Err(_) => break,
            Ok(_) => {}
        }
        if let Some(guard) = guard {
            let display = fds.last().unwrap().revents();
            if display.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
                break;
            }
            if display.contains(PollFlags::IN) {
                match guard.read_without_dispatch() {
                    Ok(()) => {}
                    Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
            }
        }
        let notified = !fds[0].revents().is_empty();
        let mut ready = [false; MAX_PIPES];
        for (slot, fd) in ready.iter_mut().zip(&fds[1..]) {
            *slot = !fd.revents().is_empty();
        }
        drop(fds);
        if notified {
            match io::retry_on_intr(|| io::read(&wake, &mut [0u8; 256])) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let now = Instant::now();
        for index in (0..pipes.len()).rev() {
            let pipe = &mut pipes[index];
            let result = if now >= pipe.deadline {
                Err("Wayland transfer timed out".into())
            } else if ready[index] {
                match pipe.step() {
                    Ok(false) | Err(Errno::AGAIN | Errno::INTR) => continue,
                    Ok(true) => Ok(()),
                    Err(e) => Err(e.to_string()),
                }
            } else {
                continue;
            };
            pipes.swap_remove(index).finish(result);
        }
        for pipe in incoming.try_iter() {
            if pipes.len() == MAX_PIPES {
                pipe.finish(Err("Too many Wayland transfers".into()));
            } else {
                pipes.push(pipe);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_selection_fails_instead_of_pasting_a_prefix() {
        let (fd, write) = pipe_with(PipeFlags::CLOEXEC).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut input = Pipe {
            fd,
            deadline: Instant::now() + TIMEOUT,
            direction: Direction::Read {
                bytes: Vec::new(),
                limit: 4,
                reply: Box::new(move |r| tx.send(r).unwrap()),
            },
        };
        io::write(&write, b"123").unwrap();
        assert!(!input.step().unwrap());
        io::write(&write, b"45").unwrap();
        drop(write);
        let error = loop {
            match input.step() {
                Ok(false) => continue,
                Ok(true) => panic!("accepted a truncated selection"),
                Err(e) => break e,
            }
        };
        input.finish(Err(error.to_string()));
        assert!(rx.recv().unwrap().is_err());
    }

    #[test]
    fn self_paste_larger_than_pipe_capacity_drains_through_eof() {
        let (read, write) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).unwrap();
        let bytes = Arc::new("한글".repeat(32768).into_bytes());
        let (tx, rx) = mpsc::channel();
        let mut input = Pipe {
            fd: read,
            deadline: Instant::now() + TIMEOUT,
            direction: Direction::Read {
                bytes: Vec::new(),
                limit: bytes.len(),
                reply: Box::new(move |r| tx.send(r).unwrap()),
            },
        };
        let mut output = Pipe {
            fd: write,
            deadline: Instant::now() + TIMEOUT,
            direction: Direction::Write { bytes: bytes.clone(), offset: 0 },
        };
        loop {
            match output.step() {
                Ok(true) => break,
                Ok(false) | Err(Errno::AGAIN) => assert!(!input.step().unwrap()),
                Err(e) => panic!("{e}"),
            }
        }
        drop(output);
        while !input.step().unwrap() {}
        input.finish(Ok(()));
        assert_eq!(&rx.recv().unwrap().unwrap(), bytes.as_ref());
    }
}
