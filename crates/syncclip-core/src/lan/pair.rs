use super::*;
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::{io::Read, net::TcpStream};

const APPROVE: Duration = Duration::from_secs(60);

fn pair_channel(mut socket: TcpStream, code: &str, client: bool) -> io::Result<(Wire, String)> {
    let pass = Password::new(code.as_bytes());
    let a = Identity::new(b"SyncClip v1 applicant");
    let b = Identity::new(b"SyncClip v1 inviter");
    let (exchange, out) = if client {
        Spake2::<Ed25519Group>::start_a(&pass, &a, &b)
    } else {
        Spake2::<Ed25519Group>::start_b(&pass, &a, &b)
    };
    socket.write_all(&out)?;
    let mut incoming = vec![0u8; out.len()];
    socket.read_exact(&mut incoming)?;
    let shared = exchange
        .finish(&incoming)
        .map_err(|_| ErrorKind::PermissionDenied)?;
    let check = wire::derive(&shared, b"SyncClip-v1", b"pairing-check");
    let digits = u32::from_be_bytes([check[0], check[1], check[2], check[3]]) % 1_000_000;
    Ok((Wire::new(socket, &shared, client), format!("{digits:06}")))
}

impl Network {
    /// An address is optional when subnet discovery is available.
    pub fn join(&self, input: &str) -> io::Result<()> {
        let hub = self.0.0.clone();
        let (code, direct) = match input.trim().split_once('@') {
            Some((code, addr)) => {
                let addr: SocketAddr = addr.parse().map_err(|_| {
                    io::Error::new(ErrorKind::InvalidInput, "请指定 IPv4 地址和端口")
                })?;
                if !hub.permits(addr) {
                    return Err(ErrorKind::InvalidInput.into());
                }
                (code, Some(addr))
            }
            None => (input.trim(), None),
        };
        if code.len() != 4 || !code.bytes().all(|c| c.is_ascii_digit()) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "请输入四位数字邀请码",
            ));
        }
        let code = code.to_owned();
        let key = {
            let mut st = hub.state.lock().unwrap();
            hub.check(&st, st.disk.key)?;
            if st.joining {
                return Err(io::Error::new(ErrorKind::WouldBlock, "正在等待加入结果"));
            }
            st.joining = true;
            st.disk.key
        };
        let result = thread::Builder::new()
            .name("syncclip-join".into())
            .spawn(move || {
                let result = hub.join_worker(key, &code, direct);
                let mut st = hub.state.lock().unwrap();
                if st.disk.key == key {
                    st.joining = false;
                    if let Err(e) = result {
                        hub.error(e);
                    }
                }
            });
        if let Err(e) = result {
            self.0.0.state.lock().unwrap().joining = false;
            return Err(e);
        }
        Ok(())
    }
    pub fn approve(&self, token: u64, accepted: bool) -> io::Result<()> {
        let hub = &self.0.0;
        let mut st = hub.state.lock().unwrap();
        let expired = || io::Error::new(ErrorKind::TimedOut, "加入请求已过期");
        if st.issued.elapsed() >= PIN_TTL {
            st.rotate();
        }
        st.invites
            .remove(&token)
            .ok_or_else(expired)?
            .send(accepted)
            .map_err(|_| expired())
    }
}

impl Hub {
    pub(super) fn permits(&self, addr: SocketAddr) -> bool {
        let IpAddr::V4(ip) = addr.ip() else {
            return false;
        };
        addr.port() > 0
            && !ip.is_multicast()
            && !ip.is_broadcast()
            && !ip.is_unspecified()
            && (!self.local_only || ip.is_loopback())
    }

