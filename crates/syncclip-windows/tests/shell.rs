#![cfg(windows)]

use std::mem::{offset_of, size_of};
use syncclip_windows::{VirtualFileFormats, file_group_descriptor};
use windows_sys::Win32::{
    System::{
        Com::{DVASPECT_CONTENT, TYMED_HGLOBAL, TYMED_ISTREAM},
        DataExchange::GetClipboardFormatNameW,
    },
    UI::Shell::{FILEDESCRIPTORW, FILEGROUPDESCRIPTORW},
};

#[test]
fn windows_resolves_both_registered_names_and_request_shapes() {
    fn format_name(id: u16) -> String {
        let mut buffer = [0; 64];
        // SAFETY: buffer is writable for the requested number of UTF-16 units.
        let written =
            unsafe { GetClipboardFormatNameW(id.into(), buffer.as_mut_ptr(), buffer.len() as i32) };
        assert!(written > 0);
        String::from_utf16(&buffer[..written as usize]).unwrap()
    }
    let ids = VirtualFileFormats::register().unwrap();
    assert_eq!(ids, VirtualFileFormats::register().unwrap());
    let [group, file] = ids.formats();
    assert_eq!(format_name(group.cfFormat), "FileGroupDescriptorW");
    assert_eq!(format_name(file.cfFormat), "FileContents");
    assert_eq!((group.lindex, group.tymed), (-1, TYMED_HGLOBAL as u32));
    assert_eq!((file.lindex, file.tymed), (0, TYMED_ISTREAM as u32));
    for request in [group, file] {
        assert_eq!(request.dwAspect, DVASPECT_CONTENT);
        assert!(request.ptd.is_null());
    }
}

#[test]
fn single_item_uses_the_shell_abi_and_preserves_large_sizes_and_unicode() {
    assert_eq!(size_of::<FILEGROUPDESCRIPTORW>(), 596);
    assert_eq!(offset_of!(FILEGROUPDESCRIPTORW, fgd), 4);
    assert_eq!(offset_of!(FILEDESCRIPTORW, cFileName), 72);
    let name = "项目素材 📷.zip";
    for size in [0, 1, (8_u64 << 30) + 333, u64::MAX] {
        let group = file_group_descriptor(name, size).unwrap();
        // Copy out of the packed structure before taking references to fields.
        let count = group.cItems;
        let [item] = group.fgd;
        let flags = item.dwFlags;
        let attrs = item.dwFileAttributes;
        let wide = item.cFileName;
        let end = wide.iter().position(|&unit| unit == 0).unwrap();
        assert_eq!(count, 1);
        assert_eq!(flags, 0x80000044);
        assert_eq!(attrs, 0x80);
        assert_eq!(String::from_utf16(&wide[..end]).unwrap(), name);
        assert_eq!(
            (u64::from(item.nFileSizeHigh) << 32) | u64::from(item.nFileSizeLow),
            size
        );
    }
}

#[test]
fn rejects_invalid_leaf_names_and_never_truncates_utf16() {
    for name in [
        "",
        "..",
        "../a",
        r"dir\a",
        "NUL.txt",
        "COM1",
        "name:stream",
        "bad\0name",
        "a.",
        "a ",
    ] {
        assert!(file_group_descriptor(name, 0).is_err(), "{name:?}");
    }
    let max = format!("{}x", "📷".repeat(129));
    assert!(file_group_descriptor(&max, 0).is_ok());
    assert!(file_group_descriptor(&format!("{max}x"), 0).is_err());
}
