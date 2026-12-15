//! One file version, one producer, one progress surface for every consumer.
use crate::{history::FileInfo, pause::Paused};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::SystemTime,
};
use syncclip_core::{
    cache::{Cache, Digest},
    lan::Network,
    session::{Progress, Session},
    transfers::{Control, FileVersion, State},
};
use syncclip_windows::progress::{DialogStatus, ProgressDialog};

pub fn active(state: State) -> bool {
    matches!(
        state,
        State::Running | State::Paused | State::WaitingForSource
    )
}
type Sources = Arc<Mutex<Vec<(String, String)>>>;
struct Job {
    sources: Sources,
    session: Session,
    name: String,
    len: u64,
    worker: Option<thread::JoinHandle<io::Result<()>>>,
    error: Arc<Mutex<Option<String>>>,
    dialog: Option<ProgressDialog>,
    paused: Option<Paused>,
    last: DialogStatus,
    suppress_ui: bool,
    ready: Option<(PathBuf, SystemTime)>,
}

pub struct Jobs {
    pub root: PathBuf,
    net: Network,
    group: String,
    jobs: HashMap<Digest, Job>,
}
fn remote(
    net: &Network,
    sources: &Sources,
    key: Digest,
    pos: u64,
    buf: &mut [u8],
) -> io::Result<()> {
    let choices = sources.lock().unwrap().clone();
    let mut failure = io::Error::from(io::ErrorKind::NotFound);
    for (group, id) in choices {
        match net.read_from_group(&group, &id, key, pos, buf) {
            Ok(()) => return Ok(()),
            Err(e) => failure = e,
        }
    }
    Err(failure)
}
fn stamp(path: &Path, size: u64) -> io::Result<SystemTime> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() != size {
        return Err(io::ErrorKind::InvalidData.into());
    }
    meta.modified()
}

// Only remove named cache links that still identify the original blob.
// Comparing names or timestamps alone could delete a user's replacement.
fn same_file(a: &Path, b: &Path) -> bool {
    use std::{fs::File, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    fn identity(path: &Path) -> Option<(u32, u32, u32)> {
        if !fs::symlink_metadata(path).ok()?.is_file() {
            return None;
        }
        let file = File::open(path).ok()?;
        let mut data = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file handle stays open, and data is writable.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut data) } == 0 {
            return None;
        }
        Some((
            data.dwVolumeSerialNumber,
            data.nFileIndexHigh,
            data.nFileIndexLow,
        ))
    }
    identity(a).is_some_and(|id| identity(b) == Some(id))
}

