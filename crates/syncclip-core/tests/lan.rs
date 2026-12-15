//! Each station uses a separate temporary directory, ephemeral TCP listener and
//! local-only discovery. Nothing in this suite publishes to the physical LAN.
use std::{
    io::{self, ErrorKind},
    path::Path,
    sync::mpsc::Receiver,
    thread,
    time::{Duration, Instant},
};
use syncclip_core::lan::{Event, Network};

const DEADLINE: Duration = Duration::from_secs(18);
struct Station(Network, Receiver<Event>);

impl Station {
    fn new(path: &Path, name: &str) -> Self {
        let (net, events) =
            Network::start_loopback(path, name.to_owned(), |_, key, offset, out| {
                if key != [9u8; 32] {
                    return Err(ErrorKind::NotFound.into());
                }
                for (i, byte) in out.iter_mut().enumerate() {
                    *byte = (offset + i as u64) as u8;
                }
                Ok(())
            })
            .unwrap();
        Self(net, events)
    }
    fn next(&self) -> Event {
        self.1
            .recv_timeout(DEADLINE)
            .expect("expected remote event")
    }
    fn join(&self, other: &Self, direct: bool, approve: bool) {
        let target = other.0.snapshot();
        let initial = self.0.snapshot();
        let input = if direct {
            format!("{}@127.0.0.1:{}", target.code, target.port)
        } else {
            target.code.clone()
        };
        self.0.join(&input).unwrap();
        let Event::Verifying { name, verify, addr } = self.next() else {
            panic!("pairing handshake failed")
        };
        assert_eq!(name, target.name);
        assert_eq!(addr.port(), target.port);
        let Event::Invitation {
            name,
            verify: other_verify,
            addr,
            token,
        } = other.next()
        else {
            panic!("missing invitation")
        };
        assert_eq!(verify, other_verify);
        assert_eq!(name, initial.name);
        assert_eq!(addr.port(), initial.port);
        assert_eq!(initial.group, self.0.snapshot().group);
        other.0.approve(token, approve).unwrap();
        if approve {
            assert!(matches!(self.next(), Event::Joined));
            assert_eq!(target.group, self.0.snapshot().group);
            assert_ne!(target.code, other.0.snapshot().code);
            wait(|| {
                other
                    .0
                    .snapshot()
                    .members
                    .iter()
                    .any(|m| m.id == initial.id && m.online)
            });
        } else {
            assert!(matches!(self.next(), Event::Error(_)));
            assert_eq!(initial.group, self.0.snapshot().group);
        }
    }
    fn record(&self, other: &Self, expected: &[u8], realtime: bool) {
        let Event::Record {
            source,
            name,
            group,
            data,
            live,
        } = self.next()
        else {
            panic!("missing record")
        };
        let owner = other.0.snapshot();
        assert_eq!((source, name, group), (owner.id, owner.name, owner.group));
        assert_eq!(data, expected);
        assert_eq!(live, realtime);
    }
}

fn wait(mut predicate: impl FnMut() -> bool) {
    let start = Instant::now();
    while !predicate() {
        assert!(
            start.elapsed() < DEADLINE,
            "peer did not become visible in time"
        );
        thread::sleep(Duration::from_millis(35));
    }
}

#[test]
fn discover_pair_exchange_records_and_read_by_digest() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let a = Station::new(&root.path().join("a"), "书房");
    let b = Station::new(&root.path().join("b"), "笔记本");
    a.0.send(b"before".to_vec())?;
    b.join(&a, false, true);
    a.0.send(b"after".to_vec())?;
    b.record(&a, b"after", true);
    b.0.send(vec![0; 1024 * 128])?;
    a.record(&b, &vec![0; 1024 * 128], true);
    let mut buf = vec![0; 65536];
    let source = a.0.snapshot().id;
    for offset in [0u64, 65536, 8u64 << 30 | 93] {
        b.0.read(&source, [9; 32], offset, &mut buf)?;
        assert!(
            buf.iter()
                .enumerate()
                .all(|(i, x)| *x == (offset + i as u64) as u8)
        );
    }
    assert_eq!(
        b.0.read(&source, [0; 32], 0, &mut buf).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    Ok(())
}

#[test]
fn wrong_pin_rejection_and_leave_are_atomic() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let a = Station::new(&root.path().join("a"), "A");
    let b = Station::new(&root.path().join("b"), "B");
    let before = b.0.snapshot();
    let old = a.0.snapshot();
    a.0.refresh_code();
    b.0.join(&format!("{}@127.0.0.1:{}", old.code, old.port))?;
    assert!(matches!(b.next(), Event::Error(_)));
    assert!(a.1.try_recv().is_err());
    assert_eq!(before.group, b.0.snapshot().group);
    b.join(&a, true, false);
    b.join(&a, true, true);
    assert!(
        b.0.send_to_group(&before.group, b"private".to_vec())
            .is_err()
    );
    b.0.leave()?;
    assert!(matches!(b.next(), Event::Joined));
    assert!(b.0.snapshot().members.is_empty());
    assert_ne!(old.group, b.0.snapshot().group);
    assert!(b.0.read(&old.id, [9u8; 32], 0, &mut [0; 32]).is_err());
    assert!(b.0.join("42").is_err());
    assert!(b.0.join("1234@192.0.2.1:4141").is_err());
    Ok(())
}

