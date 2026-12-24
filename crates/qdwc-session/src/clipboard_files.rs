// SPDX-License-Identifier: GPL-3.0-only

//! Pasting the guest's files on the client, the way Explorer takes virtual files: an
//! IDataObject on the clipboard offers the file list (FileGroupDescriptorW) and one IStream per
//! file (FileContents), which asks the server for pieces as Explorer reads. Explorer shows its
//! own progress and can cancel; nothing crosses the network before the paste.
//!
//! The object lives on a COM thread of its own (OLE needs a single-threaded apartment with a
//! message loop): Explorer's calls wait there for the network, never on the session window's
//! thread, so the video and the input go on during a paste.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use log::{debug, trace, warn};
use qdwc_core::clipboard::{File, FileAnswer, FileAsk, MAX_PIECE, mime};
use windows::Win32::Foundation::{
    E_FAIL, E_NOTIMPL, FILETIME, HGLOBAL, S_FALSE, S_OK, STG_E_ACCESSDENIED,
};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl,
    IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE,
    STATFLAG, STATSTG, STGC, STGM_READ, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK,
    STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    OleInitialize, OleIsCurrentClipboard, OleSetClipboard, OleUninitialize, ReleaseStgMedium,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{FILEDESCRIPTORW, SHCreateStdEnumFmtEtc};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, TranslateMessage, WM_APP,
};
use windows::core::{BOOL, HRESULT, Ref, implement, w};

/// How long Explorer waits for a piece before the copy fails.
const PIECE_TIMEOUT: Duration = Duration::from_secs(30);
/// The file list is small: it comes fast or not at all.
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// Explorer's descriptor names hold 260 UTF-16 units, terminator included.
const NAME_UNITS: usize = 260;

// FILEDESCRIPTORW.dwFlags.
const FD_ATTRIBUTES: u32 = 0x4;
const FD_WRITESTIME: u32 = 0x20;
const FD_FILESIZE: u32 = 0x40;
const FD_PROGRESSUI: u32 = 0x4000;
const FD_UNICODE: u32 = 0x8000_0000;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
/// Milliseconds from 1601-01-01 (FILETIME) to 1970-01-01.
const FILETIME_TO_UNIX_MS: i64 = 11_644_473_600_000;
const DV_E_FORMATETC: HRESULT = HRESULT(0x8004_0064_u32 as i32);
const OLE_E_ADVISENOTSUPPORTED: HRESULT = HRESULT(0x8004_0003_u32 as i32);
const STG_E_READFAULT: HRESULT = HRESULT(0x8003_001E_u32 as i32);
/// DROPEFFECT_COPY: the files are copied, never moved out of the guest.
const DROPEFFECT_COPY: u32 = 1;
/// Wakes the COM thread to run the commands queued for it.
const WM_APP_COMMAND: u32 = WM_APP + 1;

enum Command {
    /// The guest copied files: put a fresh data object on the clipboard.
    Offer,
    /// The guest's clipboard is empty: take ours off if it is still there.
    Clear,
}

struct Thread {
    commands: mpsc::Sender<Command>,
    id: u32,
}

static THREAD: OnceLock<Thread> = OnceLock::new();
/// Answers to our file requests, by request id.
static WAITING: Mutex<Option<std::collections::HashMap<u32, mpsc::Sender<Option<FileAnswer>>>>> =
    Mutex::new(None);

fn formats() -> (u16, u16, u16) {
    // SAFETY: registering format names is idempotent.
    unsafe {
        (
            RegisterClipboardFormatW(w!("FileGroupDescriptorW")) as u16,
            RegisterClipboardFormatW(w!("FileContents")) as u16,
            RegisterClipboardFormatW(w!("Preferred DropEffect")) as u16,
        )
    }
}

