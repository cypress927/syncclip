//! System clipboard bridge. All clipboard handles, windows and OLE objects
//! belong to a dedicated STA. Only owned Rust values cross the thread boundary.
use image::{DynamicImage, ImageDecoder, codecs::bmp::BmpDecoder, codecs::png::PngDecoder};
use std::{
    ffi::OsString,
    io::{self, Cursor, ErrorKind},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        Arc, Weak,
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::Duration,
};
use syncclip_core::session::Session;
use windows::{
    Win32::System::{
        Com::IDataObject,
        Ole::{OleInitialize, OleSetClipboard, OleUninitialize},
    },
    core::Interface,
};
use windows_sys::{
    Win32::{
        Foundation::{GlobalFree, HGLOBAL, HWND, S_OK, WAIT_FAILED},
        System::{
            DataExchange::{
                AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
                GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
                OpenClipboard, RegisterClipboardFormatW, RemoveClipboardFormatListener,
                SetClipboardData,
            },
            Memory::{
                GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
            },
            Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT, OleIsCurrentClipboard},
        },
        UI::{
            Shell::{DROPFILES, DragQueryFileW},
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG,
                MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
                QS_ALLINPUT, TranslateMessage, WM_QUIT,
            },
        },
    },
    core::{PCWSTR, w},
};

const MAX_DATA: usize = 32 * 1024 * 1024;
const MAX_PIXELS: usize = 128 * 1024 * 1024;
const MAX_FILES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Text(String),
    /// Full-resolution PNG bytes.
    Image(Vec<u8>),
    Files(Vec<PathBuf>),
}

pub enum Output {
    Content(Content),
    /// Send descriptors now. Only a subsequent IStream read pulls a file.
    Virtual(Vec<(String, Session)>),
}

#[derive(Debug)]
pub enum Event {
    Captured(Content),
    Error(String),
}

// An automatic write may still be rendering a PNG or waiting for another
// application to release the clipboard when the user switches modes.
struct AutomaticWrite {
    sequence: u32,
    permit: Weak<()>,
}

impl AutomaticWrite {
    fn cancelled(&self) -> bool {
        self.permit.strong_count() == 0
    }
}

enum Command {
    Write(Output, Option<AutomaticWrite>),
    Clear,
    Stop(Sender<()>),
}

pub struct Clipboard {
    tx: Sender<Command>,
    auto_writes: Arc<()>,
}

impl Clipboard {
    /// Always observe new external copies, starting at the current sequence.
    pub fn start() -> io::Result<(Self, Receiver<Event>)> {
        Self::open(true)
    }

    /// The isolated transfer probe must never capture user content.
    pub fn write_only() -> io::Result<(Self, Receiver<Event>)> {
        Self::open(false)
    }

    fn open(listen: bool) -> io::Result<(Self, Receiver<Event>)> {
        let (tx, rx) = mpsc::channel();
        let (events, incoming) = mpsc::channel();
        let (started, result) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("SyncClip clipboard STA".into())
            .spawn(move || match Bridge::new(listen) {
                Ok(mut bridge) => {
                    if started.send(Ok(())).is_ok() {
                        let stop = bridge.run(rx, &events);
                        if let Err(e) = bridge.release(true) {
                            let _ = events.send(Event::Error(e.to_string()));
                        }
                        drop(bridge);
                        if let Some(ack) = stop {
                            let _ = ack.send(());
                        }
                    }
                }
                Err(err) => {
                    let _ = started.send(Err(err));
                }
            })?;
        result.recv().map_err(|_| disconnected())??;
        Ok((
            Self {
                tx,
                auto_writes: Arc::new(()),
            },
            incoming,
        ))
    }

    pub fn sequence() -> u32 {
        // SAFETY: this function returns a scalar and takes no arguments.
        unsafe { GetClipboardSequenceNumber() }
    }

    fn submit(&self, command: Command) -> io::Result<()> {
        self.tx.send(command).map_err(|_| disconnected())
    }

    /// Invalidate queued automatic writes without resetting the listener or
    /// disturbing an explicit copy, a published reference or a running paste.
    pub fn cancel_auto_writes(&mut self) {
        self.auto_writes = Arc::new(());
    }

