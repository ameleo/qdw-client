// SPDX-License-Identifier: GPL-3.0-only

//! The Windows clipboard, bridged to the guest's through the server's `clipboard` channel, the
//! way RDP does it: whoever copied last announces what it holds, and data travel only when
//! something is pasted.
//!
//! - Copy on the client: the window listens to clipboard changes and announces text and images;
//!   the server asks for the data when the guest pastes, and the session thread reads them.
//! - Copy in the guest: the window takes the clipboard with delayed rendering (formats without
//!   data); when an application pastes, Windows asks the window (WM_RENDERFORMAT), which asks
//!   the server and waits for the answer.
//!
//! Text is UTF-8 on the wire; images are PNG, offered here as PNG and as a device-independent
//! bitmap, which every application reads. Files copied in Explorer go as a file list (folders
//! walked, paths relative), then each file's size and pieces, read from disk when asked; a lock
//! keeps a paste's files readable when the clipboard changes meanwhile.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant};

use log::{debug, warn};
use qdwc_core::clipboard::{ClipboardSender, File, FileAnswer, FileAsk, MAX_PIECE, mime};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::Graphics::Gdi::{BI_BITFIELDS, BI_RGB, BITMAPINFOHEADER};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT, TranslateMessage, WM_QUIT,
};
use windows::core::w;

/// How long a paste waits for the guest's data.
const PASTE_TIMEOUT: Duration = Duration::from_secs(5);

static SENDER: Mutex<Option<ClipboardSender>> = Mutex::new(None);
/// Answers awaited by a paste in progress, by request id.
type Answers = HashMap<u32, mpsc::Sender<(String, Vec<u8>)>>;
static PENDING: Mutex<Option<Answers>> = Mutex::new(None);
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
/// What the guest's clipboard holds, while ours stands for it.
static GUEST_MIMES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The guest's image of the current copy, fetched once for both formats that offer it.
static GUEST_PNG: Mutex<Option<Vec<u8>>> = Mutex::new(None);
type FileList = Arc<Vec<PathBuf>>;
/// The files of the client's copy, as the last file list sent described them, in its order;
/// shared by the locks that froze it.
static FILES: LazyLock<Mutex<FileList>> = LazyLock::new(Mutex::default);
/// Files frozen by the guest for a paste in progress, by lock id. A lock taken before the list
/// was read (the guest locks first, then asks for the list) is `None` until the list is read.
static LOCKED: Mutex<Option<HashMap<u32, Option<FileList>>>> = Mutex::new(None);
/// The most locks the guest holds at once: a paste takes one, and one more lock drops the
/// oldest.
const MAX_LOCKS: usize = 16;
/// The largest image the guest's PNG is converted from, in pixels (8192 x 8192): its bitmap is
/// a buffer of 4 bytes a pixel, which a PNG of a few bytes may claim at any size.
const MAX_PIXELS: u64 = 8192 * 8192;
/// More entries than this in a copied folder tree and the copy is not offered: walking it
/// would stall the paste.
const MAX_FILES: usize = 100_000;

/// Sequence number of the clipboard content last announced to the guest.
static ANNOUNCED: AtomicU32 = AtomicU32::new(0);

/// The "PNG" format browsers and Office put on the clipboard.
fn png_format() -> u32 {
    // SAFETY: registering a format name is idempotent.
    unsafe { RegisterClipboardFormatW(w!("PNG")) }
}

