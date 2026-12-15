use super::discovery::Discovery;
use super::*;
use std::{io::Read, net::TcpStream};

const BEACON_LEN: usize = 38;

fn tag(key: Key, prefix: &[u8]) -> [u8; 16] {
    let mac = wire::derive(&key, prefix, b"SyncClip-v1 discovery");
    let mut out = [0; 16];
    out.copy_from_slice(&mac[..16]);
    out
}

#[derive(Serialize, Deserialize)]
enum Request {
    Read {
        digest: Key,
        offset: u64,
        size: u32,
    },
    Record {
        seq: u64,
        live: bool,
        #[serde(with = "binary")]
        bytes: Vec<u8>,
    },
}

#[derive(Serialize, Deserialize)]
enum Answer {
    File(#[serde(with = "binary")] Vec<u8>),
    Unavailable,
    Ack(u64),
}

// Bincode's native byte slices have the same representation as Vec<u8>,
// without one serialization and deserialization call per individual byte.
mod binary {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(bytes)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        <&[u8]>::deserialize(d).map(Vec::from)
    }
}

impl Hub {
    /// A best-effort authenticated goodbye retires the old incarnation at
    /// online peers. Offline peers drop its backlog on seeing a new epoch.
    pub(super) fn tell_departure(&self, me: Peer, old: &Disk) {
        let recipients: Vec<_> = old
            .members
            .values()
            .map(Stored::addr)
            .filter(|addr| self.permits(*addr))
            .collect();
        if recipients.is_empty() {
            return;
        }
        let key = old.key;
        let _ = thread::Builder::new()
            .name("syncclip-departure".into())
            .spawn(move || {
                for addr in recipients {
                    if let Ok(mut w) =
                        wire::connect(addr, wire::GROUP).and_then(|raw| Wire::group(raw, key, true))
                    {
                        let _ = w.send(&(&me, true));
                    }
                }
            });
    }