/// Starts the COM thread; once, at startup.
pub fn start() {
    let (commands, receive) = mpsc::channel();
    let (id_tx, id_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("clipboard-com".into())
        .spawn(move || run(receive, id_tx))
        .expect("cannot start the clipboard COM thread");
    if let Ok(id) = id_rx.recv() {
        let _ = THREAD.set(Thread { commands, id });
    }
}

fn command(c: Command) {
    if let Some(thread) = THREAD.get()
        && thread.commands.send(c).is_ok()
    {
        // SAFETY: posting to a thread with a message queue.
        let _ = unsafe {
            PostThreadMessageW(
                thread.id,
                WM_APP_COMMAND,
                Default::default(),
                Default::default(),
            )
        };
    }
}

/// The guest copied files: offer them on the client clipboard.
pub fn offer() {
    command(Command::Offer);
}

/// The guest's clipboard emptied.
pub fn clear() {
    command(Command::Clear);
}

fn run(commands: mpsc::Receiver<Command>, id: mpsc::Sender<u32>) {
    // SAFETY: OLE on this thread, uninitialised before it ends.
    if let Err(e) = unsafe { OleInitialize(None) } {
        warn!("no OLE on the clipboard thread, the guest's files cannot be pasted: {e}");
        return;
    }
    let mut msg = MSG::default();
    // SAFETY: a call that creates this thread's message queue before its id is shared.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::PeekMessageW(
            &mut msg,
            None,
            0,
            0,
            windows::Win32::UI::WindowsAndMessaging::PM_NOREMOVE,
        );
        let _ = id.send(GetCurrentThreadId());
    }
    let mut current: Option<IDataObject> = None;
    // SAFETY: the usual message loop; OLE's clipboard window lives on this thread.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd.is_invalid() && msg.message == WM_APP_COMMAND {
                while let Ok(c) = commands.try_recv() {
                    match c {
                        Command::Offer => {
                            let object: IDataObject = Files::default().into();
                            match OleSetClipboard(&object) {
                                Ok(()) => {
                                    debug!("guest files offered on the clipboard");
                                    crate::clipboard::own_change();
                                    current = Some(object);
                                }
                                Err(e) => warn!("the guest's files are not offered: {e}"),
                            }
                        }
                        Command::Clear => {
                            if let Some(object) = current.take()
                                && OleIsCurrentClipboard(&object).is_ok()
                            {
                                let _ = OleSetClipboard(None);
                                crate::clipboard::own_change();
                            }
                        }
                    }
                }
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        drop(current);
        OleUninitialize();
    }
}

/// The answer to one of our file requests (session thread).
pub fn answer(id: u32, answer: Option<FileAnswer>) {
    if let Some(waiting) = WAITING.lock().unwrap().as_mut().and_then(|w| w.remove(&id)) {
        let _ = waiting.send(answer);
    }
}

/// Asks the guest for the size or a piece of a file and waits, on the COM thread.
fn fetch_file(index: u32, ask: FileAsk, locked: u32) -> Option<FileAnswer> {
    let sender = crate::clipboard::sender()?;
    let id = crate::clipboard::next_id();
    let (tx, rx) = mpsc::channel();
    WAITING
        .lock()
        .unwrap()
        .get_or_insert_with(Default::default)
        .insert(id, tx);
    let answer = if sender.file_request(id, index, ask, Some(locked)) {
        rx.recv_timeout(PIECE_TIMEOUT).ok().flatten()
    } else {
        None
    };
    sender.forget(id);
    if let Some(w) = WAITING.lock().unwrap().as_mut() {
        w.remove(&id);
    }
    answer
}

/// The guest's list, as Explorer can paste it: entries with an unsafe or too long path are left
/// out, keeping each entry's index in the guest's list for the content requests.
struct Listing {
    files: Vec<File>,
    /// For each descriptor, the index of its file in the guest's list.
    index: Vec<u32>,
}

fn safe(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path.split('/').all(windows_name)
        && path.encode_utf16().count() < NAME_UNITS
}