    /// Supply the sequence observed when accepting a remote record. Any newer
    /// local copy takes precedence, even if rendering a large image took time.
    pub fn write(&self, output: Output, expected: Option<u32>) -> io::Result<()> {
        let automatic = expected.map(|sequence| AutomaticWrite {
            sequence,
            permit: Arc::downgrade(&self.auto_writes),
        });
        self.submit(Command::Write(output, automatic))
    }

    pub fn clear(&self) -> io::Result<()> {
        self.submit(Command::Clear)
    }

    /// Shut down file sessions first to release any paused COM reads.
    pub fn shutdown(&self) -> io::Result<()> {
        let (tx, rx) = mpsc::channel();
        self.submit(Command::Stop(tx))?;
        rx.recv_timeout(Duration::from_secs(3))
            .map_err(|_| io::Error::new(ErrorKind::TimedOut, "等待剪贴板线程退出超时"))
    }
}

fn disconnected() -> io::Error {
    io::Error::new(ErrorKind::BrokenPipe, "系统剪贴板线程已退出")
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg)
}

struct Formats {
    png: u32,
    exclude: u32,
    history: u32,
    cloud: u32,
    password: u32,
}

impl Formats {
    fn new() -> io::Result<Self> {
        fn register(name: PCWSTR) -> io::Result<u32> {
            // SAFETY: all callers pass static nul-terminated format names.
            let id = unsafe { RegisterClipboardFormatW(name) };
            if id == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(id)
            }
        }
        Ok(Self {
            png: register(w!("PNG"))?,
            exclude: register(w!("ExcludeClipboardContentFromMonitorProcessing"))?,
            history: register(w!("CanIncludeInClipboardHistory"))?,
            cloud: register(w!("CanUploadToCloudClipboard"))?,
            password: register(w!("Clipboard Viewer Ignore"))?,
        })
    }
}

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances OleInitialize on the same thread.
        unsafe { OleUninitialize() };
    }
}

struct Bridge {
    hwnd: HWND,
    formats: Formats,
    listen: bool,
    seen: u32,
    last_automatic: Option<u32>,
    current: Option<IDataObject>,
    _sta: Apartment,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // SAFETY: window was created on this STA, before its message loop.
        unsafe {
            if self.listen {
                RemoveClipboardFormatListener(self.hwnd);
            }
            DestroyWindow(self.hwnd);
        }
    }
}

