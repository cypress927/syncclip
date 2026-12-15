//! A demand-driven file shared by stream readers and both progress surfaces.
//! Clone the session handle, never create a job per stream or window.
use crate::cache::Cache;
use crate::transfers::{Access, Control, FileVersion, State, Transfers};
use std::fs::File;
use std::io::{self, ErrorKind, Read as _, Seek, SeekFrom};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub state: State,
    pub done: u64,
    pub total: u64,
    pub cancelled: bool,
}

struct Task {
    jobs: Transfers,
    access: Option<Access>,
    cancelled: bool,
    producer: Arc<Mutex<()>>,
    shutdown: bool,
}

type Source = dyn Fn(u64, &mut [u8]) -> io::Result<()> + Send + Sync;
struct Shared {
    file: FileVersion,
    source: Box<Source>,
    task: Mutex<Task>,
    changed: Condvar,
}

#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
    // The producer lock also identifies a stream generation. A cancelled
    // callback can finish late without stalling the next paste.
    producer: Arc<Mutex<()>>,
}

impl Session {
    pub fn new(
        cache: Cache,
        file: FileVersion,
        source: impl Fn(u64, &mut [u8]) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        let producer = Arc::new(Mutex::new(()));
        Self {
            producer: producer.clone(),
            shared: Arc::new(Shared {
                file,
                source: Box::new(source),
                task: Mutex::new(Task {
                    jobs: Transfers::new(cache),
                    access: None,
                    cancelled: false,
                    producer,
                    shutdown: false,
                }),
                changed: Condvar::new(),
            }),
        }
    }

