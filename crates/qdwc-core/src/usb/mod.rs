// SPDX-License-Identifier: GPL-3.0-only

//! Client USB devices attached to the guest, through QEMU's usb-redir, on the server's `usb`
//! data channel.
//!
//! The platform finds the devices to redirect and takes them from this machine
//! ([`UsbSystem`]); each is offered to the server, which gives it one of the VM's usb-redir
//! slots or refuses it. Once attached, the device speaks usbredir with QEMU through the server,
//! this side being the usb-host ([`host::Host`]): the guest's requests go to the device
//! ([`UsbDevice`]), and the device's completions back. A device the server refuses, that leaves
//! the guest or this machine, is given back to this machine.
//!
//! Only while the session lasts, and only with the server's slots: the offer says how many
//! (`usb_slots`), none for a shadow client.

pub mod descriptors;
pub mod host;
pub mod redir;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use libwebrtc::prelude::*;
use log::{debug, info, warn};
use qdw_protocol::MAX_CHUNK;
use qdw_protocol::Message as _;
use qdw_protocol::v1::{
    UsbAttach, UsbClientMessage, UsbData, UsbDetach, UsbServerMessage, usb_client_message,
    usb_server_message,
};
use tokio::sync::mpsc;

pub use host::{Completion, Request};
pub use redir::{Speed, Status};

/// A device to redirect, as the platform describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Chosen by the platform, unique while the session lasts.
    pub id: u32,
    pub vendor_id: u16,
    pub product_id: u16,
    /// For people: the server's audit trail, the logs.
    pub name: String,
    pub speed: Speed,
}

/// A device taken from this machine. Dropping it gives it back.
pub trait UsbDevice: Send {
    fn info(&self) -> &DeviceInfo;
    /// Hands the device `request`; its completion comes through [`UsbEvents::completed`] with
    /// `op`, whatever happens, a cancelled request's too.
    fn submit(&mut self, op: u64, request: Request);
    /// Cancels `op` if it is still pending.
    fn cancel(&mut self, op: u64);
}

/// The USB devices of the platform.
pub trait UsbSystem: Send + Sync + 'static {
    /// Begins taking the devices to redirect from this machine, each told to `events` as it is
    /// taken, now or when plugged in later. Dropping what this returns ends it.
    fn start(&self, events: UsbEvents) -> Box<dyn Send>;
}

enum Event {
    Arrived(Box<dyn UsbDevice>),
    Left(u32),
    Completed(u32, u64, Completion),
    /// With when it came out of the channel.
    Message(UsbServerMessage, Instant),
}

/// Where the platform tells of its devices; from any thread.
#[derive(Clone)]
pub struct UsbEvents(mpsc::UnboundedSender<Event>);

impl UsbEvents {
    /// A device was taken from this machine, to redirect.
    pub fn arrived(&self, device: Box<dyn UsbDevice>) {
        let _ = self.0.send(Event::Arrived(device));
    }

    /// The device `id` goes back to this machine: unplugged, or given back by the user. It
    /// leaves the guest, then is dropped.
    pub fn left(&self, id: u32) {
        let _ = self.0.send(Event::Left(id));
    }

    /// The request `op` of the device `id` ended.
    pub fn completed(&self, id: u32, op: u64, completion: Completion) {
        let _ = self.0.send(Event::Completed(id, op, completion));
    }
}

/// Bytes queued on the channel past which sending waits.
const QUEUE_HIGH: u64 = 1024 * 1024;