impl Bridge {
    fn new(listen: bool) -> io::Result<Self> {
        let formats = Formats::new()?;
        // SAFETY: this dedicated thread owns OLE and the message-only window.
        unsafe { OleInitialize(None) }.map_err(io::Error::other)?;
        let sta = Apartment;
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                w!("STATIC"),
                w!("SyncClip"),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let bridge = Self {
            hwnd,
            formats,
            listen,
            seen: Clipboard::sequence(),
            last_automatic: None,
            current: None,
            _sta: sta,
        };
        // SAFETY: notifications wake the STA. The sequence is checked even if
        // multiple notifications arrive at once, or another app delays rendering.
        if listen && unsafe { AddClipboardFormatListener(hwnd) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(bridge)
    }

    fn run(&mut self, commands: Receiver<Command>, events: &Sender<Event>) -> Option<Sender<()>> {
        loop {
            if let Err(e) = pump() {
                let _ = events.send(Event::Error(e.to_string()));
                return None;
            }
            for _ in 0..16 {
                let result = match commands.try_recv() {
                    Err(TryRecvError::Disconnected) => return None,
                    Err(TryRecvError::Empty) => break,
                    Ok(Command::Stop(ack)) => return Some(ack),
                    Ok(Command::Write(output, expected)) => self.write(output, expected),
                    Ok(Command::Clear) => self.release(false),
                };
                if let Err(error) = result {
                    let _ = events.send(Event::Error(format!("剪贴板操作失败，{error}")));
                }
            }
            let seq = Clipboard::sequence();
            if self.listen && self.seen != seq && seq != 0
                && let Err(error) = self.capture(seq, events)
                // Another app can hold the clipboard for several frames.
                && error.kind() != ErrorKind::WouldBlock
            {
                self.seen = seq;
                let _ = events.send(Event::Error(format!("读取剪贴板失败，{error}")));
            }
        }
    }

    fn owns_virtual(&self) -> bool {
        self.current.as_ref().is_some_and(|object| {
            // SAFETY: pointer borrows our live IDataObject in its original STA.
            unsafe { OleIsCurrentClipboard(object.as_raw()) == S_OK }
        })
    }

    fn release(&mut self, exit: bool) -> io::Result<()> {
        let seq = Clipboard::sequence();
        let virtual_owner = self.owns_virtual();
        // Native HGLOBAL payloads remain valid after our window goes away.
        if !virtual_owner && (exit || !self.owns_native()) {
            self.current = None;
            return Ok(());
        }
        let lock = Open::acquire(self.hwnd)?;
        if seq != 0 && Clipboard::sequence() == seq && (virtual_owner || self.owns_native()) {
            lock.empty()?;
            self.seen = Clipboard::sequence();
        }
        drop(lock);
        self.current = None;
        Ok(())
    }

    fn owns_native(&self) -> bool {
        // SAFETY: compares HWND values without dereferencing them.
        unsafe { GetClipboardOwner() == self.hwnd }
    }

    fn capture(&mut self, seq: u32, events: &Sender<Event>) -> io::Result<()> {
        if self.owns_native() || self.owns_virtual() {
            self.seen = seq;
            return Ok(());
        }
        self.current = None;
        let lock = Open::acquire(self.hwnd)?;
        if seq == 0 || seq != Clipboard::sequence() {
            return Ok(());
        }
        if lock.private(&self.formats) {
            self.seen = Clipboard::sequence();
            return Ok(());
        }
        let raw = lock.read(&self.formats)?;
        // Delayed rendering can increment the sequence while the lock is held.
        let sequence = Clipboard::sequence();
        drop(lock);
        self.seen = sequence;
        if let Some(raw) = raw {
            let content = raw.decode()?;
            events
                .send(Event::Captured(content))
                .map_err(|_| disconnected())?;
        }
        Ok(())
    }

    fn write(&mut self, output: Output, automatic: Option<AutomaticWrite>) -> io::Result<()> {
        let observed = Clipboard::sequence();
        if let Some(request) = &automatic
            && (request.cancelled()
                || !allow_remote(
                    request.sequence,
                    observed,
                    self.seen,
                    self.last_automatic,
                    self.owns_native() || self.owns_virtual(),
                ))
        {
            return Ok(());
        }
        let stale = || {
            automatic
                .as_ref()
                .is_some_and(|request| request.cancelled() || observed != Clipboard::sequence())
        };
        match output {
            Output::Content(content) => {
                let data = render(content, self.formats.png)?;
                let lock = Open::acquire(self.hwnd)?;
                if stale() {
                    return Ok(());
                }
                lock.empty()?;
                for (format, payload) in data {
                    lock.publish(format, payload)?;
                }
                self.seen = Clipboard::sequence();
                drop(lock);
                self.current = None;
            }
            Output::Virtual(files) => {
                let object = crate::transfer_objects(files).map_err(io::Error::other)?;
                for attempt in 0..8 {
                    if stale() {
                        return Ok(());
                    }
                    // OLE opens and closes the clipboard itself. Check the
                    // sequence immediately before each attempted publication.
                    // SAFETY: the STA retains this live object during the call.
                    match unsafe { OleSetClipboard(&object) } {
                        Ok(()) => break,
                        Err(e)
                            if attempt < 7
                                && e.code() == windows::Win32::Foundation::CLIPBRD_E_CANT_OPEN =>
                        {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => return Err(io::Error::other(e)),
                    }
                }
                self.current = Some(object);
                let posted = Clipboard::sequence();
                if self.owns_virtual() {
                    self.seen = posted;
                }
            }
        }
        self.last_automatic = automatic.map(|request| request.sequence);
        Ok(())
    }
}

/// Several peer records can be queued against the same clipboard sequence.
/// Let the last one win only while we still own that automatic update.
/// Never overwrite an external copy still awaiting its listener notification.
fn allow_remote(expected: u32, current: u32, seen: u32, last: Option<u32>, own: bool) -> bool {
    current != 0
        && expected != 0
        && ((expected == current && (seen == current || own)) || (own && last == Some(expected)))
}

fn pump() -> io::Result<()> {
    // SAFETY: wait on our thread's queue with no kernel objects. The timeout
    // bounds command latency when neither the clipboard nor COM is active.
    unsafe {
        if MsgWaitForMultipleObjectsEx(0, null(), 25, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
            == WAIT_FAILED
        {
            return Err(io::Error::last_os_error());
        }
        let mut msg = MSG::default();
        for _ in 0..64 {
            if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                break;
            }
            if msg.message == WM_QUIT {
                return Err(disconnected());
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

/// All borrowed system handles are copied before this guard is dropped.
struct Open;

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: one close per successful open on this STA.
        unsafe { CloseClipboard() };
    }
}

impl Open {
    fn acquire(hwnd: HWND) -> io::Result<Self> {
        for _ in 0..10 {
            // SAFETY: hwnd is our live message window.
            if unsafe { OpenClipboard(hwnd) } != 0 {
                return Ok(Self);
            }
            thread::sleep(Duration::from_millis(10));
        }
        Err(io::Error::new(
            ErrorKind::WouldBlock,
            "其他应用正在使用剪贴板，请重试",
        ))
    }

    fn empty(&self) -> io::Result<()> {
        // SAFETY: the clipboard is open with a non-null owner window.
        if unsafe { EmptyClipboard() } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn publish(&self, format: u32, mut block: Block) -> io::Result<()> {
        // SAFETY: the block stays owned here on failure. On success only
        // Windows may release it and our drop guard is disarmed.
        if unsafe { SetClipboardData(format, block.0) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        block.0 = null_mut();
        Ok(())
    }

    fn available(&self, format: u32) -> bool {
        // SAFETY: takes a scalar format ID.
        unsafe { IsClipboardFormatAvailable(format) != 0 }
    }

    fn private(&self, formats: &Formats) -> bool {
        self.available(formats.exclude)
            || self.available(formats.password)
            || [formats.history, formats.cloud].into_iter().any(|f| {
                self.available(f)
                    && !self
                        .bytes(f, 256)
                        .is_ok_and(|v| v.starts_with(&1_u32.to_le_bytes()))
            })
    }

    fn handle(&self, format: u32) -> io::Result<HGLOBAL> {
        // SAFETY: all queried formats use HGLOBAL payloads. Lifetime ends
        // when this guard closes the clipboard.
        let handle = unsafe { GetClipboardData(format) };
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(handle)
        }
    }

    fn bytes(&self, format: u32, limit: usize) -> io::Result<Vec<u8>> {
        let handle = self.handle(format)?;
        // SAFETY: inspect exactly the allocation owned by the open clipboard,
        // and copy its bytes before releasing the lock.
        unsafe {
            let size = GlobalSize(handle);
            if size == 0 {
                return Err(invalid("剪贴板数据为空"));
            }
            if size > limit {
                return Err(invalid("剪贴板数据过大，请改为分享文件"));
            }
            let p = GlobalLock(handle);
            if p.is_null() {
                return Err(io::Error::last_os_error());
            }
            let bytes = std::slice::from_raw_parts(p.cast::<u8>(), size).to_vec();
            GlobalUnlock(handle);
            Ok(bytes)
        }
    }

    fn files(&self) -> io::Result<Vec<PathBuf>> {
        let handle = self.handle(CF_HDROP.into())?;
        // SAFETY: DragQueryFileW receives the HDROP from CF_HDROP. Its length
        // query excludes the terminator; each second call has room for both.
        unsafe {
            let count = DragQueryFileW(handle, u32::MAX, null_mut(), 0);
            if count == 0 || count as usize > MAX_FILES {
                return Err(invalid("一次复制需选择 1 至 4096 个文件"));
            }
            let mut paths = Vec::with_capacity(count as usize);
            let mut total = 0usize;
            for index in 0..count {
                let len = DragQueryFileW(handle, index, null_mut(), 0);
                if len == 0 || len > 32767 {
                    return Err(invalid("文件路径无效"));
                }
                total += len as usize * 2;
                if total > MAX_DATA {
                    return Err(invalid("文件路径列表过大"));
                }
                let mut wide = vec![0; len as usize + 1];
                if DragQueryFileW(handle, index, wide.as_mut_ptr(), len + 1) != len {
                    return Err(invalid("无法取得完整文件路径"));
                }
                paths.push(PathBuf::from(OsString::from_wide(&wide[..len as usize])));
            }
            Ok(paths)
        }
    }

    fn read(&self, formats: &Formats) -> io::Result<Option<Raw>> {
        if self.available(CF_HDROP.into()) {
            return Ok(Some(Raw::Files(self.files()?)));
        }
        if self.available(formats.png) {
            return Ok(Some(Raw::Png(self.bytes(formats.png, MAX_DATA)?)));
        }
        if self.available(CF_UNICODETEXT.into()) {
            return Ok(Some(Raw::Text(
                self.bytes(CF_UNICODETEXT.into(), MAX_DATA * 2)?,
            )));
        }
        for format in [u32::from(CF_DIB), u32::from(CF_DIBV5)] {
            if self.available(format) {
                return Ok(Some(Raw::Dib(self.bytes(format, MAX_PIXELS + 4096)?)));
            }
        }
        Ok(None)
    }
}

struct Block(HGLOBAL);

impl Drop for Block {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: only blocks not owned by the system have a live handle.
            unsafe { GlobalFree(self.0) };
        }
    }
}

impl Block {
    fn copy(data: &[u8]) -> io::Result<Self> {
        // SAFETY: the allocation is locked for a copy of exactly its requested
        // length. It must be movable and unlocked before going to Windows.
        unsafe {
            let block = Self(GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, data.len()));
            if block.0.is_null() {
                return Err(io::Error::last_os_error());
            }
            let ptr = GlobalLock(block.0);
            if ptr.is_null() {
                return Err(io::Error::last_os_error());
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast(), data.len());
            GlobalUnlock(block.0);
            Ok(block)
        }
    }
}

enum Raw {
    Text(Vec<u8>),
    Png(Vec<u8>),
    Dib(Vec<u8>),
    Files(Vec<PathBuf>),
}

impl Raw {
    fn decode(self) -> io::Result<Content> {
        match self {
            Self::Text(bytes) => {
                let wide: Vec<_> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_le_bytes(*pair))
                    .take_while(|unit| *unit != 0)
                    .collect();
                let text = String::from_utf16(&wide).map_err(|_| invalid("文字编码无效"))?;
                Ok(Content::Text(text))
            }
            Self::Files(files) => Ok(Content::Files(files)),
            Self::Png(mut bytes) => {
                decode_png(&bytes)?;
                // GlobalSize reports allocation size, including unrelated
                // trailing padding. Only share complete PNG chunks through IEND.
                let mut pos = 8;
                loop {
                    let header = bytes
                        .get(pos..pos + 8)
                        .ok_or_else(|| invalid("PNG 数据不完整"))?;
                    let len = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
                    if len > MAX_DATA || pos + 12 + len > bytes.len() {
                        return Err(invalid("PNG 数据不完整"));
                    }
                    pos += 12 + len;
                    if &header[4..] == b"IEND" {
                        bytes.truncate(pos);
                        break;
                    }
                }
                Ok(Content::Image(bytes))
            }
            Self::Dib(bytes) => {
                let image = decode_dib(bytes)?;
                let mut png = Cursor::new(Vec::new());
                image
                    .write_to(&mut png, image::ImageFormat::Png)
                    .map_err(io::Error::other)?;
                if png.get_ref().len() > MAX_DATA {
                    return Err(invalid("截图过大，请改为分享文件"));
                }
                Ok(Content::Image(png.into_inner()))
            }
        }
    }
}

fn decode_dib(bytes: Vec<u8>) -> io::Result<DynamicImage> {
    let header = bytes.first_chunk::<4>().map(|s| u32::from_le_bytes(*s));
    if let Some(size @ (108 | 124)) = header
        && bytes.len() >= size as usize
    {
        // V4 and V5 embed the channel masks in the header. Supply an explicit
        // pixel offset so the BMP decoder will not count the masks twice.
        let depth = u16::from_le_bytes(bytes[14..16].try_into().unwrap());
        let mut colors = u32::from_le_bytes(bytes[32..36].try_into().unwrap());
        if colors == 0 && depth <= 8 {
            colors = 1 << depth;
        }
        let offset = 14 + u64::from(size) + 4 * u64::from(colors);
        if offset > bytes.len() as u64 + 14 {
            return Err(invalid("位图数据不完整"));
        }
        let mut bmp = Vec::with_capacity(bytes.len() + 14);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&(bytes.len() as u32 + 14).to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&(offset as u32).to_le_bytes());
        bmp.extend_from_slice(&bytes);
        drop(bytes);
        bounded_image(BmpDecoder::new(Cursor::new(bmp)).map_err(io::Error::other)?)
    } else {
        bounded_image(
            BmpDecoder::new_without_file_header(Cursor::new(bytes)).map_err(io::Error::other)?,
        )
    }
}

