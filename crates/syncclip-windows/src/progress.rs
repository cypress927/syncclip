//! Windows Shell progress UI for transfers explicitly owned by SyncClip.
//! This interface cannot attach to another process's Explorer dialog.
//!
//! Keep it on an STA thread with a message loop, separate from file I/O.
//! Poll for changes in status. A steady Running value is not a resume command.

use std::{marker::PhantomData, rc::Rc};
use syncclip_core::transfers::Control;
use windows::{
    Win32::{
        Foundation::{E_FAIL, E_INVALIDARG, E_UNEXPECTED, HWND},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Shell::{
            CLSID_ProgressDialog, IOperationsProgressDialog, OPPROGDLG_DONTDISPLAYLOCATIONS,
            OPPROGDLG_ENABLEPAUSE, PDM_RUN,
            PropertiesSystem::{
                PDOPS_CANCELLED, PDOPS_ERRORS, PDOPS_PAUSED, PDOPS_RUNNING, PDOPS_STOPPED,
                PDOPSTATUS,
            },
            SPACTION_COPYING,
        },
    },
    core::{Error, Result},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogStatus {
    Running,
    Paused,
    Cancelled,
    Stopped,
}

impl DialogStatus {
    /// A stable RUNNING poll must never undo a pause issued by the tray.
    pub fn change_to(self, now: Self) -> Option<Control> {
        match (self, now) {
            (Self::Running, Self::Paused) => Some(Control::Pause),
            (Self::Paused, Self::Running) => Some(Control::Resume),
            (Self::Running | Self::Paused, Self::Cancelled | Self::Stopped) => {
                Some(Control::Cancel)
            }
            _ => None,
        }
    }

    fn from_shell(status: PDOPSTATUS) -> Result<Self> {
        match status {
            PDOPS_RUNNING => Ok(Self::Running),
            PDOPS_PAUSED => Ok(Self::Paused),
            PDOPS_CANCELLED => Ok(Self::Cancelled),
            PDOPS_STOPPED => Ok(Self::Stopped),
            PDOPS_ERRORS => Err(Error::new(E_FAIL, "Shell reported an operation error")),
            _ => Err(Error::new(E_UNEXPECTED, "Unknown Shell operation status")),
        }
    }
}

// Keep COM initialization and release on the same thread, even on error paths.
struct Apartment(PhantomData<Rc<()>>);

impl Apartment {
    fn enter() -> Result<Self> {
        // SAFETY: the reserved argument is null. An incompatible MTA returns
        // an error; S_OK and S_FALSE each require one CoUninitialize.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        Ok(Self(PhantomData))
    }

    fn create_dialog(&self) -> Result<IOperationsProgressDialog> {
        // SAFETY: this thread owns an initialized apartment and the Shell CLSID
        // is static. Request the supported interface without aggregation.
        unsafe { CoCreateInstance(&CLSID_ProgressDialog, None, CLSCTX_INPROC_SERVER) }
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances a successful enter() on this same thread.
        unsafe { CoUninitialize() }
    }
}

/// A modeless, single-file native operation dialog created by SyncClip.
/// Shell exposes user status, but no setter for its pause toggle. PauseTimer
/// only controls elapsed-time accounting and cannot pause the actual transfer.
pub struct ProgressDialog {
    // Rust drops fields in declaration order. Release COM before leaving STA.
    dialog: IOperationsProgressDialog,
    _apartment: Apartment,
    open: bool,
}

impl ProgressDialog {
    /// Display the native progress window, with pause and cancellation enabled.
    pub fn start(completed: u64, total: u64) -> Result<Self> {
        let apartment = Apartment::enter()?;
        let dialog = apartment.create_dialog()?;
        let flags = (OPPROGDLG_ENABLEPAUSE.0 | OPPROGDLG_DONTDISPLAYLOCATIONS.0) as u32;
        // SAFETY: modeless dialog without an owner, on the creating STA.
        unsafe { dialog.StartProgressDialog(HWND::default(), flags)? };
        let this = Self {
            dialog,
            _apartment: apartment,
            open: true,
        };
        // SAFETY: the dialog is started and the operation is a Shell constant.
        unsafe {
            this.dialog.SetOperation(SPACTION_COPYING)?;
            this.dialog.SetMode(PDM_RUN.0 as u32)?;
        }
        // GetOperationStatus may report PDOPS_ERRORS until the initial
        // operation, mode and counters have been submitted to the Shell.
        this.update(completed, total)?;
        Ok(this)
    }

    pub fn status(&self) -> Result<DialogStatus> {
        // SAFETY: the live dialog can only be used in its creating apartment.
        DialogStatus::from_shell(unsafe { self.dialog.GetOperationStatus()? })
    }

    /// Report progress in bytes. A completed empty file counts as one item.
    pub fn update(&self, completed: u64, total: u64) -> Result<()> {
        if completed > total {
            return Err(Error::new(E_INVALIDARG, "Byte count exceeds file size"));
        }
        let finished = u64::from(completed == total);
        let points = if total == 0 { 1 } else { completed };
        // SAFETY: the dialog is live and all six arguments are scalar counts.
        unsafe {
            self.dialog
                .UpdateProgress(points, total.max(1), completed, total, finished, 1)
        }
    }

    pub fn close(mut self) -> Result<()> {
        self.stop()
    }

    fn stop(&mut self) -> Result<()> {
        if std::mem::take(&mut self.open) {
            // SAFETY: one stop per started dialog, before releasing COM.
            unsafe { self.dialog.StopProgressDialog()? };
        }
        Ok(())
    }
}

impl Drop for ProgressDialog {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_shell_states_without_treating_errors_as_resume() {
        for (raw, expected) in [
            (PDOPS_RUNNING, DialogStatus::Running),
            (PDOPS_PAUSED, DialogStatus::Paused),
            (PDOPS_CANCELLED, DialogStatus::Cancelled),
            (PDOPS_STOPPED, DialogStatus::Stopped),
        ] {
            assert_eq!(DialogStatus::from_shell(raw).unwrap(), expected);
        }
        assert!(DialogStatus::from_shell(PDOPS_ERRORS).is_err());
        assert!(DialogStatus::from_shell(PDOPSTATUS(0)).is_err());
    }

    #[test]
    fn shell_exposes_native_dialog_interface_without_showing_a_window() -> Result<()> {
        let sta = Apartment::enter()?;
        let _dialog = sta.create_dialog()?;
        Ok(())
    }
}
