//! A single-record native tray window for exercising the Windows transfer probe.
//! Commands are intentions only. The controller owns the task and calls update().
use super::Mode;
use std::io;
use std::ptr::{null, null_mut};
use syncclip_core::{session::Progress, transfers::State};
use windows_sys::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::{
            COLOR_BTNFACE, CreateFontW, DEFAULT_CHARSET, DeleteObject, GetSysColorBrush, HFONT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{
                ICC_PROGRESS_CLASS, INITCOMMONCONTROLSEX, InitCommonControlsEx, PBM_SETPOS,
                PBM_SETRANGE32, PBM_SETSTATE, PBS_SMOOTH, PBST_NORMAL, PBST_PAUSED,
                PROGRESS_CLASSW,
            },
            HiDpi::GetDpiForSystem,
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const CLASS: PCWSTR = w!("SyncClip.TransferProbe");
const TRAY: u32 = WM_APP + 1;
const PAUSE: isize = 101;
const RESUME: isize = 102;
const CANCEL: isize = 103;
const EXIT: isize = 104;
const PULL: isize = 105;
const DROP_FILE: isize = 106;
const COPY: isize = 107;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    Pause,
    Resume,
    Cancel,
    Exit,
    Start(Mode),
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: Windows owns the incoming handles. GWLP_USERDATA only contains
    // an integer command, so nested COM message pumps never borrow Rust state.
    unsafe {
        match msg {
            WM_COMMAND if (wp >> 16) == BN_CLICKED as usize && lp != 0 => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (wp & 0xffff) as isize);
            }
            WM_CLOSE => {
                ShowWindow(hwnd, SW_HIDE);
            }
            TRAY if matches!(lp as u32, WM_LBUTTONUP | WM_RBUTTONUP) => {
                ShowWindow(hwnd, SW_SHOWNORMAL);
                SetForegroundWindow(hwnd);
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        0
    }
}

struct TransferWindow {
    window: HWND,
    font: HFONT,
    title_font: HFONT,
    status: HWND,
    progress: HWND,
    toggle: HWND,
    cancel: HWND,
    choices: Vec<HWND>,
    last: Option<Progress>,
}

struct WindowClass(HINSTANCE);

impl Drop for WindowClass {
    fn drop(&mut self) {
        // SAFETY: the class is unregistered after both of its windows are gone.
        unsafe { UnregisterClassW(CLASS, self.0) };
    }
}

pub struct Tray {
    panel: TransferWindow,
    paused: Option<TransferWindow>,
    icon: NOTIFYICONDATAW,
    class: WindowClass,
}