#[test]
fn persisted_outbox_syncs_as_history_and_clear_does_not_replay() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let ap = root.path().join("a");
    let bp = root.path().join("b");
    let a = Station::new(&ap, "A");
    let b = Station::new(&bp, "B");
    b.join(&a, true, true);
    let before = b.0.snapshot();
    b.0.shutdown();
    a.0.send(b"forgotten".to_vec())?;
    a.0.clear_history();
    a.0.send(b"backlog".to_vec())?;
    a.0.shutdown();
    let a = Station::new(&ap, "A");
    let b = Station::new(&bp, "B");
    let after = b.0.snapshot();
    assert_eq!((before.id, before.group), (after.id, after.group));
    b.record(&a, b"backlog", false);
    a.0.send(b"now".to_vec())?;
    b.record(&a, b"now", true);
    Ok(())
}

#[test]
fn third_peer_gets_only_new_records_and_departure_retires_membership() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let a = Station::new(&root.path().join("a"), "A");
    let b = Station::new(&root.path().join("b"), "B");
    let c = Station::new(&root.path().join("c"), "C");
    b.join(&a, true, true);
    a.0.send(b"prior".to_vec())?;
    b.record(&a, b"prior", true);
    c.join(&b, true, true);
    wait(|| {
        [&a, &b, &c].into_iter().all(|node| {
            node.0
                .snapshot()
                .members
                .iter()
                .filter(|m| m.online)
                .count()
                == 2
        })
    });
    a.0.send(b"new".to_vec())?;
    c.record(&a, b"new", true);
    b.record(&a, b"new", true);
    c.0.leave()?;
    assert!(matches!(c.next(), Event::Joined));
    wait(|| {
        [&a, &b]
            .into_iter()
            .all(|node| node.0.snapshot().members.len() == 1)
    });
    b.0.send(b"remaining".to_vec())?;
    a.record(&b, b"remaining", true);
    assert!(c.1.try_recv().is_err());
    let group = a.0.snapshot().group;
    let source = b.0.snapshot().id;
    assert_eq!(
        c.0.read_from_group(&group, &source, [9; 32], 0, &mut [0; 1])
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    Ok(())
}

#[test]
fn real_socket_restart_keeps_the_existing_transfer_and_offline_cache() -> io::Result<()> {
    use sha2::{Digest, Sha256};
    use syncclip_core::{
        cache::Cache,
        session::Session,
        transfers::{Control, FileVersion, State},
    };
    let root = tempfile::tempdir()?;
    let source_dir = root.path().join("source");
    let source = Station::new(&source_dir, "source");
    let destination = Station::new(&root.path().join("destination"), "destination");
    destination.join(&source, true, true);
    const CHUNK: usize = 64 * 1024;
    let bytes: Vec<_> = (0..CHUNK * 3 + 97).map(|i| i as u8).collect();
    let version = FileVersion {
        size: bytes.len() as u64,
        digest: Sha256::digest(&bytes).into(),
    };
    let peer = source.0.snapshot();
    let transport = destination.0.clone();
    let session = Session::new(
        Cache::open(root.path().join("cache"))?,
        version,
        move |offset, out| transport.read_from_group(&peer.group, &peer.id, [9; 32], offset, out),
    );
    let mut head = vec![0; CHUNK];
    assert_eq!(session.read_at(0, &mut head)?, CHUNK);
    assert_eq!(head, &bytes[..CHUNK]);
    source.0.shutdown();
    let reader = session.open_reader();
    let remaining = bytes.len() - CHUNK;
    let (finish, result) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let mut tail = vec![0; remaining];
        finish
            .send(reader.read_at(CHUNK as u64, &mut tail).map(|_| tail))
            .unwrap();
    });
    wait(|| session.progress().unwrap().state == State::WaitingForSource);
    session.control(Control::Pause)?;
    let restarted = Station::new(&source_dir, "source");
    wait(|| {
        destination
            .0
            .snapshot()
            .members
            .iter()
            .any(|m| m.online && m.addr.port() == restarted.0.snapshot().port)
    });
    assert_eq!(session.progress()?.state, State::Paused);
    assert_eq!(session.progress()?.done, CHUNK as u64);
    session.control(Control::Resume)?;
    let tail = result.recv_timeout(DEADLINE).unwrap()?;
    worker.join().unwrap();
    assert_eq!(tail, &bytes[CHUNK..]);
    assert_eq!(session.progress()?.state, State::Cached);
    restarted.0.shutdown();
    destination.0.shutdown();
    let mut offline = vec![0; bytes.len()];
    session.open_reader().read_at(0, &mut offline)?;
    assert_eq!(offline, bytes);
    Ok(())
}
