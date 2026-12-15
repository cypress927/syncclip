use super::{
    Mode, clipboard, shell_drop,
    tray::{Command, Tray},
};
use sha2::{Digest, Sha256};
use std::{
    io,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use syncclip_core::{
    cache::Cache,
    session::Session,
    transfers::{Control, FileVersion, State},
};
use syncclip_windows::{
    progress::{DialogStatus, ProgressDialog},
    stream::file_stream,
    transfer_object,
};

const CHUNK: usize = 64 * 1024;
const SIZE: u64 = 16 * 1024 * 1024;

fn generated_session(cache: Cache) -> Session {
    let mut hash = Sha256::new();
    let chunk = [0x53; CHUNK];
    for _ in 0..SIZE / CHUNK as u64 {
        hash.update(&chunk[..]);
    }
    Session::new(
        cache,
        FileVersion {
            size: SIZE,
            digest: hash.finalize().into(),
        },
        |_, out| {
            // Deliberate latency for interactive testing. No network or user data.
            thread::sleep(Duration::from_secs_f64(
                0.2 * out.len() as f64 / CHUNK as f64,
            ));
            out.fill(0x53);
            Ok(())
        },
    )
}

fn consume(session: Session) -> windows::core::Result<()> {
    let stream = file_stream(SIZE, move |pos, buf| session.read_at(pos, buf));
    let mut out = [0u8; CHUNK];
    let mut count = 0u64;
    while count < SIZE {
        let mut read = 0;
        // SAFETY: out is writable for CHUNK bytes, read is a valid output pointer.
        unsafe { stream.Read(out.as_mut_ptr().cast(), CHUNK as u32, Some(&mut read)) }.ok()?;
        if read == 0 {
            return Err(windows::Win32::Foundation::STG_E_READFAULT.into());
        }
        count += u64::from(read);
    }
    Ok(())
}

pub fn run(initial: Option<Mode>) -> Result<(), Box<dyn std::error::Error>> {
    let mut tray = Tray::new()?;
    let Some(mode) = tray.choose(initial) else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let session = generated_session(Cache::open(dir.path())?);
    let dest = dir.path().join("output");
    if mode == Mode::ShellDrop {
        std::fs::create_dir(&dest)?;
    }
    let output = dest.join("项目素材.bin");
    // The descriptor omits FD_PROGRESSUI so the folder handler does not
    // request the legacy cancel-only dialog. Show our native dialog only
    // when a consumer actually requests bytes, whichever entry point it used.
    let mut dialog: Option<ProgressDialog> = None;
    let mut last = DialogStatus::Running;
    let (stop, stopped) = mpsc::channel();
    let source = session.clone();
    let worker = thread::spawn(move || match mode {
        Mode::Clipboard => clipboard::serve(source, stopped),
        Mode::ShellDrop => {
            shell_drop::serve(|| transfer_object("项目素材.bin", source), &dest, stopped)
        }
        Mode::Pull => consume(source),
    });
    let mut checked = false;
    let mut cached_at = None;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        loop {
            let command = tray.poll();
            let mut action = match command {
                Some(Command::Exit) => break,
                Some(Command::Pause) => Some(Control::Pause),
                Some(Command::Resume) => Some(Control::Resume),
                Some(Command::Cancel) => Some(Control::Cancel),
                Some(Command::Start(_)) | None => None,
            };
            if let Some(shell) = &dialog {
                let now = shell.status()?;
                if let Some(change) = last.change_to(now)
                    && (action.is_none() || change == Control::Cancel)
                {
                    action = Some(change);
                }
                last = now;
            }
            if let Some(control) = action {
                session.control(control)?;
            }
            let p = session.progress()?;
            let view = dialog_view(p.state, last);
            if view != View::Shell || (last == DialogStatus::Paused && p.state != State::Paused) {
                drop(dialog.take());
            }
            tray.update(p, view == View::Paused)?;
            // A full cache can precede the Shell finishing its last write.
            // Only report success after comparing the actual output bytes.
            if mode == Mode::ShellDrop && p.state == State::Cached && !checked {
                let since = cached_at.get_or_insert_with(Instant::now);
                let valid = output.metadata().is_ok_and(|m| m.len() == SIZE)
                    && std::fs::read(&output).is_ok_and(|bytes| {
                        bytes.len() as u64 == SIZE && bytes.iter().all(|&byte| byte == 0x53)
                    });
                if valid || since.elapsed() > Duration::from_secs(5) {
                    tray.report_output(valid);
                    checked = true;
                }
            }
            if view == View::Shell {
                if let Some(shell) = &dialog {
                    shell.update(p.done, p.total)?;
                } else {
                    dialog = Some(ProgressDialog::start(p.done, p.total)?);
                    last = DialogStatus::Running;
                }
            }
            if worker.is_finished() && p.state != State::Cached && !p.cancelled {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    })();
    // Wake any blocked COM read before stopping its apartment.
    let exiting = !worker.is_finished();
    let cancelled = session.progress().is_ok_and(|p| p.cancelled);
    let _ = session.shutdown();
    drop(stop);
    let outcome = worker
        .join()
        .map_err(|_| io::Error::other("transfer worker panicked"))?;
    result?;
    if !(cancelled || exiting) {
        outcome?;
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum View {
    None,
    Shell,
    Paused,
}

/// Only switch views for a pause initiated outside the native dialog. The
/// original reader and its position live independently of either window.
fn dialog_view(state: State, last: DialogStatus) -> View {
    if matches!(state, State::Remote | State::Cached) {
        View::None
    } else if state == State::Paused && last != DialogStatus::Paused {
        View::Paused
    } else {
        View::Shell
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_replace_a_running_dialog_when_the_tray_pauses() {
        use DialogStatus::{Paused, Running};
        assert_eq!(dialog_view(State::Paused, Running), View::Paused);
        assert_eq!(dialog_view(State::Paused, Paused), View::Shell);
        assert_eq!(dialog_view(State::Running, Paused), View::Shell);
    }

    #[test]
    fn only_incomplete_transfers_need_a_dialog() {
        for last in [
            DialogStatus::Running,
            DialogStatus::Paused,
            DialogStatus::Cancelled,
        ] {
            assert_eq!(dialog_view(State::Remote, last), View::None);
            assert_eq!(dialog_view(State::Cached, last), View::None);
            assert_eq!(dialog_view(State::Running, last), View::Shell);
        }
    }
}
