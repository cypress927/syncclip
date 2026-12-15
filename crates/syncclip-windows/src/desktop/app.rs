//! Coordinates persistence, device events, the OS clipboard and a single
//! per-version transfer registry. No clipboard data passes through the UI.
use super::{
    history::{Body, History, Message, Record, Sources, atomic},
    jobs::{Jobs, active},
    model::{Action, FileView, Invitation, PeerView, RecordView, View},
    pause,
};
use chrono::{Local, Utc};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use syncclip_core::{
    cache::{Cache, Digest},
    lan::{Event as LanEvent, Network},
    session::Progress,
    transfers::State,
};
use syncclip_windows::clipboard::{Clipboard, Content, Event as ClipEvent, Output};

struct Entry {
    record: Record,
    view: RecordView,
}
impl Entry {
    fn new(r: Record) -> io::Result<Self> {
        let mut view = RecordView {
            id: r.id(),
            source: r.name.clone(),
            local: r.local,
            timestamp_ms: r.message.at,
            ..Default::default()
        };
        match &r.message.body {
            Body::Text(text) => view.text = Some(Arc::from(text.as_str())),
            Body::Image(_) => view.image = Some(r.message.image_preview()?.into()),
            Body::Files(files) => {
                for f in files {
                    view.files.push(FileView {
                        digest: f.digest,
                        available: true,
                        name: f.name.clone(),
                        progress: Progress {
                            done: 0,
                            total: f.size,
                            state: State::Remote,
                            cancelled: false,
                        },
                        thumbnail: (!f.preview.is_empty()).then(|| Arc::from(f.preview.as_slice())),
                        error: None,
                    });
                }
            }
        }
        Ok(Self { record: r, view })
    }
}

struct Input {
    content: Content,
    group: String,
    at: i64,
    revision: u64,
}
struct Ready {
    result: io::Result<Record>,
    revision: u64,
}

// The receiving device chooses when to write to its OS clipboard. Local
// captures arrive on a separate channel regardless of this setting.
trait ClipboardTarget {
    fn sequence(&self) -> u32;
    fn write(&mut self, output: Output, expected: Option<u32>) -> io::Result<()>;
    fn cancel_auto_writes(&mut self);
    fn clear(&self) -> io::Result<()>;
    fn shutdown(&self) -> io::Result<()>;
}

impl ClipboardTarget for Clipboard {
    fn sequence(&self) -> u32 {
        Clipboard::sequence()
    }
    fn write(&mut self, output: Output, expected: Option<u32>) -> io::Result<()> {
        Clipboard::write(self, output, expected)
    }
    fn cancel_auto_writes(&mut self) {
        Clipboard::cancel_auto_writes(self)
    }
    fn clear(&self) -> io::Result<()> {
        Clipboard::clear(self)
    }
    fn shutdown(&self) -> io::Result<()> {
        Clipboard::shutdown(self)
    }
}

struct Engine<C = Clipboard> {
    dir: PathBuf,
    sources: Sources,
    history: History,
    entries: Vec<Entry>,
    net: Network,
    lan: Receiver<LanEvent>,
    clip: C,
    captures: Receiver<ClipEvent>,
    prepare: Sender<Input>,
    prepared: Receiver<Ready>,
    revision: u64,
    jobs: Jobs,
    running: HashMap<String, bool>,
    view: View,
    last_seen: HashMap<String, String>,
    last_write: Option<String>,
    last_local: Option<Instant>,
    invitation_at: Option<Instant>,
    notice_id: u64,
    dirty: bool,
}
fn readable_cache(path: &Path) -> io::Result<()> {
    Cache::open(path)?;
    tempfile::NamedTempFile::new_in(path)?;
    Ok(())
}
fn local_path(entry: &Entry) -> io::Result<Vec<PathBuf>> {
    entry
        .record
        .origins
        .iter()
        .map(|o| {
            if o.valid() {
                Ok(o.path.clone())
            } else {
                Err(io::Error::other("源文件已变更，请重新复制"))
            }
        })
        .collect()
}
fn output(entry: &Entry, jobs: &mut Jobs, selected: Option<String>) -> io::Result<Output> {
    let record = &entry.record;
    match &record.message.body {
        Body::Text(text) => Ok(Output::Content(Content::Text(
            selected
                .filter(|s| !s.is_empty() && text.contains(s))
                .unwrap_or_else(|| text.clone()),
        ))),
        Body::Image(bytes) => Ok(Output::Content(Content::Image(bytes.clone()))),
        Body::Files(_) if record.local => Ok(Output::Content(Content::Files(local_path(entry)?))),
        Body::Files(files) => {
            for info in files {
                jobs.recheck(info)?;
            }
            if files.iter().all(|f| jobs.ready(&f.digest)) {
                // FAT or a directory without hard-link support can still
                // serve the verified cached bytes through a virtual stream.
                if let Ok(paths) = files
                    .iter()
                    .map(|f| jobs.local(f))
                    .collect::<io::Result<Vec<_>>>()
                {
                    return Ok(Output::Content(Content::Files(paths)));
                }
            }
            Ok(Output::Virtual(
                files
                    .iter()
                    .map(|f| Ok((f.name.clone(), jobs.session(&f.digest)?)))
                    .collect::<io::Result<_>>()?,
            ))
        }
    }
}
impl Engine {
    fn open(dir: PathBuf, cache: PathBuf) -> io::Result<Self> {
        let sources = Sources::default();
        let serve = sources.clone();
        let name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into());
        let network = Network::start(&dir.join("network"), name, move |group, key, pos, out| {
            serve.read(group, key, pos, out)
        })?;
        Self::with_services(dir, cache, sources, network, Clipboard::start()?)
    }
}

