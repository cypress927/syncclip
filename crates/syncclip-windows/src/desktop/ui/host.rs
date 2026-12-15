use super::super::model::{Action, View};
use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, RecvTimeoutError, Sender},
};
use std::{io, thread, time::Duration};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_SET_VALUE},
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "SyncClip";

fn startup_command() -> io::Result<String> {
    let exe = std::env::current_exe()?;
    let path = exe
        .to_str()
        .ok_or_else(|| io::Error::other("当前路径无法写入启动项"))?;
    Ok(format!("\"{path}\" --hidden"))
}

pub fn startup_enabled() -> bool {
    let current: io::Result<String> = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN)
        .and_then(|key| key.get_value(VALUE));
    current.is_ok_and(|s| startup_command().is_ok_and(|cmd| s.eq_ignore_ascii_case(&cmd)))
}

pub fn set_startup(enabled: bool) -> io::Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if enabled {
        hkcu.create_subkey(RUN)?
            .0
            .set_value(VALUE, &startup_command()?)
    } else if startup_enabled() {
        hkcu.open_subkey_with_flags(RUN, KEY_SET_VALUE)?
            .delete_value(VALUE)
    } else {
        Ok(())
    }
}

// Hidden winit windows may not paint. Deliver visibility changes directly to
// this window's UI thread rather than waiting for the next egui update.
static WAKE: OnceLock<u32> = OnceLock::new();
const REVEAL: usize = 1;
const TOGGLE: usize = 2;
const QUIT: usize = 3;
const SUBCLASS_ID: usize = 0x5343;
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    // SAFETY: this subclass stores no Rust pointer and runs only on the owner thread.
    unsafe {
        if msg == WM_NCDESTROY {
            RemoveWindowSubclass(hwnd, Some(window_proc), id);
        } else if msg == WM_SYSCOMMAND && (wp & 0xfff0) == SC_MINIMIZE as usize {
            ShowWindow(hwnd, SW_HIDE);
            return 0;
        } else if WAKE.get() == Some(&msg) {
            if wp == TOGGLE && IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 {
                ShowWindow(hwnd, SW_HIDE);
            } else if wp == QUIT {
                // A hidden window has to render once to process the eframe close request.
                ShowWindow(hwnd, SW_SHOWNA);
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            } else {
                ShowWindow(
                    hwnd,
                    if IsIconic(hwnd) != 0 {
                        SW_RESTORE
                    } else {
                        SW_SHOW
                    },
                );
                SetForegroundWindow(hwnd);
                PostMessageW(hwnd, WM_PAINT, 0, 0);
            }
            return 0;
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

#[derive(Clone, Copy)]
struct Panel(usize);
impl Panel {
    fn wake(self, action: usize) {
        if let Some(&msg) = WAKE.get() {
            // SAFETY: an integer message with no borrowed data, consumed on the UI thread.
            unsafe { PostMessageW(self.0 as HWND, msg, action, 0) };
        }
    }
    fn visible(self) -> bool {
        // SAFETY: query only. No window handles are owned by this wrapper.
        unsafe { IsWindowVisible(self.0 as HWND) != 0 }
    }
}

pub struct Desktop {
    _icon: TrayIcon,
    panel: Panel,
    _actions: Arc<Sender<Action>>,
    sync_item: CheckMenuItem,
    auto_apply: Arc<AtomicBool>,
    exiting: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<View>>>,
    stop: Arc<AtomicBool>,
    listener: Option<thread::JoinHandle<()>>,
}

impl Desktop {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        rx: Receiver<View>,
        tx: Sender<Action>,
        logo: &egui::IconData,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let RawWindowHandle::Win32(handle) = cc.window_handle()?.as_raw() else {
            return Err(io::Error::other("无法获取 Windows 窗口").into());
        };
        let panel = Panel(handle.hwnd.get() as usize);
        // SAFETY: cc refers to our own live eframe window, created on this thread.
        unsafe {
            let msg = RegisterWindowMessageW(w!("SyncClip.Desktop.Wake.1"));
            if msg == 0 {
                return Err(io::Error::last_os_error().into());
            }
            let _ = WAKE.set(msg);
            if SetWindowSubclass(panel.0 as HWND, Some(window_proc), SUBCLASS_ID, 0) == 0 {
                return Err(io::Error::other("无法注册托盘窗口").into());
            }
        }
        let menu = Menu::new();
        let show = MenuItem::with_id("show", "打开 SyncClip", true, None);
        let sync_item = CheckMenuItem::with_id("sync", super::AUTO_APPLY_LABEL, true, false, None);
        let folder = MenuItem::with_id("folder", "打开接收目录", true, None);
        let quit = MenuItem::with_id("quit", "退出 SyncClip", true, None);
        menu.append_items(&[
            &show,
            &sync_item,
            &folder,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let auto_apply = Arc::new(AtomicBool::new(false));
        let exiting = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let finish = exiting.clone();
        let current_mode = auto_apply.clone();
        let stopped = stop.clone();
        let ctx = cc.egui_ctx.clone();
        let actions = Arc::new(tx);
        let tx = Arc::downgrade(&actions);
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if stopped.load(Ordering::Acquire) {
                return;
            }
            let Some(tx) = tx.upgrade() else {
                return;
            };
            match event.id.as_ref() {
                "show" => panel.wake(REVEAL),
                "sync" => {
                    let _ = tx.send(Action::SetAutoApply(!current_mode.load(Ordering::Acquire)));
                }
                "folder" => {
                    let _ = tx.send(Action::OpenFolder);
                }
                "quit" => {
                    finish.store(true, Ordering::Release);
                    panel.wake(QUIT);
                }
                _ => return,
            }
            ctx.request_repaint();
        }));
        let stopped = stop.clone();
        let ctx = cc.egui_ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if !stopped.load(Ordering::Acquire)
                && matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                )
            {
                panel.wake(TOGGLE);
                ctx.request_repaint();
            }
        }));
        let icon = TrayIconBuilder::new()
            .with_icon(Icon::from_rgba(logo.rgba.clone(), logo.width, logo.height)?)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("SyncClip · 本机复制自动共享给群组")
            .build()?;
        let latest = Arc::new(Mutex::new(None));
        let stopped = stop.clone();
        let inbox = latest.clone();
        let ctx = cc.egui_ctx.clone();
        let current_mode = auto_apply.clone();
        let listener = thread::Builder::new()
            .name("syncclip-view".into())
            .spawn(move || {
                let mut reveal = 0;
                let mut invite = None;
                while !stopped.load(Ordering::Acquire) {
                    match rx.recv_timeout(Duration::from_millis(150)) {
                        Ok(view) => {
                            let current = view.invitation.as_ref().map(|i| i.id.clone());
                            let wake =
                                view.reveal != reveal || (current.is_some() && current != invite);
                            reveal = view.reveal;
                            invite = current;
                            let mode_changed = current_mode.swap(view.auto_apply, Ordering::AcqRel)
                                != view.auto_apply;
                            *inbox.lock().unwrap() = Some(view);
                            if wake {
                                panel.wake(REVEAL);
                            }
                            // The tray check mark also needs the persisted mode on hidden startup.
                            if wake || mode_changed || panel.visible() {
                                ctx.request_repaint();
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
        Ok(Self {
            _icon: icon,
            _actions: actions,
            panel,
            sync_item,
            auto_apply,
            exiting,
            latest,
            listener: Some(listener),
            stop,
        })
    }

    pub fn latest(&self) -> Option<View> {
        let enabled = self.auto_apply.load(Ordering::Acquire);
        if enabled != self.sync_item.is_checked() {
            self.sync_item.set_checked(enabled);
        }
        self.latest.lock().unwrap().take()
    }
    pub fn exiting(&self) -> bool {
        self.exiting.load(Ordering::Acquire)
    }
    pub fn hide(&self) {
        // SAFETY: called on the owner thread before the window is closed.
        unsafe { ShowWindow(self.panel.0 as HWND, SW_HIDE) };
    }
}
impl Drop for Desktop {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.listener.take() {
            let _ = thread.join();
        }
    }
}