    /// Bind a new destination to the current generation without starting I/O.
    /// An IStream clone keeps its existing generation; only GetData opens a new one.
    pub fn open_reader(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            producer: self.shared.task.lock().unwrap().producer.clone(),
        }
    }

    fn current(&self, task: &Task) -> bool {
        !task.shutdown && Arc::ptr_eq(&self.producer, &task.producer)
    }

    pub fn progress(&self) -> io::Result<Progress> {
        let shared = &self.shared;
        let task = shared.task.lock().unwrap();
        let total = shared.file.size;
        let (state, done) = match task.access {
            Some(Access::Local(_)) => (State::Cached, total),
            None => (State::Remote, 0),
            Some(_) => task.jobs.status(shared.file)?,
        };
        Ok(Progress {
            state,
            done,
            total,
            cancelled: task.cancelled,
        })
    }

    /// Permanent stop for application exit. Wake paused readers before joining
    /// their threads; even a later GetData cannot create a new transfer.
    pub fn shutdown(&self) -> io::Result<()> {
        let mut task = self.shared.task.lock().unwrap();
        task.shutdown = true;
        self.cancel_locked(&mut task)
    }

    /// End this process's readers without discarding a resumable prefix.
    /// The owner persists running/paused intent before dropping the session.
    pub fn suspend(&self) {
        let mut task = self.shared.task.lock().unwrap();
        task.shutdown = true;
        self.shared.changed.notify_all();
    }

    /// Return the verified cache path only after the last block was committed.
    pub fn local_path(&self) -> Option<std::path::PathBuf> {
        match self.shared.task.lock().unwrap().access.as_ref() {
            Some(Access::Local(path)) => Some(path.clone()),
            _ => None,
        }
    }

    /// An asynchronous destination may report cancellation long after a
    /// replacement paste has started. Only affect the reader's own transfer.
    pub fn cancel_reader(&self) -> io::Result<()> {
        let mut task = self.shared.task.lock().unwrap();
        if self.current(&task) {
            self.cancel_locked(&mut task)?;
        }
        Ok(())
    }

    fn cancel_locked(&self, task: &mut Task) -> io::Result<()> {
        let shared = &self.shared;
        if task.cancelled || matches!(task.access, Some(Access::Local(_))) {
            return Ok(());
        }
        task.producer = Arc::new(Mutex::new(()));
        task.cancelled = true;
        shared.changed.notify_all();
        if task.access.take().is_some() {
            task.jobs.cancel(shared.file)?;
        }
        Ok(())
    }

    /// Commands are explicit, never toggles. Duplicate UI events are harmless.
    pub fn control(&self, command: Control) -> io::Result<()> {
        let shared = &self.shared;
        let mut task = shared.task.lock().unwrap();
        let file = shared.file;
        if task.shutdown || matches!(task.access, Some(Access::Local(_))) {
            return Ok(());
        }
        match command {
            Control::Cancel => return self.cancel_locked(&mut task),
            Control::Pause if task.access.is_some() => {
                task.jobs.pause(file)?;
                task.access = Some(Access::Pending(State::Paused));
            }
            Control::Resume if task.access == Some(Access::Pending(State::Paused)) => {
                task.access = Some(task.jobs.resume(file)?);
            }
            Control::Pull if task.access.is_none() => {
                task.access = Some(task.jobs.request(file)?);
                task.cancelled = false;
            }
            _ => return Ok(()),
        }
        shared.changed.notify_all();
        Ok(())
    }

    /// A copy destination asks for a byte range. No reads means no prefetch.
    /// A paused read sleeps until resumed or cancelled by either UI.
    pub fn read_at(&self, offset: u64, out: &mut [u8]) -> io::Result<usize> {
        let shared = &self.shared;
        let count = shared
            .file
            .size
            .saturating_sub(offset)
            .min(out.len() as u64) as usize;
        let _producer = self.producer.lock().unwrap();
        let mut task = shared.task.lock().unwrap();
        // The generation check and first request must be atomic with cancellation.
        if !self.current(&task) {
            return Err(ErrorKind::Interrupted.into());
        }
        if count == 0 && shared.file.size != 0 {
            return Ok(0);
        }
        if task.access.is_none() {
            task.access = Some(task.jobs.request(shared.file)?);
            task.cancelled = false;
        }
        let mut failures = 0;
        loop {
            if !self.current(&task) {
                return Err(ErrorKind::Interrupted.into());
            }
            let read = match task.access.as_ref() {
                None => return Err(ErrorKind::Interrupted.into()),
                Some(Access::Local(path)) => {
                    let mut file = File::open(path)?;
                    drop(task);
                    file.seek(SeekFrom::Start(offset))?;
                    file.read_exact(&mut out[..count])?;
                    return Ok(count);
                }
                Some(Access::Pending(_)) => {
                    task = shared.changed.wait(task).unwrap();
                    continue;
                }
                Some(Access::Read(read)) => *read,
            };
            let end = offset + count as u64;
            if read.offset() >= end {
                task.jobs.read_prefix(read, offset, &mut out[..count])?;
                return Ok(count);
            }
            let len = (end - read.offset()).min(64 * 1024) as usize;
            drop(task);
            let mut bytes = vec![0; len];
            let result = (shared.source)(read.offset(), &mut bytes);
            task = shared.task.lock().unwrap();
            // Cancellation or pause invalidates the outstanding ticket.
            if !self.current(&task) || task.access != Some(Access::Read(read)) {
                continue;
            }
            if let Err(error) = result {
                if !matches!(
                    error.kind(),
                    ErrorKind::TimedOut
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::NotConnected
                        | ErrorKind::BrokenPipe
                        | ErrorKind::ConnectionRefused
                        | ErrorKind::UnexpectedEof
                ) {
                    task.jobs.detach(read)?;
                    task.access = None;
                    return Err(error);
                }
                // The provider can reopen its connection at the next call. A
                // user pause or cancel interrupts the backoff immediately.
                task.jobs.disconnected(read)?;
                let waiting = Access::Pending(State::WaitingForSource);
                task.access = Some(waiting);
                let delay = Duration::from_millis(250 << failures.min(4));
                failures = (failures + 1).min(4);
                let (guard, _) = shared
                    .changed
                    .wait_timeout_while(task, delay, |job| {
                        self.current(job)
                            && job.access == Some(Access::Pending(State::WaitingForSource))
                    })
                    .unwrap();
                task = guard;
                if self.current(&task)
                    && task.access == Some(Access::Pending(State::WaitingForSource))
                {
                    task.access = Some(task.jobs.reconnected(shared.file)?);
                }
                continue;
            }
            failures = 0;
            match task.jobs.receive(read, &bytes) {
                Ok(next) => task.access = Some(next),
                Err(e) => {
                    task.access = None;
                    let _ = task.jobs.cancel(shared.file);
                    return Err(e);
                }
            }
        }
    }
}