/// Whether `name` is a file or folder name Windows takes as it is: no character it reserves
/// (`:` would name a stream, `\\` a folder), no control character, no dot or space at its end
/// (dropped), and not a device's (`CON`, `NUL.txt`, `COM1`…).
fn windows_name(name: &str) -> bool {
    const DEVICES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let device = DEVICES.iter().any(|d| stem.eq_ignore_ascii_case(d))
        || (stem.len() == 4
            && ["COM", "LPT"]
                .iter()
                .any(|p| stem.as_bytes()[..3].eq_ignore_ascii_case(p.as_bytes()))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'));
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        && !device
}

#[derive(Default)]
struct State {
    listing: Option<Listing>,
    /// The lock taken on the guest's content for this paste.
    locked: Option<u32>,
}

/// The guest's copied files, as an IDataObject for the client clipboard.
///
/// Not agile: windows-rs makes objects agile by default, with its own IMarshal, which suits
/// threads of one process. The clipboard hands the object to other processes, and with that
/// marshaler the pasting side fell back to the plain clipboard, where FileContents cannot be
/// asked for by index. Standard marshaling brings Explorer's calls to the clipboard thread.
#[implement(IDataObject, Agile = false)]
#[derive(Default)]
struct Files {
    state: Mutex<State>,
}

impl Files {
    /// Locks the guest's content and fetches its list, once.
    fn listing(&self) -> windows::core::Result<std::sync::MutexGuard<'_, State>> {
        let mut state = self.state.lock().unwrap();
        if state.listing.is_some() {
            return Ok(state);
        }
        let sender = crate::clipboard::sender().ok_or(E_FAIL)?;
        // One lock for this copy: a list that could not be fetched is asked again under it, so
        // no lock is left that nothing unlocks.
        if state.locked.is_none() {
            let lock = crate::clipboard::next_id();
            sender.lock(lock);
            state.locked = Some(lock);
        }
        let data = crate::clipboard::fetch_blocking(mime::FILES, LIST_TIMEOUT).ok_or(E_FAIL)?;
        let all = qdwc_core::clipboard::decode_files(&data).ok_or(E_FAIL)?;
        let mut listing = Listing {
            files: Vec::new(),
            index: Vec::new(),
        };
        for (i, file) in all.into_iter().enumerate() {
            if safe(&file.path) {
                listing.files.push(file);
                listing.index.push(i as u32);
            } else {
                warn!(
                    "guest file {:?} left out: unsafe or too long path",
                    file.path
                );
            }
        }
        debug!("guest file list: {} entries", listing.files.len());
        state.listing = Some(listing);
        Ok(state)
    }

    fn descriptors(&self) -> windows::core::Result<HGLOBAL> {
        let state = self.listing()?;
        let listing = state.listing.as_ref().ok_or(E_FAIL)?;
        let count = listing.files.len();
        let bytes = 4 + count * size_of::<FILEDESCRIPTORW>();
        // SAFETY: the memory is sized for the count and the descriptors, written in bounds and
        // unlocked before it is handed over.
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
            let base = GlobalLock(memory) as *mut u8;
            if base.is_null() {
                return Err(E_FAIL.into());
            }
            std::ptr::write_unaligned(base as *mut u32, count as u32);
            let descriptors = base.add(4) as *mut FILEDESCRIPTORW;
            for (i, file) in listing.files.iter().enumerate() {
                let mut d = FILEDESCRIPTORW {
                    dwFlags: FD_ATTRIBUTES | FD_FILESIZE | FD_PROGRESSUI | FD_UNICODE,
                    dwFileAttributes: if file.directory {
                        FILE_ATTRIBUTE_DIRECTORY
                    } else {
                        FILE_ATTRIBUTE_NORMAL
                    },
                    nFileSizeHigh: (file.size >> 32) as u32,
                    nFileSizeLow: file.size as u32,
                    ..Default::default()
                };
                // The guest's time, in 100 ns from 1601: none when it is out of range.
                let time = file
                    .modified_ms
                    .checked_add(FILETIME_TO_UNIX_MS)
                    .and_then(|ms| u64::try_from(ms).ok())
                    .and_then(|ms| ms.checked_mul(10_000));
                if file.modified_ms > 0
                    && let Some(t) = time
                {
                    d.dwFlags |= FD_WRITESTIME;
                    d.ftLastWriteTime = FILETIME {
                        dwLowDateTime: t as u32,
                        dwHighDateTime: (t >> 32) as u32,
                    };
                }
                for (j, unit) in file.path.replace('/', "\\").encode_utf16().enumerate() {
                    d.cFileName[j] = unit;
                }
                std::ptr::write_unaligned(descriptors.add(i), d);
            }
            let _ = GlobalUnlock(memory);
            Ok(memory)
        }
    }

    fn stream(&self, lindex: i32) -> windows::core::Result<IStream> {
        let state = self.listing()?;
        let listing = state.listing.as_ref().ok_or(E_FAIL)?;
        let i = usize::try_from(lindex).map_err(|_| DV_E_FORMATETC)?;
        let file = listing.files.get(i).ok_or(DV_E_FORMATETC)?;
        if file.directory {
            return Err(DV_E_FORMATETC.into());
        }
        Ok(Stream {
            index: listing.index[i],
            size: file.size,
            locked: state.locked.ok_or(E_FAIL)?,
            read: Mutex::new(Reading::default()),
        }
        .into())
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        // The paste is over (or the clipboard moved on): free the guest's locked content.
        if let Some(lock) = self.state.lock().unwrap().locked
            && let Some(sender) = crate::clipboard::sender()
        {
            sender.unlock(lock);
        }
    }
}