impl Tray {
    pub fn new() -> io::Result<Self> {
        // SAFETY: all UI calls stay on the current thread. The class name, title
        // and control names are static, NUL-terminated UTF-16. Drop also handles
        // partial initialization after class registration.
        unsafe {
            if InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_PROGRESS_CLASS,
            }) == 0
            {
                return Err(io::Error::other("初始化 Windows 进度控件失败"));
            }
            let instance = GetModuleHandleW(null());
            let icon = LoadIconW(null_mut(), IDI_APPLICATION);
            let class = WNDCLASSW {
                hInstance: instance,
                lpfnWndProc: Some(window_proc),
                hIcon: icon,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(io::Error::last_os_error());
            }
            let class = WindowClass(instance);
            let panel = TransferWindow::create(instance, false)?;
            let mut tip = [0; 128];
            for (unit, value) in tip.iter_mut().zip("SyncClip 传输验证".encode_utf16()) {
                *unit = value;
            }
            let icon = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: panel.window,
                uID: 1,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: TRAY,
                hIcon: icon,
                szTip: tip,
                ..Default::default()
            };
            if Shell_NotifyIconW(NIM_ADD, &icon) == 0 {
                return Err(io::Error::other("无法创建 SyncClip 托盘图标"));
            }
            ShowWindow(panel.window, SW_SHOWNORMAL);
            Ok(Self {
                panel,
                paused: None,
                icon,
                class,
            })
        }
    }

    pub fn choose(&mut self, initial: Option<Mode>) -> Option<Mode> {
        // SAFETY: this native prompt and the controls belong to our UI thread.
        unsafe {
            let mode = if let Some(mode) = initial {
                mode
            } else {
                loop {
                    match self.poll() {
                        Some(Command::Exit) => return None,
                        Some(Command::Start(Mode::Clipboard)) => {
                            if MessageBoxW(
                                self.panel.window,
                                w!(
                                    "将用测试文件引用替换当前系统剪贴板，退出后不会恢复原内容。继续吗？"
                                ),
                                w!("复制引用"),
                                MB_OKCANCEL | MB_DEFBUTTON2 | MB_ICONWARNING,
                            ) == IDOK
                            {
                                break Mode::Clipboard;
                            }
                        }
                        Some(Command::Start(mode)) => break mode,
                        _ => std::thread::sleep(std::time::Duration::from_millis(25)),
                    }
                }
            };
            for button in self.panel.choices.drain(..) {
                DestroyWindow(button);
            }
            ShowWindow(self.panel.progress, SW_SHOW);
            Some(mode)
        }
    }

    pub fn report_output(&self, valid: bool) {
        let message = if valid {
            w!("已缓存  ·  100%     系统写入校验通过")
        } else {
            w!("已缓存  ·  100%     系统写入校验未通过")
        };
        // SAFETY: the status window is owned by this UI thread.
        unsafe { SetWindowTextW(self.panel.status, message) };
    }

    /// This view replaces only an app-owned running dialog whose pause
    /// button the Shell won't let us set. It never overlays Explorer's UI.
    pub fn update(&mut self, progress: Progress, show_paused: bool) -> io::Result<()> {
        self.panel.update(progress);
        if !show_paused {
            self.paused = None;
        } else if self.paused.is_none() {
            let mut view = TransferWindow::create(self.class.0, true)?;
            view.update(progress);
            // SAFETY: show behind the panel, leaving its controls accessible.
            unsafe {
                SetWindowPos(
                    view.window,
                    self.panel.window,
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )
            };
            self.paused = Some(view);
        }
        Ok(())
    }

    /// Dispatch the whole UI thread. Both windows send the same commands.
    pub fn poll(&mut self) -> Option<Command> {
        // SAFETY: handles remain live on this UI thread throughout dispatch.
        unsafe {
            let windows = [Some(&self.panel), self.paused.as_ref()];
            let mut msg = MSG::default();
            for _ in 0..64 {
                for view in windows.into_iter().flatten() {
                    match SetWindowLongPtrW(view.window, GWLP_USERDATA, 0) {
                        PAUSE => return Some(Command::Pause),
                        RESUME => return Some(Command::Resume),
                        CANCEL => return Some(Command::Cancel),
                        EXIT => return Some(Command::Exit),
                        PULL => return Some(Command::Start(Mode::Pull)),
                        DROP_FILE => return Some(Command::Start(Mode::ShellDrop)),
                        COPY => return Some(Command::Start(Mode::Clipboard)),
                        _ => {}
                    }
                }
                if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                    break;
                }
                if msg.message == WM_QUIT {
                    return Some(Command::Exit);
                }
                if !windows.into_iter().flatten().any(|view| {
                    IsChild(view.window, msg.hwnd) != 0 && IsDialogMessageW(view.window, &msg) != 0
                }) {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            None
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: remove our only icon while its callback window is still live.
        unsafe { Shell_NotifyIconW(NIM_DELETE, &self.icon) };
    }
}

impl TransferWindow {
    fn create(instance: HINSTANCE, paused: bool) -> io::Result<Self> {
        // SAFETY: all child controls and fonts are created and owned on this thread.
        unsafe {
            let dpi = GetDpiForSystem() as i32;
            let px = |n: i32| (n * dpi + 48) / 96;
            let font = |height, weight| {
                CreateFontW(
                    -px(height),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.into(),
                    0,
                    0,
                    0,
                    0,
                    w!("Microsoft YaHei UI"),
                )
            };
            let mut tray = Self {
                window: null_mut(),
                font: font(14, 400),
                title_font: font(18, 600),
                status: null_mut(),
                progress: null_mut(),
                toggle: null_mut(),
                cancel: null_mut(),
                choices: Vec::new(),
                last: None,
            };
            let style = WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
            let mut rect = windows_sys::Win32::Foundation::RECT {
                right: px(410),
                bottom: px(174),
                ..Default::default()
            };
            if AdjustWindowRectEx(&mut rect, style, 0, 0) == 0 {
                return Err(io::Error::last_os_error());
            }
            tray.window = CreateWindowExW(
                0,
                CLASS,
                if paused {
                    w!("已暂停复制 · SyncClip")
                } else {
                    w!("SyncClip 传输验证")
                },
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                rect.right - rect.left,
                rect.bottom - rect.top,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if tray.window.is_null() {
                return Err(io::Error::last_os_error());
            }
            let child =
                |class, text, style, id: isize, [x, y, width, height]: [i32; 4], font: HFONT| {
                    let hwnd = CreateWindowExW(
                        0,
                        class,
                        text,
                        WS_CHILD | WS_VISIBLE | style,
                        px(x),
                        px(y),
                        px(width),
                        px(height),
                        tray.window,
                        id as HMENU,
                        instance,
                        null(),
                    );
                    if hwnd.is_null() {
                        return Err(io::Error::last_os_error());
                    }
                    SendMessageW(hwnd, WM_SETFONT, font as usize, 0);
                    Ok(hwnd)
                };
            child(
                w!("STATIC"),
                w!("项目素材.bin"),
                0,
                0,
                [20, 16, 370, 29],
                tray.title_font,
            )?;
            tray.status = child(
                w!("STATIC"),
                w!("16 MiB  ·  本机生成的测试文件"),
                0,
                0,
                [20, 50, 370, 23],
                tray.font,
            )?;
            tray.progress = child(
                PROGRESS_CLASSW,
                null(),
                PBS_SMOOTH,
                0,
                [20, 82, 370, 14],
                tray.font,
            )?;
            SendMessageW(tray.progress, PBM_SETRANGE32, 0, 1000);
            let button = |text, id, x| {
                child(
                    w!("BUTTON"),
                    text,
                    WS_TABSTOP,
                    id,
                    [x, 118, 92, 34],
                    tray.font,
                )
            };
            tray.toggle = button(w!("暂停"), PAUSE, 196)?;
            tray.cancel = button(w!("取消"), CANCEL, 298)?;
            if !paused {
                ShowWindow(tray.toggle, SW_HIDE);
                ShowWindow(tray.cancel, SW_HIDE);
                ShowWindow(tray.progress, SW_HIDE);
                button(w!("退出验证"), EXIT, 20)?;
                tray.choices.push(child(
                    w!("STATIC"),
                    w!("系统写入使用临时目录，复制引用会替换剪贴板。"),
                    0,
                    0,
                    [20, 76, 370, 26],
                    tray.font,
                )?);
                for (i, (text, id)) in [
                    (w!("手动拉取"), PULL),
                    (w!("系统写入"), DROP_FILE),
                    (w!("复制引用"), COPY),
                ]
                .into_iter()
                .enumerate()
                {
                    tray.choices.push(child(
                        w!("BUTTON"),
                        text,
                        WS_TABSTOP,
                        id,
                        [126 + 90 * i as i32, 118, 84, 34],
                        tray.font,
                    )?);
                }
            }
            Ok(tray)
        }
    }

    fn update(&mut self, p: Progress) {
        if self.last == Some(p) {
            return;
        }
        let Progress {
            done,
            total,
            state,
            cancelled,
        } = p;
        let changed = self.last.is_none_or(|old| old.state != state);
        self.last = Some(p);
        let label = match state {
            State::Running => "拉取中",
            State::Paused => "已暂停",
            State::WaitingForSource => "等待来源上线",
            State::Cached => "已缓存",
            State::Remote if cancelled => "已取消",
            State::Remote => "等待粘贴",
        };
        let value = if state == State::Cached {
            1000
        } else {
            (u128::from(done.min(total)) * 1000 / u128::from(total.max(1))) as usize
        };
        let text = format!("{label}  ·  {}%     {done} / {total} 字节", value / 10);
        let wide: Vec<_> = text.encode_utf16().chain([0]).collect();
        // SAFETY: controls belong to this window. SetWindowTextW copies its text
        // immediately, and the progress messages have integer arguments only.
        unsafe {
            SetWindowTextW(self.status, wide.as_ptr());
            SendMessageW(self.progress, PBM_SETPOS, value, 0);
            if changed {
                let paused = state == State::Paused;
                let mode = if paused || state == State::WaitingForSource {
                    PBST_PAUSED
                } else {
                    PBST_NORMAL
                };
                SendMessageW(self.progress, PBM_SETSTATE, mode as usize, 0);
                SetWindowLongPtrW(self.toggle, GWLP_ID, if paused { RESUME } else { PAUSE });
                SetWindowTextW(self.toggle, if paused { w!("继续") } else { w!("暂停") });
                let show = if matches!(state, State::Remote | State::Cached) {
                    SW_HIDE
                } else {
                    SW_SHOW
                };
                ShowWindow(self.toggle, show);
                ShowWindow(self.cancel, show);
            }
        }
    }
}

impl Drop for TransferWindow {
    fn drop(&mut self) {
        // SAFETY: destroy the controls before their fonts and class. The shared
        // system icon, cursor, and background brush remain owned by Windows.
        unsafe {
            if !self.window.is_null() {
                DestroyWindow(self.window);
            }
            DeleteObject(self.font);
            DeleteObject(self.title_font);
        }
    }
}
