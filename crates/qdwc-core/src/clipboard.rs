// SPDX-License-Identifier: GPL-3.0-only

//! The server's `clipboard` data channel (`qdw.v1`, modelled on RDP's): whoever copied last
//! announces the types it holds, the other side asks for the data when something is pasted, and
//! the data travel in chunks. Files go as RDP sends them: a file list, then each file's size and
//! pieces on request, under a lock while a paste runs. This module sends with flow control and
//! hands over whole messages; the platform shell bridges them to the system clipboard.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use libwebrtc::prelude::{DataBuffer, DataChannel, DataChannelState};
use log::warn;
use qdw_protocol::v1::{
    ClipboardData, ClipboardFileData, ClipboardFileList, ClipboardFileRequest, ClipboardGrab,
    ClipboardLock, ClipboardMessage, ClipboardRelease, ClipboardRequest, ClipboardUnlock,
    clipboard_message,
};
use qdw_protocol::{MAX_CHUNK, MAX_CLIPBOARD, MAX_FILE_PIECE, Message as _};

/// The data of one message we send: the protocol's chunk, kept within 60 KiB so a message with
/// its headers fits the 64 KiB a peer accepts when it announces no maximum (RFC 8841).
const SEND_CHUNK: usize = if MAX_CHUNK < 60 * 1024 {
    MAX_CHUNK
} else {
    60 * 1024
};

pub use qdw_protocol::v1::ClipboardFile as File;

use tokio::sync::mpsc;

/// Media types of the protocol.
pub mod mime {
    pub const TEXT: &str = "text/plain;charset=utf-8";
    pub const PNG: &str = "image/png";
    pub use qdw_protocol::FILE_LIST_MIME as FILES;
}

/// The largest file piece one request asks for.
pub const MAX_PIECE: u32 = MAX_FILE_PIECE;

/// A file list as the data of the files type.
pub fn encode_files(files: Vec<File>) -> Vec<u8> {
    ClipboardFileList { files }.encode_to_vec()
}

pub fn decode_files(data: &[u8]) -> Option<Vec<File>> {
    ClipboardFileList::decode(data).ok().map(|l| l.files)
}

/// What a file request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAsk {
    Size,
    Piece { offset: u64, length: u32 },
}