/// The USB channel of a session.
pub(crate) struct Usb {
    channel: Arc<Mutex<Option<DataChannel>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Usb {
    /// Redirects the devices of `system` on `channel`, which the server opened, as many at once
    /// as it has `slots`.
    pub(crate) fn attach(
        channel: DataChannel,
        system: Arc<dyn UsbSystem>,
        slots: u32,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let events = UsbEvents(tx);
        let messages = events.clone();
        channel.on_message(Some(Box::new(
            move |buffer: DataBuffer| match UsbServerMessage::decode(buffer.data) {
                Ok(message) => {
                    let _ = messages.0.send(Event::Message(message, Instant::now()));
                }
                Err(e) => warn!("unreadable USB message: {e}"),
            },
        )));
        let starter = events.clone();
        let started: Arc<Mutex<Option<Box<dyn Send>>>> = Arc::default();
        let start_slot = started.clone();
        let start = move || {
            let mut slot = start_slot.lock().unwrap();
            if slot.is_none() {
                info!("USB: redirecting, {slots} at once");
                *slot = Some(system.start(starter.clone()));
            }
        };
        // The devices are taken from this machine only once the channel can carry them.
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
        let sender = slot.clone();
        let task = runtime.spawn(async move {
            let mut devices = Devices {
                channel: sender,
                slots,
                entries: HashMap::new(),
                waited: Duration::ZERO,
            };
            devices.run(rx).await;
            // Gives every device back: the platform's watch goes after them.
            drop(devices);
            drop(started);
        });
        Self {
            channel: slot,
            task,
        }
    }

    /// The session ends: the devices go back to this machine.
    pub(crate) fn detach(&self) {
        if let Some(channel) = self.channel.lock().unwrap().take() {
            channel.on_message(None);
            channel.on_state_change(None);
        }
        self.task.abort();
    }
}

/// A device and where it stands.
struct Entry {
    device: Box<dyn UsbDevice>,
    /// Once a slot took it.
    host: Option<host::Host>,
    stats: Stats,
}

/// How often the bulk transfers of a device are summed up in the log.
const STATS_PERIOD: Duration = Duration::from_secs(5);

/// Where a device's bulk transfers spend their time, for the debug log: in the device, from
/// their submission to their completion, or waiting for the guest, from the moment none is in
/// flight to the guest's next one (QEMU, the server, the network and back).
struct Stats {
    since: Instant,
    /// The bulk transfers in flight: when each was submitted, and whether it reads.
    in_flight: HashMap<u64, (Instant, bool)>,
    /// Since when none is in flight.
    idle_since: Option<Instant>,
    transfers: u32,
    read: u64,
    written: u64,
    asked: u64,
    in_device: Duration,
    waiting_guest: Duration,
    most_in_flight: usize,
    /// Sending to the server waited for the channel to drain.
    waiting_channel: Duration,
    /// The first guest message not answered yet, as it came out of the channel.
    received_at: Option<Instant>,
    /// The last one, and how many came since the first.
    last_received_at: Option<Instant>,
    unanswered: u32,
    /// Of `inside`: from the first guest message to the last before the answer, the time the
    /// rest of a transfer takes to come; then from the last to the answer, this client and the
    /// device.
    receiving: Duration,
    after_last: Duration,
    /// Guest messages answered, and their bytes.
    messages: u32,
    message_bytes: u64,
    /// The last answer, as it went into the channel, until the guest's next message.
    answered_at: Option<Instant>,
    /// From a guest message to the answer: this client and the device.
    inside: Duration,
    inside_count: u32,
    /// From the answer to the guest's next message: the network, both WebRTC stacks, the
    /// server, QEMU and the guest.
    outside: Duration,
    outside_count: u32,
}

fn average_ms(total: Duration, count: u32) -> f64 {
    if count == 0 {
        0.0
    } else {
        total.as_secs_f64() * 1e3 / f64::from(count)
    }
}

impl Stats {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            in_flight: HashMap::new(),
            idle_since: None,
            transfers: 0,
            read: 0,
            written: 0,
            asked: 0,
            in_device: Duration::ZERO,
            waiting_guest: Duration::ZERO,
            most_in_flight: 0,
            waiting_channel: Duration::ZERO,
            received_at: None,
            last_received_at: None,
            unanswered: 0,
            receiving: Duration::ZERO,
            after_last: Duration::ZERO,
            messages: 0,
            message_bytes: 0,
            answered_at: None,
            inside: Duration::ZERO,
            inside_count: 0,
            outside: Duration::ZERO,
            outside_count: 0,
        }
    }

    fn submitted(&mut self, op: u64, request: &Request) {
        let Request::Bulk {
            endpoint, length, ..
        } = request
        else {
            return;
        };
        let now = Instant::now();
        if self.in_flight.is_empty()
            && let Some(idle) = self.idle_since.take()
        {
            self.waiting_guest += now - idle;
        }
        self.asked += u64::from(*length);
        self.in_flight.insert(op, (now, endpoint & 0x80 != 0));
        self.most_in_flight = self.most_in_flight.max(self.in_flight.len());
    }

    fn completed(&mut self, op: u64, completion: &Completion) {
        let Some((submitted, reads)) = self.in_flight.remove(&op) else {
            return;
        };
        let now = Instant::now();
        self.in_device += now - submitted;
        self.transfers += 1;
        if reads {
            self.read += u64::from(completion.length);
        } else {
            self.written += u64::from(completion.length);
        }
        if self.in_flight.is_empty() {
            self.idle_since = Some(now);
        }
    }

    /// A message of the guest, `bytes` long, came out of the channel at `at`.
    fn received(&mut self, at: Instant, bytes: usize) {
        if let Some(sent) = self.answered_at.take() {
            self.outside += at.saturating_duration_since(sent);
            self.outside_count += 1;
        }
        self.received_at.get_or_insert(at);
        self.last_received_at = Some(at);
        self.unanswered += 1;
        self.message_bytes += bytes as u64;
    }

    /// An answer to the guest went into the channel.
    fn answered(&mut self) {
        let now = Instant::now();
        if let Some(received) = self.received_at.take() {
            self.inside += now - received;
            self.inside_count += 1;
            if let Some(last) = self.last_received_at.take() {
                self.receiving += last.saturating_duration_since(received);
                self.after_last += now.saturating_duration_since(last);
            }
            self.messages += std::mem::take(&mut self.unanswered);
        }
        self.answered_at = Some(now);
    }

    fn report(&mut self, id: u32) {
        let elapsed = self.since.elapsed();
        if elapsed < STATS_PERIOD {
            return;
        }
        if self.transfers > 0 {
            let n = self.transfers;
            let seconds = elapsed.as_secs_f64();
            debug!(
                "USB: device {id}: {n} bulk transfers in {seconds:.1}s, {:.1} MB/s read, \
                 {:.1} MB/s written, {} bytes asked on average, at most {} in flight; \
                 {:.2} ms in the device and {:.2} ms waiting for the guest on average, \
                 {:.0} ms waiting for the channel",
                self.read as f64 / 1e6 / seconds,
                self.written as f64 / 1e6 / seconds,
                self.asked / u64::from(n),
                self.most_in_flight,
                self.in_device.as_secs_f64() * 1e3 / f64::from(n),
                self.waiting_guest.as_secs_f64() * 1e3 / f64::from(n),
                self.waiting_channel.as_secs_f64() * 1e3,
            );
            debug!(
                "USB: device {id}: from a guest message out of the channel to the answer into \
                 it {:.2} ms on average ({}), from the answer to the next guest message \
                 {:.2} ms ({})",
                average_ms(self.inside, self.inside_count),
                self.inside_count,
                average_ms(self.outside, self.outside_count),
                self.outside_count,
            );
            debug!(
                "USB: device {id}: of which {:.2} ms from the first guest message to the last \
                 before the answer, {:.2} ms from the last to the answer; {:.1} guest messages \
                 of {} bytes on average per answer",
                average_ms(self.receiving, self.inside_count),
                average_ms(self.after_last, self.inside_count),
                f64::from(self.messages) / f64::from(self.inside_count.max(1)),
                self.message_bytes / u64::from(self.messages.max(1)),
            );
        }
        let in_flight = std::mem::take(&mut self.in_flight);
        let idle_since = self.idle_since;
        let received_at = self.received_at;
        let last_received_at = self.last_received_at;
        let unanswered = self.unanswered;
        let answered_at = self.answered_at;
        *self = Self::new();
        self.last_received_at = last_received_at;
        self.unanswered = unanswered;
        self.in_flight = in_flight;
        self.idle_since = idle_since;
        self.received_at = received_at;
        self.answered_at = answered_at;
    }
}