fn hglobal_medium(memory: HGLOBAL) -> STGMEDIUM {
    STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: memory },
        pUnkForRelease: ManuallyDrop::new(None),
    }
}

impl IDataObject_Impl for Files_Impl {
    fn GetData(&self, format: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        // SAFETY: COM passes a valid FORMATETC.
        let format = unsafe { format.as_ref() }.ok_or(DV_E_FORMATETC)?;
        let (descriptor, contents, effect) = formats();
        trace!(
            "GetData format {} lindex {} tymed {:#x}",
            format.cfFormat, format.lindex, format.tymed
        );
        if format.cfFormat == descriptor && format.tymed & TYMED_HGLOBAL.0 as u32 != 0 {
            return Ok(hglobal_medium(self.descriptors()?));
        }
        if format.cfFormat == contents && format.tymed & TYMED_ISTREAM.0 as u32 != 0 {
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(self.stream(format.lindex)?)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        if format.cfFormat == effect && format.tymed & TYMED_HGLOBAL.0 as u32 != 0 {
            // SAFETY: four bytes allocated, written, unlocked.
            unsafe {
                let memory = GlobalAlloc(GMEM_MOVEABLE, 4)?;
                let p = GlobalLock(memory) as *mut u32;
                if p.is_null() {
                    return Err(E_FAIL.into());
                }
                p.write_unaligned(DROPEFFECT_COPY);
                let _ = GlobalUnlock(memory);
                return Ok(hglobal_medium(memory));
            }
        }
        Err(DV_E_FORMATETC.into())
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        // SAFETY: COM passes a valid FORMATETC.
        let Some(format) = (unsafe { format.as_ref() }) else {
            return DV_E_FORMATETC;
        };
        let (descriptor, contents, effect) = formats();
        let ok = (format.cfFormat == descriptor || format.cfFormat == effect)
            && format.tymed & TYMED_HGLOBAL.0 as u32 != 0
            || format.cfFormat == contents && format.tymed & TYMED_ISTREAM.0 as u32 != 0;
        trace!(
            "QueryGetData format {} lindex {} tymed {:#x}: {ok}",
            format.cfFormat, format.lindex, format.tymed
        );
        if ok { S_OK } else { DV_E_FORMATETC }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        // SAFETY: COM passes a writable FORMATETC; "same format" asks for ptd to be null.
        if let Some(out) = unsafe { out.as_mut() } {
            out.ptd = std::ptr::null_mut();
        }
        E_NOTIMPL
    }

    fn SetData(
        &self,
        _: *const FORMATETC,
        medium: *const STGMEDIUM,
        release: BOOL,
    ) -> windows::core::Result<()> {
        // Explorer tells how the paste went ("Performed DropEffect", "Paste Succeeded"): noted
        // and dropped. Owning the medium, we release it.
        if release.as_bool() && !medium.is_null() {
            // SAFETY: the caller handed the medium over.
            unsafe { ReleaseStgMedium(medium as *mut STGMEDIUM) };
        }
        Ok(())
    }

    fn EnumFormatEtc(&self, direction: u32) -> windows::core::Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let (descriptor, contents, effect) = formats();
        let format = |cf: u16, tymed: i32, lindex: i32| FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex,
            tymed: tymed as u32,
        };
        // SAFETY: the shell copies the array into the enumerator it returns.
        unsafe {
            SHCreateStdEnumFmtEtc(&[
                format(descriptor, TYMED_HGLOBAL.0, -1),
                format(contents, TYMED_ISTREAM.0, -1),
                format(effect, TYMED_HGLOBAL.0, -1),
            ])
        }
    }

    fn DAdvise(
        &self,
        _: *const FORMATETC,
        _: u32,
        _: Ref<IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[derive(Default)]
struct Reading {
    position: u64,
    /// The piece last fetched, and where it starts in the file.
    piece: Vec<u8>,
    piece_start: u64,
}

/// One guest file, read on demand by pieces of MAX_PIECE. Not agile, like `Files`: Explorer
/// reads it from its own process.
#[implement(IStream, Agile = false)]
struct Stream {
    index: u32,
    size: u64,
    locked: u32,
    read: Mutex<Reading>,
}

impl Stream {
    /// Copies up to `out.len()` bytes from the current position, fetching pieces as needed.
    fn read_into(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut r = self.read.lock().unwrap();
        let mut done = 0;
        while done < out.len() && r.position < self.size {
            let piece_end = r.piece_start + r.piece.len() as u64;
            if r.position < r.piece_start || r.position >= piece_end {
                let length = (self.size - r.position).min(u64::from(MAX_PIECE)) as u32;
                let offset = r.position;
                let answer = fetch_file(self.index, FileAsk::Piece { offset, length }, self.locked)
                    .ok_or(STG_E_READFAULT)?;
                if answer.data.is_empty() {
                    return Err(STG_E_READFAULT);
                }
                r.piece = answer.data;
                r.piece_start = offset;
            }
            let from = (r.position - r.piece_start) as usize;
            let n = (r.piece.len() - from).min(out.len() - done);
            out[done..done + n].copy_from_slice(&r.piece[from..from + n]);
            done += n;
            r.position += n as u64;
        }
        Ok(done)
    }
}

impl ISequentialStream_Impl for Stream_Impl {
    fn Read(&self, pv: *mut c_void, cb: u32, read: *mut u32) -> HRESULT {
        // SAFETY: COM passes a buffer of `cb` bytes.
        let out = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
        match self.read_into(out) {
            Ok(n) => {
                if !read.is_null() {
                    // SAFETY: an optional out-pointer, checked.
                    unsafe { *read = n as u32 };
                }
                if n < cb as usize { S_FALSE } else { S_OK }
            }
            Err(e) => {
                warn!("guest file {} not read: {e}", self.index);
                e
            }
        }
    }

    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for Stream_Impl {
    fn Seek(
        &self,
        distance: i64,
        origin: STREAM_SEEK,
        position: *mut u64,
    ) -> windows::core::Result<()> {
        let mut r = self.read.lock().unwrap();
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => r.position as i64,
            STREAM_SEEK_END => self.size as i64,
            _ => return Err(E_FAIL.into()),
        };
        let target = base
            .checked_add(distance)
            .filter(|t| *t >= 0)
            .ok_or(E_FAIL)?;
        r.position = target as u64;
        if !position.is_null() {
            // SAFETY: an optional out-pointer, checked.
            unsafe { *position = r.position };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(
        &self,
        target: Ref<IStream>,
        cb: u64,
        read: *mut u64,
        written: *mut u64,
    ) -> windows::core::Result<()> {
        let target = target.ok()?;
        let (mut total_read, mut total_written) = (0u64, 0u64);
        let mut buffer = vec![0u8; MAX_PIECE as usize];
        while total_read < cb {
            let want = (cb - total_read).min(buffer.len() as u64) as usize;
            let n = self.read_into(&mut buffer[..want])?;
            if n == 0 {
                break;
            }
            total_read += n as u64;
            let mut w = 0u32;
            // SAFETY: writing our buffer's first `n` bytes to the caller's stream.
            unsafe { target.Write(buffer.as_ptr() as *const c_void, n as u32, Some(&mut w)) }
                .ok()?;
            total_written += u64::from(w);
        }
        // SAFETY: optional out-pointers, checked.
        unsafe {
            if !read.is_null() {
                *read = total_read;
            }
            if !written.is_null() {
                *written = total_written;
            }
        }
        Ok(())
    }

    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Stat(&self, stat: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
        // SAFETY: COM passes a writable STATSTG; no name is returned.
        let stat = unsafe { stat.as_mut() }.ok_or(E_FAIL)?;
        *stat = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: self.size,
            grfMode: STGM_READ,
            ..Default::default()
        };
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

#[cfg(test)]
mod tests {
    use super::safe;

    #[test]
    fn unsafe_paths_are_refused() {
        assert!(safe("report.pdf"));
        assert!(safe("photos/2026/a.jpg"));
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            "C:/x",
            "a\\b",
            "./a",
        ] {
            assert!(!safe(bad), "{bad:?} accepted");
        }
        assert!(!safe(&"x".repeat(260)));
    }

    #[test]
    fn names_windows_does_not_take_are_refused() {
        for good in [
            "CONTRACT.pdf",
            "com10.txt",
            "a.b.c",
            "été/àé.txt",
            "LPT",
            "nul_x",
        ] {
            assert!(safe(good), "{good:?} refused");
        }
        for bad in [
            "CON",
            "nul.txt",
            "a/Com1.log",
            "LPT9",
            "aux .txt",
            "dot.",
            "space ",
            "a?b",
            "a*b",
            "a<b",
            "a|b",
            "a\"b",
            "tab\tname",
            "folder./x",
        ] {
            assert!(!safe(bad), "{bad:?} accepted");
        }
    }
}