fn available(format: u32) -> bool {
    // SAFETY: a query on the clipboard, which need not be open.
    unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

/// Starts listening to the client's clipboard; call once the window exists.
pub fn listen(hwnd: HWND) {
    // SAFETY: our own window.
    if let Err(e) = unsafe { AddClipboardFormatListener(hwnd) } {
        warn!("clipboard changes will not be seen: {e}");
    }
}

pub fn set_sender(sender: ClipboardSender) {
    *SENDER.lock().unwrap() = Some(sender);
}

pub(crate) fn sender() -> Option<ClipboardSender> {
    SENDER.lock().unwrap().clone()
}

/// A fresh request id, unique across data and file requests.
pub(crate) fn next_id() -> u32 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// The clipboard change we just made ourselves (the guest's copy offered): not to be announced
/// back to the guest.
pub(crate) fn own_change() {
    // SAFETY: a plain query.
    ANNOUNCED.store(unsafe { GetClipboardSequenceNumber() }, Ordering::Relaxed);
}

/// Whether the clipboard belongs to this process: one of our windows, or OLE's clipboard window
/// holding our data object.
fn ours(owner: Option<HWND>) -> bool {
    let Some(owner) = owner else { return false };
    let mut pid = 0u32;
    // SAFETY: a plain query with a valid out-pointer.
    unsafe { GetWindowThreadProcessId(owner, Some(&mut pid)) };
    pid == std::process::id()
}

/// The client's clipboard changed (WM_CLIPBOARDUPDATE), or the window got the focus: announce
/// what it holds, unless it is ours (standing for the guest's) or already announced.
pub fn local_changed(hwnd: HWND) {
    // SAFETY: plain queries.
    let (owner, sequence) = unsafe { (GetClipboardOwner().ok(), GetClipboardSequenceNumber()) };
    let _ = hwnd;
    if ours(owner) || ANNOUNCED.swap(sequence, Ordering::Relaxed) == sequence {
        return;
    }
    let mut mimes = Vec::new();
    if available(u32::from(CF_UNICODETEXT.0)) {
        mimes.push(mime::TEXT.to_string());
    }
    if available(png_format()) || available(u32::from(CF_DIB.0)) {
        mimes.push(mime::PNG.to_string());
    }
    if available(u32::from(CF_HDROP.0)) {
        mimes.push(mime::FILES.to_string());
    }
    // What the settings let the clipboard carry: nothing announced is nothing the guest asks.
    let settings = crate::settings::current();
    mimes.retain(|m| settings.carries(m));
    let Some(sender) = sender() else { return };
    // A new copy: its files are listed when the guest asks. Locks still waiting for the
    // previous copy's list will not get one.
    set_files(Vec::new());
    if mimes.is_empty() {
        sender.release();
    } else {
        debug!("client copied {mimes:?}");
        sender.grab(mimes);
    }
}

/// The client clipboard's data in the first of `mimes` it has, read on the calling thread
/// (the session's, not the window's: the window may be waiting on a paste).
pub fn read_local(mimes: &[String]) -> Option<(String, Vec<u8>)> {
    let settings = crate::settings::current();
    let _open = Open::new(None)?;
    for wanted in mimes.iter().filter(|m| settings.carries(m)) {
        match wanted.as_str() {
            mime::TEXT => {
                if let Some(text) = read_text() {
                    return Some((mime::TEXT.into(), text.into_bytes()));
                }
            }
            mime::PNG => {
                if let Some(png) = read_global(png_format())
                    .or_else(|| read_global(u32::from(CF_DIB.0)).and_then(|dib| dib_to_png(&dib)))
                {
                    return Some((mime::PNG.into(), png));
                }
            }
            mime::FILES => {
                if let Some(list) = read_files() {
                    return Some((mime::FILES.into(), list));
                }
            }
            _ => {}
        }
    }
    None
}

/// The files copied in Explorer, folders walked: the file list to send, and the real paths
/// kept for the requests that follow. The clipboard must be open.
fn read_files() -> Option<Vec<u8>> {
    // SAFETY: the handle belongs to the open clipboard; the path buffer is ours.
    let roots: Vec<PathBuf> = unsafe {
        let drop = HDROP(GetClipboardData(u32::from(CF_HDROP.0)).ok()?.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        (0..count)
            .filter_map(|i| {
                let mut buffer = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                let n = DragQueryFileW(drop, i, Some(&mut buffer)) as usize;
                (n > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buffer[..n])))
            })
            .collect()
    };
    let mut entries = Vec::new();
    let mut paths = Vec::new();
    for root in &roots {
        let name = root.file_name()?.to_string_lossy().into_owned();
        walk(root, name, &mut entries, &mut paths);
        if entries.len() > MAX_FILES {
            warn!("copy of over {MAX_FILES} files not offered");
            return None;
        }
    }
    debug!("client file list: {} entries", entries.len());
    set_files(paths);
    Some(qdwc_core::clipboard::encode_files(entries))
}

