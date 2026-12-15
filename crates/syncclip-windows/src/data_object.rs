//! Read-only virtual file. Enumerating formats and reading the descriptor never
//! opens the content stream. The caller decides when to publish the data object.

use crate::{VirtualFileFormats, file_group_descriptor};
use std::mem::{ManuallyDrop, size_of};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use windows::{
    Win32::{
        Foundation::{
            DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX,
            DV_E_TYMED, E_ABORT, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_POINTER, ERROR_CANCELLED,
            GlobalFree, HGLOBAL, OLE_E_ADVISENOTSUPPORTED, S_OK,
        },
        System::{
            Com::{
                DATADIR_GET, FORMATETC, IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl,
                IEnumFORMATETC, IEnumSTATDATA, IStream, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        },
        UI::Shell::{
            COPYENGINE_E_CANCELLED, COPYENGINE_E_USER_CANCELLED, IDataObjectAsyncCapability,
            IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
        },
    },
    core::{BOOL, Error, HRESULT, Ref, Result, implement},
};
use windows_sys::Win32::UI::Shell::FILEDESCRIPTORW;

/// `open` must return a fresh stream at offset zero for each content request.
/// The streams may share a single download and its underlying cache.
pub fn virtual_file(
    name: &str,
    size: u64,
    open: impl Fn() -> Result<IStream> + Send + Sync + 'static,
) -> Result<IDataObject> {
    virtual_files_with_cancel(
        &[(name.to_owned(), size)],
        move |_| open(),
        || Box::new(|| Ok(())),
    )
}

type Cancel = Box<dyn FnOnce() -> Result<()> + Send>;

#[derive(Default)]
struct Operations {
    count: usize,
    cancel: Option<Cancel>,
}

pub(crate) fn virtual_files_with_cancel(
    files: &[(String, u64)],
    open: impl Fn(usize) -> Result<IStream> + Send + Sync + 'static,
    capture_cancel: impl Fn() -> Cancel + Send + Sync + 'static,
) -> Result<IDataObject> {
    if files.is_empty() || files.len() > 4096 {
        return Err(Error::new(E_INVALIDARG, "一次复制需选择 1 至 4096 个文件"));
    }
    let descriptors = files
        .iter()
        .map(|(name, size)| {
            file_group_descriptor(name, *size)
                .map(|group| group.fgd[0])
                .map_err(|e| Error::new(E_INVALIDARG, e.to_string()))
        })
        .collect::<Result<Vec<_>>>()?;
    let formats = VirtualFileFormats::register().map_err(|e| Error::new(E_FAIL, e.to_string()))?;
    Ok(VirtualFile {
        formats,
        descriptors,
        open: Box::new(open),
        capture_cancel: Box::new(capture_cancel),
        async_mode: AtomicBool::new(true),
        operations: Mutex::default(),
    }
    .into())
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct VirtualFile {
    formats: VirtualFileFormats,
    descriptors: Vec<FILEDESCRIPTORW>,
    open: Box<dyn Fn(usize) -> Result<IStream> + Send + Sync>,
    capture_cancel: Box<dyn Fn() -> Cancel + Send + Sync>,
    async_mode: AtomicBool,
    operations: Mutex<Operations>,
}

// Only consumers that negotiated this optional interface report completion.
// A quiet stream is not evidence of a user pause or cancellation.
impl IDataObjectAsyncCapability_Impl for VirtualFile_Impl {
    fn SetAsyncMode(&self, enabled: BOOL) -> Result<()> {
        self.async_mode.store(enabled.as_bool(), Ordering::Release);
        Ok(())
    }
    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(self.async_mode.load(Ordering::Acquire).into())
    }
    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        let mut ops = self.operations.lock().map_err(|_| E_FAIL)?;
        if ops.count == 0 {
            // EndOperation carries no per-destination ID. Only the last close
            // can cancel, and only for the generation at the first open.
            ops.cancel = Some(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.capture_cancel)()))
                    .map_err(|_| E_FAIL)?,
            );
        }
        ops.count = ops.count.checked_add(1).ok_or(E_FAIL)?;
        Ok(())
    }
    fn InOperation(&self) -> Result<BOOL> {
        Ok((self.operations.lock().map_err(|_| E_FAIL)?.count > 0).into())
    }
    fn EndOperation(&self, result: HRESULT, _: Ref<IBindCtx>, _: u32) -> Result<()> {
        let mut ops = self.operations.lock().map_err(|_| E_FAIL)?;
        ops.count = ops.count.saturating_sub(1);
        if ops.count > 0 {
            return Ok(());
        }
        let cancel = ops.cancel.take();
        drop(ops);
        if let Some(cancel) = cancel
            && (matches!(
                result,
                E_ABORT | DRAGDROP_S_CANCEL | COPYENGINE_E_CANCELLED | COPYENGINE_E_USER_CANCELLED
            ) || result == HRESULT::from_win32(ERROR_CANCELLED.0))
        {
            return std::panic::catch_unwind(std::panic::AssertUnwindSafe(cancel))
                .map_err(|_| E_FAIL)?;
        }
        Ok(())
    }
}

