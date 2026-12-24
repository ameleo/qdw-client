// SPDX-License-Identifier: GPL-3.0-only

//! The client's network printers in the guest, on the server's `ipp` data channel: the server
//! shows each one as an IPP-over-USB printer, which the guest installs with its own driverless
//! support, as for a printer plugged in, and relays the guest's IPP requests here; this side
//! sends them to the real printer and returns its responses, byte for byte.
//!
//! The platform says which printers go ([`IppSystem`]), among those [`Discovery`] finds. Each
//! takes one of the VM's usb-redir slots, as a USB device does: the server refuses it when none
//! is free.

pub mod codec;
pub mod discovery;
pub mod http;

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use libwebrtc::prelude::*;
use log::{debug, info, warn};
use qdw_protocol::fragment::{self, Reassembler};
use qdw_protocol::v1::{
    IppAbort, IppAck, IppFetch, IppHttpRequest, IppMessage, IppPrinterAnnounce, IppPrinterRemove,
    IppRequest, IppResponse, IppResponseData, IppResponseEnd, IppResponseHead, ipp_message,
};
use qdw_protocol::{IPP_WINDOW, MAX_CHUNK, MAX_IPP_MESSAGE};
use tokio::sync::{Notify, mpsc};

pub use discovery::Discovery;

/// A printer of the network, as it says it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Printer {
    /// Where its requests go: `ipp://` or `ipps://`, address, port and resource path.
    pub uri: String,
    /// Its IEEE 1284 device id (`printer-device-id`): the guest takes its make and model there.
    pub device_id: String,
    /// Its `printer-uuid`, a `urn:uuid:` URI; empty if it has none.
    pub uuid: String,
    /// For people.
    pub name: String,
    /// Its scanner's eSCL root (`http(s)://address:port/eSCL`), when it has one: found by
    /// DNS-SD (`_uscan._tcp`, `_uscans._tcp`), this printer's by its UUID, else by its host.
    pub scanner: Option<String>,
}

impl Printer {
    /// What tells it from the others, from one session to the next: its uuid, or its URI.
    pub fn key(&self) -> &str {
        if self.uuid.is_empty() {
            &self.uri
        } else {
            &self.uuid
        }
    }
}

/// The printers the platform sends to the guest.
pub trait IppSystem: Send + Sync + 'static {
    /// Begins sending the printers chosen, each told to `events`, now or when chosen later.
    /// Dropping what this returns ends it.
    fn start(&self, events: IppEvents) -> Box<dyn Send>;
    /// The server's answer to the printer `id`: in the guest (`None`), or not, or no longer.
    fn added(&self, id: u32, error: Option<&str>);
}

enum Event {
    Plugged(u32, Printer),
    Unplugged(u32),
    /// A data channel message from the server.
    Message(Vec<u8>),
    /// Bytes of an exchange's document went to the printer.
    Written(u32, u32),
    /// The printer's response, or why there is none.
    Answered(IppResponse),
    /// The scanner's response begins.
    Head(IppResponseHead),
    /// The next piece of the scanner's response body.
    Data(u32, Bytes),
    /// The scanner's response body is whole.
    End(u32),
    /// The scanner did not answer, or not to the end: the exchange ends.
    Failed(u32, String),
}

/// What the server took of a scan response's body, so that the client keeps at most
/// IPP_WINDOW of it unacknowledged.
#[derive(Default)]
struct Credit {
    acked: std::sync::atomic::AtomicU64,
    more: Notify,
}

impl Credit {
    fn ack(&self, bytes: u32) {
        self.acked
            .fetch_add(u64::from(bytes), std::sync::atomic::Ordering::Relaxed);
        self.more.notify_one();
    }

    /// Waits until `more` bytes fit, `sent` sent so far.
    async fn wait(&self, sent: u64, more: u64) {
        loop {
            let acked = self.acked.load(std::sync::atomic::Ordering::Relaxed);
            if (sent + more).saturating_sub(acked) <= u64::from(IPP_WINDOW) {
                return;
            }
            self.more.notified().await;
        }
    }
}

/// Where the platform tells of its printers; from any thread.
#[derive(Clone)]
pub struct IppEvents(mpsc::UnboundedSender<Event>);