struct Devices {
    channel: Arc<Mutex<Option<DataChannel>>>,
    slots: u32,
    entries: HashMap<u32, Entry>,
    /// Time `send` waited for the channel to drain, since last taken.
    waited: Duration,
}

impl Devices {
    async fn run(&mut self, mut events: mpsc::UnboundedReceiver<Event>) {
        while let Some(event) = events.recv().await {
            match event {
                Event::Arrived(device) => self.arrived(device).await,
                Event::Left(id) => {
                    if let Some(mut entry) = self.entries.remove(&id) {
                        info!("USB: device {id} out of the guest");
                        if let Some(host) = entry.host.as_mut() {
                            let actions = host.unplugged();
                            self.act(id, &mut entry, actions).await;
                        }
                        self.send(usb_client_message::Message::Detach(UsbDetach {
                            device: id,
                        }))
                        .await;
                    }
                }
                Event::Completed(id, op, completion) => {
                    if let Some(mut entry) = self.entries.remove(&id) {
                        entry.stats.completed(op, &completion);
                        let actions = match entry.host.as_mut() {
                            Some(host) => host.completed(op, completion),
                            None => Vec::new(),
                        };
                        if self.act(id, &mut entry, actions).await {
                            self.entries.insert(id, entry);
                        }
                    }
                }
                Event::Message(message, at) => self.message(message, at).await,
            }
        }
    }

