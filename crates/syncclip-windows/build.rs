#[cfg(windows)]
#[path = "src/desktop/icon.rs"]
mod icon;

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=src/desktop/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("syncclip.ico");
    let sizes = [16u32, 24, 32, 48, 64, 128];
    let mut header = vec![0, 0, 1, 0, sizes.len() as u8, 0];
    let mut data = Vec::new();
    for n in sizes {
        let mask = n.div_ceil(32) * 4 * n;
        let len = 40 + n * n * 4 + mask;
        let offset = 6 + 16 * sizes.len() as u32 + data.len() as u32;
        header.extend([n as u8, n as u8, 0, 0, 1, 0, 32, 0]);
        header.extend(len.to_le_bytes());
        header.extend(offset.to_le_bytes());
        for val in [40, n, n * 2, 0x20_0001, 0, n * n * 4, 0, 0, 0, 0] {
            data.extend(val.to_le_bytes());
        }
        for row in icon::rgba(n).chunks_exact(4 * n as usize).rev() {
            for px in row.as_chunks::<4>().0 {
                data.extend([px[2], px[1], px[0], px[3]]);
            }
        }
        data.resize(data.len() + mask as usize, 0);
    }
    header.extend(data);
    std::fs::write(&out, header)?;
    tauri_winres::WindowsResource::new()
        .set_icon(out.to_str().unwrap())
        .set("ProductName", "SyncClip")
        .set("FileDescription", "SyncClip")
        .set("OriginalFilename", "syncclip.exe")
        .compile()
}
#[cfg(not(windows))]
fn main() {}