/// The files of the current copy, as just listed: locks waiting for the list get it.
fn set_files(paths: Vec<PathBuf>) {
    let paths = Arc::new(paths);
    let mut locked = LOCKED.lock().unwrap();
    for waiting in locked.iter_mut().flat_map(|l| l.values_mut()) {
        if waiting.is_none() {
            *waiting = Some(Arc::clone(&paths));
        }
    }
    *FILES.lock().unwrap() = paths;
}

/// Adds `path` under the relative name `relative`, then, for a folder, what it holds.
fn walk(path: &Path, relative: String, entries: &mut Vec<File>, paths: &mut Vec<PathBuf>) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64);
    let directory = meta.is_dir();
    entries.push(File {
        path: relative.clone(),
        directory,
        size: if directory { 0 } else { meta.len() },
        modified_ms,
    });
    paths.push(path.to_path_buf());
    if !directory || entries.len() > MAX_FILES {
        return;
    }
    let Ok(read) = std::fs::read_dir(path) else {
        return;
    };
    let mut children: Vec<_> = read.filter_map(Result::ok).collect();
    children.sort_by_key(|c| c.file_name());
    for child in children {
        let name = child.file_name().to_string_lossy().into_owned();
        walk(&child.path(), format!("{relative}/{name}"), entries, paths);
    }
}

/// The guest pastes our files and freezes the current list under `id`, or the list read next
/// when none is yet.
pub fn lock(id: u32) {
    let mut locked = LOCKED.lock().unwrap();
    let files = FILES.lock().unwrap();
    let frozen = (!files.is_empty()).then(|| Arc::clone(&files));
    let locked = locked.get_or_insert_with(HashMap::new);
    if !locked.contains_key(&id)
        && locked.len() >= MAX_LOCKS
        && let Some(&oldest) = locked.keys().min()
    {
        warn!("guest holds {MAX_LOCKS} locks on our files: lock {oldest} dropped");
        locked.remove(&oldest);
    }
    locked.insert(id, frozen);
}

pub fn unlock(id: u32) {
    if let Some(locked) = LOCKED.lock().unwrap().as_mut() {
        locked.remove(&id);
    }
}

/// The size or a piece of file `index` of our file list (the one locked under `locked`, or the
/// current one); `None` when it cannot be read. Blocking: on the session's worker threads.
pub fn read_file(index: u32, ask: FileAsk, locked: Option<u32>) -> Option<FileAnswer> {
    if !crate::settings::current().carries(mime::FILES) {
        warn!("guest asks for file {index}: files are turned off in the settings");
        return None;
    }
    let path = match locked {
        Some(id) => match LOCKED.lock().unwrap().as_ref().and_then(|l| l.get(&id)) {
            Some(Some(files)) => files.get(index as usize).cloned(),
            // Locked before the list was read, and it is not yet: the current copy's.
            Some(None) => FILES.lock().unwrap().get(index as usize).cloned(),
            None => None,
        },
        None => FILES.lock().unwrap().get(index as usize).cloned(),
    };
    let Some(path) = path else {
        warn!(
            "guest asks for file {index} (lock {locked:?}): not in our list of {} files",
            FILES.lock().unwrap().len()
        );
        return None;
    };
    debug!("guest reads {path:?} ({ask:?}, lock {locked:?})");
    let read = || -> std::io::Result<FileAnswer> {
        if std::fs::metadata(&path)?.is_dir() {
            // A folder of the list: nothing to read, which is not a failure.
            return Ok(FileAnswer::default());
        }
        let mut file = std::fs::File::open(&path)?;
        Ok(match ask {
            FileAsk::Size => FileAnswer {
                size: file.metadata()?.len(),
                data: Vec::new(),
            },
            FileAsk::Piece { offset, length } => {
                file.seek(SeekFrom::Start(offset))?;
                let mut data = Vec::new();
                file.take(u64::from(length.min(MAX_PIECE)))
                    .read_to_end(&mut data)?;
                FileAnswer { size: 0, data }
            }
        })
    };
    read()
        .inspect_err(|e| warn!("{path:?} not read for the guest: {e}"))
        .ok()
}

/// The open clipboard, closed on drop. Opening fails while another program holds it: retried
/// briefly.
struct Open;

