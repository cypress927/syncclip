//! Single-file integration probe. Clipboard ownership requires explicit opt-in.
#![cfg_attr(windows, windows_subsystem = "windows")]
#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod probe;
#[cfg(windows)]
mod shell_drop;
#[cfg(windows)]
mod tray;

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Pull,
    ShellDrop,
    Clipboard,
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mode = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => None,
        [arg] if arg == "--pull" => Some(Mode::Pull),
        [arg] if arg == "--shell-drop" => Some(Mode::ShellDrop),
        [arg] if arg == "--clipboard" => Some(Mode::Clipboard),
        _ => return Err("usage: transfer_probe [--pull | --shell-drop | --clipboard]".into()),
    };
    let result = probe::run(mode);
    if let Err(ref error) = result {
        let text: Vec<_> = format!("验证未能完成\n{error:?}")
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: both UI strings are null terminated and held through the call.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                windows_sys::core::w!("SyncClip 传输验证"),
                0x10,
            );
        }
    }
    result
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This probe requires Windows.");
}
