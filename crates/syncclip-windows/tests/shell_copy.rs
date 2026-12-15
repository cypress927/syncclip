//! System-level smoke test of virtual content copied to Shell file streams.
//! Uses only generated data, a private temporary folder and no clipboard.
#![cfg(windows)]

use sha2::{Digest, Sha256};
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use syncclip_core::{
    cache::Cache,
    session::Session,
    transfers::{FileVersion, State},
};
use syncclip_windows::transfer_object;
use windows::{
    Win32::{
        Foundation::DV_E_FORMATETC,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize, DATADIR_GET, FORMATETC, IDataObject, STGC_DEFAULT,
            STGM_SHARE_EXCLUSIVE, STGM_WRITE, TYMED_ISTREAM,
        },
        System::Ole::ReleaseStgMedium,
        UI::Shell::{
            FOF_NO_UI, FOFX_EARLYFAILURE, FOFX_NOCOPYHOOKS, FileOperation, IFileOperation,
            IShellItem, SHCreateItemFromParsingName, SHCreateStreamOnFileEx,
        },
    },
    core::{HSTRING, Result},
};

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances successful initialization on this same test thread.
        unsafe { CoUninitialize() }
    }
}

// Some versions of IFileOperation only ask for ID lists or HDROP. A direct
// Shell stream destination still exercises the real Windows writer in this case.
fn copy_to_shell_stream(object: &IDataObject, output: &std::path::Path, size: u64) -> Result<()> {
    let path = HSTRING::from(output.as_os_str());
    let mut formats = [FORMATETC::default(); 2];
    let mut fetched = 0;
    // SAFETY: we read the virtual file formats from our object, clone the
    // stream before releasing its medium, and use a fresh temporary file.
    unsafe {
        let list = object.EnumFormatEtc(DATADIR_GET.0 as u32)?;
        list.Next(&mut formats, Some(&mut fetched)).ok()?;
        assert_eq!(fetched, 2);
        let mut medium = object.GetData(&formats[1])?;
        assert_eq!(medium.tymed, TYMED_ISTREAM.0 as u32);
        let source = medium.u.pstm.as_ref().unwrap().clone();
        ReleaseStgMedium(&mut medium);
        let target =
            SHCreateStreamOnFileEx(&path, (STGM_WRITE | STGM_SHARE_EXCLUSIVE).0, 0, true, None)?;
        let (mut read, mut written) = (0, 0);
        source.CopyTo(&target, size, Some(&mut read), Some(&mut written))?;
        target.Commit(STGC_DEFAULT)?;
        assert_eq!((read, written), (size, size));
    }
    Ok(())
}

#[test]
fn shell_copy_from_virtual_file_uses_shared_cache_without_clipboard() -> Result<()> {
    // SAFETY: the test thread owns its STA through the last COM release.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let _apartment = Apartment;
    let root = tempfile::tempdir()?;
    let payload: Vec<_> = (0..256 * 1024 + 13).map(|i| (i % 251) as u8).collect();
    let file = FileVersion {
        digest: Sha256::digest(&payload).into(),
        size: payload.len() as u64,
    };
    let fetched = Arc::new(AtomicUsize::new(0));
    let count = fetched.clone();
    let session = Session::new(
        Cache::open(root.path().join("cache"))?,
        file,
        move |offset, buf| {
            let pos = offset as usize;
            buf.copy_from_slice(&payload[pos..pos + buf.len()]);
            count.fetch_add(buf.len(), Ordering::SeqCst);
            Ok(())
        },
    );
    let name = "项目素材.bin";
    let object = transfer_object(name, session.clone())?;
    for label in ["first", "second"] {
        let destination = root.path().join(label);
        fs::create_dir(&destination)?;
        let path = HSTRING::from(destination.as_os_str());
        // SAFETY: valid interfaces and path on this STA. Disable Shell UI and
        // copy hooks before submitting the sole generated file for copying.
        unsafe {
            let folder: IShellItem = SHCreateItemFromParsingName(&path, None)?;
            let operation: IFileOperation =
                CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            operation.SetOperationFlags(FOF_NO_UI | FOFX_EARLYFAILURE | FOFX_NOCOPYHOOKS)?;
            match operation.CopyItems(&object, &folder) {
                Ok(()) => {
                    let performed = operation.PerformOperations();
                    let aborted = operation.GetAnyOperationsAborted();
                    performed?;
                    assert!(!aborted?.as_bool());
                }
                Err(error) if error.code() == DV_E_FORMATETC => {
                    eprintln!(
                        "CopyItems rejected virtual format ({:?}); verifying SHCreateStreamOnFileEx instead.",
                        error.code()
                    );
                    if label == "first" {
                        assert_eq!(session.progress()?.done, 0);
                    }
                    copy_to_shell_stream(&object, &destination.join(name), file.size)?;
                }
                Err(error) => return Err(error),
            }
        }
        let copied = fs::read(destination.join(name))?;
        assert_eq!(copied.len() as u64, file.size);
        assert_eq!(<[u8; 32]>::from(Sha256::digest(&copied)), file.digest);
        assert_eq!(session.progress()?.state, State::Cached);
        assert_eq!(fetched.load(Ordering::SeqCst) as u64, file.size);
    }
    Ok(())
}