impl Open {
    fn new(owner: Option<HWND>) -> Option<Self> {
        for _ in 0..10 {
            // SAFETY: closed by Drop.
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Some(Open);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: opened in `new`.
        let _ = unsafe { CloseClipboard() };
    }
}

/// A copy of a clipboard format's global memory; the clipboard must be open.
fn read_global(format: u32) -> Option<Vec<u8>> {
    // SAFETY: the handle belongs to the open clipboard; it is locked only while copied.
    unsafe {
        let handle = GetClipboardData(format).ok()?;
        let memory = HGLOBAL(handle.0);
        let size = GlobalSize(memory);
        let data = GlobalLock(memory) as *const u8;
        if data.is_null() {
            return None;
        }
        let copy = std::slice::from_raw_parts(data, size).to_vec();
        let _ = GlobalUnlock(memory);
        Some(copy)
    }
}

fn read_text() -> Option<String> {
    let bytes = read_global(u32::from(CF_UNICODETEXT.0))?;
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&b| u16::from_le_bytes(b))
        .take_while(|&u| u != 0)
        .collect();
    Some(String::from_utf16_lossy(&units))
}

/// Global memory holding `data`, for SetClipboardData, which then owns it.
fn global(data: &[u8]) -> Option<HANDLE> {
    // SAFETY: the allocation is sized for `data` and unlocked before being handed over.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1)).ok()?;
        let target = GlobalLock(memory) as *mut u8;
        if target.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
        let _ = GlobalUnlock(memory);
        Some(HANDLE(memory.0))
    }
}

/// The guest copied: take the client clipboard for it, without the data (delayed rendering).
/// On the window's thread.
pub fn guest_grabbed(hwnd: HWND, mut mimes: Vec<String>) {
    // What the settings let the clipboard carry; the client's clipboard stays as it is if
    // nothing is left.
    let settings = crate::settings::current();
    mimes.retain(|m| settings.carries(m));
    if mimes.is_empty() {
        return;
    }
    if mimes.iter().any(|m| m == mime::FILES) {
        // Files go through a data object on the clipboard COM thread.
        *GUEST_MIMES.lock().unwrap() = mimes;
        crate::clipboard_files::offer();
        return;
    }
    let Some(_open) = Open::new(Some(hwnd)) else {
        warn!("clipboard busy: the guest's copy is not offered");
        return;
    };
    // SAFETY: the clipboard is open by this window; null handles ask for delayed rendering.
    unsafe {
        let _ = EmptyClipboard();
        // Keep clipboard history and cloud sync from rendering every format as soon as the
        // guest copies: the data would cross the network for nothing, and an image can be
        // megabytes. As in a browser, data move only when something is pasted. The marker's
        // presence is what counts; its content is ignored.
        let exclude = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        if let Some(marker) = global(&[0]) {
            let _ = SetClipboardData(exclude, Some(marker));
        }
        if mimes.iter().any(|m| m == mime::TEXT) {
            let _ = SetClipboardData(u32::from(CF_UNICODETEXT.0), None);
        }
        if mimes.iter().any(|m| m == mime::PNG) {
            let _ = SetClipboardData(png_format(), None);
            let _ = SetClipboardData(u32::from(CF_DIB.0), None);
        }
    }
    *GUEST_PNG.lock().unwrap() = None;
    *GUEST_MIMES.lock().unwrap() = mimes;
}

/// The answer to one of our requests arrived (session thread): hand it to the paste waiting.
pub fn answer(id: u32, mime: String, data: Vec<u8>) {
    if let Some(waiting) = PENDING.lock().unwrap().as_mut().and_then(|p| p.remove(&id)) {
        let _ = waiting.send((mime, data));
    }
}

/// Asks the guest for `wanted` and blocks until the answer, without handling messages: for the
/// clipboard COM thread, where Explorer's calls wait anyway.
pub(crate) fn fetch_blocking(wanted: &str, timeout: Duration) -> Option<Vec<u8>> {
    let sender = sender()?;
    let id = next_id();
    let (tx, rx) = mpsc::channel();
    PENDING
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(id, tx);
    let answer = if sender.request(id, vec![wanted.to_string()]) {
        rx.recv_timeout(timeout).ok()
    } else {
        None
    };
    sender.forget(id);
    PENDING.lock().unwrap().as_mut().map(|p| p.remove(&id));
    match answer {
        Some((mime, data)) if mime == wanted => Some(data),
        _ => None,
    }
}

