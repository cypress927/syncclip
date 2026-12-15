//! Exercise a local OLE consumer against the real virtual file and transfer
//! session. No system clipboard, Explorer window or network connection is used.
#![cfg(windows)]

use sha2::{Digest, Sha256};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::Duration,
};
use syncclip_core::{
    cache::Cache,
    session::Session,
    transfers::{Control, FileVersion, State},
};
use syncclip_windows::{progress::DialogStatus, transfer_object};
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, S_OK},
        System::{
            Com::{DATADIR_GET, FORMATETC, IDataObject, IStream, TYMED_ISTREAM},
            Ole::ReleaseStgMedium,
        },
    },
    core::{HRESULT, Interface, Result},
};

const PAYLOAD: &[u8] = b"independent cursors";

fn fixture() -> (tempfile::TempDir, Session, Arc<AtomicUsize>) {
    let dir = tempfile::tempdir().unwrap();
    let fetched = Arc::new(AtomicUsize::new(0));
    let count = fetched.clone();
    let file = FileVersion {
        digest: Sha256::digest(PAYLOAD).into(),
        size: PAYLOAD.len() as u64,
    };
    let session = Session::new(Cache::open(&dir).unwrap(), file, move |offset, buf| {
        let start = offset as usize;
        buf.copy_from_slice(&PAYLOAD[start..start + buf.len()]);
        count.fetch_add(buf.len(), Ordering::SeqCst);
        Ok(())
    });
    (dir, session, fetched)
}

fn open_stream(object: &IDataObject) -> Result<IStream> {
    let mut formats = [FORMATETC::default(); 2];
    let mut fetched = 0;
    // SAFETY: the local provider enumerates a descriptor and one stream format.
    // Clone the stream reference before releasing the caller-owned media.
    unsafe {
        let list = object.EnumFormatEtc(DATADIR_GET.0 as u32)?;
        list.Next(&mut formats, Some(&mut fetched)).ok()?;
        assert_eq!(fetched, 2);
        let [info, content] = formats;
        let mut descriptor = object.GetData(&info)?;
        ReleaseStgMedium(&mut descriptor);
        object.QueryGetData(&content).ok()?;
        let mut body = object.GetData(&content)?;
        assert_eq!(body.tymed, TYMED_ISTREAM.0 as u32);
        let stream = body.u.pstm.as_ref().unwrap().clone();
        ReleaseStgMedium(&mut body);
        Ok(stream)
    }
}

fn read(stream: &IStream, bytes: &mut [u8]) -> (HRESULT, u32) {
    let mut n = u32::MAX;
    // SAFETY: bytes and n remain writable for the duration of the call.
    let status =
        unsafe { stream.Read(bytes.as_mut_ptr().cast(), bytes.len() as u32, Some(&mut n)) };
    (status, n)
}

#[test]
fn metadata_and_stream_creation_are_lazy_and_destinations_share_one_cache() -> Result<()> {
    let (_dir, session, fetched) = fixture();
    let object = transfer_object("项目素材.zip", session.clone())?;
    let first = open_stream(&object)?;
    let second = open_stream(&object)?;
    assert_eq!(session.progress()?.state, State::Remote);
    assert_eq!(fetched.load(Ordering::SeqCst), 0);

    let mut a = [0; PAYLOAD.len()];
    let mut b = [0; PAYLOAD.len()];
    assert_eq!(read(&first, &mut a[..5]), (S_OK, 5));
    assert_eq!(read(&second, &mut b[..3]), (S_OK, 3));
    assert_eq!(fetched.load(Ordering::SeqCst), 5);
    let progress = session.progress()?;
    assert_eq!((progress.state, progress.done), (State::Running, 5));
    assert_eq!(read(&first, &mut a[5..]), (S_OK, PAYLOAD.len() as u32 - 5));
    assert_eq!(session.progress()?.state, State::Cached);
    assert_eq!(read(&second, &mut b[3..]), (S_OK, PAYLOAD.len() as u32 - 3));
    assert_eq!(&a, PAYLOAD);
    assert_eq!(&b, PAYLOAD);
    let mut c = [0; PAYLOAD.len()];
    assert_eq!(
        read(&open_stream(&object)?, &mut c),
        (S_OK, PAYLOAD.len() as u32)
    );
    assert_eq!(&c, PAYLOAD);
    assert_eq!(fetched.load(Ordering::SeqCst), PAYLOAD.len());
    Ok(())
}