impl VirtualFile {
    fn formats(&self) -> [FORMATETC; 2] {
        self.formats.formats().map(|f| FORMATETC {
            cfFormat: f.cfFormat,
            dwAspect: f.dwAspect,
            lindex: f.lindex,
            tymed: f.tymed,
            ..Default::default()
        })
    }

    fn select(&self, req: *const FORMATETC) -> Result<FORMATETC> {
        // SAFETY: the COM caller supplies a readable FORMATETC. Reject null.
        let req = unsafe { req.as_ref() }.ok_or(E_POINTER)?;
        let mut fmt = self
            .formats()
            .into_iter()
            .find(|fmt| fmt.cfFormat == req.cfFormat)
            .ok_or(DV_E_FORMATETC)?;
        if req.dwAspect != fmt.dwAspect {
            return Err(DV_E_DVASPECT.into());
        }
        if fmt.lindex == 0 && (0..self.descriptors.len() as i32).contains(&req.lindex) {
            fmt.lindex = req.lindex;
        } else if req.lindex != fmt.lindex {
            return Err(DV_E_LINDEX.into());
        }
        if req.tymed & fmt.tymed == 0 {
            return Err(DV_E_TYMED.into());
        }
        Ok(fmt)
    }

    fn descriptor_handle(&self) -> Result<HGLOBAL> {
        // FILEGROUPDESCRIPTORW has a variable-length final array after cItems.
        // SAFETY: count is bounded. The allocation holds precisely the count
        // and the contiguous array. Ownership passes through STGMEDIUM.
        unsafe {
            let count = self.descriptors.len();
            let length = size_of::<u32>() + count * size_of::<FILEDESCRIPTORW>();
            let handle = GlobalAlloc(GMEM_MOVEABLE, length)?;
            let dest = GlobalLock(handle);
            if dest.is_null() {
                let err = Error::from_thread();
                let _ = GlobalFree(Some(handle));
                return Err(err);
            }
            dest.cast::<u32>().write_unaligned(count as u32);
            std::ptr::copy_nonoverlapping(
                self.descriptors.as_ptr().cast::<u8>(),
                dest.cast::<u8>().add(size_of::<u32>()),
                length - size_of::<u32>(),
            );
            // The final successful unlock also returns zero.
            let _ = GlobalUnlock(handle);
            Ok(handle)
        }
    }
}