impl Job {
    fn new(root: &Path, net: Network, info: &FileInfo) -> io::Result<Self> {
        let sources = Sources::default();
        let peers = sources.clone();
        let key = info.digest;
        let cache = Cache::named(root, key, &info.name)?;
        let ready = cache
            .cached(&key)?
            .and_then(|path| stamp(&path, info.size).ok().map(|t| (path, t)));
        let error: Arc<Mutex<Option<String>>> = Arc::default();
        let err = error.clone();
        let session = Session::new(
            cache,
            FileVersion {
                size: info.size,
                digest: key,
            },
            move |pos, out| {
                let result = remote(&net, &peers, key, pos, out);
                *err.lock().unwrap() = match &result {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        Some("来源文件已变更或停止共享".into())
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        Some(e.to_string())
                    }
                    _ => None,
                };
                result
            },
        );
        Ok(Self {
            sources,
            session,
            name: info.name.clone(),
            len: info.size,
            worker: None,
            error,
            dialog: None,
            paused: None,
            last: DialogStatus::Running,
            suppress_ui: false,
            ready,
        })
    }
    fn progress(&self) -> io::Result<Progress> {
        if self.ready.is_some() {
            return Ok(Progress {
                done: self.len,
                total: self.len,
                state: State::Cached,
                cancelled: false,
            });
        }
        self.session.progress()
    }
    fn pull(&mut self, paused: bool) -> io::Result<()> {
        if self.ready.is_some() || self.worker.is_some() {
            return Ok(());
        }
        *self.error.lock().unwrap() = None;
        self.session.control(Control::Pull)?;
        if paused {
            self.session.control(Control::Pause)?;
        }
        let stream = self.session.open_reader();
        let len = self.len;
        // Request just the final byte. Session fills the missing prefix once,
        // sharing any blocks already requested by an OLE stream.
        self.worker = Some(thread::spawn(move || {
            stream
                .read_at(len.saturating_sub(1), &mut [0u8; 1])
                .map(|_| ())
        }));
        Ok(())
    }
    fn update(&mut self) -> io::Result<Progress> {
        if self.worker.as_ref().is_some_and(|w| w.is_finished()) {
            let result = self
                .worker
                .take()
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("读取线程异常")));
            if let Err(e) = result
                && e.kind() != io::ErrorKind::Interrupted
            {
                *self.error.lock().unwrap() = Some(format!("拉取失败 · {e}"));
            }
        }
        let mut action = self.paused.as_ref().and_then(Paused::command);
        if let Some(dialog) = &self.dialog {
            let now = dialog.status().map_err(io::Error::other)?;
            action = self.last.change_to(now);
            self.last = now;
        }
        if let Some(command) = action {
            self.session.control(command)?;
        }
        let p = self.progress()?;
        if p.state == State::Cached
            && self.ready.is_none()
            && let Some(path) = self.session.local_path()
        {
            self.ready = Some((path.clone(), stamp(&path, self.len)?));
            *self.error.lock().unwrap() = None;
        }
        if !active(p.state) {
            self.dialog = None;
            self.paused = None;
            self.last = DialogStatus::Running;
            self.suppress_ui = false;
        } else if !self.suppress_ui {
            if p.state == State::Paused
                && (self.dialog.is_none() || self.last != DialogStatus::Paused)
            {
                self.dialog = None;
                if self.paused.is_none() {
                    self.paused = Some(Paused::new(&self.name, p)?);
                }
            } else {
                self.paused = None;
                if p.state != State::Paused && self.last == DialogStatus::Paused {
                    self.dialog = None;
                }
                if let Some(shell) = &self.dialog {
                    shell.update(p.done, p.total).map_err(io::Error::other)?;
                } else {
                    self.dialog =
                        Some(ProgressDialog::start(p.done, p.total).map_err(io::Error::other)?);
                    self.last = DialogStatus::Running;
                }
            }
        }
        Ok(p)
    }
}