#[test]
fn fresh_get_data_retries_after_cancel_but_old_streams_stay_cancelled() -> Result<()> {
    let (_dir, tray, fetched) = fixture();
    let object = transfer_object("交付.bin", tray.clone())?;
    let original = open_stream(&object)?;
    let unopened = open_stream(&object)?;
    let mut buf = [0; PAYLOAD.len()];
    let cancelled = (HRESULT::from_win32(ERROR_CANCELLED.0), 0);
    assert_eq!(read(&original, &mut buf[..3]), (S_OK, 3));
    tray.control(Control::Cancel)?;
    assert!(tray.progress()?.cancelled);
    // SAFETY: Clone returns an independent cursor on the same stream generation.
    let stale = unsafe { original.Clone()? };
    let replacement = open_stream(&object)?;
    assert!(tray.progress()?.cancelled);
    assert_eq!(read(&original, &mut buf), cancelled);
    assert_eq!(read(&unopened, &mut buf), cancelled);
    assert_eq!(fetched.load(Ordering::SeqCst), 3);
    assert_eq!(read(&replacement, &mut buf[..2]), (S_OK, 2));
    assert!(!tray.progress()?.cancelled);
    assert_eq!(read(&stale, &mut buf), cancelled);
    assert_eq!(tray.progress()?.done, 2);
    assert_eq!(
        read(&replacement, &mut buf[2..]),
        (S_OK, PAYLOAD.len() as u32 - 2)
    );
    assert_eq!(&buf, PAYLOAD);
    assert_eq!(tray.progress()?.state, State::Cached);
    assert_eq!(read(&original, &mut buf), cancelled);
    assert_eq!(fetched.load(Ordering::SeqCst), 3 + PAYLOAD.len());
    tray.shutdown()?;
    assert_eq!(read(&open_stream(&object)?, &mut buf), cancelled);
    Ok(())
}

#[test]
fn paused_ole_read_wakes_on_resume_or_cancellation() -> Result<()> {
    const LIMIT: Duration = Duration::from_secs(5);
    for command in [Control::Resume, Control::Cancel] {
        let (_dir, session, fetched) = fixture();
        let reader = session.clone();
        let (ready, paused) = mpsc::channel();
        let (finish, result) = mpsc::channel();
        // Construct and use COM interfaces only on the consumer thread.
        let worker = thread::spawn(move || {
            let object = transfer_object("read.bin", reader.clone()).unwrap();
            let stream = open_stream(&object).unwrap();
            let mut byte = [0];
            assert_eq!(read(&stream, &mut byte), (S_OK, 1));
            reader.control(Control::Pause).unwrap();
            ready.send(()).unwrap();
            let outcome = read(&stream, &mut byte);
            finish.send((outcome, byte[0])).unwrap();
        });
        paused.recv_timeout(LIMIT).unwrap();
        assert_eq!(
            result.recv_timeout(Duration::from_millis(100)),
            Err(RecvTimeoutError::Timeout)
        );
        assert_eq!(session.progress()?.state, State::Paused);
        assert_eq!(fetched.load(Ordering::SeqCst), 1);
        session.control(command)?;
        let (outcome, byte) = result.recv_timeout(LIMIT).unwrap();
        worker.join().unwrap();
        if command == Control::Resume {
            assert_eq!(outcome, (S_OK, 1));
            assert_eq!(byte, PAYLOAD[1]);
            assert_eq!(session.progress()?.done, 2);
        } else {
            assert_eq!(outcome, (HRESULT::from_win32(ERROR_CANCELLED.0), 0));
            assert_eq!(fetched.load(Ordering::SeqCst), 1);
        }
    }
    Ok(())
}