    fn retire(&self, key: Key, peer: Peer) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        self.check(&st, key)?;
        if st
            .disk
            .members
            .get(&peer.id)
            .is_some_and(|m| m.peer.epoch == peer.epoch)
        {
            st.retired.insert(peer.epoch);
            st.seen.remove(&peer.id);
            st.readers.remove(&peer.id);
            st.disk.members.remove(&peer.id);
            for pending in &mut st.disk.pending {
                pending.recipients.remove(&peer.id);
            }
            self.discard_finished(&mut st)?;
        }
        Ok(())
    }
    pub(super) fn run(self: Arc<Self>, listener: TcpListener, mut udp: Discovery) {
        let boot: [u8; 16] = OsRng.r#gen();
        let mut pulse = Instant::now() - Duration::from_secs(5);
        let mut work = pulse;
        while self.running() {
            for _ in 0..8 {
                let Ok((socket, addr)) = listener.accept() else {
                    break;
                };
                if !self.permits(addr) || self.workers.load(Ordering::Relaxed) >= 24 {
                    continue;
                }
                self.workers.fetch_add(1, Ordering::Relaxed);
                let hub = self.clone();
                if thread::Builder::new()
                    .name("syncclip-connection".into())
                    .spawn(move || {
                        let _ = hub.incoming(socket, addr.ip());
                        hub.workers.fetch_sub(1, Ordering::Relaxed);
                    })
                    .is_err()
                {
                    self.workers.fetch_sub(1, Ordering::Relaxed);
                }
            }
            for _ in 0..48 {
                let mut buf = [0; BEACON_LEN + 1];
                let Ok((n, from)) = udp.receiver.recv_from(&mut buf) else {
                    break;
                };
                if n != BEACON_LEN || &buf[..4] != wire::MAGIC || buf[4..20] == boot {
                    continue;
                }
                let addr = SocketAddr::new(from.ip(), u16::from_be_bytes([buf[20], buf[21]]));
                if !self.permits(addr) {
                    continue;
                }
                let key = {
                    let mut st = self.state.lock().unwrap();
                    if st.candidates.len() < 128 || st.candidates.contains_key(&addr) {
                        st.candidates.insert(addr, Instant::now());
                    }
                    st.disk.key
                };
                if tag(key, &buf[..22]) == buf[22..BEACON_LEN] {
                    self.ping(addr, key);
                }
            }
            if pulse.elapsed() >= Duration::from_secs(1) {
                let (key, known) = {
                    let mut st = self.state.lock().unwrap();
                    st.candidates.retain(|_, t| t.elapsed() < TTL);
                    st.pings.retain(|_, t| t.elapsed() < TTL);
                    st.live.retain(|_, (time, _)| time.elapsed() < TTL);
                    let peers: Vec<_> = st.disk.members.values().map(Stored::addr).collect();
                    (st.disk.key, peers)
                };
                let mut buf = Vec::with_capacity(BEACON_LEN);
                buf.extend_from_slice(wire::MAGIC);
                buf.extend_from_slice(&boot);
                buf.extend_from_slice(&self.port.to_be_bytes());
                let auth = tag(key, &buf);
                buf.extend_from_slice(&auth);
                udp.announce(&buf);
                self.ip.store(u32::from(udp.primary()), Ordering::Relaxed);
                for addr in known {
                    self.ping(addr, key);
                }
                pulse = Instant::now();
            }
            if work.elapsed() >= Duration::from_millis(55) {
                self.dispatch();
                work = Instant::now();
            }
            thread::sleep(Duration::from_millis(15));
        }
    }

    fn ping(self: &Arc<Self>, addr: SocketAddr, key: Key) {
        if !self.permits(addr) {
            return;
        }
        {
            let mut st = self.state.lock().unwrap();
            if st.pings.len() >= 256
                || st
                    .pings
                    .get(&addr)
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
            {
                return;
            }
            st.pings.insert(addr, Instant::now());
        }
        let hub = self.clone();
        let _ = thread::Builder::new()
            .name("syncclip-heartbeat".into())
            .spawn(move || {
                let _ = hub.dial(addr, key, None);
            });
    }

    pub(super) fn remember(&self, key: Key, peer: &Peer, ip: IpAddr) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        self.check(&st, key)?;
        if st.retired.contains(&peer.epoch) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let previous = st.disk.members.get(&peer.id);
        if previous.is_none() && st.disk.members.len() >= 128 {
            return Err(ErrorKind::OutOfMemory.into());
        }
        let same_epoch = previous.is_some_and(|m| m.peer.epoch == peer.epoch);
        if previous.is_none_or(|m| m.peer != *peer || m.ip != ip) {
            let received = if same_epoch {
                previous.map_or(0, |m| m.received)
            } else {
                0
            };
            if !same_epoch {
                if let Some(old) = previous.map(|p| p.peer.epoch) {
                    st.retired.insert(old);
                }
                for p in &mut st.disk.pending {
                    p.recipients.remove(&peer.id);
                }
            }
            for (_, members) in st.live.values_mut() {
                members.remove(&peer.id);
            }
            st.readers.remove(&peer.id);
            st.disk.members.insert(
                peer.id.clone(),
                Stored {
                    peer: peer.clone(),
                    ip,
                    received,
                },
            );
            self.discard_finished(&mut st)?;
        }
        st.seen.insert(peer.id.clone(), Instant::now());
        Ok(())
    }

    pub(super) fn dial(
        &self,
        addr: SocketAddr,
        key: Key,
        expected: Option<&str>,
    ) -> io::Result<Wire> {
        if !self.permits(addr) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let me = {
            let st = self.state.lock().unwrap();
            self.check(&st, key)?;
            self.peer(&st)
        };
        let raw = wire::connect(addr, wire::GROUP)?;
        let mut w = Wire::group(raw, key, true)?;
        w.send(&(&me, false))?;
        let peer: Peer = w.recv(1024)?;
        peer.validate(&self.id)?;
        if peer.port != addr.port() || expected.is_some_and(|id| id != peer.id) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        self.remember(key, &peer, addr.ip())?;
        Ok(w)
    }

    fn incoming(&self, mut socket: TcpStream, ip: IpAddr) -> io::Result<()> {
        wire::configure(&socket)?;
        let mut header = [0u8; 5];
        socket.read_exact(&mut header)?;
        if &header[..4] != wire::MAGIC {
            return Err(ErrorKind::InvalidData.into());
        }
        match header[4] {
            wire::PAIR => return self.on_pair(socket, ip),
            wire::GROUP => {}
            _ => return Err(ErrorKind::InvalidData.into()),
        }
        let (key, me) = {
            let st = self.state.lock().unwrap();
            (st.disk.key, self.peer(&st))
        };
        let mut w = Wire::group(socket, key, false)?;
        let (peer, leaving): (Peer, bool) = w.recv(1024)?;
        peer.validate(&me.id)?;
        if leaving {
            return self.retire(key, peer);
        }
        self.remember(key, &peer, ip)?;
        w.send(&me)?;
        while self.running() {
            let req: Request = w.recv(MAX_RECORD + 128)?;
            {
                let st = self.state.lock().unwrap();
                self.check(&st, key)?;
                if !st
                    .disk
                    .members
                    .get(&peer.id)
                    .is_some_and(|m| m.peer.epoch == peer.epoch)
                {
                    return Err(ErrorKind::PermissionDenied.into());
                }
            }
            let reply = match req {
                Request::Read {
                    digest,
                    offset,
                    size,
                } => {
                    if size == 0
                        || (size as usize) > MAX_CHUNK
                        || offset.checked_add(u64::from(size)).is_none()
                    {
                        return Err(ErrorKind::InvalidInput.into());
                    }
                    let mut buf = vec![0; size as usize];
                    if (self.serve)(&group(key), digest, offset, &mut buf).is_ok() {
                        Answer::File(buf)
                    } else {
                        Answer::Unavailable
                    }
                }
                Request::Record { seq, live, bytes } => {
                    if seq == 0 || bytes.len() > MAX_RECORD {
                        return Err(ErrorKind::InvalidInput.into());
                    }
                    let mut st = self.state.lock().unwrap();
                    self.check(&st, key)?;
                    let stored = st
                        .disk
                        .members
                        .get_mut(&peer.id)
                        .ok_or(ErrorKind::NotConnected)?;
                    if stored.peer.epoch != peer.epoch {
                        return Err(ErrorKind::PermissionDenied.into());
                    }
                    if seq > stored.received {
                        let prev = stored.received;
                        stored.received = seq;
                        if let Err(e) = st.disk.save(&self.dir) {
                            st.disk.members.get_mut(&peer.id).unwrap().received = prev;
                            return Err(e);
                        }
                        let event = Event::Record {
                            source: peer.id.clone(),
                            name: peer.name.clone(),
                            group: group(key),
                            data: bytes,
                            live,
                        };
                        self.tx.send(event).map_err(|_| ErrorKind::BrokenPipe)?;
                    }
                    Answer::Ack(seq)
                }
            };
            {
                let mut st = self.state.lock().unwrap();
                self.check(&st, key)?;
                st.seen.insert(peer.id.clone(), Instant::now());
            }
            w.send(&reply)?;
        }
        Ok(())
    }

    fn dispatch(self: &Arc<Self>) {
        let mut st = self.state.lock().unwrap();
        if st.disk.pending.is_empty() {
            return;
        }
        let key = st.disk.key;
        let mut todo = HashSet::new();
        for p in &st.disk.pending {
            for id in &p.recipients {
                if !st.sending.contains(id) && st.online(id) {
                    todo.insert(id.clone());
                }
            }
        }
        for id in todo {
            let hub = self.clone();
            st.sending.insert(id.clone());
            let id2 = id.clone();
            if thread::Builder::new()
                .name("syncclip-outbox".into())
                .spawn(move || {
                    let status = hub.flush(&id, key);
                    let mut st = hub.state.lock().unwrap();
                    if st.disk.key == key {
                        st.sending.remove(&id);
                        if status.is_err() {
                            st.seen.remove(&id);
                            for (_, members) in st.live.values_mut() {
                                members.remove(&id);
                            }
                        }
                    }
                })
                .is_err()
            {
                st.sending.remove(&id2);
            }
        }
    }

    fn flush(&self, id: &str, key: Key) -> io::Result<()> {
        let addr = {
            let st = self.state.lock().unwrap();
            self.check(&st, key)?;
            st.disk
                .members
                .get(id)
                .ok_or(ErrorKind::NotConnected)?
                .addr()
        };
        let mut w = self.dial(addr, key, Some(id))?;
        loop {
            let seq = {
                let st = self.state.lock().unwrap();
                self.check(&st, key)?;
                let Some(pending) = st.disk.pending.iter().find(|p| p.recipients.contains(id))
                else {
                    return Ok(());
                };
                pending.seq
            };
            let packet = fs::read(self.packet(key, seq))?;
            let bytes = wire::open_packet(&key, &packet)?;
            let live = {
                let st = self.state.lock().unwrap();
                self.check(&st, key)?;
                if !st
                    .disk
                    .pending
                    .iter()
                    .any(|p| p.seq == seq && p.recipients.contains(id))
                {
                    continue;
                }
                st.live
                    .get(&seq)
                    .is_some_and(|(t, members)| t.elapsed() < TTL && members.contains(id))
            };
            w.send(&Request::Record { seq, live, bytes })?;
            if !matches!(w.recv::<Answer>(64)?,Answer::Ack(ack) if ack==seq) {
                return Err(ErrorKind::InvalidData.into());
            }
            let mut st = self.state.lock().unwrap();
            self.check(&st, key)?;
            if let Some(p) = st.disk.pending.iter_mut().find(|p| p.seq == seq) {
                p.recipients.remove(id);
                self.discard_finished(&mut st)?;
            }
        }
    }
}