    fn join_worker(&self, key: Key, code: &str, direct: Option<SocketAddr>) -> io::Result<()> {
        let started = Instant::now();
        let mut attempted = HashSet::new();
        while started.elapsed() < Duration::from_secs(5) {
            let (peer, next) = {
                let st = self.state.lock().unwrap();
                self.check(&st, key)?;
                // Refresh after every attempt. A station that just came online
                // must not wait behind all the old, unreachable addresses.
                let addr = direct.or_else(|| {
                    st.candidates
                        .iter()
                        .filter(|(addr, time)| time.elapsed() < TTL && !attempted.contains(*addr))
                        .max_by_key(|(_, time)| **time)
                        .map(|(addr, _)| *addr)
                });
                (self.peer(&st), addr)
            };
            if let Some(addr) = next {
                if !attempted.insert(addr) {
                    break;
                }
                let Ok(mut channel) =
                    wire::connect(addr, wire::PAIR).and_then(|s| pair_channel(s, code, true))
                else {
                    continue;
                };
                let (wire, verify) = &mut channel;
                if wire.send(&peer).is_err() {
                    continue;
                }
                let Ok(inviter) = wire.recv::<Peer>(1024) else {
                    continue;
                };
                inviter.validate(&self.id)?;
                if inviter.port != addr.port() {
                    return Err(ErrorKind::InvalidData.into());
                }
                let _ = self.tx.send(Event::Verifying {
                    name: inviter.name.clone(),
                    addr,
                    verify: verify.clone(),
                });
                wire.socket
                    .set_read_timeout(Some(APPROVE + Duration::from_secs(5)))?;
                let granted: Option<Key> = wire.recv(64).map_err(|_| {
                    io::Error::new(ErrorKind::TimedOut, "加入超时，请核对邀请端状态")
                })?;
                let Some(granted) = granted else {
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "对方拒绝了加入请求或邀请码已过期",
                    ));
                };
                let mut st = self.state.lock().unwrap();
                self.check(&st, key)?;
                if st.disk.key == granted {
                    return Err(io::Error::new(ErrorKind::AlreadyExists, "已在该群组中"));
                }
                self.switch(&mut st, granted, Some((inviter, addr.ip())))?;
                let confirmed = self.peer(&st);
                drop(st);
                let _ = wire.send(&confirmed);
                return Ok(());
            }
            thread::sleep(Duration::from_millis(120));
        }
        Err(io::Error::new(
            ErrorKind::NotFound,
            "未找到群组，请检查邀请码、网络及防火墙",
        ))
    }

    pub(super) fn on_pair(&self, socket: TcpStream, ip: IpAddr) -> io::Result<()> {
        let (code, key, me) = {
            let mut st = self.state.lock().unwrap();
            if st.issued.elapsed() >= PIN_TTL {
                st.rotate();
            }
            st.attempts
                .retain(|_, (time, _)| time.elapsed() < Duration::from_secs(60));
            if st.attempts.len() >= 64 || st.invites.len() >= 4 {
                return Err(ErrorKind::WouldBlock.into());
            }
            let attempt = st.attempts.entry(ip).or_insert((Instant::now(), 0));
            if attempt.1 >= if self.local_only { 64 } else { 6 } {
                return Err(ErrorKind::PermissionDenied.into());
            }
            attempt.1 += 1;
            (st.code.clone(), st.disk.key, self.peer(&st))
        };
        let (mut wire, verify) = pair_channel(socket, &code, false)?;
        let applicant: Peer = wire.recv(1024)?;
        applicant.validate(&self.id)?;
        let addr = SocketAddr::new(ip, applicant.port);
        let (tx, rx) = mpsc::channel();
        let token = OsRng.r#gen();
        {
            let mut st = self.state.lock().unwrap();
            self.check(&st, key)?;
            if st.code != code || st.issued.elapsed() >= PIN_TTL {
                return Err(ErrorKind::PermissionDenied.into());
            }
            wire.send(&me)?;
            st.invites.insert(token, tx);
        }
        let _ = self.tx.send(Event::Invitation {
            token,
            name: applicant.name.clone(),
            addr,
            verify,
        });
        let accepted = rx.recv_timeout(APPROVE).unwrap_or(false);
        {
            let mut st = self.state.lock().unwrap();
            st.invites.remove(&token);
            if !accepted
                || self.check(&st, key).is_err()
                || st.code != code
                || st.issued.elapsed() >= PIN_TTL
            {
                drop(st);
                return wire.send(&None::<Key>);
            }
            st.rotate();
        }
        wire.send(&Some(key))?;
        // A successful write is not proof the applicant persisted its new group.
        // The applicant acknowledges the new incarnation over the paired
        // channel. This also works if an inbound connection would be blocked.
        let joined: Peer = wire.recv(1024)?;
        if joined.id != applicant.id
            || joined.port != applicant.port
            || joined.name != applicant.name
        {
            return Err(ErrorKind::InvalidData.into());
        }
        self.remember(key, &joined, ip)
    }
}