#[test]
fn native_dialog_and_tray_control_one_cursor() -> Result<()> {
    use DialogStatus::{Cancelled, Paused, Running};
    let (_dir, tray, fetched) = fixture();
    let shell = tray.clone();
    let stream = open_stream(&transfer_object("交付.bin", tray.clone())?)?;
    let mut bytes = [0; 3];
    assert_eq!(read(&stream, &mut bytes), (S_OK, 3));
    shell.control(Running.change_to(Paused).unwrap())?;
    assert_eq!(tray.progress()?.state, State::Paused);
    assert_eq!(tray.progress()?.done, 3);
    tray.control(Control::Resume)?;
    assert_eq!(Paused.change_to(Paused), None);
    assert_eq!(read(&stream, &mut bytes), (S_OK, 3));
    assert_eq!(bytes, PAYLOAD[3..6]);
    tray.control(Control::Pause)?;
    assert_eq!(Running.change_to(Running), None);
    assert_eq!(shell.progress()?.state, State::Paused);
    shell.control(Paused.change_to(Running).unwrap())?;
    assert_eq!(tray.progress()?.done, 6);
    shell.control(Running.change_to(Cancelled).unwrap())?;
    assert_eq!(
        read(&stream, &mut bytes),
        (HRESULT::from_win32(ERROR_CANCELLED.0), 0)
    );
    assert_eq!(fetched.load(Ordering::SeqCst), 6);
    Ok(())
}

#[test]
fn late_end_operation_cannot_cancel_a_new_paste() -> Result<()> {
    use windows::Win32::UI::Shell::{COPYENGINE_E_USER_CANCELLED, IDataObjectAsyncCapability};
    let (_dir, tray, _fetched) = fixture();
    let object = transfer_object("交付.bin", tray.clone())?;
    let operation: IDataObjectAsyncCapability = object.cast()?;
    let mut bytes = [0; 2];
    // SAFETY: the object is ours and the reserved bind context is null.
    unsafe { operation.StartOperation(None)? };
    let first = open_stream(&object)?;
    assert_eq!(read(&first, &mut bytes), (S_OK, 2));
    tray.control(Control::Cancel)?;
    let next = open_stream(&object)?;
    assert_eq!(read(&next, &mut bytes), (S_OK, 2));
    // SAFETY: finish the old operation after another consumer started reading.
    unsafe { operation.EndOperation(COPYENGINE_E_USER_CANCELLED, None, 0)? };
    assert_eq!(tray.progress()?.state, State::Running);
    assert_eq!(read(&next, &mut bytes), (S_OK, 2));
    assert_eq!(tray.progress()?.done, 4);
    Ok(())
}

#[test]
fn async_target_cancellation_is_observed_without_polling_or_timeout_guesses() -> Result<()> {
    use windows::Win32::UI::Shell::{COPYENGINE_E_USER_CANCELLED, IDataObjectAsyncCapability};
    let (_dir, tray, fetched) = fixture();
    let object = transfer_object("交付.bin", tray.clone())?;
    let operation: IDataObjectAsyncCapability = object.cast()?;
    let stream = open_stream(&object)?;
    let mut bytes = [0; 2];
    // SAFETY: these methods use null reserved arguments and our own object.
    unsafe {
        assert!(operation.GetAsyncMode()?.as_bool());
        operation.StartOperation(None)?;
        operation.StartOperation(None)?;
        assert!(operation.InOperation()?.as_bool());
        assert_eq!(read(&stream, &mut bytes), (S_OK, 2));
        operation.EndOperation(COPYENGINE_E_USER_CANCELLED, None, 0)?;
        assert!(operation.InOperation()?.as_bool());
        assert_eq!(tray.progress()?.state, State::Running);
        operation.EndOperation(COPYENGINE_E_USER_CANCELLED, None, 0)?;
        assert!(!operation.InOperation()?.as_bool());
    }
    assert_eq!(tray.progress()?.state, State::Remote);
    assert_eq!(
        read(&stream, &mut bytes),
        (HRESULT::from_win32(ERROR_CANCELLED.0), 0)
    );
    assert_eq!(fetched.load(Ordering::SeqCst), 2);
    Ok(())
}
