//! Read-only Shell virtual file stream. Clones share the byte source, never the cursor.
use std::{
    ffi::c_void,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex},
};
use windows::{
    Win32::{
        Foundation::{
            E_FAIL, ERROR_CANCELLED, S_FALSE, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION,
            STG_E_INVALIDPOINTER, STG_E_READFAULT, STG_E_WRITEFAULT,
        },
        System::Com::{
            ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC,
            STGM_READ, STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END,
            STREAM_SEEK_SET,
        },
    },
    core::{HRESULT, Ref, Result, implement},
};

const CHUNK: usize = 64 * 1024;
type Reader = dyn Fn(u64, &mut [u8]) -> io::Result<usize> + Send + Sync;

/// The callback supplies bytes at the specified offset, blocking when paused.
/// Interrupted means the user cancelled this transfer. It is never retried.
pub fn file_stream(
    size: u64,
    read_at: impl Fn(u64, &mut [u8]) -> io::Result<usize> + Send + Sync + 'static,
) -> IStream {
    SourceStream {
        size,
        read_at: Arc::new(read_at),
        offset: Mutex::new(0),
    }
    .into()
}

#[implement(IStream)]
struct SourceStream {
    size: u64,
    read_at: Arc<Reader>,
    offset: Mutex<u64>,
}

impl SourceStream {
    fn chunk(&self, buf: &mut [u8]) -> Result<usize> {
        let mut offset = self.offset.lock().map_err(|_| E_FAIL)?;
        let len = self.size.saturating_sub(*offset).min(buf.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        // Never unwind through a COM vtable if the application callback panics.
        let n = catch_unwind(AssertUnwindSafe(|| {
            (self.read_at)(*offset, &mut buf[..len])
        }))
        .map_err(|_| E_FAIL)?
        .map_err(|err| match err.kind() {
            io::ErrorKind::Interrupted => HRESULT::from_win32(ERROR_CANCELLED.0),
            io::ErrorKind::PermissionDenied => STG_E_ACCESSDENIED,
            _ => STG_E_READFAULT,
        })?;
        // A premature EOF would silently truncate a file of known size.
        if n == 0 || n > len {
            return Err(STG_E_READFAULT.into());
        }
        *offset += n as u64;
        Ok(n)
    }
}

// IStream byte-count outputs are optional and may point to uninitialized memory.
unsafe fn report<T>(ptr: *mut T, n: T) {
    if !ptr.is_null() {
        // SAFETY: the COM caller provides writable storage for T when non-null.
        unsafe { ptr.write(n) };
    }
}

impl ISequentialStream_Impl for SourceStream_Impl {
    fn Read(&self, pv: *mut c_void, cb: u32, read: *mut u32) -> HRESULT {
        // SAFETY: optional COM output pointer.
        unsafe { report(read, 0) };
        if cb == 0 {
            return S_OK;
        }
        if pv.is_null() {
            return STG_E_INVALIDPOINTER;
        }
        // COM may provide uninitialized output memory. Use bounded initialized
        // scratch storage for the Rust callback, even for multi-GB requests.
        let mut buf = vec![0; (cb as usize).min(CHUNK)];
        let mut done = 0;
        while done < cb {
            let limit = ((cb - done) as usize).min(CHUNK);
            let n = match self.chunk(&mut buf[..limit]) {
                Ok(0) => return S_FALSE,
                Ok(n) => n,
                Err(e) => return e.code(),
            };
            // SAFETY: COM supplies cb writable bytes. n is bounded by cb - done.
            unsafe {
                pv.cast::<u8>()
                    .add(done as usize)
                    .copy_from_nonoverlapping(buf.as_ptr(), n);
                done += n as u32;
                report(read, done);
            }
        }
        S_OK
    }

