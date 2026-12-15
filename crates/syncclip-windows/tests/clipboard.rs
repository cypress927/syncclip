//! Tests use local COM objects and temporary caches only. They never claim
//! the desktop clipboard, read user content, or launch the shell.
#![cfg(windows)]

use sha2::{Digest, Sha256};
use syncclip_core::{
    cache::Cache,
    session::Session,
    transfers::{Control, FileVersion, State},
};
use syncclip_windows::transfer_objects;
use windows::{
    Win32::{
        Foundation::{DV_E_LINDEX, ERROR_CANCELLED, S_OK},
        System::{
            Com::{DATADIR_GET, FORMATETC, IDataObject, IStream},
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Ole::ReleaseStgMedium,
        },
        UI::Shell::{COPYENGINE_E_USER_CANCELLED, IDataObjectAsyncCapability},
    },
    core::{HRESULT, Interface, Result},
};
use windows_sys::Win32::UI::Shell::FILEDESCRIPTORW;

fn source(dir: &tempfile::TempDir, bytes: &'static [u8]) -> Session {
    Session::new(
        Cache::open(dir).unwrap(),
        FileVersion {
            digest: Sha256::digest(bytes).into(),
            size: bytes.len() as u64,
        },
        move |offset, out| {
            out.copy_from_slice(&bytes[offset as usize..offset as usize + out.len()]);
            Ok(())
        },
    )
}

fn formats(object: &IDataObject) -> Result<[FORMATETC; 3]> {
    let mut formats = [FORMATETC::default(); 3];
    let mut count = 0;
    // SAFETY: the enumerator fills exactly the requested three slots.
    unsafe {
        let list = object.EnumFormatEtc(DATADIR_GET.0 as u32)?;
        list.Next(&mut formats, Some(&mut count)).ok()?;
    }
    assert_eq!(count, 3);
    Ok(formats)
}

fn stream(object: &IDataObject, fmt: &FORMATETC) -> Result<IStream> {
    // SAFETY: these formats are the file-content streams advertised by object.
    unsafe {
        let mut medium = object.GetData(fmt)?;
        let stream = medium.u.pstm.as_ref().unwrap().clone();
        ReleaseStgMedium(&mut medium);
        Ok(stream)
    }
}

fn read(source: &IStream, buf: &mut [u8]) -> (HRESULT, u32) {
    let mut size = 0u32;
    // SAFETY: the buffer and byte count are live writable objects.
    let hr = unsafe { source.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut size)) };
    (hr, size)
}

#[test]
fn unicode_file_group_descriptors_are_lazy_and_indexed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let first = source(&dir, b"abcd");
    let second = source(&dir, b"XYZ");
    let object = transfer_objects(vec![
        ("项目.bin".into(), first.clone()),
        ("文档 🦀.zip".into(), second.clone()),
    ])?;
    let [group, a, b] = formats(&object)?;
    assert_eq!((group.lindex, a.lindex, b.lindex), (-1, 0, 1));
    // SAFETY: our first format is a packed HGLOBAL. Validate its size before
    // reading both variable-length array entries. Never store a pointer to it.
    unsafe {
        let mut desc = object.GetData(&group)?;
        let handle = desc.u.hGlobal;
        assert!(GlobalSize(handle) >= 4 + 2 * size_of::<FILEDESCRIPTORW>());
        let ptr = GlobalLock(handle).cast::<u8>();
        assert!(!ptr.is_null());
        let count = ptr.cast::<u32>().read_unaligned();
        let items = ptr.add(4).cast::<[FILEDESCRIPTORW; 2]>().read_unaligned();
        let _ = GlobalUnlock(handle);
        ReleaseStgMedium(&mut desc);
        assert_eq!(count, 2);
        for (index, item) in items.iter().enumerate() {
            let wide = item.cFileName;
            let len = wide.iter().position(|x| *x == 0).unwrap();
            assert_eq!(
                String::from_utf16(&wide[..len]).unwrap(),
                ["项目.bin", "文档 🦀.zip"][index]
            );
        }
        assert_eq!(
            object.QueryGetData(&FORMATETC { lindex: 2, ..b }),
            DV_E_LINDEX
        );
    }
    let x = stream(&object, &a)?;
    let y = stream(&object, &b)?;
    assert_eq!(first.progress()?.state, State::Remote);
    assert_eq!(second.progress()?.state, State::Remote);
    let mut bytes = [0; 4];
    assert_eq!(read(&y, &mut bytes[..3]), (S_OK, 3));
    assert_eq!(&bytes[..3], b"XYZ");
    assert_eq!(first.progress()?.state, State::Remote);
    assert_eq!(second.progress()?.state, State::Cached);
    assert_eq!(read(&x, &mut bytes), (S_OK, 4));
    assert_eq!(&bytes, b"abcd");
    Ok(())
}

#[test]
fn opening_an_empty_member_publishes_a_verified_empty_cache() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let empty = Session::new(
        Cache::open(&dir)?,
        FileVersion {
            digest: Sha256::digest([]).into(),
            size: 0,
        },
        |_, _| panic!("an empty file needs no source reads"),
    );
    let object = transfer_objects(vec![
        ("empty".into(), empty.clone()),
        ("nonempty".into(), source(&dir, b"data")),
    ])?;
    let [_, a, _] = formats(&object)?;
    assert_eq!(empty.progress()?.state, State::Remote);
    let _stream = stream(&object, &a)?;
    assert_eq!(empty.progress()?.state, State::Cached);
    Ok(())
}

#[test]
fn group_cancel_leaves_completed_items_and_rejects_old_readers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let first = source(&dir, b"abcd");
    let second = source(&dir, b"XYZ");
    let object = transfer_objects(vec![
        ("a".into(), first.clone()),
        ("b".into(), second.clone()),
    ])?;
    let operation: IDataObjectAsyncCapability = object.cast()?;
    // SAFETY: operation is negotiated on our own object. No bind context.
    unsafe { operation.StartOperation(None)? };
    let [_, a, b] = formats(&object)?;
    let x = stream(&object, &a)?;
    let y = stream(&object, &b)?;
    let mut buf = [0; 4];
    assert_eq!(read(&x, &mut buf), (S_OK, 4));
    assert_eq!(read(&y, &mut buf[..1]), (S_OK, 1));
    second.control(Control::Pause)?;
    // SAFETY: closes the operation started above on our own data object.
    unsafe { operation.EndOperation(COPYENGINE_E_USER_CANCELLED, None, 0)? };
    assert_eq!(first.progress()?.state, State::Cached);
    assert!(second.progress()?.cancelled);
    assert_eq!(
        read(&y, &mut buf[..1]),
        (HRESULT::from_win32(ERROR_CANCELLED.0), 0)
    );
    assert_eq!(read(&stream(&object, &b)?, &mut buf[..3]), (S_OK, 3));
    assert_eq!(&buf[..3], b"XYZ");
    Ok(())
}

#[test]
fn empty_group_and_invalid_member_fail_before_reading() {
    let dir = tempfile::tempdir().unwrap();
    let file = source(&dir, b"sample");
    assert!(transfer_objects(vec![]).is_err());
    assert!(
        transfer_objects(vec![
            ("a".into(), file.clone()),
            ("../b".into(), file.clone())
        ])
        .is_err()
    );
    assert_eq!(file.progress().unwrap().state, State::Remote);
}