impl<C: ClipboardTarget> Engine<C> {
    fn with_services(
        dir: PathBuf,
        cache: PathBuf,
        sources: Sources,
        (net, lan): (Network, Receiver<LanEvent>),
        (clip, captures): (C, Receiver<ClipEvent>),
    ) -> io::Result<Self> {
        let cache = if readable_cache(&cache).is_ok() {
            cache
        } else {
            let other = dir.join("Files");
            readable_cache(&other)?;
            other
        };
        // Keep the existing preference across upgrades. It now gates writes only.
        let auto_apply = fs::read(dir.join("integration")).is_ok_and(|data| data == b"on");
        let history = History::open(&dir)?;
        let (past, rejected) = history.load()?;
        let snapshot = net.snapshot();
        let mut jobs = Jobs::new(cache.clone(), net.clone(), snapshot.group.clone());
        let mut entries = Vec::with_capacity(past.len());
        for record in past {
            if record.local {
                if record.source != snapshot.id {
                    continue;
                }
                if record.group == snapshot.group {
                    sources.add(&record);
                }
            } else {
                for f in record.message.files() {
                    jobs.register(f, &record.source, &record.group)?;
                }
            }
            entries.push(Entry::new(record)?);
        }
        let running: HashMap<String, bool> = fs::read(dir.join("active.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let restore = jobs.restore(&running);
        let (prepare, input) = mpsc::channel::<Input>();
        let (ready, prepared) = mpsc::channel();
        let id = snapshot.id;
        let device = snapshot.name;
        // Reading and hashing user-selected files never blocks the UI or
        // clipboard apartment. Preserve the order of local copy operations.
        thread::Builder::new()
            .name("SyncClip share".into())
            .spawn(move || {
                while let Ok(i) = input.recv() {
                    let result =
                        Message::prepare(i.content, i.at).map(|(message, origins)| Record {
                            group: i.group,
                            source: id.clone(),
                            name: device.clone(),
                            message,
                            origins,
                            local: true,
                        });
                    if ready
                        .send(Ready {
                            result,
                            revision: i.revision,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        let mut app = Self {
            dir,
            history,
            sources,
            entries,
            net,
            lan,
            clip,
            captures,
            prepare,
            prepared,
            revision: 0,
            jobs,
            running,
            view: View {
                auto_apply,
                group: snapshot.group,
                ..Default::default()
            },
            last_seen: HashMap::new(),
            last_write: None,
            last_local: None,
            invitation_at: None,
            notice_id: 0,
            dirty: true,
        };
        if rejected > 0 {
            app.notice(format!("{rejected} 条记录已损坏，原文件已保留"));
        }
        if cache.starts_with(&app.dir) {
            app.notice("程序目录不可写，已改用本机用户数据目录保存缓存");
        }
        if let Err(e) = restore {
            app.notice(format!("恢复任务失败 · {e}"));
        }
        Ok(app)
    }
    fn notice(&mut self, msg: impl Into<String>) {
        self.notice_id += 1;
        self.view.notice = Some((self.notice_id, msg.into()));
        self.dirty = true;
    }
    fn queue(&mut self, content: Content) -> io::Result<()> {
        self.last_local = Some(Instant::now());
        if matches!(content, Content::Files(_)) {
            self.notice("正在核对文件并生成分享记录");
        }
        self.prepare
            .send(Input {
                content,
                group: self.view.group.clone(),
                at: Utc::now().timestamp_millis(),
                revision: self.revision,
            })
            .map_err(|_| io::Error::other("无法准备本机内容"))
    }
    fn insert(&mut self, record: Record) -> io::Result<Option<String>> {
        let id = record.id();
        if self.entries.iter().any(|e| e.view.id == id) {
            return Ok(None);
        }
        let entry = Entry::new(record)?;
        if !entry.record.local {
            for f in entry.record.message.files() {
                self.jobs
                    .register(f, &entry.record.source, &entry.record.group)?;
            }
        }
        self.history.save(&entry.record)?;
        self.sources.add(&entry.record);
        let at = entry.record.message.at;
        let index = self.entries.partition_point(|e| e.record.message.at > at);
        self.entries.insert(index, entry);
        self.dirty = true;
        Ok(Some(id))
    }
    fn publish(&mut self, item: Ready) -> io::Result<()> {
        if item.revision != self.revision {
            return Ok(());
        }
        let r = item.result?;
        if r.group != self.view.group {
            return Ok(());
        }
        let data = r.message.encode()?;
        let is_file = !r.message.files().is_empty();
        if self.insert(r)?.is_some() {
            self.net.send_to_group(&self.view.group, data)?;
            if is_file {
                self.notice("已加入本机记录，已提交群组同步");
            }
        }
        Ok(())
    }
    fn write(
        &mut self,
        id: String,
        selected: Option<String>,
        expected: Option<u32>,
    ) -> io::Result<()> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.view.id == id)
            .ok_or(io::ErrorKind::NotFound)?;
        let data = output(entry, &mut self.jobs, selected)?;
        let reference = matches!(data, Output::Virtual(_));
        self.clip.write(data, expected)?;
        self.last_write = Some(id);
        if expected.is_none() {
            self.last_local = Some(Instant::now());
            self.notice(if reference {
                "已复制引用，粘贴时拉取"
            } else {
                "已复制"
            });
        }
        Ok(())
    }
    fn receive(&mut self, e: LanEvent) -> io::Result<()> {
        match e {
            LanEvent::Record {
                group,
                source,
                name,
                data,
                live,
            } => {
                if group != self.view.group {
                    return Ok(());
                }
                let expected = (live && self.view.auto_apply).then(|| self.clip.sequence());
                let mut message = Message::decode(&data)?;
                // Use reception time for live traffic. Clock skew on another
                // computer must not put an item above all future local copies.
                let now = Utc::now().timestamp_millis();
                if live || message.at > now {
                    message.at = now;
                }
                let record = Record {
                    source,
                    group,
                    name,
                    message,
                    origins: vec![],
                    local: false,
                };
                let id = self.insert(record)?;
                if let (Some(id), Some(sequence)) = (id, expected)
                    && self
                        .last_local
                        .is_none_or(|at| at.elapsed() > Duration::from_millis(450))
                {
                    self.write(id, None, Some(sequence))?;
                }
            }
            LanEvent::Invitation {
                token,
                name,
                addr,
                verify,
            } => {
                if self.view.invitation.is_some() {
                    self.net.approve(token, false)?;
                    return Ok(());
                }
                self.invitation_at = Some(Instant::now());
                self.view.invitation = Some(Invitation {
                    id: token.to_string(),
                    name,
                    address: addr.to_string(),
                    verification: verify,
                });
            }
            LanEvent::Verifying { name, addr, verify } => {
                self.view.joining = format!("请与 {name}（{addr}）核对 {verify}，等待对方确认");
            }
            LanEvent::Joined => {
                let group = self.net.snapshot().group;
                self.clip.cancel_auto_writes();
                self.revision += 1;
                self.jobs.switch(&group);
                self.sources.clear();
                for entry in self.entries.iter().filter(|e| e.record.group == group) {
                    let record = &entry.record;
                    if record.local {
                        self.sources.add(record);
                    } else {
                        for f in record.message.files() {
                            self.jobs.register(f, &record.source, &group)?;
                        }
                    }
                }
                self.view.group = group;
                self.view.invitation = None;
                self.view.joining.clear();
                self.last_seen.clear();
                self.notice("已切换群组，已有记录仍保留在本机");
            }
            LanEvent::Error(text) => {
                self.view.joining.clear();
                self.notice(text);
            }
        }
        self.dirty = true;
        Ok(())
    }
    fn action(&mut self, a: Action) -> io::Result<()> {
        match a {
            Action::Exit => {}
            Action::ShareFiles(paths) => self.queue(Content::Files(paths))?,
            Action::Copy(id, selection) => self.write(id, selection, None)?,
            Action::Transfer(id, index, command) => {
                let entry = self
                    .entries
                    .iter()
                    .find(|e| e.view.id == id)
                    .ok_or(io::ErrorKind::NotFound)?;
                if entry.record.local {
                    return Ok(());
                }
                let file = entry
                    .record
                    .message
                    .files()
                    .get(index)
                    .ok_or(io::ErrorKind::NotFound)?;
                self.jobs.control(&file.digest, command)?;
            }
            Action::SetAutoApply(value) => {
                if self.view.auto_apply != value {
                    atomic(
                        &self.dir.join("integration"),
                        if value { b"on" } else { b"off" },
                    )?;
                    if !value {
                        self.clip.cancel_auto_writes();
                    }
                    self.view.auto_apply = value;
                    self.notice(if value {
                        "其他设备新复制的内容将自动写入本机剪贴板"
                    } else {
                        "已关闭自动写入，本机复制的内容仍会共享给群组"
                    });
                }
            }
            Action::Join(code) => {
                self.net.join(&code)?;
                self.view.joining = "正在寻找邀请设备…".into();
            }
            Action::Leave => self.net.leave()?,
            Action::Decide(token, ok) => {
                self.view.invitation = None;
                self.net
                    .approve(token.parse().map_err(io::Error::other)?, ok)?;
            }
            Action::RefreshCode => {
                self.net.refresh_code();
                self.notice("本机邀请码已更新");
            }
            Action::Clear { keep_active } => self.clear(keep_active)?,
            Action::OpenFolder => {
                Command::new("explorer.exe").arg(&self.jobs.root).spawn()?;
            }
        }
        self.dirty = true;
        Ok(())
    }
    fn clear(&mut self, keep_active: bool) -> io::Result<()> {
        self.clip.cancel_auto_writes();
        self.revision += 1;
        let mut retained = HashSet::new();
        if keep_active {
            for entry in &self.entries {
                if !entry.record.local
                    && entry.record.message.files().iter().any(|f| {
                        self.jobs
                            .inspect(&f.digest)
                            .is_ok_and(|(p, _)| active(p.state))
                    })
                {
                    retained.insert(entry.view.id.clone());
                }
            }
        }
        if self
            .last_write
            .as_ref()
            .is_none_or(|id| !retained.contains(id))
        {
            self.clip.clear()?;
            self.last_write = None;
        }
        self.net.clear_history();
        self.sources.clear();
        let keep: Vec<Digest> = self
            .entries
            .iter()
            .filter(|e| retained.contains(&e.view.id))
            .flat_map(|e| e.record.message.files().iter().map(|f| f.digest))
            .collect();
        let mut failures = Vec::new();
        for e in &self.entries {
            if retained.contains(&e.view.id) {
                continue;
            }
            if !e.record.local {
                for info in e.record.message.files() {
                    if !keep.contains(&info.digest)
                        && let Err(err) = self.jobs.remove_link(info)
                    {
                        failures.push(err);
                    }
                }
            }
            if let Err(err) = self.history.forget(&e.record) {
                failures.push(err);
            }
        }
        self.entries.retain(|e| retained.contains(&e.view.id));
        if let Err(err) = self.jobs.retain(&keep) {
            failures.push(err);
        }
        self.dirty = true;
        if let Some(err) = failures.first() {
            return Err(io::Error::other(format!(
                "{} 项未清理，{err}",
                failures.len()
            )));
        }
        self.notice(if retained.is_empty() {
            "本机记录和缓存已清空"
        } else {
            "已保留传输中的记录和缓存"
        });
        Ok(())
    }
    fn poll(&mut self) -> io::Result<()> {
        pause::pump();
        for _ in 0..32 {
            let Ok(event) = self.captures.try_recv() else {
                break;
            };
            match event {
                ClipEvent::Captured(content) => self.queue(content)?,
                ClipEvent::Error(e) => self.notice(e),
            }
        }
        for _ in 0..16 {
            let Ok(e) = self.lan.try_recv() else {
                break;
            };
            self.receive(e)?;
        }
        while let Ok(item) = self.prepared.try_recv() {
            self.publish(item)?;
        }
        let live = self.jobs.tick()?;
        if live != self.running {
            atomic(&self.dir.join("active.json"), &serde_json::to_vec(&live)?)?;
            self.running = live;
            self.dirty = true;
        }
        Ok(())
    }
    fn render(&mut self, slow: bool) -> io::Result<View> {
        if slow || self.dirty {
            let net = self.net.snapshot();
            self.view.device = net.name;
            self.view.address = format!("{}:{}", net.ip, net.port);
            self.view.code = net.code;
            self.view.peers = net
                .members
                .into_iter()
                .map(|m| {
                    if m.online {
                        self.last_seen
                            .insert(m.id.clone(), Local::now().format("%m-%d %H:%M").to_string());
                    }
                    PeerView {
                        name: m.name,
                        address: m.addr.to_string(),
                        online: m.online,
                        last_seen: self.last_seen.get(&m.id).cloned().unwrap_or_default(),
                    }
                })
                .collect();
            if self
                .invitation_at
                .is_some_and(|at| at.elapsed() > Duration::from_secs(60))
            {
                self.view.invitation = None;
                self.invitation_at = None;
            }
            if fs::remove_file(self.dir.join("show")).is_ok() {
                self.view.reveal += 1;
            }
        }
        for entry in &mut self.entries {
            for (index, (file, info)) in entry
                .view
                .files
                .iter_mut()
                .zip(entry.record.message.files())
                .enumerate()
            {
                if entry.record.local {
                    if slow || self.dirty {
                        let valid = entry.record.origins.get(index).is_some_and(|o| o.valid());
                        file.available = valid;
                        file.error = (!valid).then(|| "源文件已变更或移除".into());
                        file.progress = Progress {
                            state: State::Cached,
                            total: info.size,
                            done: info.size,
                            cancelled: false,
                        };
                    }
                    continue;
                }
                if slow {
                    self.jobs.recheck(info)?;
                }
                let (p, error) = self.jobs.inspect(&info.digest)?;
                if p.state == State::Cached && file.progress.state != State::Cached {
                    let _ = self.jobs.local(info);
                }
                file.progress = p;
                file.available = p.state == State::Cached || entry.record.group == self.view.group;
                file.error = error;
            }
        }
        self.view.cache_bytes = self.jobs.cached_bytes();
        self.dirty = false;
        let mut v = self.view.clone();
        v.records = self.entries.iter().map(|r| r.view.clone()).collect();
        Ok(v)
    }

    fn stop(&mut self) {
        self.clip.cancel_auto_writes();
        self.jobs.suspend();
        let _ = self.clip.shutdown();
        self.net.shutdown();
    }
}
pub fn run(
    dir: PathBuf,
    cache: PathBuf,
    views: Sender<View>,
    actions: Receiver<Action>,
    boot: SyncSender<io::Result<()>>,
) {
    let mut app = match Engine::open(dir, cache) {
        Ok(app) => app,
        Err(e) => {
            let _ = boot.send(Err(e));
            return;
        }
    };
    let _ = boot.send(Ok(()));
    let mut slow = Instant::now();
    let mut next = slow;
    loop {
        match actions.recv_timeout(Duration::from_millis(25)) {
            Ok(Action::Exit) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(a) => {
                if let Err(e) = app.action(a) {
                    app.notice(e.to_string());
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
        if let Err(e) = app.poll() {
            app.notice(e.to_string());
        }
        let now = Instant::now();
        if now >= slow || app.dirty || (!app.running.is_empty() && now >= next) {
            match app.render(now >= slow) {
                Ok(v) => {
                    if views.send(v).is_err() {
                        break;
                    }
                }
                Err(e) => app.notice(e.to_string()),
            }
            if now >= slow {
                slow = now + Duration::from_secs(2);
            }
            next = now + Duration::from_millis(140);
        }
    }
    app.stop();
}

#[cfg(test)]
mod tests;