/// A whole message from the server.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The guest copied: its clipboard holds these types.
    Grab(Vec<String>),
    /// The guest's clipboard holds nothing to share anymore.
    Release,
    /// The guest pastes: send the data of this request, in the first type of `mimes` we have.
    Request {
        id: u32,
        mimes: Vec<String>,
    },
    /// The answer to one of our requests, reassembled. An empty `mime` means no data.
    Data {
        id: u32,
        mime: String,
        data: Vec<u8>,
    },
    /// Keep the files of our current copy readable under `0` until unlocked.
    Lock(u32),
    Unlock(u32),
    /// The guest pastes our files: the size or a piece of file `index` of our file list (the
    /// list locked under `locked`, or the current one).
    FileRequest {
        id: u32,
        index: u32,
        ask: FileAsk,
        locked: Option<u32>,
    },
    /// The answer to one of our file requests, reassembled; `None` if the file could not be
    /// read. Which field matters depends on what was asked: `size` for a size, `data` for a
    /// piece (the two look alike for an empty file, so only the asker can tell).
    FileData {
        id: u32,
        answer: Option<FileAnswer>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileAnswer {
    pub size: u64,
    pub data: Vec<u8>,
}

/// Above this much data queued in the channel, sending waits: libwebrtc closes a data channel
/// whose queue passes 16 MiB, and a clipboard image can be bigger.
const QUEUE_HIGH: u64 = 1024 * 1024;

/// Sends on the clipboard channel. Cheap to clone; messages sent before the channel is open
/// are dropped.
#[derive(Clone, Default)]
pub struct ClipboardSender {
    pub(crate) channel: Arc<Mutex<Option<DataChannel>>>,
    /// The ids of our requests whose answer is awaited, shared with the `Receiver`.
    asked: Arc<Mutex<HashSet<u32>>>,
}

impl ClipboardSender {
    fn send(&self, message: clipboard_message::Message) -> bool {
        let guard = self.channel.lock().unwrap();
        let Some(channel) = guard.as_ref() else {
            return false;
        };
        if channel.state() != DataChannelState::Open {
            return false;
        }
        let bytes = ClipboardMessage {
            message: Some(message),
        }
        .encode_to_vec();
        match channel.send(&bytes, true) {
            Ok(()) => true,
            Err(e) => {
                warn!("clipboard message not sent: {e:?}");
                false
            }
        }
    }

    fn queued(&self) -> u64 {
        self.channel
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, DataChannel::buffered_amount)
    }

    /// The client copied: its clipboard holds `mimes`.
    pub fn grab(&self, mimes: Vec<String>) -> bool {
        self.send(clipboard_message::Message::Grab(ClipboardGrab { mimes }))
    }

    /// The client's clipboard holds nothing to share anymore.
    pub fn release(&self) -> bool {
        self.send(clipboard_message::Message::Release(ClipboardRelease {}))
    }

    /// Asks the guest for its data, in the first of `mimes` it has.
    pub fn request(&self, id: u32, mimes: Vec<String>) -> bool {
        self.ask(
            id,
            clipboard_message::Message::Request(ClipboardRequest { id, mimes }),
        )
    }

    /// Sends request `id`, its answer awaited from then on.
    fn ask(&self, id: u32, message: clipboard_message::Message) -> bool {
        self.asked.lock().unwrap().insert(id);
        let sent = self.send(message);
        if !sent {
            self.forget(id);
        }
        sent
    }

    /// Request `id` is answered or given up on: what still comes for it is dropped, with what
    /// had come.
    pub fn forget(&self, id: u32) {
        self.asked.lock().unwrap().remove(&id);
    }

    /// Answers request `id` with `data` of type `mime`, in chunks, waiting whenever the channel
    /// queue is full. An empty `mime` says there is nothing to give.
    pub async fn data(&self, id: u32, mime: &str, data: &[u8]) -> bool {
        let data = if data.len() > MAX_CLIPBOARD {
            warn!(
                "clipboard data of {} bytes over the {MAX_CLIPBOARD} limit: not sent",
                data.len()
            );
            return self.data_chunk(id, "", &[], true);
        } else {
            data
        };
        let mut chunks = data.chunks(SEND_CHUNK).peekable();
        if chunks.peek().is_none() {
            return self.data_chunk(id, mime, &[], true);
        }
        while let Some(chunk) = chunks.next() {
            while self.queued() > QUEUE_HIGH {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if !self.data_chunk(id, mime, chunk, chunks.peek().is_none()) {
                return false;
            }
        }
        true
    }

    /// Freezes the guest's current copy under `clip_data_id` for a paste of its files.
    pub fn lock(&self, clip_data_id: u32) -> bool {
        self.send(clipboard_message::Message::Lock(ClipboardLock {
            clip_data_id,
        }))
    }

    pub fn unlock(&self, clip_data_id: u32) -> bool {
        self.send(clipboard_message::Message::Unlock(ClipboardUnlock {
            clip_data_id,
        }))
    }

    /// Asks the guest for the size or a piece of file `index` of its file list.
    pub fn file_request(&self, id: u32, index: u32, ask: FileAsk, locked: Option<u32>) -> bool {
        let (size, offset, length) = match ask {
            FileAsk::Size => (true, 0, 0),
            FileAsk::Piece { offset, length } => (false, offset, length.min(MAX_FILE_PIECE)),
        };
        self.ask(
            id,
            clipboard_message::Message::FileRequest(ClipboardFileRequest {
                id,
                index,
                size,
                offset,
                length,
                clip_data_id: locked,
            }),
        )
    }

    /// Answers file request `id`: `None` when the file cannot be read.
    pub async fn file_answer(&self, id: u32, answer: Option<FileAnswer>) -> bool {
        let one = |size: u64, data: &[u8], last: bool, failed: bool| {
            clipboard_message::Message::FileData(ClipboardFileData {
                id,
                size,
                data: data.to_vec(),
                last,
                failed,
            })
        };
        match answer {
            None => self.send(one(0, &[], true, true)),
            Some(FileAnswer { size, data }) if data.is_empty() => {
                self.send(one(size, &[], true, false))
            }
            Some(FileAnswer { data, .. }) => {
                let mut chunks = data.chunks(SEND_CHUNK).peekable();
                if chunks.peek().is_none() {
                    return self.send(one(0, &[], true, false));
                }
                while let Some(chunk) = chunks.next() {
                    while self.queued() > QUEUE_HIGH {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    if !self.send(one(0, chunk, chunks.peek().is_none(), false)) {
                        return false;
                    }
                }
                true
            }
        }
    }

    fn data_chunk(&self, id: u32, mime: &str, data: &[u8], last: bool) -> bool {
        self.send(clipboard_message::Message::Data(ClipboardData {
            id,
            mime: mime.to_string(),
            data: data.to_vec(),
            last,
        }))
    }
}

/// Reassembles the chunks of each answer and forwards whole events.
///
/// Only the answers to requests we made and still await are reassembled: the peer chooses the
/// ids, and chunks kept for any id it sends, never ended, would grow without bound.
pub(crate) struct Receiver {
    asked: Arc<Mutex<HashSet<u32>>>,
    partial: HashMap<u32, (String, Vec<u8>)>,
    partial_files: HashMap<u32, Vec<u8>>,
}

impl Receiver {
    /// Takes the answers to the requests `sender` makes.
    pub(crate) fn new(sender: &ClipboardSender) -> Self {
        Self {
            asked: sender.asked.clone(),
            partial: HashMap::new(),
            partial_files: HashMap::new(),
        }
    }

    /// Whether an answer to `id` is awaited. The chunks of the answers given up on go.
    fn awaited(&mut self, id: u32) -> bool {
        let asked = self.asked.lock().unwrap();
        self.partial.retain(|id, _| asked.contains(id));
        self.partial_files.retain(|id, _| asked.contains(id));
        if !asked.contains(&id) {
            log::debug!("clipboard answer {id} to no request: dropped");
            return false;
        }
        true
    }

    /// The answer to `id` is whole, or dropped: what still comes for it is not ours.
    fn answered(&self, id: u32) {
        self.asked.lock().unwrap().remove(&id);
    }

    pub(crate) fn on_message(&mut self, buffer: DataBuffer, events: &mpsc::UnboundedSender<Event>) {
        let message = match ClipboardMessage::decode(buffer.data) {
            Ok(m) => m.message,
            Err(e) => {
                warn!("unreadable clipboard message: {e}");
                return;
            }
        };
        let event = match message {
            Some(clipboard_message::Message::Grab(g)) => Event::Grab(g.mimes),
            Some(clipboard_message::Message::Release(_)) => Event::Release,
            Some(clipboard_message::Message::Request(r)) => Event::Request {
                id: r.id,
                mimes: r.mimes,
            },
            Some(clipboard_message::Message::Data(d)) => {
                if !self.awaited(d.id) {
                    return;
                }
                let entry = self
                    .partial
                    .entry(d.id)
                    .or_insert_with(|| (d.mime.clone(), Vec::new()));
                if entry.1.len() + d.data.len() > MAX_CLIPBOARD {
                    warn!("clipboard answer {} over the size limit: dropped", d.id);
                    self.partial.remove(&d.id);
                    self.answered(d.id);
                    let _ = events.send(Event::Data {
                        id: d.id,
                        mime: String::new(),
                        data: Vec::new(),
                    });
                    return;
                }
                entry.1.extend_from_slice(&d.data);
                if !d.last {
                    return;
                }
                let (mime, data) = self.partial.remove(&d.id).unwrap_or_default();
                self.answered(d.id);
                Event::Data {
                    id: d.id,
                    mime,
                    data,
                }
            }
            Some(clipboard_message::Message::Lock(l)) => Event::Lock(l.clip_data_id),
            Some(clipboard_message::Message::Unlock(u)) => Event::Unlock(u.clip_data_id),
            Some(clipboard_message::Message::FileRequest(r)) => Event::FileRequest {
                id: r.id,
                index: r.index,
                ask: if r.size {
                    FileAsk::Size
                } else {
                    FileAsk::Piece {
                        offset: r.offset,
                        length: r.length.min(MAX_FILE_PIECE),
                    }
                },
                locked: r.clip_data_id,
            },
            Some(clipboard_message::Message::FileData(d)) => {
                if !self.awaited(d.id) {
                    return;
                }
                if d.failed {
                    self.partial_files.remove(&d.id);
                    self.answered(d.id);
                    Event::FileData {
                        id: d.id,
                        answer: None,
                    }
                } else {
                    let received = self.partial_files.entry(d.id).or_default();
                    received.extend_from_slice(&d.data);
                    if received.len() > MAX_FILE_PIECE as usize {
                        warn!("file piece {} over the size limit: dropped", d.id);
                        self.partial_files.remove(&d.id);
                        self.answered(d.id);
                        Event::FileData {
                            id: d.id,
                            answer: None,
                        }
                    } else if d.last {
                        let data = self.partial_files.remove(&d.id).unwrap_or_default();
                        self.answered(d.id);
                        Event::FileData {
                            id: d.id,
                            answer: Some(FileAnswer { size: d.size, data }),
                        }
                    } else {
                        return;
                    }
                }
            }
            // A message of a newer server.
            None => return,
        };
        let _ = events.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(id: u32, mime: &str, bytes: &[u8], last: bool) -> Vec<u8> {
        ClipboardMessage {
            message: Some(clipboard_message::Message::Data(ClipboardData {
                id,
                mime: mime.into(),
                data: bytes.to_vec(),
                last,
            })),
        }
        .encode_to_vec()
    }

    fn feed(receiver: &mut Receiver, tx: &mpsc::UnboundedSender<Event>, bytes: &[u8]) {
        receiver.on_message(
            DataBuffer {
                data: bytes,
                binary: true,
            },
            tx,
        );
    }

    /// A receiver awaiting the answers to `ids`.
    fn awaiting(ids: &[u32]) -> (ClipboardSender, Receiver) {
        let sender = ClipboardSender::default();
        sender.asked.lock().unwrap().extend(ids);
        let receiver = Receiver::new(&sender);
        (sender, receiver)
    }

    #[test]
    fn chunks_are_reassembled_per_request() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_sender, mut receiver) = awaiting(&[1, 2]);
        // Two answers interleaved: each comes out whole, once its last chunk is in.
        feed(&mut receiver, &tx, &data(1, mime::TEXT, b"hel", false));
        feed(&mut receiver, &tx, &data(2, mime::PNG, b"\x89P", false));
        feed(&mut receiver, &tx, &data(1, mime::TEXT, b"lo", true));
        assert_eq!(
            rx.try_recv().unwrap(),
            Event::Data {
                id: 1,
                mime: mime::TEXT.into(),
                data: b"hello".to_vec()
            }
        );
        assert!(rx.try_recv().is_err());
        feed(&mut receiver, &tx, &data(2, mime::PNG, b"NG", true));
        assert_eq!(
            rx.try_recv().unwrap(),
            Event::Data {
                id: 2,
                mime: mime::PNG.into(),
                data: b"\x89PNG".to_vec()
            }
        );
    }

    #[test]
    fn an_oversized_answer_is_dropped_as_empty() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_sender, mut receiver) = awaiting(&[7]);
        // Exactly the limit, in chunks of the protocol's size and one for the rest.
        let chunk = vec![0u8; MAX_CHUNK];
        for _ in 0..MAX_CLIPBOARD / MAX_CHUNK {
            feed(&mut receiver, &tx, &data(7, mime::PNG, &chunk, false));
        }
        let rest = vec![0u8; MAX_CLIPBOARD % MAX_CHUNK];
        feed(&mut receiver, &tx, &data(7, mime::PNG, &rest, false));
        assert!(rx.try_recv().is_err());
        feed(&mut receiver, &tx, &data(7, mime::PNG, &[1], false));
        assert_eq!(
            rx.try_recv().unwrap(),
            Event::Data {
                id: 7,
                mime: String::new(),
                data: Vec::new()
            }
        );
    }

    #[test]
    fn only_the_answers_awaited_are_kept() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (sender, mut receiver) = awaiting(&[3, 4]);
        // Chunks for ids never asked are not kept, nor delivered when they end.
        feed(&mut receiver, &tx, &data(9, mime::TEXT, b"junk", false));
        feed(&mut receiver, &tx, &data(9, mime::TEXT, b"", true));
        assert!(receiver.partial.is_empty());
        assert!(rx.try_recv().is_err());
        // An answer given up on goes with what it had received.
        feed(&mut receiver, &tx, &data(3, mime::TEXT, b"lat", false));
        sender.forget(3);
        feed(&mut receiver, &tx, &data(4, mime::TEXT, b"ok", true));
        assert!(matches!(rx.try_recv(), Ok(Event::Data { id: 4, .. })));
        assert!(receiver.partial.is_empty());
        feed(&mut receiver, &tx, &data(3, mime::TEXT, b"e", true));
        assert!(rx.try_recv().is_err());
        // Answered once: a second answer to the same id is not ours.
        feed(&mut receiver, &tx, &data(4, mime::TEXT, b"again", true));
        assert!(rx.try_recv().is_err());
        assert!(sender.asked.lock().unwrap().is_empty());
    }
}
