//! Windows Shell virtual files and native progress dialogs.
#![cfg(windows)]

pub mod clipboard;
pub mod data_object;
pub mod progress;
pub mod stream;

/// Both an OLE consumer and the tray see the very same shared file session.
pub fn transfer_object(
    name: &str,
    session: syncclip_core::session::Session,
) -> windows::core::Result<windows::Win32::System::Com::IDataObject> {
    transfer_objects(vec![(name.to_owned(), session)])
}

/// A single Shell file group. Index N always opens the Nth session at offset zero.
pub fn transfer_objects(
    files: Vec<(String, syncclip_core::session::Session)>,
) -> windows::core::Result<windows::Win32::System::Com::IDataObject> {
    let metadata = files
        .iter()
        .map(|(name, session)| Ok((name.clone(), session.progress()?.total)))
        .collect::<io::Result<Vec<_>>>()?;
    let sources = files.clone();
    data_object::virtual_files_with_cancel(
        &metadata,
        move |index| {
            let shared = sources[index].1.open_reader();
            let size = shared.progress()?.total;
            // A zero-length stream may never receive Read. Publish its empty
            // cache on the first content request, without contacting a source.
            if size == 0 {
                shared.read_at(0, &mut [])?;
            }
            Ok(stream::file_stream(size, move |offset, buf| {
                shared.read_at(offset, buf)
            }))
        },
        move || {
            let readers: Vec<_> = files
                .iter()
                .map(|(_, session)| session.open_reader())
                .collect();
            Box::new(move || {
                let mut result = Ok(());
                for reader in readers {
                    if let Err(error) = reader.cancel_reader() {
                        result = Err(error.into());
                    }
                }
                result
            })
        },
    )
}

use std::io;
use windows_sys::Win32::{
    Storage::FileSystem::FILE_ATTRIBUTE_NORMAL,
    System::{
        Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL, TYMED_ISTREAM},
        DataExchange::RegisterClipboardFormatW,
    },
    UI::Shell::{
        CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, FD_ATTRIBUTES, FD_FILESIZE, FD_UNICODE,
        FILEDESCRIPTORW, FILEGROUPDESCRIPTORW,
    },
};

/// Session-specific format IDs. Never persist these or send them to peers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualFileFormats {
    descriptor: u16,
    contents: u16,
}

impl VirtualFileFormats {
    pub fn register() -> io::Result<Self> {
        fn format_id(id: u32) -> io::Result<u16> {
            if id == 0 {
                return Err(io::Error::last_os_error());
            }
            u16::try_from(id).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
        }

        // SAFETY: both Shell constants point to static, NUL-terminated UTF-16 strings.
        unsafe {
            Ok(Self {
                descriptor: format_id(RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW))?,
                contents: format_id(RegisterClipboardFormatW(CFSTR_FILECONTENTS))?,
            })
        }
    }

    /// The descriptor covers the group. The contents stream belongs to item zero.
    pub fn formats(self) -> [FORMATETC; 2] {
        [
            FORMATETC {
                cfFormat: self.descriptor,
                dwAspect: DVASPECT_CONTENT,
                lindex: -1,
                tymed: TYMED_HGLOBAL as u32,
                ..Default::default()
            },
            FORMATETC {
                cfFormat: self.contents,
                dwAspect: DVASPECT_CONTENT,
                lindex: 0,
                tymed: TYMED_ISTREAM as u32,
                ..Default::default()
            },
        ]
    }
}

/// Build the packed native FileGroupDescriptorW payload without reading the file.
/// Accept a display name only, never the sender's local path.
pub fn file_group_descriptor(name: &str, size: u64) -> io::Result<FILEGROUPDESCRIPTORW> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "AUX" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
    ) || matches!(
        stem.strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT")),
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    );
    if name.is_empty()
        || reserved
        || name.ends_with(['.', ' '])
        || name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(|c| c < ' ')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Windows file name",
        ));
    }

    let mut wide = [0; 260];
    for (i, unit) in name.encode_utf16().enumerate() {
        if i >= wide.len() - 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file name exceeds shell descriptor",
            ));
        }
        wide[i] = unit;
    }

    Ok(FILEGROUPDESCRIPTORW {
        cItems: 1,
        fgd: [FILEDESCRIPTORW {
            // FD_PROGRESSUI requests a separate cancel-only Shell dialog on
            // the Windows folder target. The caller owns the transfer UI.
            dwFlags: (FD_ATTRIBUTES | FD_FILESIZE | FD_UNICODE) as u32,
            dwFileAttributes: FILE_ATTRIBUTE_NORMAL,
            nFileSizeHigh: (size >> 32) as u32,
            nFileSizeLow: size as u32,
            cFileName: wide,
            ..Default::default()
        }],
    })
}