impl Jobs {
    pub fn new(root: PathBuf, net: Network, group: String) -> Self {
        Self {
            root,
            net,
            group,
            jobs: HashMap::new(),
        }
    }
    pub fn register(&mut self, info: &FileInfo, peer: &str, group: &str) -> io::Result<()> {
        if !self.jobs.contains_key(&info.digest) {
            let job = Job::new(&self.root, self.net.clone(), info)?;
            self.jobs.insert(info.digest, job);
        }
        let job = self.jobs.get_mut(&info.digest).unwrap();
        if job.len != info.size {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "文件版本冲突"));
        }
        if group == self.group {
            let mut ids = job.sources.lock().unwrap();
            if !ids.iter().any(|(_, p)| p == peer) {
                ids.push((group.to_owned(), peer.to_owned()));
            }
        }
        Ok(())
    }
    pub fn switch(&mut self, group: &str) {
        self.group = group.to_owned();
        for job in self.jobs.values_mut() {
            if job.ready.is_none() {
                let _ = job.session.control(Control::Cancel);
            }
            job.sources.lock().unwrap().clear();
        }
    }
    pub fn control(&mut self, key: &Digest, cmd: Control) -> io::Result<()> {
        let job = self.jobs.get_mut(key).ok_or(io::ErrorKind::NotFound)?;
        if cmd == Control::Pull {
            if job.sources.lock().unwrap().is_empty() {
                return Err(io::Error::other("该文件属于其他群组"));
            }
            if job.progress()?.state == State::Remote {
                job.pull(false)?;
            }
            return Ok(());
        }
        if cmd == Control::Resume {
            job.suppress_ui = false;
        }
        job.session.control(cmd)
    }
    pub fn restore(&mut self, jobs: &HashMap<String, bool>) -> io::Result<()> {
        for (digest, job) in &mut self.jobs {
            if let Some(paused) = jobs.get(&hex::encode(digest))
                && !job.sources.lock().unwrap().is_empty()
            {
                job.pull(*paused)?;
                if *paused {
                    job.suppress_ui = true;
                }
            }
        }
        Ok(())
    }
    pub fn inspect(&self, key: &Digest) -> io::Result<(Progress, Option<String>)> {
        let job = self.jobs.get(key).ok_or(io::ErrorKind::NotFound)?;
        let mut error = job.error.lock().unwrap().clone();
        if job.sources.lock().unwrap().is_empty() && job.ready.is_none() {
            error = Some("已退出来源群组".into());
        }
        Ok((job.progress()?, error))
    }
    pub fn session(&self, key: &Digest) -> io::Result<Session> {
        let job = self.jobs.get(key).ok_or(io::ErrorKind::NotFound)?;
        if job.ready.is_none() && job.sources.lock().unwrap().is_empty() {
            return Err(io::Error::other("来源群组已退出"));
        }
        Ok(job.session.clone())
    }
    pub fn tick(&mut self) -> io::Result<HashMap<String, bool>> {
        let mut live = HashMap::new();
        for (digest, job) in &mut self.jobs {
            let p = match job.update() {
                Ok(p) => p,
                Err(e) => {
                    job.dialog = None;
                    job.paused = None;
                    job.suppress_ui = true;
                    return Err(e);
                }
            };
            if active(p.state) {
                live.insert(hex::encode(digest), p.state == State::Paused);
            }
        }
        Ok(live)
    }
    pub fn cached_bytes(&self) -> u64 {
        self.jobs
            .values()
            .filter_map(|j| j.progress().ok())
            .map(|p| p.done)
            .fold(0, u64::saturating_add)
    }
    pub fn suspend(&self) {
        for job in self.jobs.values() {
            job.session.suspend();
        }
    }
    pub fn retain(&mut self, keep: &[Digest]) -> io::Result<()> {
        for (k, j) in &self.jobs {
            if !keep.contains(k) {
                j.session.shutdown()?;
            }
        }
        self.jobs.retain(|k, _| keep.contains(k));
        Cache::open(&self.root)?.retain(keep)
    }
    pub fn ready(&self, key: &Digest) -> bool {
        self.jobs.get(key).is_some_and(|job| job.ready.is_some())
    }
    /// External changes to the blob invalidate even previously opened readers.
    pub fn recheck(&mut self, info: &FileInfo) -> io::Result<()> {
        let Some(job) = self.jobs.get(&info.digest) else {
            return Ok(());
        };
        if let Some((path, time)) = &job.ready
            && stamp(path, job.len).ok() != Some(*time)
        {
            job.session.suspend();
            let other = Job::new(&self.root, self.net.clone(), info)?;
            *other.sources.lock().unwrap() = job.sources.lock().unwrap().clone();
            self.jobs.insert(info.digest, other);
        }
        Ok(())
    }

    /// Only aliases of the same content under different names need a hard link.
    pub fn local(&self, info: &FileInfo) -> io::Result<PathBuf> {
        let (source, _) = self
            .jobs
            .get(&info.digest)
            .and_then(|j| j.ready.as_ref())
            .ok_or(io::ErrorKind::NotFound)?;
        if source.file_name().is_some_and(|n| n == info.name.as_str()) {
            return Ok(self.root.join(hex::encode(info.digest)).join(&info.name));
        }
        let folder = self.root.join(hex::encode(info.digest));
        fs::create_dir_all(&folder)?;
        if !fs::symlink_metadata(&folder)?.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let path = folder.join(&info.name);
        if !same_file(source, &path) {
            if path.try_exists()? {
                return Err(io::Error::other("缓存目录有同名文件，已保留原文件"));
            }
            fs::hard_link(source, &path)?;
        }
        Ok(path)
    }
    pub fn remove_link(&self, info: &FileInfo) -> io::Result<()> {
        let folder = self.root.join(hex::encode(info.digest));
        if !fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
            return Ok(());
        }
        let path = folder.join(&info.name);
        let Some((blob, _)) = self.jobs.get(&info.digest).and_then(|j| j.ready.as_ref()) else {
            return Ok(());
        };
        if blob.file_name() != path.file_name() && same_file(blob, &path) {
            fs::remove_file(path)?;
            let _ = fs::remove_dir(folder);
        }
        Ok(())
    }
}