fn bounded_image(decoder: impl ImageDecoder) -> io::Result<DynamicImage> {
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || width > 32768
        || height > 32768
        || u64::from(width) * u64::from(height) > (MAX_PIXELS / 4) as u64
        || decoder.total_bytes() > MAX_PIXELS as u64
    {
        return Err(invalid("图像尺寸超出限制，请改为分享文件"));
    }
    DynamicImage::from_decoder(decoder).map_err(io::Error::other)
}

fn decode_png(bytes: &[u8]) -> io::Result<DynamicImage> {
    if bytes.len() > MAX_DATA {
        return Err(invalid("图像数据过大"));
    }
    bounded_image(PngDecoder::new(Cursor::new(bytes)).map_err(io::Error::other)?)
}

/// A top-down sRGB BITMAPV5HEADER followed by straight-alpha BGRA pixels.
/// Windows synthesizes CF_DIB and CF_BITMAP for legacy consumers.
fn dibv5(image: DynamicImage) -> Vec<u8> {
    let mut rgba = image.into_rgba8();
    let mut bytes = vec![0_u8; 124];
    bytes[0..4].copy_from_slice(&124_u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&rgba.width().to_le_bytes());
    bytes[8..12].copy_from_slice(&(-(rgba.height() as i32)).to_le_bytes());
    bytes[12..14].copy_from_slice(&1_u16.to_le_bytes());
    bytes[14..16].copy_from_slice(&32_u16.to_le_bytes());
    bytes[16..20].copy_from_slice(&3_u32.to_le_bytes()); // BI_BITFIELDS
    bytes[20..24].copy_from_slice(&(rgba.as_raw().len() as u32).to_le_bytes());
    bytes[40..44].copy_from_slice(&0x00ff0000_u32.to_le_bytes());
    bytes[44..48].copy_from_slice(&0x0000ff00_u32.to_le_bytes());
    bytes[48..52].copy_from_slice(&0x000000ff_u32.to_le_bytes());
    bytes[52..56].copy_from_slice(&0xff000000_u32.to_le_bytes());
    bytes[56..60].copy_from_slice(&0x73524742_u32.to_le_bytes()); // LCS_sRGB
    bytes[108..112].copy_from_slice(&4_u32.to_le_bytes()); // LCS_GM_IMAGES
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    bytes.extend_from_slice(&rgba);
    bytes
}

