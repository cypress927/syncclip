use sha2::{Digest, Sha256};
use std::{
    io::{self, ErrorKind},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};
use syncclip_core::{
    cache::Cache,
    session::{Progress, Session},
    transfers::{Control, FileVersion, State},
};
use tempfile::tempdir;

const DATA: &[u8] = b"abcdefghij";
const TIMEOUT: Duration = Duration::from_secs(5);

fn version() -> FileVersion {
    FileVersion {
        digest: Sha256::digest(DATA).into(),
        size: DATA.len() as u64,
    }
}

fn read(session: &Session, offset: u64, size: usize) -> io::Result<Vec<u8>> {
    let mut output = vec![0; size];
    let n = session.read_at(offset, &mut output)?;
    output.truncate(n);
    Ok(output)
}

// A timeout turns a missed wake-up into a test failure instead of a hung suite.
fn reader(session: &Session, offset: u64) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let session = session.clone();
    let (ready, started) = mpsc::channel();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        ready.send(()).unwrap();
        let result = read(&session, offset, DATA.len());
        drop(session);
        let _ = tx.send(result);
    });
    started.recv_timeout(TIMEOUT).unwrap();
    rx
}

#[test]
fn readers_share_progress_prefix_and_cache_across_pause_resume() -> io::Result<()> {
    let dir = tempdir()?;
    let ranges = Arc::new(Mutex::new(Vec::new()));
    let requests = ranges.clone();
    let tray = Session::new(Cache::open(&dir)?, version(), move |offset, out| {
        requests.lock().unwrap().push((offset, out.len()));
        let start = offset as usize;
        out.copy_from_slice(&DATA[start..start + out.len()]);
        Ok(())
    });
    let dialog = tray.clone();
    assert_eq!(tray.progress()?.state, State::Remote);
    assert!(ranges.lock().unwrap().is_empty());
    assert_eq!(read(&dialog, 0, 6)?, b"abcdef");
    assert_eq!(read(&tray, 1, 3)?, b"bcd");
    assert_eq!(*ranges.lock().unwrap(), [(0, 6)]);

    dialog.control(Control::Pause)?;
    tray.control(Control::Pull)?;
    let first = reader(&tray, 0);
    let second = reader(&dialog, 6);
    assert!(matches!(
        first.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    assert_eq!(
        tray.progress()?,
        Progress {
            state: State::Paused,
            done: 6,
            cancelled: false,
            total: 10
        }
    );
    assert_eq!(tray.progress()?, dialog.progress()?);
    tray.control(Control::Resume)?;
    dialog.control(Control::Resume)?;
    assert_eq!(first.recv_timeout(TIMEOUT).unwrap()?, DATA);
    assert_eq!(second.recv_timeout(TIMEOUT).unwrap()?, &DATA[6..]);
    assert_eq!(dialog.progress()?.state, State::Cached);
    assert_eq!(read(&tray, 0, 99)?, DATA);
    assert!(read(&tray, 10, 5)?.is_empty());
    assert_eq!(*ranges.lock().unwrap(), [(0, 6), (6, 4)]);

    // A fresh session can paste offline without invoking its source at all.
    let offline = Session::new(Cache::open(&dir)?, version(), |_, _| panic!("cache miss"));
    assert_eq!(read(&offline, 0, 10)?, DATA);
    Ok(())
}

#[test]
fn cancel_wakes_paused_reader_and_other_waiters() -> io::Result<()> {
    let dir = tempdir()?;
    let tray = Session::new(Cache::open(&dir)?, version(), |_, _| panic!("paused"));
    tray.control(Control::Pull)?;
    tray.control(Control::Pause)?;
    let a = reader(&tray, 0);
    let b = reader(&tray, 4);
    assert!(matches!(
        a.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    tray.control(Control::Cancel)?;
    tray.control(Control::Resume)?;
    for result in [a, b] {
        assert_eq!(
            result.recv_timeout(TIMEOUT).unwrap().unwrap_err().kind(),
            ErrorKind::Interrupted
        );
    }
    assert_eq!(tray.progress()?.state, State::Remote);
    assert_eq!(
        read(&tray, 0, 1).unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    Ok(())
}

#[test]
fn cancel_during_source_io_discards_the_late_chunk() -> io::Result<()> {
    let dir = tempdir()?;
    let (entered, started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    let session = Session::new(Cache::open(&dir)?, version(), move |offset, out| {
        if offset != 0 {
            entered.send(offset).unwrap();
            gate.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
        }
        out.copy_from_slice(&DATA[offset as usize..offset as usize + out.len()]);
        Ok(())
    });
    assert_eq!(read(&session, 0, 3)?, b"abc");
    let result = reader(&session, 3);
    assert_eq!(started.recv_timeout(TIMEOUT).unwrap(), 3);
    session.control(Control::Cancel)?;
    let replacement = session.open_reader();
    assert!(session.progress()?.cancelled);
    release.send(()).unwrap();
    assert_eq!(
        result.recv_timeout(TIMEOUT).unwrap().unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    assert_eq!(
        session.progress()?,
        Progress {
            state: State::Remote,
            done: 0,
            cancelled: true,
            total: 10
        }
    );
    let cache = Cache::open(&dir)?;
    let file = version();
    assert!(cache.cached(&file.digest)?.is_none());
    let fresh = cache.begin(file.digest, file.size)?;
    assert_eq!(fresh.offset(), 0);
    fresh.cancel()?;
    assert_eq!(read(&replacement, 0, 10)?, DATA);
    assert!(!session.progress()?.cancelled);
    assert_eq!(
        read(&session, 0, 1).unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    Ok(())
}

#[test]
fn next_paste_can_finish_before_cancelled_source_returns() -> io::Result<()> {
    let dir = tempdir()?;
    let (entered, started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    let session = Session::new(Cache::open(&dir)?, version(), move |offset, out| {
        if offset != 0 {
            entered.send(()).unwrap();
            gate.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
            out.fill(0xff);
        } else {
            out.copy_from_slice(&DATA[..out.len()]);
        }
        Ok(())
    });
    assert_eq!(read(&session, 0, 3)?, &DATA[..3]);
    let late = reader(&session, 3);
    started.recv_timeout(TIMEOUT).unwrap();
    session.control(Control::Cancel)?;
    let replacement = session.open_reader();
    assert_eq!(
        reader(&replacement, 0).recv_timeout(TIMEOUT).unwrap()?,
        DATA
    );
    release.send(()).unwrap();
    assert_eq!(
        late.recv_timeout(TIMEOUT).unwrap().unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    assert_eq!(session.progress()?.state, State::Cached);
    assert_eq!(read(&replacement, 0, DATA.len())?, DATA);
    Ok(())
}

#[test]
fn explicit_pull_after_cancel_starts_a_new_reader_only() -> io::Result<()> {
    let dir = tempdir()?;
    let tray = Session::new(Cache::open(&dir)?, version(), |pos, out| {
        out.copy_from_slice(&DATA[pos as usize..pos as usize + out.len()]);
        Ok(())
    });
    let first = tray.open_reader();
    assert_eq!(read(&first, 0, 3)?, b"abc");
    tray.control(Control::Cancel)?;
    tray.control(Control::Pull)?;
    assert!(!tray.progress()?.cancelled);
    assert_eq!(tray.progress()?.state, State::Running);
    assert_eq!(
        read(&first, 0, 1).unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    assert_eq!(read(&tray.open_reader(), 0, DATA.len())?, DATA);
    Ok(())
}

#[test]
fn shutdown_wakes_waiters_and_rejects_even_new_readers() -> io::Result<()> {
    let dir = tempdir()?;
    let session = Session::new(Cache::open(&dir)?, version(), |_, _| panic!("stopped"));
    session.control(Control::Pull)?;
    session.control(Control::Pause)?;
    let paused = reader(&session, 0);
    assert!(matches!(
        paused.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    session.shutdown()?;
    assert_eq!(
        paused.recv_timeout(TIMEOUT).unwrap().unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    let next = session.open_reader();
    next.control(Control::Pull)?;
    assert_eq!(
        read(&next, 0, 1).unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    assert!(next.progress()?.cancelled);
    Ok(())
}

#[test]
fn transient_disconnect_retries_the_same_offset_without_new_task() -> io::Result<()> {
    let dir = tempdir()?;
    let offsets = Arc::new(Mutex::new(Vec::new()));
    let attempts = offsets.clone();
    let session = Session::new(Cache::open(&dir)?, version(), move |pos, out| {
        let mut log = attempts.lock().unwrap();
        log.push(pos);
        if log.len() == 2 {
            return Err(ErrorKind::ConnectionReset.into());
        }
        out.copy_from_slice(&DATA[pos as usize..pos as usize + out.len()]);
        Ok(())
    });
    assert_eq!(read(&session, 0, 4)?, b"abcd");
    let output = reader(&session, 4);
    assert_eq!(output.recv_timeout(TIMEOUT).unwrap()?, &DATA[4..]);
    assert_eq!(*offsets.lock().unwrap(), [0, 4, 4]);
    assert_eq!(session.progress()?.state, State::Cached);
    Ok(())
}

#[test]
fn manually_pausing_during_retry_blocks_an_automatic_resume() -> io::Result<()> {
    let dir = tempdir()?;
    let (tx, rx) = mpsc::channel();
    let session = Session::new(Cache::open(&dir)?, version(), move |_, _| {
        tx.send(()).unwrap();
        Err(ErrorKind::NotConnected.into())
    });
    let out = reader(&session, 0);
    rx.recv_timeout(TIMEOUT).unwrap();
    let start = std::time::Instant::now();
    while session.progress()?.state != State::WaitingForSource {
        assert!(start.elapsed() < TIMEOUT);
        thread::yield_now();
    }
    session.control(Control::Pause)?;
    assert!(rx.recv_timeout(Duration::from_millis(350)).is_err());
    assert_eq!(session.progress()?.state, State::Paused);
    session.control(Control::Cancel)?;
    assert_eq!(
        out.recv_timeout(TIMEOUT).unwrap().unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    Ok(())
}