    async fn arrived(&mut self, device: Box<dyn UsbDevice>) {
        let info = device.info().clone();
        if self.entries.len() >= self.slots as usize {
            // Given back at once: this machine keeps it.
            warn!(
                "USB: {:04x}:{:04x} {:?} not redirected, the VM takes {} at once",
                info.vendor_id, info.product_id, info.name, self.slots
            );
            return;
        }
        info!(
            "USB: offering {:04x}:{:04x} {:?} ({})",
            info.vendor_id, info.product_id, info.name, info.id
        );
        self.entries.insert(
            info.id,
            Entry {
                device,
                host: None,
                stats: Stats::new(),
            },
        );
        self.send(usb_client_message::Message::Attach(UsbAttach {
            device: info.id,
            vendor_id: u32::from(info.vendor_id),
            product_id: u32::from(info.product_id),
            name: info.name,
        }))
        .await;
    }

    async fn message(&mut self, message: UsbServerMessage, at: Instant) {
        let Some(message) = message.message else {
            return;
        };
        match message {
            usb_server_message::Message::Attached(a) => {
                let Some(mut entry) = self.entries.remove(&a.device) else {
                    return;
                };
                info!("USB: device {} attached to the guest", a.device);
                let (host, actions) = host::Host::new(entry.device.info().speed);
                entry.host = Some(host);
                if self.act(a.device, &mut entry, actions).await {
                    self.entries.insert(a.device, entry);
                }
            }
            usb_server_message::Message::Refused(r) => {
                if self.entries.remove(&r.device).is_some() {
                    warn!("USB: device {} refused: {}", r.device, r.reason);
                }
            }
            usb_server_message::Message::Data(d) => {
                let Some(mut entry) = self.entries.remove(&d.device) else {
                    return;
                };
                entry.stats.received(at, d.bytes.len());
                let actions = match entry.host.as_mut() {
                    Some(host) => host.from_guest(&d.bytes),
                    None => Vec::new(),
                };
                if self.act(d.device, &mut entry, actions).await {
                    self.entries.insert(d.device, entry);
                }
            }
            usb_server_message::Message::Detached(d) => {
                if self.entries.remove(&d.device).is_some() {
                    info!("USB: device {} left the guest", d.device);
                }
            }
        }
    }

    /// Does what the device's host says. False once the device is done with: the caller
    /// drops it, which gives it back.
    async fn act(&mut self, id: u32, entry: &mut Entry, actions: Vec<host::Action>) -> bool {
        let mut keep = true;
        for action in actions {
            match action {
                host::Action::Guest(bytes) => {
                    for chunk in bytes.chunks(MAX_CHUNK) {
                        self.send(usb_client_message::Message::Data(UsbData {
                            device: id,
                            bytes: chunk.to_vec(),
                        }))
                        .await;
                    }
                    entry.stats.answered();
                }
                host::Action::Submit(op, request) => {
                    entry.stats.submitted(op, &request);
                    entry.device.submit(op, request);
                }
                host::Action::Cancel(op) => entry.device.cancel(op),
                host::Action::Close(why) => {
                    warn!("USB: device {id} taken out of the guest: {why}");
                    self.send(usb_client_message::Message::Detach(UsbDetach {
                        device: id,
                    }))
                    .await;
                    keep = false;
                }
            }
        }
        entry.stats.waiting_channel += std::mem::take(&mut self.waited);
        entry.stats.report(id);
        keep
    }

    async fn send(&mut self, message: usb_client_message::Message) {
        let bytes = UsbClientMessage {
            message: Some(message),
        }
        .encode_to_vec();
        let start = Instant::now();
        loop {
            {
                let guard = self.channel.lock().unwrap();
                let Some(channel) = guard.as_ref() else {
                    return;
                };
                if channel.buffered_amount() <= QUEUE_HIGH {
                    if let Err(e) = channel.send(&bytes, true) {
                        debug!("USB message not sent: {e:?}");
                    }
                    self.waited += start.elapsed();
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}
