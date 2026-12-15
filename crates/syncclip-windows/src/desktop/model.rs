//! Immutable snapshots for the desktop UI. Record IDs stay stable across updates.
use std::{path::PathBuf, sync::Arc};
use syncclip_core::{session::Progress, transfers::Control};

#[derive(Clone, Default)]
pub struct View {
    pub device: String,
    pub address: String,
    pub group: String,
    pub code: String,
    /// Only controls whether a live peer record replaces the OS clipboard.
    pub auto_apply: bool,
    pub peers: Vec<PeerView>,
    pub records: Vec<RecordView>,
    pub cache_bytes: u64,
    pub invitation: Option<Invitation>,
    /// Optional current pairing state, e.g. verification digits.
    pub joining: String,
    /// Change the serial for each message, including repeated messages.
    pub notice: Option<(u64, String)>,
    /// Increment when a second launch or a background action should open the panel.
    pub reveal: u64,
}

#[derive(Clone, Default)]
pub struct PeerView {
    pub name: String,
    pub address: String,
    pub online: bool,
    pub last_seen: String,
}

#[derive(Clone)]
pub struct Invitation {
    pub id: String,
    pub name: String,
    pub address: String,
    pub verification: String,
}

#[derive(Clone, Default)]
pub struct RecordView {
    pub id: String,
    pub source: String,
    pub local: bool,
    pub timestamp_ms: i64,
    pub text: Option<Arc<str>>,
    /// Screenshot preview, not a file thumbnail. PNG or JPEG.
    pub image: Option<Arc<[u8]>>,
    pub files: Vec<FileView>,
}

#[derive(Clone)]
pub struct FileView {
    pub digest: [u8; 32],
    pub available: bool,
    pub name: String,
    pub progress: Progress,
    pub thumbnail: Option<Arc<[u8]>>,
    pub error: Option<String>,
}

#[derive(Debug)]
pub enum Action {
    ShareFiles(Vec<PathBuf>),
    /// Optional selected substring of the record's text.
    Copy(String, Option<String>),
    Transfer(String, usize, Control),
    SetAutoApply(bool),
    Join(String),
    Decide(String, bool),
    Leave,
    RefreshCode,
    Clear {
        keep_active: bool,
    },
    OpenFolder,
    Exit,
}
