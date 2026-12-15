//! Exercise the same STA and ownership logic used by the desktop client.
use std::{
    ptr::{null, null_mut},
    sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError},
    time::Duration,
};
use syncclip_core::session::Session;
use syncclip_windows::clipboard::{Clipboard, Event, Output};
use windows::{
    Win32::Foundation::E_FAIL,
    core::{Error, Result},
};
use windows_sys::Win32::{
    Foundation::WAIT_FAILED,
    UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
        PeekMessageW, QS_ALLINPUT, TranslateMessage, WM_QUIT,
    },
};

pub fn serve(source: Session, stop: Receiver<()>) -> Result<()> {
    let (bridge, events) = Clipboard::write_only()?;
    if stop.try_recv() == Err(TryRecvError::Empty) {
        bridge.write(
            Output::Virtual(vec![("项目素材.bin".to_owned(), source)]),
            None,
        )?;
        while stop.recv_timeout(Duration::from_millis(50)) == Err(RecvTimeoutError::Timeout) {
            if let Ok(Event::Error(msg)) = events.try_recv() {
                let _ = bridge.shutdown();
                return Err(Error::new(E_FAIL, msg));
            }
        }
    }
    bridge.shutdown()?;
    Ok(())
}

pub(super) fn pump(stop: &Receiver<()>) -> Result<()> {
    // SAFETY: process messages only for this thread. With zero handles the
    // wait needs no handle array; the timeout bounds idle shutdown latency.
    unsafe {
        let mut msg = MSG::default();
        while stop.try_recv() == Err(TryRecvError::Empty) {
            if MsgWaitForMultipleObjectsEx(0, null(), 25, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                == WAIT_FAILED
            {
                return Err(Error::from_thread());
            }
            for _ in 0..64 {
                if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                    break;
                }
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}