fn text_payload(text: &str) -> io::Result<Vec<u8>> {
    if text.contains('\0') || text.len() > MAX_DATA {
        return Err(invalid("文字包含空字符或超过大小限制"));
    }
    Ok(text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect())
}

fn drop_payload(paths: &[PathBuf]) -> io::Result<Vec<u8>> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(invalid("一次复制需选择 1 至 4096 个文件"));
    }
    let len = size_of::<DROPFILES>();
    let mut bytes = vec![0; len];
    bytes[..4].copy_from_slice(&(len as u32).to_le_bytes());
    bytes[16..20].copy_from_slice(&1_u32.to_le_bytes()); // fWide
    for path in paths {
        if !path.is_absolute() {
            return Err(invalid("文件路径必须为绝对路径"));
        }
        for unit in path.as_os_str().encode_wide() {
            if unit == 0 || bytes.len() >= MAX_DATA {
                return Err(invalid("文件路径无效或过长"));
            }
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&[0, 0]);
    }
    bytes.extend_from_slice(&[0, 0]);
    Ok(bytes)
}

fn render(content: Content, png: u32) -> io::Result<Vec<(u32, Block)>> {
    // Prepare and validate every payload before taking the clipboard lock.
    match content {
        Content::Text(text) => Ok(vec![(
            CF_UNICODETEXT.into(),
            Block::copy(&text_payload(&text)?)?,
        )]),
        Content::Files(paths) => Ok(vec![(
            CF_HDROP.into(),
            Block::copy(&drop_payload(&paths)?)?,
        )]),
        Content::Image(data) => {
            let image = decode_png(&data)?;
            Ok(vec![
                (png, Block::copy(&data)?),
                (CF_DIBV5.into(), Block::copy(&dibv5(image))?),
            ])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_modes_cancels_old_automatic_writes_only() -> io::Result<()> {
        let (tx, rx) = mpsc::channel();
        let mut clip = Clipboard {
            tx,
            auto_writes: Arc::new(()),
        };
        let text = || Output::Content(Content::Text("测试".into()));
        clip.write(text(), Some(5))?;
        clip.write(text(), None)?;
        clip.cancel_auto_writes();
        clip.write(text(), Some(5))?;
        let Command::Write(_, Some(old)) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(old.cancelled());
        assert!(matches!(rx.try_recv(), Ok(Command::Write(_, None))));
        let Command::Write(_, Some(new)) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(!new.cancelled());
        Ok(())
    }

    #[test]
    fn remote_writes_respect_new_local_copies_and_queue_order() {
        assert!(allow_remote(1, 1, 1, None, false));
        assert!(allow_remote(1, 2, 2, Some(1), true));
        assert!(!allow_remote(1, 2, 2, Some(1), false));
        assert!(!allow_remote(1, 2, 2, None, true));
        assert!(!allow_remote(2, 2, 1, None, false));
        assert!(!allow_remote(0, 0, 0, Some(0), true));
    }

    #[test]
    fn text_roundtrip_preserves_whitespace_and_supplementary_characters() {
        let text = "  测试 🦀\r\n\ttext\n\n";
        let mut payload = text_payload(text).unwrap();
        payload.extend_from_slice(&[b'X', 0]);
        assert_eq!(
            Raw::Text(payload).decode().unwrap(),
            Content::Text(text.into())
        );
        assert!(text_payload("x\0y").is_err());
    }

    #[test]
    fn shell_understands_multiple_local_paths_without_using_clipboard() {
        let paths = [
            PathBuf::from(r"C:\样例 1\图 🦀.png"),
            PathBuf::from(r"D:\sample.zip"),
        ];
        let bytes = drop_payload(&paths).unwrap();
        assert!(bytes.ends_with(&[0; 4]));
        assert!(drop_payload(&[PathBuf::from("relative.txt")]).is_err());
        let block = Block::copy(&bytes).unwrap();
        // SAFETY: the test owns this DROPFILES allocation until all queries return.
        unsafe {
            assert_eq!(DragQueryFileW(block.0, u32::MAX, null_mut(), 0), 2);
            for (i, path) in paths.iter().enumerate() {
                let mut buf = [0_u16; 260];
                let count = DragQueryFileW(block.0, i as u32, buf.as_mut_ptr(), buf.len() as u32);
                let decoded = OsString::from_wide(&buf[..count as usize]);
                assert_eq!(PathBuf::from(decoded), *path);
            }
        }
    }

    #[test]
    fn screenshot_dib_to_png_keeps_orientation_and_alpha() {
        let pixels = image::RgbaImage::from_vec(
            2,
            2,
            vec![0, 255, 0, 255, 0, 0, 255, 128, 255, 0, 0, 23, 0, 0, 0, 0],
        )
        .unwrap();
        let bytes = dibv5(DynamicImage::ImageRgba8(pixels.clone()));
        let Content::Image(data) = Raw::Dib(bytes).decode().unwrap() else {
            panic!()
        };
        assert_eq!(decode_png(&data).unwrap().to_rgba8(), pixels);
        let padded = [data.as_slice(), b"unrelated bytes"].concat();
        assert_eq!(Raw::Png(padded).decode().unwrap(), Content::Image(data));
        assert!(decode_png(b"bad PNG").is_err());
    }
}