impl Network {
    pub fn read(&self, source: &str, digest: Key, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let expected = group(self.0.0.state.lock().unwrap().disk.key);
        self.read_from_group(&expected, source, digest, offset, out)
    }

    /// The group captured when the record arrived remains a condition of
    /// every read, including a retry that runs after switching groups.
    pub fn read_from_group(
        &self,
        expected: &str,
        source: &str,
        digest: Key,
        offset: u64,
        out: &mut [u8],
    ) -> io::Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        if out.len() > MAX_CHUNK || offset.checked_add(out.len() as u64).is_none() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let hub = &self.0.0;
        let (key, addr, channel) = {
            let mut st = hub.state.lock().unwrap();
            hub.check(&st, st.disk.key)?;
            if group(st.disk.key) != expected {
                return Err(ErrorKind::PermissionDenied.into());
            }
            let addr = st
                .disk
                .members
                .get(source)
                .ok_or(ErrorKind::NotConnected)?
                .addr();
            let reader = st.readers.entry(source.to_owned()).or_default().clone();
            (st.disk.key, addr, reader)
        };
        let mut entry = channel.lock().unwrap();
        hub.check(&hub.state.lock().unwrap(), key)?;
        let mut wire = match entry.take() {
            Some(w) => w,
            None => hub
                .dial(addr, key, Some(source))
                .map_err(connection_error)?,
        };
        wire.send(&Request::Read {
            digest,
            offset,
            size: out.len() as u32,
        })
        .map_err(connection_error)?;
        let reply: Answer = wire.recv(MAX_CHUNK + 64).map_err(connection_error)?;
        let st = hub.state.lock().unwrap();
        hub.check(&st, key)?;
        match reply {
            Answer::File(data) if data.len() == out.len() => {
                out.copy_from_slice(&data);
                *entry = Some(wire);
                Ok(())
            }
            Answer::Unavailable => Err(io::Error::new(ErrorKind::NotFound, "来源文件已清除或变化")),
            _ => Err(ErrorKind::InvalidData.into()),
        }
    }
}

fn connection_error(e: io::Error) -> io::Error {
    match e.kind() {
        ErrorKind::InvalidData | ErrorKind::InvalidInput => e,
        _ => io::Error::new(ErrorKind::NotConnected, e),
    }
}
