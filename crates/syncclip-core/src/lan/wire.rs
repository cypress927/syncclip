//! Length-delimited, bounded records. Each TCP connection derives independent
//! direction keys. Neither a captured record nor a sequence number from another
//! connection will authenticate under the next pair of challenge nonces.
use super::{Duration, ErrorKind, Key, OsRng, Rng, Sha256, io};
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, AeadInPlace},
};
use bincode::Options;
use hkdf::Hkdf;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
};

pub(super) const MAGIC: &[u8; 4] = b"SC01";
pub(super) const PAIR: u8 = 1;
pub(super) const GROUP: u8 = 2;

pub(super) fn derive(key: &[u8], salt: &[u8], info: &[u8]) -> Key {
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(Some(salt), key)
        .expand(info, &mut out)
        .expect("32-byte HKDF output");
    out
}

pub(super) fn connect(addr: SocketAddr, mode: u8) -> io::Result<TcpStream> {
    let timeout = if addr.ip().is_loopback() { 250 } else { 1100 };
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(timeout))?;
    configure(&s)?;
    s.write_all(&[MAGIC[0], MAGIC[1], MAGIC[2], MAGIC[3], mode])?;
    Ok(s)
}

pub(super) fn configure(s: &TcpStream) -> io::Result<()> {
    // Winsock propagates the nonblocking flag from the listening socket.
    s.set_nonblocking(false)?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(8)))?;
    s.set_write_timeout(Some(Duration::from_secs(8)))
}

fn auth_error(_: aes_gcm::Error) -> io::Error {
    ErrorKind::PermissionDenied.into()
}

pub(super) fn seal_packet(key: &Key, bytes: &[u8]) -> io::Result<Vec<u8>> {
    let nonce: [u8; 12] = OsRng.r#gen();
    let cipher = Aes256Gcm::new((&derive(key, b"SyncClip", b"outbox-v1")).into());
    let mut result = nonce.to_vec();
    result.extend(
        cipher
            .encrypt(Nonce::from_slice(&nonce), bytes)
            .map_err(auth_error)?,
    );
    Ok(result)
}
pub(super) fn open_packet(key: &Key, bytes: &[u8]) -> io::Result<Vec<u8>> {
    let (nonce, body) = bytes.split_at_checked(12).ok_or(ErrorKind::InvalidData)?;
    let cipher = Aes256Gcm::new((&derive(key, b"SyncClip", b"outbox-v1")).into());
    cipher
        .decrypt(Nonce::from_slice(nonce), body)
        .map_err(auth_error)
}

struct Direction {
    cipher: Aes256Gcm,
    counter: u64,
}

impl Direction {
    fn new(key: Key) -> Self {
        Self {
            cipher: Aes256Gcm::new((&key).into()),
            counter: 0,
        }
    }
    fn nonce(&mut self) -> io::Result<[u8; 12]> {
        let mut nonce = [0; 12];
        nonce[4..].copy_from_slice(&self.counter.to_be_bytes());
        self.counter = self.counter.checked_add(1).ok_or(ErrorKind::InvalidData)?;
        Ok(nonce)
    }
}

pub(super) struct Wire {
    pub(super) socket: TcpStream,
    outgoing: Direction,
    incoming: Direction,
}

impl Wire {
    pub(super) fn group(mut socket: TcpStream, key: Key, client: bool) -> io::Result<Self> {
        let mine: [u8; 32] = OsRng.r#gen();
        let mut salts = [0; 64];
        if client {
            socket.write_all(&mine)?;
            salts[..32].copy_from_slice(&mine);
            socket.read_exact(&mut salts[32..])?;
        } else {
            socket.read_exact(&mut salts[..32])?;
            salts[32..].copy_from_slice(&mine);
            socket.write_all(&mine)?;
        }
        Ok(Self::new(
            socket,
            &derive(&key, &salts, b"SyncClip v1 group"),
            client,
        ))
    }
    pub(super) fn new(socket: TcpStream, secret: &[u8], client: bool) -> Self {
        let c2s = Direction::new(derive(secret, b"SyncClip-v1", b"client-to-server"));
        let s2c = Direction::new(derive(secret, b"SyncClip-v1", b"server-to-client"));
        let (outgoing, incoming) = if client { (c2s, s2c) } else { (s2c, c2s) };
        Self {
            socket,
            outgoing,
            incoming,
        }
    }

    pub(super) fn send<T: Serialize>(&mut self, value: &T) -> io::Result<()> {
        let mut body = bincode::serialize(value).map_err(io::Error::other)?;
        let n = self.outgoing.nonce()?;
        self.outgoing
            .cipher
            .encrypt_in_place(Nonce::from_slice(&n), &[], &mut body)
            .map_err(auth_error)?;
        let size = u32::try_from(body.len()).map_err(|_| ErrorKind::InvalidData)?;
        self.socket.write_all(&size.to_be_bytes())?;
        self.socket.write_all(&body)
    }
    pub(super) fn recv<T: DeserializeOwned>(&mut self, max: usize) -> io::Result<T> {
        let mut len = [0u8; 4];
        self.socket.read_exact(&mut len)?;
        let size = u32::from_be_bytes(len) as usize;
        if size < 16 || size > max + 16 {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut body = vec![0; size];
        self.socket.read_exact(&mut body)?;
        let n = self.incoming.nonce()?;
        self.incoming
            .cipher
            .decrypt_in_place(Nonce::from_slice(&n), &[], &mut body)
            .map_err(auth_error)?;
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(max as u64)
            .reject_trailing_bytes()
            .deserialize(&body)
            .map_err(|_| ErrorKind::InvalidData.into())
    }
}