#[allow(non_snake_case)]
impl IDataObject_Impl for VirtualFile_Impl {
    fn GetData(&self, req: *const FORMATETC) -> Result<STGMEDIUM> {
        let fmt = self.select(req)?;
        let u = if fmt.tymed == TYMED_HGLOBAL.0 as u32 {
            STGMEDIUM_0 {
                hGlobal: self.descriptor_handle()?,
            }
        } else {
            let stream = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.open)(fmt.lindex as usize)
            }))
            .map_err(|_| E_FAIL)??;
            STGMEDIUM_0 {
                pstm: ManuallyDrop::new(Some(stream)),
            }
        };
        // With no custom releaser, the receiver calls ReleaseStgMedium once.
        Ok(STGMEDIUM {
            tymed: fmt.tymed,
            u,
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }

    fn QueryGetData(&self, req: *const FORMATETC) -> HRESULT {
        self.select(req).map_or_else(|error| error.code(), |_| S_OK)
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let [group, content] = self.formats();
        let mut formats = Vec::with_capacity(1 + self.descriptors.len());
        formats.push(group);
        for index in 0..self.descriptors.len() {
            formats.push(FORMATETC {
                lindex: index as i32,
                ..content
            });
        }
        // SAFETY: formats are initialized, device independent and copied by Shell.
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn GetCanonicalFormatEtc(&self, input: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if input.is_null() || out.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM supplies a readable input and writable output.
        unsafe {
            let mut fmt = input.read();
            fmt.ptd = std::ptr::null_mut();
            out.write(fmt);
        }
        DATA_S_SAMEFORMATETC
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<'_, IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use windows::Win32::{
        Foundation::E_OUTOFMEMORY,
        System::{
            Com::{DATADIR_SET, TYMED_ISTREAM},
            Ole::ReleaseStgMedium,
        },
        UI::Shell::SHCreateMemStream,
    };
    use windows_sys::Win32::UI::Shell::FILEGROUPDESCRIPTORW;

    struct Medium(STGMEDIUM);

    impl Drop for Medium {
        fn drop(&mut self) {
            // SAFETY: only constructed around an owned successful GetData result.
            unsafe { ReleaseStgMedium(&mut self.0) }
        }
    }

    fn formats(object: &IDataObject) -> Result<[FORMATETC; 2]> {
        let mut formats = [FORMATETC::default(); 2];
        let mut count = 0;
        // SAFETY: the enumerator is queried with correctly sized out parameters.
        unsafe {
            let list = object.EnumFormatEtc(DATADIR_GET.0 as u32)?;
            list.Next(&mut formats, Some(&mut count)).ok()?;
            assert_eq!(count, 2);
            assert!(object.EnumFormatEtc(DATADIR_SET.0 as u32).is_err());
        }
        Ok(formats)
    }

    #[test]
    fn descriptor_is_lazy_and_each_read_gets_a_new_stream() -> Result<()> {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let object = virtual_file("项目素材.zip", 5, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            // SAFETY: the immutable sample is valid for the lifetime of the stream.
            unsafe { SHCreateMemStream(Some(b"hello")) }.ok_or_else(|| E_OUTOFMEMORY.into())
        })?;
        let [descriptor, mut contents] = formats(&object)?;
        // SAFETY: inputs are formats advertised by our object. Medium owns each
        // returned allocation. All borrows end before its destructor runs.
        unsafe {
            assert_eq!(object.QueryGetData(&descriptor), S_OK);
            assert_eq!(object.QueryGetData(&contents), S_OK);
            let medium = Medium(object.GetData(&descriptor)?);
            assert_eq!(medium.0.tymed, TYMED_HGLOBAL.0 as u32);
            let handle = medium.0.u.hGlobal;
            let ptr = GlobalLock(handle);
            assert!(!ptr.is_null());
            let group = ptr.cast::<FILEGROUPDESCRIPTORW>().read_unaligned();
            let _ = GlobalUnlock(handle);
            let count = group.cItems;
            let [item] = group.fgd;
            let size = item.nFileSizeLow;
            let wide = item.cFileName;
            let end = wide.iter().position(|&c| c == 0).unwrap();
            assert_eq!(count, 1);
            assert_eq!(size, 5);
            assert_eq!(String::from_utf16(&wide[..end]).unwrap(), "项目素材.zip");
            assert_eq!(requests.load(Ordering::SeqCst), 0);

            contents.tymed |= TYMED_HGLOBAL.0 as u32;
            for _ in 0..2 {
                let medium = Medium(object.GetData(&contents)?);
                assert_eq!(medium.0.tymed, TYMED_ISTREAM.0 as u32);
                let stream = medium.0.u.pstm.as_ref().unwrap();
                let mut bytes = [0u8; 5];
                let mut read = 0;
                stream
                    .Read(bytes.as_mut_ptr().cast(), 5, Some(&mut read))
                    .ok()?;
                assert_eq!(read, 5);
                assert_eq!(&bytes, b"hello");
            }
        }
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn invalid_requests_are_rejected_before_opening() -> Result<()> {
        let object = virtual_file("file", 1, || Err(E_FAIL.into()))?;
        let [descriptor, contents] = formats(&object)?;
        // SAFETY: all malformed requests still point at valid local structures.
        unsafe {
            for (req, expected) in [
                (
                    FORMATETC {
                        lindex: 0,
                        ..descriptor
                    },
                    DV_E_LINDEX,
                ),
                (
                    FORMATETC {
                        lindex: 1,
                        ..contents
                    },
                    DV_E_LINDEX,
                ),
                (
                    FORMATETC {
                        lindex: -1,
                        ..contents
                    },
                    DV_E_LINDEX,
                ),
                (
                    FORMATETC {
                        cfFormat: 0,
                        ..contents
                    },
                    DV_E_FORMATETC,
                ),
                (
                    FORMATETC {
                        dwAspect: 0,
                        ..contents
                    },
                    DV_E_DVASPECT,
                ),
                (
                    FORMATETC {
                        tymed: 0,
                        ..contents
                    },
                    DV_E_TYMED,
                ),
            ] {
                assert_eq!(object.QueryGetData(&req), expected);
                assert_eq!(object.GetData(&req).err().unwrap().code(), expected);
            }
            assert_eq!(object.QueryGetData(std::ptr::null()), E_POINTER);
            assert_eq!(object.GetData(&contents).err().unwrap().code(), E_FAIL);
        }
        Ok(())
    }
}
