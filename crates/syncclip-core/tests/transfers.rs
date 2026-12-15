use sha2::{Digest, Sha256};
use std::{fs, io};
use syncclip_core::cache::Cache;
use syncclip_core::transfers::{
    Access, Clear, Control, CopyAction, FileVersion, Read, State, Transfers,
};

fn version(data: &[u8]) -> FileVersion {
    FileVersion {
        digest: Sha256::digest(data).into(),
        size: data.len() as u64,
    }
}

fn read(action: Access) -> Read {
    let Access::Read(read) = action else {
        panic!("expected a source read, got {action:?}")
    };
    read
}

#[test]
fn repeated_requests_never_control_the_job() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut t = Transfers::new(Cache::open(&dir)?);
    let f = version(b"......abcd");
    assert_eq!(t.status(f)?, (State::Remote, 0));
    let start = read(t.request(f)?);
    let current = read(t.receive(start, b"......")?);
    assert!(t.receive(start, b"bad").is_err());
    assert_eq!(t.request(f)?, Access::Pending(State::Running));
    assert_eq!(t.resume(f)?, Access::Pending(State::Running));
    assert!(!State::Running.controls().contains(&Control::Resume));
    t.pause(f)?;
    assert_eq!(t.request(f)?, Access::Pending(State::Paused));
    assert_eq!(t.reconnected(f)?, Access::Pending(State::Paused));
    assert!(t.receive(current, b"abcd").is_err());
    t.clear(Clear::KeepJobs)?;
    assert_eq!(t.status(f)?, (State::Paused, 6));
    let resumed = read(t.resume(f)?);
    assert!(t.receive(current, b"abcd").is_err());
    assert_eq!(resumed.offset(), 6);
    t.disconnected(resumed)?;
    assert_eq!(t.request(f)?, Access::Pending(State::WaitingForSource));
    let next = read(t.reconnected(f)?);
    assert_eq!(t.reconnected(f)?, Access::Pending(State::Running));
    assert_eq!(next.offset(), 6);
    assert_eq!(t.status(f)?.0.copy_action(), CopyAction::Reference);
    let local = t.receive(next, b"abcd")?;
    assert_eq!(t.status(f)?.0.copy_action(), CopyAction::File);
    assert_eq!(t.request(f)?, local);
    assert_eq!(t.request(f)?, local);
    Ok(())
}

#[test]
fn cancelled_reads_cannot_write_to_a_replacement_job() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut t = Transfers::new(Cache::open(&dir)?);
    let f = version(b"abc");
    let stale = read(t.request(f)?);
    t.cancel(f)?;
    let active = read(t.request(f)?);
    assert!(t.receive(stale, b"abc").is_err());
    assert!(t.receive(active, b"bad").is_err());
    assert_eq!(t.status(f)?, (State::Remote, 0));
    let active = read(t.request(f)?);
    let partial = read(t.receive(active, b"a")?);
    t.clear(Clear::CancelJobs)?;
    assert!(t.receive(partial, b"bc").is_err());
    assert_eq!(read(t.request(f)?).offset(), 0);
    Ok(())
}

#[test]
fn empty_file_and_pasted_copies_are_independent_of_cache() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut t = Transfers::new(Cache::open(&dir)?);
    let f = version(b"");
    let Access::Local(cache) = t.request(f)? else {
        panic!("zero-byte file needs no data")
    };
    assert!(t.request(FileVersion { size: 1, ..f }).is_err());
    let pasted = dir.path().join("output");
    fs::copy(&cache, &pasted)?;
    fs::write(&pasted, b"edited")?;
    assert_eq!(t.request(f)?, Access::Local(cache.clone()));
    t.clear(Clear::KeepJobs)?;
    assert!(!cache.exists());
    assert_eq!(fs::read(pasted)?, b"edited");
    Ok(())
}
