//! Manual pulls and clipboard reads both call request(). Only a new Read
//! authorizes fetching bytes. Destinations never own transfer state.
use crate::cache::{Cache, Digest, PartialFile};
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileVersion {
    pub digest: Digest,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Remote,
    Running,
    Paused,
    WaitingForSource,
    Cached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyAction {
    Reference,
    File,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Pull,
    Pause,
    Resume,
    Cancel,
}

impl State {
    pub fn copy_action(self) -> CopyAction {
        if self == Self::Cached {
            CopyAction::File
        } else {
            CopyAction::Reference
        }
    }

    pub fn controls(self) -> &'static [Control] {
        use Control::*;
        match self {
            Self::Remote => &[Pull],
            Self::Running | Self::WaitingForSource => &[Pause, Cancel],
            Self::Paused => &[Resume, Cancel],
            Self::Cached => &[],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Read {
    file: FileVersion,
    offset: u64,
    generation: u64,
}

impl Read {
    pub fn file(self) -> FileVersion {
        self.file
    }
    pub fn offset(self) -> u64 {
        self.offset
    }
}

#[derive(Debug, PartialEq, Eq)]
#[must_use = "a Read must be handed to the transport exactly once"]
pub enum Access {
    Local(PathBuf),
    Pending(State),
    Read(Read),
}

struct Job {
    partial: PartialFile,
    read: Read,
    state: State,
}

fn conflict() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "conflicting file size")
}

impl Job {
    fn check(&self, file: FileVersion) -> io::Result<()> {
        if self.read.file != file {
            return Err(conflict());
        }
        Ok(())
    }
}

pub struct Transfers {
    cache: Cache,
    jobs: HashMap<Digest, Job>,
    generation: u64,
}

#[derive(Clone, Copy, Debug)]
pub enum Clear {
    KeepJobs,
    CancelJobs,
}

impl Transfers {
    pub fn new(cache: Cache) -> Self {
        Self {
            cache,
            jobs: HashMap::new(),
            generation: 0,
        }
    }

    /// Querying state never starts a transfer.
    pub fn status(&self, file: FileVersion) -> io::Result<(State, u64)> {
        if let Some(job) = self.jobs.get(&file.digest) {
            job.check(file)?;
            return Ok((job.state, job.partial.offset()));
        }
        Ok(if self.local(file)?.is_some() {
            (State::Cached, file.size)
        } else {
            (State::Remote, 0)
        })
    }

    fn local(&self, file: FileVersion) -> io::Result<Option<PathBuf>> {
        let path = self.cache.cached(&file.digest)?;
        if let Some(ref path) = path
            && path.metadata()?.len() != file.size
        {
            return Err(conflict());
        }
        Ok(path)
    }

    pub fn request(&mut self, file: FileVersion) -> io::Result<Access> {
        if let Some(job) = self.jobs.get(&file.digest) {
            job.check(file)?;
            return Ok(Access::Pending(job.state));
        }
        if let Some(path) = self.local(file)? {
            return Ok(Access::Local(path));
        }
        let partial = self.cache.begin(file.digest, file.size)?;
        let offset = partial.offset();
        if offset == file.size {
            return partial.finish().map(Access::Local);
        }
        self.generation += 1;
        let read = Read {
            file,
            offset,
            generation: self.generation,
        };
        self.jobs.insert(
            file.digest,
            Job {
                partial,
                read,
                state: State::Running,
            },
        );
        Ok(Access::Read(read))
    }

    fn current(&mut self, read: Read) -> io::Result<&mut Job> {
        self.jobs
            .get_mut(&read.file.digest)
            .filter(|job| job.state == State::Running && job.read == read)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "stale read"))
    }

    pub(crate) fn read_prefix(&mut self, read: Read, pos: u64, out: &mut [u8]) -> io::Result<()> {
        self.current(read)?.partial.read_prefix(pos, out)
    }

    /// Late and duplicate chunks cannot change a new or paused transfer.
    pub fn receive(&mut self, read: Read, bytes: &[u8]) -> io::Result<Access> {
        let job = self.current(read)?;
        if bytes.is_empty() {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        job.partial.append(bytes)?;
        job.read.offset = job.partial.offset();
        if job.read.offset < read.file.size {
            return Ok(Access::Read(job.read));
        }
        let done = self.jobs.remove(&read.file.digest).expect("validated job");
        done.partial.finish().map(Access::Local)
    }

    pub fn disconnected(&mut self, read: Read) -> io::Result<()> {
        self.current(read)?.state = State::WaitingForSource;
        Ok(())
    }

    /// Release this writer after a source error, leaving its prefix for retry.
    pub(crate) fn detach(&mut self, read: Read) -> io::Result<()> {
        self.current(read)?;
        self.jobs.remove(&read.file.digest);
        Ok(())
    }

    pub fn pause(&mut self, file: FileVersion) -> io::Result<()> {
        let job = self.jobs.get_mut(&file.digest).ok_or(ErrorKind::NotFound)?;
        job.check(file)?;
        job.state = State::Paused;
        Ok(())
    }

    pub fn resume(&mut self, file: FileVersion) -> io::Result<Access> {
        self.wake(file, State::Paused)
    }

    pub fn reconnected(&mut self, file: FileVersion) -> io::Result<Access> {
        self.wake(file, State::WaitingForSource)
    }

    fn wake(&mut self, file: FileVersion, from: State) -> io::Result<Access> {
        let job = self.jobs.get_mut(&file.digest).ok_or(ErrorKind::NotFound)?;
        job.check(file)?;
        if job.state != from {
            return Ok(Access::Pending(job.state));
        }
        self.generation += 1;
        job.read.generation = self.generation;
        job.state = State::Running;
        Ok(Access::Read(job.read))
    }

    pub fn cancel(&mut self, file: FileVersion) -> io::Result<()> {
        self.jobs
            .get(&file.digest)
            .ok_or(ErrorKind::NotFound)?
            .check(file)?;
        self.jobs
            .remove(&file.digest)
            .expect("validated job")
            .partial
            .cancel()
    }

    pub fn clear(&mut self, policy: Clear) -> io::Result<()> {
        match policy {
            Clear::KeepJobs => self.cache.clear_completed(),
            Clear::CancelJobs => {
                self.jobs.clear();
                self.cache.clear()
            }
        }
    }
}
