//! Win32 substitute for the pause state the native Shell dialog cannot set.
use std::{
    io,
    ptr::{null, null_mut},
    sync::OnceLock,
};
use syncclip_core::{session::Progress, transfers::Control};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::{
            COLOR_WINDOW, CreateFontW, DEFAULT_CHARSET, DeleteObject, GetSysColorBrush, HFONT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::*, HiDpi::GetDpiForSystem, WindowsAndMessaging::*},
    },
    core::w,
};
const CLASS: *const u16 = w!("SyncClip.Paused");
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: the only per-window data is a scalar command ID.
    unsafe {
        match msg {
            WM_COMMAND if wp >> 16 == BN_CLICKED as usize && lp != 0 => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (wp & 65535) as isize);
            }
            WM_CLOSE => {
                ShowWindow(hwnd, SW_HIDE);
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
    0
}
pub fn pump() {
    // SAFETY: handle messages for this thread only, including modeless COM UI.
    unsafe {
        let mut msg = MSG::default();
        for _ in 0..128 {
            if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
pub struct Paused(HWND, HFONT);
impl Paused {
    pub fn new(name: &str, progress: Progress) -> io::Result<Self> {
        static CLASS_ID: OnceLock<u16> = OnceLock::new();
        // SAFETY: all controls live and are released on this same UI thread;
        // CreateWindowExW copies the captions and title during creation.
        unsafe {
            let instance = GetModuleHandleW(null());
            if *CLASS_ID.get_or_init(|| {
                InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                    dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                    dwICC: ICC_PROGRESS_CLASS,
                });
                RegisterClassW(&WNDCLASSW {
                    hInstance: instance,
                    lpfnWndProc: Some(proc),
                    lpszClassName: CLASS,
                    hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                    hbrBackground: GetSysColorBrush(COLOR_WINDOW),
                    ..Default::default()
                })
            }) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let dpi = GetDpiForSystem() as i32;
            let px = |v: i32| (v * dpi + 48) / 96;
            let window = CreateWindowExW(
                0,
                CLASS,
                w!("已暂停复制 · SyncClip"),
                WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                px(434),
                px(215),
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if window.is_null() {
                return Err(io::Error::last_os_error());
            }
            let font = CreateFontW(
                -px(14),
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                0,
                0,
                w!("Microsoft YaHei UI"),
            );
            let this = Self(window, font);
            let child = |c, title, style, id: isize, [x, y, w, h]: [i32; 4]| -> io::Result<HWND> {
                let ctl = CreateWindowExW(
                    0,
                    c,
                    title,
                    WS_CHILD | WS_VISIBLE | style,
                    px(x),
                    px(y),
                    px(w),
                    px(h),
                    window,
                    id as HMENU,
                    instance,
                    null(),
                );
                if ctl.is_null() {
                    return Err(io::Error::last_os_error());
                }
                SendMessageW(ctl, WM_SETFONT, font as usize, 0);
                Ok(ctl)
            };
            let title: Vec<_> = name.encode_utf16().chain([0]).collect();
            child(w!("STATIC"), title.as_ptr(), 0x4080, 0, [20, 15, 375, 23])?;
            let pos = (progress.done as u128 * 1000 / progress.total.max(1) as u128) as usize;
            let status: Vec<_> = format!(
                "已暂停  ·  {}%     {} / {} 字节",
                pos / 10,
                progress.done,
                progress.total
            )
            .encode_utf16()
            .chain([0])
            .collect();
            child(w!("STATIC"), status.as_ptr(), 0, 0, [20, 45, 375, 24])?;
            let bar = child(PROGRESS_CLASSW, null(), PBS_SMOOTH, 0, [20, 78, 375, 14])?;
            SendMessageW(bar, PBM_SETRANGE32, 0, 1000);
            SendMessageW(bar, PBM_SETSTATE, PBST_PAUSED as usize, 0);
            SendMessageW(bar, PBM_SETPOS, pos, 0);
            child(w!("BUTTON"), w!("继续"), WS_TABSTOP, 1, [204, 115, 90, 32])?;
            child(w!("BUTTON"), w!("取消"), WS_TABSTOP, 2, [305, 115, 90, 32])?;
            ShowWindow(window, SW_SHOWNA);
            Ok(this)
        }
    }
    pub fn command(&self) -> Option<Control> {
        // SAFETY: this window stores only a button identifier.
        match unsafe { SetWindowLongPtrW(self.0, GWLP_USERDATA, 0) } {
            1 => Some(Control::Resume),
            2 => Some(Control::Cancel),
            _ => None,
        }
    }
}
impl Drop for Paused {
    fn drop(&mut self) {
        // SAFETY: child controls stop using the font when the window is destroyed.
        unsafe {
            DestroyWindow(self.0);
            DeleteObject(self.1);
        }
    }
}