impl IppEvents {
    /// The printer goes to the guest, as `id`, unique while the session lasts.
    pub fn plugged(&self, id: u32, printer: Printer) {
        let _ = self.0.send(Event::Plugged(id, printer));
    }

    /// The printer `id` leaves the guest.
    pub fn unplugged(&self, id: u32) {
        let _ = self.0.send(Event::Unplugged(id));
    }
}

/// Bytes queued on the channel past which sending waits.
const QUEUE_HIGH: u64 = 1024 * 1024;

/// The IPP channel of a session.
pub(crate) struct Ipp {
    channel: Arc<Mutex<Option<DataChannel>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Ipp {
    /// Sends the printers of `system` on `channel`, which the server opened.
    pub(crate) fn attach(
        channel: DataChannel,
        system: Arc<dyn IppSystem>,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let events = IppEvents(tx);
        let messages = events.clone();
        channel.on_message(Some(Box::new(move |buffer: DataBuffer| {
            let _ = messages.0.send(Event::Message(buffer.data.to_vec()));
        })));
        let starter = events.clone();
        let started: Arc<Mutex<Option<Box<dyn Send>>>> = Arc::default();
        let start_slot = started.clone();
        let start_system = system.clone();
        let start = move || {
            let mut slot = start_slot.lock().unwrap();
            if slot.is_none() {
                *slot = Some(start_system.start(starter.clone()));
            }
        };
        // The printers are announced only once the channel can carry them.
        if channel.state() == DataChannelState::Open {
            start();
        } else {
            let start = Mutex::new(Some(start));
            channel.on_state_change(Some(Box::new(move |state| {
                if state == DataChannelState::Open
                    && let Some(start) = start.lock().unwrap().take()
                {
                    start();
                }
            })));
        }
        let slot = Arc::new(Mutex::new(Some(channel)));
        let relay = Relay {
            channel: slot.clone(),
            system,
            events,
            printers: HashMap::new(),
            files: HashMap::new(),
            exchanges: HashMap::new(),
            reassembler: Reassembler::default(),
            client: http::client(),
        };
        let task = runtime.spawn(async move {
            relay.run(rx).await;
            drop(started);
        });
        Self {
            channel: slot,
            task,
        }
    }

    /// The session ends: the printers leave the guest with it.
    pub(crate) fn detach(&self) {
        if let Some(channel) = self.channel.lock().unwrap().take() {
            channel.on_message(None);
            channel.on_state_change(None);
        }
        self.task.abort();
    }
}

/// An exchange under way: the guest's request at the printer.
struct Exchange {
    /// Where its document's pieces go, until its end or the printer's response.
    document: Option<mpsc::UnboundedSender<Bytes>>,
    /// The printer of an IPP request, whose response may name its files; `None` for a file.
    printer: Option<u32>,
    /// For a scan request: what the server took of the response.
    credit: Option<Arc<Credit>>,
    task: tokio::task::JoinHandle<()>,
}

/// The attributes where a printer names the files the guest may fetch (PWG 5100.13).
const FILE_ATTRIBUTES: [&str; 2] = ["printer-icons", "printer-strings-uri"];
/// The most files remembered for a printer.
const MAX_FILES: usize = 64;

/// Remembers the files the printer names in its IPP response `body`.
fn learn_files(files: &mut BTreeSet<String>, body: &[u8]) {
    let Some(response) = codec::parse(body) else {
        return;
    };
    for name in FILE_ATTRIBUTES {
        for url in response.uris(name) {
            if files.len() >= MAX_FILES {
                return;
            }
            files.insert(url);
        }
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Relay {
    channel: Arc<Mutex<Option<DataChannel>>>,
    system: Arc<dyn IppSystem>,
    events: IppEvents,
    /// The printers announced, by id.
    printers: HashMap<u32, Printer>,
    /// The files each printer named in its responses: the only ones fetched for the server.
    files: HashMap<u32, BTreeSet<String>>,
    exchanges: HashMap<u32, Exchange>,
    reassembler: Reassembler<IppMessage>,
    client: anyhow::Result<http::Client>,
}

impl Relay {
    async fn run(mut self, mut events: mpsc::UnboundedReceiver<Event>) {
        while let Some(event) = events.recv().await {
            match event {
                Event::Plugged(id, printer) => {
                    info!("IPP: {:?} goes to the guest, as {id}", printer.name);
                    self.send(ipp_message::Message::Announce(IppPrinterAnnounce {
                        id,
                        uri: printer.uri.clone(),
                        device_id: printer.device_id.clone(),
                        uuid: printer.uuid.clone(),
                        name: printer.name.clone(),
                        escl: printer.scanner.clone().unwrap_or_default(),
                    }))
                    .await;
                    self.printers.insert(id, printer);
                }
                Event::Unplugged(id) => {
                    self.files.remove(&id);
                    if self.printers.remove(&id).is_some() {
                        info!("IPP: printer {id} leaves the guest");
                        self.send(ipp_message::Message::Remove(IppPrinterRemove { id }))
                            .await;
                    }
                }
                Event::Message(bytes) => match self.reassembler.push(&bytes) {
                    Ok(Some(message)) => self.received(message).await,
                    Ok(None) => {}
                    Err(e) => warn!("IPP: {e}"),
                },
                Event::Written(exchange, bytes) => {
                    if self.exchanges.contains_key(&exchange) {
                        self.send(ipp_message::Message::Ack(IppAck { exchange, bytes }))
                            .await;
                    }
                }
                Event::Answered(response) => {
                    // An exchange the server aborted meanwhile wants no response.
                    if let Some(exchange) = self.exchanges.remove(&response.exchange) {
                        if let Some(printer) = exchange.printer
                            && response.http_status == 200
                            && self.printers.contains_key(&printer)
                        {
                            learn_files(self.files.entry(printer).or_default(), &response.body);
                        }
                        self.send(ipp_message::Message::Response(response)).await;
                    }
                }
                Event::Head(head) => {
                    if self.exchanges.contains_key(&head.exchange) {
                        self.send(ipp_message::Message::ResponseHead(head)).await;
                    }
                }
                Event::Data(exchange, data) => {
                    if self.exchanges.contains_key(&exchange) {
                        self.send(ipp_message::Message::ResponseData(IppResponseData {
                            exchange,
                            data: data.to_vec(),
                        }))
                        .await;
                    }
                }
                Event::End(exchange) => {
                    if self.exchanges.remove(&exchange).is_some() {
                        self.send(ipp_message::Message::ResponseEnd(IppResponseEnd {
                            exchange,
                        }))
                        .await;
                    }
                }
                Event::Failed(exchange, error) => {
                    if self.exchanges.remove(&exchange).is_some() {
                        info!("IPP: scan exchange {exchange} failed: {error}");
                        self.send(ipp_message::Message::Abort(IppAbort { exchange }))
                            .await;
                    }
                }
            }
        }
    }

    async fn received(&mut self, message: IppMessage) {
        let Some(message) = message.message else {
            return;
        };
        match message {
            ipp_message::Message::Added(added) => {
                if added.error.is_empty() {
                    info!("IPP: printer {} is in the guest", added.id);
                    self.system.added(added.id, None);
                } else {
                    info!(
                        "IPP: printer {} is not in the guest: {}",
                        added.id, added.error
                    );
                    self.printers.remove(&added.id);
                    self.files.remove(&added.id);
                    self.system.added(added.id, Some(&added.error));
                }
            }
            ipp_message::Message::Request(request) => self.request(request).await,
            ipp_message::Message::Fetch(fetch) => self.fetch(fetch).await,
            ipp_message::Message::HttpRequest(request) => self.http_request(request).await,
            ipp_message::Message::ResponseAck(ack) => {
                if let Some(credit) = self
                    .exchanges
                    .get(&ack.exchange)
                    .and_then(|e| e.credit.as_ref())
                {
                    credit.ack(ack.bytes);
                }
            }
            ipp_message::Message::RequestData(data) => {
                // After the printer's response, the pieces still coming are dropped.
                if let Some(document) = self
                    .exchanges
                    .get(&data.exchange)
                    .and_then(|e| e.document.as_ref())
                {
                    let _ = document.send(Bytes::from(data.data));
                }
            }
            ipp_message::Message::RequestEnd(end) => {
                if let Some(exchange) = self.exchanges.get_mut(&end.exchange) {
                    exchange.document = None;
                }
            }
            ipp_message::Message::Abort(abort) => {
                if self.exchanges.remove(&abort.exchange).is_some() {
                    debug!("IPP: exchange {} aborted by the server", abort.exchange);
                }
            }
            ipp_message::Message::Announce(_)
            | ipp_message::Message::Remove(_)
            | ipp_message::Message::Ack(_)
            | ipp_message::Message::Response(_)
            | ipp_message::Message::ResponseHead(_)
            | ipp_message::Message::ResponseData(_)
            | ipp_message::Message::ResponseEnd(_)
            | ipp_message::Message::Fragment(_) => {
                debug!("IPP: unexpected message from the server")
            }
        }
    }

    async fn request(&mut self, request: IppRequest) {
        let IppRequest {
            exchange,
            printer_id,
            operation,
            document,
        } = request;
        let Some((uri, client)) = self.printer(exchange, printer_id).await else {
            return;
        };
        let (sender, pieces) = if document {
            let (tx, rx) = mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let events = self.events.clone();
        let task = tokio::spawn(async move {
            let response = match relay(&client, &uri, exchange, operation, pieces, &events).await {
                Ok(response) => response,
                Err(e) => {
                    info!("IPP: {uri} did not answer: {e:#}");
                    failure(exchange, format!("{e:#}"))
                }
            };
            let _ = events.0.send(Event::Answered(response));
        });
        self.exchanges.insert(
            exchange,
            Exchange {
                document: sender,
                printer: Some(printer_id),
                credit: None,
                task,
            },
        );
    }

    /// The guest asks for a file the printer named (its icons, its strings): fetched only if
    /// the printer named it in a response relayed before, and on its host, whatever the server
    /// asks; the client is no way into this network for the server.
    async fn fetch(&mut self, fetch: IppFetch) {
        let IppFetch {
            exchange,
            printer_id,
            uri: url,
        } = fetch;
        let Some((uri, client)) = self.printer(exchange, printer_id).await else {
            return;
        };
        let named = self
            .files
            .get(&printer_id)
            .is_some_and(|files| files.contains(&url));
        let url = match named
            .then_some(())
            .with_context(|| format!("{url} is not a file the printer named"))
            .and_then(|()| http::file_url(&uri, &url))
        {
            Ok(url) => url,
            Err(e) => {
                warn!("IPP: file refused: {e:#}");
                self.send(ipp_message::Message::Response(failure(
                    exchange,
                    format!("{e:#}"),
                )))
                .await;
                return;
            }
        };
        let events = self.events.clone();
        let task = tokio::spawn(async move {
            let response = match http::fetch(&client, url.clone(), MAX_BODY).await {
                Ok((http_status, content_type, body)) => {
                    debug!("IPP: {url}: HTTP {http_status}, {} bytes", body.len());
                    IppResponse {
                        exchange,
                        http_status: u32::from(http_status),
                        body,
                        error: String::new(),
                        content_type,
                    }
                }
                Err(e) => {
                    info!("IPP: {url} did not answer: {e:#}");
                    failure(exchange, format!("{e:#}"))
                }
            };
            let _ = events.0.send(Event::Answered(response));
        });
        self.exchanges.insert(
            exchange,
            Exchange {
                document: None,
                printer: None,
                credit: None,
                task,
            },
        );
    }

    /// The guest's HTTP request to the printer's scanner (eSCL): sent only under the scanner's
    /// root the client announced, whatever the server asks, and its response streamed back at
    /// the pace the server acknowledges it.
    async fn http_request(&mut self, request: IppHttpRequest) {
        let IppHttpRequest {
            exchange,
            printer_id,
            method,
            path,
            query,
            content_type,
            body,
        } = request;
        let target = (|| {
            let printer = self
                .printers
                .get(&printer_id)
                .with_context(|| format!("no printer {printer_id}"))?;
            let root = printer
                .scanner
                .as_deref()
                .with_context(|| format!("printer {printer_id} has no scanner"))?;
            anyhow::ensure!(
                matches!(method.as_str(), "GET" | "POST" | "PUT" | "DELETE"),
                "not an eSCL method: {method}"
            );
            let url = http::scan_url(root, &path, &query)?;
            let client = self.client.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
            Ok::<_, anyhow::Error>((url, client.clone()))
        })();
        let (url, client) = match target {
            Ok(target) => target,
            Err(e) => {
                warn!("IPP: scan request refused: {e:#}");
                self.send(ipp_message::Message::Abort(IppAbort { exchange }))
                    .await;
                return;
            }
        };
        let (sender, pieces) = if body {
            let (tx, rx) = mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let credit = Arc::new(Credit::default());
        let events = self.events.clone();
        let task_credit = credit.clone();
        debug!("IPP: scan exchange {exchange}: {method} {url}");
        let task = tokio::spawn(async move {
            let request = ScanRequest {
                exchange,
                method,
                url,
                content_type,
            };
            if let Err(e) = scan(&client, request, pieces, &events, &task_credit).await {
                let _ = events.0.send(Event::Failed(exchange, format!("{e:#}")));
            }
        });
        self.exchanges.insert(
            exchange,
            Exchange {
                document: sender,
                printer: None,
                credit: Some(credit),
                task,
            },
        );
    }

    /// The URI of printer `printer_id` and the client to reach it; `None` when there is none,
    /// once the server was told why.
    async fn printer(&mut self, exchange: u32, printer_id: u32) -> Option<(String, http::Client)> {
        let found = match (self.printers.get(&printer_id), &self.client) {
            (None, _) => Err(format!("no printer {printer_id}")),
            (Some(_), Err(e)) => Err(format!("{e:#}")),
            (Some(printer), Ok(client)) => Ok((printer.uri.clone(), client.clone())),
        };
        match found {
            Ok(found) => Some(found),
            Err(error) => {
                self.send(ipp_message::Message::Response(failure(exchange, error)))
                    .await;
                None
            }
        }
    }

    async fn send(&mut self, message: ipp_message::Message) {
        let parts = fragment::encode(&IppMessage {
            message: Some(message),
        });
        for part in parts {
            loop {
                {
                    let guard = self.channel.lock().unwrap();
                    let Some(channel) = guard.as_ref() else {
                        return;
                    };
                    if channel.buffered_amount() <= QUEUE_HIGH {
                        if let Err(e) = channel.send(&part, true) {
                            debug!("IPP message not sent: {e:?}");
                        }
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    }
}

/// The largest response body that fits in an `IppResponse`, with room for the rest.
const MAX_BODY: usize = MAX_IPP_MESSAGE - 1024;

/// The response of an exchange the printer could not answer.
fn failure(exchange: u32, error: String) -> IppResponse {
    IppResponse {
        exchange,
        error,
        ..Default::default()
    }
}

/// A request to a scanner, checked.
struct ScanRequest {
    exchange: u32,
    method: String,
    url: reqwest::Url,
    content_type: String,
}

/// The pieces of a request's body as a stream, each told to `events` once taken by the
/// connection.
fn acknowledged(
    exchange: u32,
    pieces: mpsc::UnboundedReceiver<Bytes>,
    events: &IppEvents,
) -> reqwest::Body {
    let written = events.clone();
    reqwest::Body::wrap_stream(futures::stream::unfold(pieces, move |mut pieces| {
        let written = written.clone();
        async move {
            let piece = pieces.recv().await?;
            let _ = written.0.send(Event::Written(exchange, piece.len() as u32));
            Some((Ok::<_, std::io::Error>(piece), pieces))
        }
    }))
}

/// Sends one request to a scanner, its body's `pieces` if it has one, and streams its response
/// back to `events`: its head, its body in MAX_CHUNK pieces, at most IPP_WINDOW of them not
/// acknowledged (`credit`), then its end. No time limit: a scanner answers a page's request
/// once the page is scanned.
async fn scan(
    client: &http::Client,
    request: ScanRequest,
    pieces: Option<mpsc::UnboundedReceiver<Bytes>>,
    events: &IppEvents,
    credit: &Credit,
) -> anyhow::Result<()> {
    let ScanRequest {
        exchange,
        method,
        url,
        content_type,
    } = request;
    let method = reqwest::Method::from_bytes(method.as_bytes())?;
    let mut builder = client.request(method, url);
    if !content_type.is_empty() {
        builder = builder.header(reqwest::header::CONTENT_TYPE, content_type);
    }
    if let Some(pieces) = pieces {
        builder = builder.body(acknowledged(exchange, pieces, events));
    }
    let mut response = builder.send().await?;
    let header = |name| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let head = IppResponseHead {
        exchange,
        http_status: u32::from(response.status().as_u16()),
        content_type: header(reqwest::header::CONTENT_TYPE),
        location: header(reqwest::header::LOCATION),
        length: response.content_length(),
    };
    debug!(
        "IPP: scan exchange {exchange}: HTTP {}, {:?} bytes",
        head.http_status, head.length
    );
    let _ = events.0.send(Event::Head(head));
    let mut sent = 0u64;
    while let Some(chunk) = response.chunk().await? {
        let mut at = 0;
        while at < chunk.len() {
            let piece = chunk.slice(at..chunk.len().min(at + MAX_CHUNK));
            at += piece.len();
            credit.wait(sent, piece.len() as u64).await;
            sent += piece.len() as u64;
            let _ = events.0.send(Event::Data(exchange, piece));
        }
    }
    let _ = events.0.send(Event::End(exchange));
    Ok(())
}

/// Sends one request to the printer: `operation`, then the document's `pieces` if it has one,
/// chunked, each told to `events` once taken by the connection. Returns once the printer
/// answered, its document sent or not.
async fn relay(
    client: &http::Client,
    uri: &str,
    exchange: u32,
    operation: Vec<u8>,
    pieces: Option<mpsc::UnboundedReceiver<Bytes>>,
    events: &IppEvents,
) -> anyhow::Result<IppResponse> {
    let body = match pieces {
        None => reqwest::Body::from(operation),
        Some(pieces) => {
            let written = events.clone();
            let document = futures::stream::unfold(pieces, move |mut pieces| {
                let written = written.clone();
                async move {
                    let piece = pieces.recv().await?;
                    let _ = written.0.send(Event::Written(exchange, piece.len() as u32));
                    Some((Ok::<_, std::io::Error>(piece), pieces))
                }
            });
            let operation = futures::stream::once(async move { Ok(Bytes::from(operation)) });
            reqwest::Body::wrap_stream(futures::StreamExt::chain(operation, document))
        }
    };
    let response = http::post(client, uri, body)?.send().await?;
    let http_status = u32::from(response.status().as_u16());
    let body = http::body(response, MAX_BODY)
        .await
        .context("the printer's response")?;
    Ok(IppResponse {
        exchange,
        http_status,
        body,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    /// A printer that reads one request, chunked or not, and answers `answer` with what it got.
    async fn printer(answer: &'static [u8]) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("ipp://{}/ipp/print", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut chunked = false;
            let mut length = 0;
            loop {
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                let lower = line.to_ascii_lowercase();
                if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
                    chunked = true;
                }
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = Vec::new();
            if chunked {
                loop {
                    let mut size = String::new();
                    socket.read_line(&mut size).await.unwrap();
                    let size = usize::from_str_radix(size.trim(), 16).unwrap();
                    let mut chunk = vec![0; size + 2];
                    socket.read_exact(&mut chunk).await.unwrap();
                    if size == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..size]);
                }
            } else {
                body.resize(length, 0);
                socket.read_exact(&mut body).await.unwrap();
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/ipp\r\nContent-Length: {}\r\n\r\n",
                answer.len()
            );
            let socket = socket.get_mut();
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(answer).await.unwrap();
            body
        });
        (uri, task)
    }

    #[tokio::test]
    async fn a_request_without_document_goes_whole() {
        let (uri, printer) = printer(b"answer").await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = http::client().unwrap();
        let response = relay(
            &client,
            &uri,
            3,
            b"operation".to_vec(),
            None,
            &IppEvents(tx),
        )
        .await
        .unwrap();
        assert_eq!(response.exchange, 3);
        assert_eq!(response.http_status, 200);
        assert_eq!(response.body, b"answer");
        assert_eq!(printer.await.unwrap(), b"operation");
    }

    #[tokio::test]
    async fn a_document_goes_chunked_each_piece_acknowledged() {
        let (uri, printer) = printer(b"done").await;
        let (tx, mut events) = mpsc::unbounded_channel();
        let (pieces, rx) = mpsc::unbounded_channel();
        pieces.send(Bytes::from_static(b"first ")).unwrap();
        pieces.send(Bytes::from_static(b"second")).unwrap();
        drop(pieces);
        let client = http::client().unwrap();
        let response = relay(&client, &uri, 5, b"op ".to_vec(), Some(rx), &IppEvents(tx))
            .await
            .unwrap();
        assert_eq!(response.body, b"done");
        assert_eq!(printer.await.unwrap(), b"op first second");
        let mut written = Vec::new();
        while let Ok(Event::Written(exchange, bytes)) = events.try_recv() {
            written.push((exchange, bytes));
        }
        assert_eq!(written, vec![(5, 6), (5, 6)]);
    }

    #[tokio::test]
    async fn a_printer_s_file_comes_with_its_type() {
        let (uri, printer) = printer(b"icon").await;
        let client = http::client().unwrap();
        let url = http::url_of(&uri)
            .unwrap()
            .replace("/ipp/print", "/icon.png");
        let url = http::file_url(&uri, &url).unwrap();
        let (status, content_type, body) = http::fetch(&client, url, MAX_BODY).await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(content_type, "application/ipp");
        assert_eq!(body, b"icon");
        assert_eq!(printer.await.unwrap(), b"");
    }

    /// An IPP response's body with these `uri` attributes, in the printer group.
    fn response_with(uris: &[(&str, &str)]) -> Vec<u8> {
        let mut body = vec![2, 0, 0, 0, 0, 0, 0, 1, 0x04];
        for (name, value) in uris {
            body.push(0x45);
            body.extend_from_slice(&(name.len() as u16).to_be_bytes());
            body.extend_from_slice(name.as_bytes());
            body.extend_from_slice(&(value.len() as u16).to_be_bytes());
            body.extend_from_slice(value.as_bytes());
        }
        body.push(0x03);
        body
    }

    #[test]
    fn only_the_files_the_printer_names_are_learnt() {
        let mut files = BTreeSet::new();
        learn_files(
            &mut files,
            &response_with(&[
                ("printer-icons", "http://10.0.0.5/icon_048.png"),
                ("", "http://10.0.0.5/icon_128.png"),
                ("printer-strings-uri", "http://10.0.0.5/en.strings"),
                ("printer-supply-info-uri", "http://10.0.0.5/supplies"),
                ("printer-uri-supported", "ipp://10.0.0.5/ipp/print"),
            ]),
        );
        assert_eq!(
            files.into_iter().collect::<Vec<_>>(),
            vec![
                "http://10.0.0.5/en.strings",
                "http://10.0.0.5/icon_048.png",
                "http://10.0.0.5/icon_128.png",
            ]
        );
        let mut files = BTreeSet::new();
        learn_files(&mut files, b"not IPP");
        let many: Vec<(String, String)> = (0..100)
            .map(|i| ("printer-icons".to_owned(), format!("http://p/{i}.png")))
            .collect();
        let many: Vec<(&str, &str)> = many.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        learn_files(&mut files, &response_with(&many));
        assert_eq!(files.len(), MAX_FILES);
    }

    #[tokio::test]
    async fn a_scanner_may_answer_before_the_whole_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // A scanner that answers once it read the head, and keeps the connection open.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut read = Vec::new();
            let mut buffer = [0u8; 4096];
            while !read.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buffer).await.unwrap();
                read.extend_from_slice(&buffer[..n]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 409 Conflict\r\nContent-Type: text/plain\r\n\
                      Content-Length: 4\r\n\r\nbusy",
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(socket);
        });
        let url =
            http::scan_url(&format!("http://127.0.0.1:{port}/eSCL"), "/ScanJobs", "").unwrap();
        let (tx, mut events) = mpsc::unbounded_channel();
        // A piece of the body, and no more: the server stopped at the head.
        let (pieces, body) = mpsc::unbounded_channel();
        pieces
            .send(Bytes::from_static(b"<scan:ScanSettings"))
            .unwrap();
        let task = tokio::spawn(async move {
            let client = http::client().unwrap();
            let request = ScanRequest {
                exchange: 3,
                method: "POST".into(),
                url,
                content_type: "text/xml".into(),
            };
            scan(
                &client,
                request,
                Some(body),
                &IppEvents(tx),
                &Credit::default(),
            )
            .await
        });
        let mut status = None;
        let mut data = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
                Ok(Some(Event::Head(head))) => status = Some(head.http_status),
                Ok(Some(Event::Data(3, piece))) => data.extend_from_slice(&piece),
                Ok(Some(Event::End(3))) => break,
                Ok(Some(Event::Written(..))) => {}
                Ok(Some(_)) => panic!("unexpected event"),
                Ok(None) => panic!("no end"),
                Err(_) => panic!("the response never ended"),
            }
        }
        assert_eq!(status, Some(409));
        assert_eq!(data, b"busy");
        drop(pieces);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_scan_streams_at_the_pace_the_server_acknowledges() {
        const PAGE: usize = 3 * 1024 * 1024;
        let page: &'static [u8] = Box::leak(vec![7u8; PAGE].into_boxed_slice());
        let (uri, scanner) = printer(page).await;
        let root = http::url_of(&uri).unwrap().replace("/ipp/print", "/eSCL");
        let url = http::scan_url(&root, "/ScanJobs/1/NextDocument", "").unwrap();
        let (tx, mut events) = mpsc::unbounded_channel();
        let credit = Arc::new(Credit::default());
        let task_credit = credit.clone();
        let task = tokio::spawn(async move {
            let client = http::client().unwrap();
            let request = ScanRequest {
                exchange: 9,
                method: "GET".into(),
                url,
                content_type: String::new(),
            };
            scan(&client, request, None, &IppEvents(tx), &task_credit).await
        });
        let next = |events: &mut mpsc::UnboundedReceiver<Event>| {
            let event = events.try_recv();
            event.ok()
        };
        // The head, then a window's worth, and no more until acknowledged.
        let mut received = 0usize;
        let mut head = None;
        let mut ended = false;
        let mut stalled = false;
        loop {
            match tokio::time::timeout(Duration::from_millis(300), events.recv()).await {
                Ok(Some(Event::Head(h))) => head = Some(h),
                Ok(Some(Event::Data(exchange, data))) => {
                    assert_eq!(exchange, 9);
                    assert!(data.len() <= MAX_CHUNK);
                    received += data.len();
                    let unacked =
                        received as u64 - credit.acked.load(std::sync::atomic::Ordering::Relaxed);
                    assert!(unacked <= u64::from(IPP_WINDOW), "{unacked} unacknowledged");
                }
                Ok(Some(Event::End(9))) => {
                    ended = true;
                    break;
                }
                Ok(Some(_)) => panic!("unexpected event"),
                Ok(None) => break,
                // Waiting for the server: it reads what came.
                Err(_) => {
                    stalled = true;
                    let unacked = received as u32
                        - credit.acked.load(std::sync::atomic::Ordering::Relaxed) as u32;
                    credit.ack(unacked);
                }
            }
        }
        assert!(next(&mut events).is_none());
        let head = head.unwrap();
        assert_eq!(head.exchange, 9);
        assert_eq!(head.http_status, 200);
        assert_eq!(head.length, Some(PAGE as u64));
        assert!(stalled, "the window never filled");
        assert!(ended);
        assert_eq!(received, PAGE);
        task.await.unwrap().unwrap();
        assert_eq!(scanner.await.unwrap(), b"");
    }

    #[tokio::test]
    async fn an_unreachable_printer_is_an_error() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = http::client().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("ipp://{}/ipp/print", listener.local_addr().unwrap());
        drop(listener);
        assert!(
            relay(&client, &uri, 1, Vec::new(), None, &IppEvents(tx))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_printer_s_redirection_is_its_answer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("ipp://{}/ipp/print", listener.local_addr().unwrap());
        tokio::spawn(async move {
            // A POST is redirected, and what follows it, a GET, answered.
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0; 4096];
                let _ = socket.read(&mut request).await;
                if !request.starts_with(b"POST") {
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    continue;
                }
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 301 Moved Permanently\r\nLocation: /elsewhere\r\n\
                          Content-Length: 0\r\n\r\n",
                    )
                    .await;
            }
        });
        let client = http::client().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let response = relay(&client, &uri, 2, b"op".to_vec(), None, &IppEvents(tx))
            .await
            .unwrap();
        assert_eq!(response.http_status, 301);
    }

    /// The printers of this machine's network.
    #[test]
    #[ignore = "browses the network"]
    fn this_network_s_printers() {
        let _ = env_logger::builder().is_test(true).try_init();
        let discovery = Discovery::start(Arc::new(|| {})).unwrap();
        std::thread::sleep(Duration::from_secs(8));
        for printer in discovery.printers() {
            println!("{printer:?}");
        }
    }
}
