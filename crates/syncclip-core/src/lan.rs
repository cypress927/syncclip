//! LAN peer transport. Discovery never includes the PIN, user data or a group
//! key. Pairing uses SPAKE2 plus explicit approval, subsequent connections use
//! fresh per-direction AEAD keys. Approved devices in a group trust each other.
mod discovery;
mod pair;
mod peers;
mod wire;

use rand::{Rng, rngs::OsRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, ErrorKind, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use wire::Wire;

type Key = [u8; 32];
type Service = dyn Fn(&str, Key, u64, &mut [u8]) -> io::Result<()> + Send + Sync;
const MAX_RECORD: usize = 32 * 1024 * 1024;
const MAX_CHUNK: usize = 64 * 1024;
const TTL: Duration = Duration::from_secs(10);
const PIN_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub struct Member {
    pub id: String,
    pub name: String,
    pub addr: SocketAddr,
    pub online: bool,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub id: String,
    pub name: String,
    pub group: String,
    pub code: String,
    pub ip: IpAddr,
    pub port: u16,
    pub members: Vec<Member>,
}

#[derive(Debug)]
pub enum Event {
    Record {
        source: String,
        name: String,
        group: String,
        data: Vec<u8>,
        live: bool,
    },
    Invitation {
        token: u64,
        name: String,
        addr: SocketAddr,
        verify: String,
    },
    Verifying {
        name: String,
        addr: SocketAddr,
        verify: String,
    },
    Joined,
    Error(String),
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct Peer {
    id: String,
    epoch: [u8; 16],
    name: String,
    port: u16,
}

impl Peer {
    fn validate(&self, me: &str) -> io::Result<()> {
        if self.id == me
            || self.id.len() != 32
            || !self.id.bytes().all(|c| c.is_ascii_hexdigit())
            || self.port == 0
            || self.name.is_empty()
            || self.name.len() > 256
            || self.name.chars().any(char::is_control)
        {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Stored {
    peer: Peer,
    ip: IpAddr,
    received: u64,
}
impl Stored {
    fn addr(&self) -> SocketAddr {
        SocketAddr::new(self.ip, self.peer.port)
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Pending {
    seq: u64,
    // Frozen at copy time. A future member never receives the backlog.
    recipients: HashSet<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Disk {
    id: String,
    epoch: [u8; 16],
    key: Key,
    seq: u64,
    members: HashMap<String, Stored>,
    pending: Vec<Pending>,
}

impl Disk {
    fn fresh(id: String, key: Key) -> Self {
        Self {
            id,
            epoch: OsRng.r#gen(),
            key,
            seq: 0,
            members: HashMap::new(),
            pending: Vec::new(),
        }
    }
    fn save(&self, dir: &Path) -> io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(file.as_file_mut(), self)?;
        file.as_file_mut().flush()?;
        file.as_file_mut().sync_all()?;
        file.persist(dir.join("peers.json")).map_err(|e| e.error)?;
        Ok(())
    }
}

fn group(key: Key) -> String {
    hex::encode(&Sha256::digest(key)[..8])
}
fn pin() -> String {
    format!("{:04}", OsRng.gen_range(0..10000))
}

struct State {
    disk: Disk,
    code: String,
    issued: Instant,
    seen: HashMap<String, Instant>,
    // Don't re-register an old heartbeat that was in flight during departure.
    retired: HashSet<[u8; 16]>,
    queue_version: u64,
    candidates: HashMap<SocketAddr, Instant>,
    invites: HashMap<u64, mpsc::Sender<bool>>,
    attempts: HashMap<IpAddr, (Instant, usize)>,
    joining: bool,
    sending: HashSet<String>,
    pings: HashMap<SocketAddr, Instant>,
    // Only a newly queued message for an online peer can change its clipboard.
    // Restarted processes and offline backlogs only append history.
    live: HashMap<u64, (Instant, HashSet<String>)>,
    readers: HashMap<String, Arc<Mutex<Option<Wire>>>>,
}

impl State {
    fn new(disk: Disk) -> Self {
        Self {
            disk,
            code: pin(),
            issued: Instant::now(),
            seen: HashMap::new(),
            retired: HashSet::new(),
            queue_version: 0,
            candidates: HashMap::new(),
            invites: HashMap::new(),
            attempts: HashMap::new(),
            joining: false,
            sending: HashSet::new(),
            pings: HashMap::new(),
            live: HashMap::new(),
            readers: HashMap::new(),
        }
    }
    fn rotate(&mut self) {
        let prev = self.code.clone();
        while self.code == prev {
            self.code = pin();
        }
        self.issued = Instant::now();
        self.invites.clear();
        self.attempts.clear();
    }
    fn online(&self, id: &str) -> bool {
        self.seen.get(id).is_some_and(|s| s.elapsed() < TTL)
    }
}

struct Hub {
    dir: PathBuf,
    id: String,
    name: String,
    ip: AtomicU32,
    local_only: bool,
    port: u16,
    tx: mpsc::Sender<Event>,
    serve: Box<Service>,
    state: Mutex<State>,
    closed: AtomicBool,
    workers: AtomicUsize,
}

impl Hub {
    fn peer(&self, state: &State) -> Peer {
        Peer {
            id: self.id.clone(),
            name: self.name.clone(),
            port: self.port,
            epoch: state.disk.epoch,
        }
    }
    fn running(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }
    fn check(&self, state: &State, key: Key) -> io::Result<()> {
        if !self.running() || state.disk.key != key {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
    fn error(&self, s: impl ToString) {
        if self.running() {
            let _ = self.tx.send(Event::Error(s.to_string()));
        }
    }
    fn packet(&self, key: Key, seq: u64) -> PathBuf {
        self.dir.join(format!("{}-{seq}.pending", group(key)))
    }
    fn switch(&self, state: &mut State, key: Key, peer: Option<(Peer, IpAddr)>) -> io::Result<()> {
        let mut next = State::new(Disk::fresh(self.id.clone(), key));
        if let Some((peer, ip)) = peer {
            next.seen.insert(peer.id.clone(), Instant::now());
            next.disk.members.insert(
                peer.id.clone(),
                Stored {
                    peer,
                    ip,
                    received: 0,
                },
            );
        }
        next.disk.save(&self.dir)?;
        let former = self.peer(state);
        let old = std::mem::replace(state, next);
        self.tell_departure(former, &old.disk);
        for pending in old.disk.pending {
            let _ = fs::remove_file(self.packet(old.disk.key, pending.seq));
        }
        let _ = self.tx.send(Event::Joined);
        Ok(())
    }
    fn discard_finished(&self, st: &mut State) -> io::Result<()> {
        let mut done = Vec::new();
        st.disk.pending.retain(|p| {
            if p.recipients.is_empty() {
                done.push(p.seq);
                false
            } else {
                true
            }
        });
        st.disk.save(&self.dir)?;
        for seq in done {
            st.live.remove(&seq);
            if let Err(e) = fs::remove_file(self.packet(st.disk.key, seq))
                && e.kind() != ErrorKind::NotFound
            {
                self.error(format!("无法清理发送队列文件 · {e}"));
            }
        }
        Ok(())
    }
}

/// The application owns the last handle. Worker threads hold only the inner hub.
#[derive(Clone)]
pub struct Network(Arc<Owner>);
struct Owner(Arc<Hub>);

impl Drop for Owner {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
    }
}

impl Network {
    pub fn start(
        dir: &Path,
        name: String,
        serve: impl Fn(&str, Key, u64, &mut [u8]) -> io::Result<()> + Send + Sync + 'static,
    ) -> io::Result<(Self, mpsc::Receiver<Event>)> {
        Self::open(dir, name, Box::new(serve), false)
    }

    /// Test and local-demo mode. Both discovery and data stay on 127.0.0.1.
    pub fn start_loopback(
        dir: &Path,
        name: String,
        serve: impl Fn(&str, Key, u64, &mut [u8]) -> io::Result<()> + Send + Sync + 'static,
    ) -> io::Result<(Self, mpsc::Receiver<Event>)> {
        Self::open(dir, name, Box::new(serve), true)
    }

    fn open(
        dir: &Path,
        name: String,
        serve: Box<Service>,
        local_only: bool,
    ) -> io::Result<(Self, mpsc::Receiver<Event>)> {
        let dir = dir.join("Network");
        fs::create_dir_all(&dir)?;
        let disk = match fs::read(dir.join("peers.json")) {
            Ok(buf) => serde_json::from_slice::<Disk>(&buf)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let disk = Disk::fresh(hex::encode(OsRng.r#gen::<[u8; 16]>()), OsRng.r#gen());
                disk.save(&dir)?;
                disk
            }
            Err(e) => return Err(e),
        };
        let bind = if local_only {
            Ipv4Addr::LOCALHOST
        } else {
            Ipv4Addr::UNSPECIFIED
        };
        let server = TcpListener::bind((bind, 0))?;
        server.set_nonblocking(true)?;
        let port = server.local_addr()?.port();
        let (tx, rx) = mpsc::channel();
        let udp = discovery::Discovery::new(local_only)?;
        let name: String = name.chars().filter(|c| !c.is_control()).take(60).collect();
        let hub = Arc::new(Hub {
            dir,
            id: disk.id.clone(),
            name: if name.trim().is_empty() {
                "SyncClip".into()
            } else {
                name
            },
            ip: AtomicU32::new(u32::from(udp.primary())),
            port,
            tx,
            serve,
            local_only,
            state: Mutex::new(State::new(disk)),
            closed: AtomicBool::new(false),
            workers: AtomicUsize::new(0),
        });
        let net = Self(Arc::new(Owner(hub.clone())));
        thread::Builder::new()
            .name("syncclip-listener".into())
            .spawn(move || hub.run(server, udp))?;
        Ok((net, rx))
    }

    pub fn snapshot(&self) -> Snapshot {
        let hub = &self.0.0;
        let mut st = hub.state.lock().unwrap();
        if st.issued.elapsed() >= PIN_TTL {
            st.rotate();
        }
        let mut members: Vec<_> = st
            .disk
            .members
            .iter()
            .map(|(id, m)| Member {
                id: id.clone(),
                name: m.peer.name.clone(),
                addr: m.addr(),
                online: st.online(id),
            })
            .collect();
        members.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then(a.name.cmp(&b.name))
                .then(a.id.cmp(&b.id))
        });
        Snapshot {
            id: hub.id.clone(),
            name: hub.name.clone(),
            group: group(st.disk.key),
            code: st.code.clone(),
            ip: IpAddr::V4(Ipv4Addr::from(hub.ip.load(Ordering::Relaxed))),
            port: hub.port,
            members,
        }
    }

    pub fn shutdown(&self) {
        let hub = &self.0.0;
        hub.closed.store(true, Ordering::Release);
        let mut st = hub.state.lock().unwrap();
        st.invites.clear();
        st.readers.clear();
    }
    pub fn refresh_code(&self) {
        self.0.0.state.lock().unwrap().rotate();
    }
    pub fn leave(&self) -> io::Result<()> {
        let hub = &self.0.0;
        let mut st = hub.state.lock().unwrap();
        hub.check(&st, st.disk.key)?;
        hub.switch(&mut st, OsRng.r#gen(), None)
    }
    pub fn clear_history(&self) {
        let hub = &self.0.0;
        let mut st = hub.state.lock().unwrap();
        st.queue_version = st.queue_version.wrapping_add(1);
        for pending in &mut st.disk.pending {
            pending.recipients.clear();
        }
        if let Err(e) = hub.discard_finished(&mut st) {
            hub.error(format!("发送队列清理失败 · {e}"));
        }
    }
    pub fn send(&self, data: Vec<u8>) -> io::Result<()> {
        let group = group(self.0.0.state.lock().unwrap().disk.key);
        self.send_to_group(&group, data)
    }
    pub fn send_to_group(&self, expected: &str, data: Vec<u8>) -> io::Result<()> {
        if data.len() > MAX_RECORD {
            return Err(ErrorKind::InvalidInput.into());
        }
        let hub = &self.0.0;
        let (key, mine, version, recipients) = {
            let st = hub.state.lock().unwrap();
            hub.check(&st, st.disk.key)?;
            if expected != group(st.disk.key) {
                return Err(ErrorKind::PermissionDenied.into());
            }
            if st.disk.members.is_empty() {
                return Ok(());
            }
            let recipients: Vec<_> = st
                .disk
                .members
                .iter()
                .map(|(id, m)| (id.clone(), m.peer.epoch, st.online(id)))
                .collect();
            (st.disk.key, st.disk.epoch, st.queue_version, recipients)
        };
        let bytes = wire::seal_packet(&key, &data)?;
        let mut file = tempfile::NamedTempFile::new_in(&hub.dir)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        let mut st = hub.state.lock().unwrap();
        hub.check(&st, key)?;
        if st.queue_version != version || st.disk.epoch != mine {
            // A clear or a group switch won the race with serializing the entry.
            return Ok(());
        }
        let mut live = HashSet::new();
        let recipients: HashSet<_> = recipients
            .into_iter()
            .filter_map(|(id, epoch, online)| {
                if !st
                    .disk
                    .members
                    .get(&id)
                    .is_some_and(|m| m.peer.epoch == epoch)
                {
                    return None;
                }
                if online && st.online(&id) {
                    live.insert(id.clone());
                }
                Some(id)
            })
            .collect();
        if recipients.is_empty() {
            return Ok(());
        }
        st.disk.seq = st.disk.seq.checked_add(1).ok_or(ErrorKind::InvalidData)?;
        let seq = st.disk.seq;
        file.persist(hub.packet(key, seq)).map_err(|e| e.error)?;
        st.disk.pending.push(Pending { seq, recipients });
        if let Err(e) = st.disk.save(&hub.dir) {
            st.disk.pending.pop();
            let _ = fs::remove_file(hub.packet(key, seq));
            return Err(e);
        }
        st.live.insert(seq, (Instant::now(), live));
        Ok(())
    }
}