    fn Write(&self, _: *const c_void, _: u32, written: *mut u32) -> HRESULT {
        // SAFETY: optional COM output pointer.
        unsafe { report(written, 0) };
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for SourceStream_Impl {
    fn Seek(&self, delta: i64, origin: STREAM_SEEK, result: *mut u64) -> Result<()> {
        let mut offset = self.offset.lock().map_err(|_| E_FAIL)?;
        // STREAM_SEEK_SET interprets the input bits as unsigned per IStream.
        *offset = match origin {
            STREAM_SEEK_SET => Some(delta as u64),
            STREAM_SEEK_CUR => offset.checked_add_signed(delta),
            STREAM_SEEK_END => self.size.checked_add_signed(delta),
            _ => None,
        }
        .ok_or(STG_E_INVALIDFUNCTION)?;
        // SAFETY: optional COM output pointer.
        unsafe { report(result, *offset) };
        Ok(())
    }

    fn CopyTo(
        &self,
        dest: Ref<IStream>,
        count: u64,
        read: *mut u64,
        written: *mut u64,
    ) -> Result<()> {
        // SAFETY: optional COM output pointers.
        unsafe {
            report(read, 0);
            report(written, 0);
        }
        let dest = dest.as_ref().ok_or(STG_E_INVALIDPOINTER)?;
        let mut buf = vec![0; count.min(CHUNK as u64) as usize];
        let mut done = 0;
        while done < count {
            let limit = (count - done).min(CHUNK as u64) as usize;
            let n = self.chunk(&mut buf[..limit])?;
            if n == 0 {
                break;
            }
            let mut copied = 0;
            // SAFETY: n bytes of initialized storage remain valid through Write.
            // No cursor lock is held while calling an external stream.
            let hr = unsafe {
                report(read, done + n as u64);
                dest.Write(buf.as_ptr().cast(), n as u32, Some(&mut copied))
            };
            if copied as usize > n {
                return Err(STG_E_WRITEFAULT.into());
            }
            done += u64::from(copied);
            // SAFETY: optional COM output pointer.
            unsafe { report(written, done) };
            hr.ok()?;
            if copied as usize != n {
                return Err(STG_E_WRITEFAULT.into());
            }
        }
        Ok(())
    }

    fn Stat(&self, info: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        if info.is_null() {
            return Err(STG_E_INVALIDPOINTER.into());
        }
        // SAFETY: caller provides writable storage for one STATSTG.
        unsafe {
            info.write(STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.size,
                grfMode: STGM_READ,
                ..Default::default()
            });
        }
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        let offset = *self.offset.lock().map_err(|_| E_FAIL)?;
        Ok(SourceStream {
            size: self.size,
            read_at: self.read_at.clone(),
            offset: Mutex::new(offset),
        }
        .into())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }
    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }
    fn Revert(&self) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        Foundation::HGLOBAL,
        System::Com::{STATFLAG_NONAME, StructuredStorage::CreateStreamOnHGlobal},
    };

    #[test]
    fn short_reads_eof_null_pointers_and_independent_clone() -> Result<()> {
        let size = (1u64 << 34) + 3;
        let stream = file_stream(size, |offset, dst| {
            dst[0] = offset as u8;
            Ok(1)
        });
        let mut stat = STATSTG::default();
        let mut bytes = [0u8; 4];
        let ptr = bytes.as_mut_ptr().cast();
        let mut read = 99;
        // SAFETY: valid storage for each call, except deliberately null pointers
        // passed to our implementation to verify explicit error handling.
        unsafe {
            stream.Stat(&mut stat, STATFLAG_NONAME)?;
            assert_eq!(stat.cbSize, size);
            assert_eq!(stat.r#type, STGTY_STREAM.0 as u32);
            assert_eq!(
                stream.Read(std::ptr::null_mut(), 1, Some(&mut read)),
                STG_E_INVALIDPOINTER
            );
            assert_eq!(read, 0);
            assert_eq!(stream.Read(ptr, 0, None), S_OK);
            assert!(stream.Seek(-1, STREAM_SEEK_CUR, None).is_err());
            stream.Seek(-3, STREAM_SEEK_END, None)?;
            let clone = stream.Clone()?;
            assert_eq!(stream.Read(ptr, 4, Some(&mut read)), S_FALSE);
            assert_eq!(read, 3);
            assert_eq!(&bytes[..3], &[0, 1, 2]);
            assert_eq!(stream.Read(ptr, 1, Some(&mut read)), S_FALSE);
            assert_eq!(read, 0);
            assert_eq!(clone.Read(ptr, 3, None), S_OK);
        }
        Ok(())
    }

    #[test]
    fn cancelled_read_reports_win32_cancellation() {
        let stream = file_stream(8, |_, _| Err(io::ErrorKind::Interrupted.into()));
        let mut byte = 0u8;
        let mut read = 99;
        // SAFETY: byte and read are writable for the duration of the call.
        let hr = unsafe { stream.Read((&raw mut byte).cast(), 1, Some(&mut read)) };
        assert_eq!(hr, HRESULT::from_win32(ERROR_CANCELLED.0));
        assert_eq!(read, 0);
    }

    #[test]
    fn copy_to_windows_memory_stream_uses_bounded_reads() -> Result<()> {
        let size = (CHUNK * 2 + 3) as u64;
        let source = file_stream(size, |offset, buf| {
            assert!(buf.len() <= CHUNK);
            buf.fill((offset / CHUNK as u64) as u8);
            Ok(buf.len())
        });
        let (mut read, mut written) = (0, 0);
        let mut bytes = [0u8; 4];
        // SAFETY: OLE owns the newly allocated HGLOBAL. All counters and
        // the destination byte buffer live through the corresponding call.
        unsafe {
            let target = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
            source.CopyTo(&target, u64::MAX, Some(&mut read), Some(&mut written))?;
            assert_eq!((read, written), (size, size));
            target.Seek((size - 4) as i64, STREAM_SEEK_SET, None)?;
            assert_eq!(target.Read(bytes.as_mut_ptr().cast(), 4, None), S_OK);
            assert_eq!(bytes, [1, 2, 2, 2]);
        }
        Ok(())
    }
}
