//! Exercise the folder's Shell drop target without using the global clipboard.
//! The caller owns a fresh empty destination and this dedicated thread.
use std::{
    fs,
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::mpsc::{Receiver, TryRecvError},
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, E_INVALIDARG, POINTL},
        System::{
            Com::IDataObject,
            Ole::{DROPEFFECT_COPY, IDropTarget, OleInitialize, OleUninitialize},
            SystemServices::{MK_CONTROL, MK_LBUTTON},
        },
        UI::Shell::{BHID_SFUIObject, BHID_SFViewObject, IShellItem, SHCreateItemFromParsingName},
    },
    core::{Error, PCWSTR, Result},
};

struct OleApartment;

impl Drop for OleApartment {
    fn drop(&mut self) {
        // SAFETY: one successful OleInitialize on this same thread. All Shell
        // objects created by serve are dropped before the apartment guard.
        unsafe { OleUninitialize() }
    }
}

pub fn serve(
    make: impl FnOnce() -> Result<IDataObject>,
    dest: &Path,
    stop: Receiver<()>,
) -> Result<()> {
    if !dest.is_absolute()
        || !fs::symlink_metadata(dest)?.is_dir()
        || fs::read_dir(dest)?.next().transpose()?.is_some()
    {
        return Err(Error::new(
            E_INVALIDARG,
            "Expected a new, empty local directory",
        ));
    }
    let path: Vec<_> = dest.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the caller has dedicated this thread to OLE and its message loop.
    unsafe { OleInitialize(None)? };
    let _apartment = OleApartment;
    // SAFETY: path is NUL terminated and valid for the call. SFViewObject
    // invokes CreateViewObject on the folder itself. SFUIObject requests the
    // same folder's drop target from its parent if the first binding fails.
    let (folder, target) = unsafe {
        let folder: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
        let target: IDropTarget = folder
            .BindToHandler(None, &BHID_SFViewObject)
            .or_else(|_| folder.BindToHandler(None, &BHID_SFUIObject))?;
        (folder, target)
    };
    let data = make()?;
    if stop.try_recv() != Err(TryRecvError::Empty) {
        return Ok(());
    }
    // SAFETY: both interfaces live on this STA. The point is in screen
    // coordinates. Ctrl requests copy; the left button is released on Drop.
    // No mouse or keyboard events are injected.
    unsafe {
        let pt = POINTL::default();
        let mut effect = DROPEFFECT_COPY;
        target.DragEnter(&data, MK_CONTROL | MK_LBUTTON, pt, &mut effect)?;
        if !effect.contains(DROPEFFECT_COPY) {
            target.DragLeave()?;
            return Err(Error::new(
                E_FAIL,
                "Shell rejected the virtual file on DragEnter",
            ));
        }
        if stop.try_recv() != Err(TryRecvError::Empty) {
            return target.DragLeave();
        }
        // Drop itself terminates the drag, including on failure. Never retry
        // it on a second target or issue DragLeave after it.
        effect = DROPEFFECT_COPY;
        target.Drop(&data, MK_CONTROL, pt, &mut effect)?;
        if !effect.contains(DROPEFFECT_COPY) {
            return Err(Error::new(E_FAIL, "Shell did not accept the copy"));
        }
    }
    // A successful Drop is not proof that the destination is complete.
    // Keep the data object and destination alive for asynchronous extraction.
    let result = super::clipboard::pump(&stop);
    drop((data, target, folder));
    result
}