/// Asks the guest for `wanted` and waits for the answer.
fn fetch(wanted: &str) -> Option<Vec<u8>> {
    let sender = sender()?;
    let id = next_id();
    let (tx, rx) = mpsc::channel();
    PENDING
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(id, tx);
    if !sender.request(id, vec![wanted.to_string()]) {
        PENDING.lock().unwrap().as_mut().map(|p| p.remove(&id));
        return None;
    }
    let answer = wait_pumping(&rx);
    sender.forget(id);
    PENDING.lock().unwrap().as_mut().map(|p| p.remove(&id));
    match answer {
        Ok((mime, data)) if mime == wanted => Some(data),
        Ok(_) => None,
        Err(()) => {
            warn!("the guest did not answer the paste within {PASTE_TIMEOUT:?}");
            None
        }
    }
}

/// Waits for the guest's answer on the window's thread while still handling its messages: the
/// video keeps being drawn, the bar keeps working. Pasting happens inside WM_RENDERFORMAT, and
/// Windows' clipboard history renders every format as soon as the guest copies, so a plain
/// blocking wait froze the picture for the whole transfer.
fn wait_pumping(rx: &mpsc::Receiver<(String, Vec<u8>)>) -> Result<(String, Vec<u8>), ()> {
    let deadline = Instant::now() + PASTE_TIMEOUT;
    loop {
        match rx.try_recv() {
            Ok(answer) => return Ok(answer),
            Err(mpsc::TryRecvError::Disconnected) => return Err(()),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(());
        }
        // Wake on any message, and every 10 ms to look for the answer, which comes from
        // another thread without a message.
        let slice = left.as_millis().min(10) as u32;
        // SAFETY: a wait on this thread's message queue, no handles.
        unsafe {
            MsgWaitForMultipleObjectsEx(None, slice, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
        let mut msg = MSG::default();
        // SAFETY: the usual message dispatch, on the window's thread.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                // Leave the quit for the main loop.
                unsafe { PostQuitMessage(msg.wParam.0 as i32) };
                return Err(());
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

thread_local! {
    /// Set while a paste is rendered. The window's messages are handled meanwhile, but the
    /// pasting application holds the clipboard open: the guest's copy or release cannot be
    /// applied then, and would be lost.
    static RENDERING: Cell<bool> = const { Cell::new(false) };
    /// The guest's last copy or release while rendering, as its message, posted again after.
    static DEFERRED: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Whether the guest's copy or release, `message`, waits for the paste under way to end. Its
/// types stay where they are until then.
pub fn deferred(message: u32) -> bool {
    if !RENDERING.get() {
        return false;
    }
    DEFERRED.set(Some(message));
    true
}

/// An application pastes one of the formats we stand for (WM_RENDERFORMAT): fetch it from the
/// guest and set it. The clipboard is already open by the pasting application.
pub fn render(hwnd: HWND, format: u32) {
    let nested = RENDERING.replace(true);
    render_format(format);
    RENDERING.set(nested);
    if !nested && let Some(message) = DEFERRED.take() {
        // SAFETY: posting to our own window.
        let _ =
            unsafe { PostMessageW(Some(hwnd), message, Default::default(), Default::default()) };
    }
}

fn render_format(format: u32) {
    let handle = if format == u32::from(CF_UNICODETEXT.0) {
        fetch(mime::TEXT).and_then(|utf8| {
            let text = String::from_utf8_lossy(&utf8);
            let bytes: Vec<u8> = text
                .encode_utf16()
                .chain(Some(0))
                .flat_map(u16::to_le_bytes)
                .collect();
            global(&bytes)
        })
    } else if format == png_format() || format == u32::from(CF_DIB.0) {
        let png = {
            let cached = GUEST_PNG.lock().unwrap().clone();
            cached.or_else(|| {
                let fetched = fetch(mime::PNG);
                GUEST_PNG.lock().unwrap().clone_from(&fetched);
                fetched
            })
        };
        png.and_then(|png| {
            if format == png_format() {
                global(&png)
            } else {
                png_to_dib(&png).and_then(|dib| global(&dib))
            }
        })
    } else {
        None
    };
    if let Some(handle) = handle {
        // SAFETY: during WM_RENDERFORMAT the clipboard is open; it takes the memory.
        let _ = unsafe { SetClipboardData(format, Some(handle)) };
    }
}

/// The window is going away while standing for the guest's copy (WM_RENDERALLFORMATS): render
/// the text, so a copy survives the session; images are left out rather than delay the exit.
pub fn render_all(hwnd: HWND) {
    let Some(_open) = Open::new(Some(hwnd)) else {
        return;
    };
    // SAFETY: plain query on the open clipboard.
    if unsafe { GetClipboardOwner() }.ok() != Some(hwnd) {
        return;
    }
    if GUEST_MIMES.lock().unwrap().iter().any(|m| m == mime::TEXT) {
        render(hwnd, u32::from(CF_UNICODETEXT.0));
    }
}

/// A device-independent bitmap (CF_DIB) as PNG: 24 and 32 bits per pixel, the formats
/// applications put on the clipboard, with or without colour masks (BI_BITFIELDS, after a
/// BITMAPINFOHEADER or in a larger header) and the optional colour table (`biClrUsed`) that
/// comes before the pixels.
fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < size_of::<BITMAPINFOHEADER>() {
        return None;
    }
    // SAFETY: the buffer holds at least a header; read unaligned.
    let header: BITMAPINFOHEADER =
        unsafe { std::ptr::read_unaligned(dib.as_ptr() as *const BITMAPINFOHEADER) };
    let (width, height) = (header.biWidth, header.biHeight);
    let bpp = header.biBitCount;
    if width <= 0 || height == 0 || !(bpp == 24 || bpp == 32) {
        return None;
    }
    let size = header.biSize as usize;
    let word = |at: usize| {
        dib.get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    // Red, green, blue, alpha: BI_RGB's, the top byte being alpha or nothing (see below).
    let mut masks = [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000];
    let mut offset = size;
    if header.biCompression == BI_BITFIELDS.0 {
        if bpp != 32 {
            return None;
        }
        // In the header from BITMAPV2INFOHEADER on, after it for a BITMAPINFOHEADER.
        let at = if size >= 52 { 40 } else { size };
        for (k, mask) in masks.iter_mut().take(3).enumerate() {
            *mask = word(at + 4 * k)?;
        }
        masks[3] = if size >= 56 {
            word(52)?
        } else {
            !(masks[0] | masks[1] | masks[2])
        };
        if size < 52 {
            offset += 12;
        }
    } else if header.biCompression != BI_RGB.0 {
        return None;
    }
    // A colour table, of no use above 8 bits per pixel, may still come first.
    offset = offset.checked_add((header.biClrUsed as usize).checked_mul(4)?)?;
    let (w, h) = (width as usize, height.unsigned_abs() as usize);
    let stride = w.checked_mul(usize::from(bpp) / 8)?.div_ceil(4) * 4;
    let pixels = dib.get(offset..offset.checked_add(stride.checked_mul(h)?)?)?;
    let channel = |pixel: u32, mask: u32| -> Option<u8> {
        if mask == 0 {
            return None;
        }
        let bits = (mask >> mask.trailing_zeros()).count_ones();
        let value = u64::from((pixel & mask) >> mask.trailing_zeros());
        Some((value * 255 / ((1u64 << bits) - 1)) as u8)
    };
    let mut rgba = Vec::with_capacity(w * h * 4);
    let mut any_alpha = false;
    for row in 0..h {
        // Positive height: rows bottom-up.
        let src = if height > 0 { h - 1 - row } else { row };
        let line = &pixels[src * stride..src * stride + stride];
        for x in 0..w {
            let p = &line[x * usize::from(bpp) / 8..];
            let pixel = if bpp == 32 {
                u32::from_le_bytes([p[0], p[1], p[2], p[3]])
            } else {
                u32::from_le_bytes([p[0], p[1], p[2], 0])
            };
            let [r, g, b] = [0, 1, 2].map(|k| channel(pixel, masks[k]).unwrap_or(0));
            let alpha = if bpp == 32 {
                channel(pixel, masks[3]).unwrap_or(255)
            } else {
                255
            };
            any_alpha |= alpha != 0;
            rgba.extend_from_slice(&[r, g, b, alpha]);
        }
    }
    if !any_alpha {
        // A 32-bit DIB whose alpha is all zero means "no alpha", not "transparent".
        rgba.as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|p| p[3] = 255);
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, w as u32, h as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&rgba).ok()?;
    }
    Some(out)
}

/// PNG to a 32-bit bottom-up device-independent bitmap, for applications that do not read PNG.
fn png_to_dib(png_data: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width, reader.info().height);
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        warn!("guest image of {width}x{height} not converted: too large");
        return None;
    }
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buffer).ok()?;
    let (w, h) = (info.width as usize, info.height as usize);
    let channels = info.color_type.samples();
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: h as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: (w * h * 4) as u32,
        ..Default::default()
    };
    // SAFETY: a plain-old-data header copied as bytes.
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const BITMAPINFOHEADER as *const u8,
            size_of::<BITMAPINFOHEADER>(),
        )
    };
    let mut dib = header_bytes.to_vec();
    dib.reserve(w * h * 4);
    for row in (0..h).rev() {
        let line = &buffer[row * info.line_size..];
        for x in 0..w {
            let p = &line[x * channels..x * channels + channels];
            let (r, g, b, a) = match channels {
                1 => (p[0], p[0], p[0], 255),
                2 => (p[0], p[0], p[0], p[1]),
                3 => (p[0], p[1], p[2], 255),
                _ => (p[0], p[1], p[2], p[3]),
            };
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    Some(dib)
}

/// Clears the guest's copy when the server says its clipboard is empty, if ours still stands
/// for it.
pub fn guest_released(hwnd: HWND) {
    crate::clipboard_files::clear();
    let Some(_open) = Open::new(Some(hwnd)) else {
        return;
    };
    // SAFETY: the clipboard is open by this window.
    unsafe {
        if GetClipboardOwner().ok() == Some(hwnd) {
            let _ = EmptyClipboard();
        }
    }
    GUEST_MIMES.lock().unwrap().clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_walked_and_files_read_by_pieces() {
        // Files on the clipboard, as the user may set it.
        crate::settings::set_current(crate::settings::Settings {
            clipboard: crate::settings::Clipboard::Files,
            ..crate::settings::Settings::default()
        });
        let root = std::env::temp_dir().join(format!("qdwc-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("docs/sub")).unwrap();
        std::fs::write(root.join("docs/Capture d'écran a.txt"), b"0123456789").unwrap();
        std::fs::write(root.join("docs/sub/empty"), b"").unwrap();

        let (mut entries, mut paths) = (Vec::new(), Vec::new());
        walk(&root.join("docs"), "docs".into(), &mut entries, &mut paths);
        let listed: Vec<(&str, bool, u64)> = entries
            .iter()
            .map(|e| (e.path.as_str(), e.directory, e.size))
            .collect();
        assert_eq!(
            listed,
            [
                ("docs", true, 0),
                ("docs/Capture d'écran a.txt", false, 10),
                ("docs/sub", true, 0),
                ("docs/sub/empty", false, 0),
            ]
        );

        // The guest locks before it asks for the list: the lock gets the list read next.
        set_files(Vec::new());
        lock(7);
        set_files(paths);
        let early = read_file(1, FileAsk::Size, Some(7)).unwrap();
        assert_eq!(early.size, 10);
        unlock(7);
        // A folder reads as empty, not as a failure.
        assert_eq!(
            read_file(0, FileAsk::Size, None),
            Some(FileAnswer::default())
        );
        let size = read_file(1, FileAsk::Size, None).unwrap();
        assert_eq!(size.size, 10);
        let piece = read_file(
            1,
            FileAsk::Piece {
                offset: 3,
                length: 4,
            },
            None,
        )
        .unwrap();
        assert_eq!(piece.data, b"3456");
        // The whole file in one piece, as the server asks for a small one.
        let whole = read_file(
            1,
            FileAsk::Piece {
                offset: 0,
                length: 10,
            },
            None,
        )
        .unwrap();
        assert_eq!(whole.data, b"0123456789");
        // A paste keeps reading its locked list after the clipboard moved on.
        lock(42);
        *FILES.lock().unwrap() = Arc::default();
        let tail = read_file(
            1,
            FileAsk::Piece {
                offset: 8,
                length: 100,
            },
            Some(42),
        )
        .unwrap();
        assert_eq!(tail.data, b"89");
        assert!(read_file(1, FileAsk::Size, None).is_none());
        unlock(42);
        assert!(read_file(1, FileAsk::Size, Some(42)).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The CRC of a PNG chunk (ISO 3309, as PNG uses it).
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    crc >> 1 ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn a_png_too_large_is_not_converted() {
        let mut png_data = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_data, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[1, 2, 3, 4])
                .unwrap();
        }
        assert!(png_to_dib(&png_data).is_some());
        // The same few bytes, claiming 100000 x 100000 pixels: 40 GB of bitmap.
        assert_eq!(&png_data[12..16], b"IHDR");
        png_data[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        png_data[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        let crc = crc32(&png_data[12..29]);
        png_data[29..33].copy_from_slice(&crc.to_be_bytes());
        assert_eq!(png_to_dib(&png_data), None);
    }

    /// The pixels of a PNG, as RGBA.
    fn decoded(png_data: Vec<u8>) -> Vec<u8> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png_data));
        decoder.set_transformations(png::Transformations::EXPAND);
        let mut reader = decoder.read_info().unwrap();
        let mut out = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut out).unwrap();
        out
    }

    /// A 2x1 top-down DIB: a 40-byte header, then `extra` (masks, colour table), then `pixels`.
    fn dib(bpp: u16, compression: u32, clr_used: u32, extra: &[u8], pixels: &[u8]) -> Vec<u8> {
        let header = BITMAPINFOHEADER {
            biSize: 40,
            biWidth: 2,
            biHeight: -1,
            biPlanes: 1,
            biBitCount: bpp,
            biCompression: compression,
            biClrUsed: clr_used,
            ..Default::default()
        };
        // SAFETY: a plain C struct, read as its bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                std::ptr::from_ref(&header).cast::<u8>(),
                size_of::<BITMAPINFOHEADER>(),
            )
        };
        [bytes, extra, pixels].concat()
    }

    #[test]
    fn a_dib_s_colour_table_and_masks_are_read() {
        // 24 bits, a colour table of two entries before the pixels (BGR, padded to 8 bytes).
        let table = [9u8; 8];
        let png = dib_to_png(&dib(24, BI_RGB.0, 2, &table, &[1, 2, 3, 4, 5, 6, 0, 0])).unwrap();
        assert_eq!(decoded(png), [3, 2, 1, 255, 6, 5, 4, 255]);
        // 32 bits, masks for R in the low byte, B in the third: RGBA in memory.
        let masks: Vec<u8> = [0x0000_00ffu32, 0x0000_ff00, 0x00ff_0000]
            .iter()
            .flat_map(|m| m.to_le_bytes())
            .collect();
        let pixels = [10, 20, 30, 0, 40, 50, 60, 0];
        let png = dib_to_png(&dib(32, BI_BITFIELDS.0, 0, &masks, &pixels)).unwrap();
        assert_eq!(decoded(png), [10, 20, 30, 255, 40, 50, 60, 255]);
        // 32 bits, 5-6-5 masks: each channel widened to 8 bits.
        let masks: Vec<u8> = [0xf800u32, 0x07e0, 0x001f]
            .iter()
            .flat_map(|m| m.to_le_bytes())
            .collect();
        let white_black = [0xff, 0xff, 0, 0, 0, 0, 0, 0];
        let png = dib_to_png(&dib(32, BI_BITFIELDS.0, 0, &masks, &white_black)).unwrap();
        assert_eq!(decoded(png), [255, 255, 255, 255, 0, 0, 0, 255]);
        // Too short for its colour table.
        assert!(dib_to_png(&dib(24, BI_RGB.0, 1000, &table, &[0; 8])).is_none());
    }

    #[test]
    fn png_and_dib_round_trip() {
        // A 3x2 picture, every pixel distinct, with some transparency.
        let (w, h) = (3u32, 2u32);
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| [i as u8 * 40, 255 - i as u8 * 30, i as u8 * 7, 200 + i as u8])
            .collect();
        let mut png_data = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_data, w, h);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&rgba)
                .unwrap();
        }
        let dib = png_to_dib(&png_data).expect("png to dib");
        let back = dib_to_png(&dib).expect("dib to png");
        let mut decoder = png::Decoder::new(std::io::Cursor::new(back));
        decoder.set_transformations(png::Transformations::EXPAND);
        let mut reader = decoder.read_info().unwrap();
        let mut out = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut out).unwrap();
        assert_eq!(out, rgba);
    }
}
