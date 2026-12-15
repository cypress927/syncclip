#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod history;
#[cfg(windows)]
mod icon;
#[cfg(windows)]
mod jobs;
#[cfg(windows)]
mod model;
#[cfg(windows)]
mod pause;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn start() -> Result<(), Box<dyn std::error::Error>> {
    use std::{fs, io, path::PathBuf, sync::mpsc};
    let hidden = std::env::args_os().skip(1).any(|arg| arg == "--hidden");
    let dir = PathBuf::from(
        std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| io::Error::other("找不到本机用户数据目录"))?,
    )
    .join("SyncClip");
    fs::create_dir_all(&dir)?;
    let instance = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("instance"))?;
    match instance.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            if !hidden {
                fs::write(dir.join("show"), [])?;
            }
            return Ok(());
        }
        Err(fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    let exe = std::env::current_exe()?;
    let cache = exe
        .parent()
        .ok_or_else(|| io::Error::other("找不到程序目录"))?
        .join("Files");
    let (actions, incoming) = mpsc::channel();
    let (render, views) = mpsc::channel();
    let (boot, ready) = mpsc::sync_channel(1);
    let engine = std::thread::Builder::new()
        .name("SyncClip desktop".into())
        .spawn(move || app::run(dir, cache, render, incoming, boot))?;
    ready.recv()??;
    let result = ui::run(views, actions.clone(), hidden);
    let _ = actions.send(model::Action::Exit);
    engine
        .join()
        .map_err(|_| io::Error::other("后台任务意外退出"))?;
    result
}

#[cfg(windows)]
fn main() {
    if let Err(e) = start() {
        let message: Vec<_> = format!("SyncClip 无法启动\n{e}")
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: the message and caption remain valid until MessageBoxW returns.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                std::ptr::null_mut(),
                message.as_ptr(),
                windows_sys::core::w!("SyncClip"),
                0x10,
            );
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("SyncClip desktop currently requires Windows.");
}
