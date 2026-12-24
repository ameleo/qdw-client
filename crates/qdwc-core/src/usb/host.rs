// SPDX-License-Identifier: GPL-3.0-only

//! The usb-host side of a usbredir stream, for one device: what QEMU's usb-redir (the
//! usb-guest) asks becomes requests to the device, and their completions become its answers.
//! No I/O here: [`Host`] takes the guest's bytes and the device's completions, and says what to
//! do ([`Action`]).
//!
//! When the stream opens, the host reads the device's descriptors and selects its first
//! configuration, then describes it to the guest (`ep_info`, `interface_info`,
//! `device_connect`) once the guest's hello came. Control, bulk and interrupt transfers go to
//! the device as the guest sends them and are answered as they complete, in any order; the
//! host polls the interrupt IN endpoints the guest asks it to (`start_interrupt_receiving`).
//! Iso and bulk streams are refused: the devices this carries (security keys, smart card
//! readers) use neither.

use std::collections::HashMap;

use anyhow::Result;
use log::{debug, info, warn};

use super::descriptors::{self, Configuration, Device};
use super::redir::{
    Codec, Connect, Control, Endpoint, Interface, OUR_CAPS, Packet, Speed, Status, Transfer,
    VERSION, ep_type,
};

/// What the device is asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// A control transfer on the default pipe; IN when bit 7 of `request_type` is set, `length`
    /// then what to read.
    Control {
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
        data: Vec<u8>,
    },
    /// SET_CONFIGURATION: the device's interfaces at their first alternate setting.
    SetConfiguration(Configuration),
    /// SET_CONFIGURATION(0): the device back to its address state, its pipes closed.
    Unconfigure,
    /// SET_INTERFACE.
    SetAltSetting { interface: u8, alt: u8 },
    /// CLEAR_FEATURE(ENDPOINT_HALT) on `endpoint`, and the pipe reset that goes with it.
    ClearHalt { endpoint: u8 },
    /// A bulk transfer; IN when bit 7 of `endpoint` is set, `length` then what to read.
    Bulk {
        endpoint: u8,
        length: u32,
        data: Vec<u8>,
    },
    /// An interrupt transfer, likewise.
    Interrupt {
        endpoint: u8,
        length: u32,
        data: Vec<u8>,
    },
    /// A port reset.
    Reset,
}

/// How a request ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub status: Status,
    /// What an IN request read.
    pub data: Vec<u8>,
    /// What moved: the bytes read, or written.
    pub length: u32,
}

impl Completion {
    pub fn failed(status: Status) -> Completion {
        Completion {
            status,
            data: Vec::new(),
            length: 0,
        }
    }
}

/// What to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Bytes of the usbredir stream for the guest.
    Guest(Vec<u8>),
    /// Hand the device a request; its completion comes back with `op`.
    Submit(u64, Request),
    /// Cancel the request `op`, if it is still pending: it completes as cancelled.
    Cancel(u64),
    /// The device cannot be served further: take it out of the guest. Why, for the log.
    Close(String),
}

/// What a pending request was for.
#[derive(Debug, Clone)]
enum Pending {
    /// Reading the descriptors, or selecting the first configuration.
    Probe(Probe),
    /// The guest's control transfer, its reply's fields.
    Control(u64, Control),
    /// The guest's id, the endpoint, and for an IN transfer the bytes it may read.
    Bulk(u64, u8, u32),
    InterruptOut(u64, u8),
    /// Polling an interrupt IN endpoint for the guest.
    InterruptIn(u8),
    SetConfiguration(u64, u8),
    SetAltSetting(u64, u8, u8),
    Reset,
}

#[derive(Debug, Clone, Copy)]
enum Probe {
    Device,
    /// The first 9 bytes of configuration `index`, for its total length.
    ConfigurationHead(u8),
    Configuration(u8),
    Select,
}

/// An interrupt IN endpoint the guest receives from.
struct Receiving {
    /// The poll in flight.
    op: Option<u64>,
    /// The id of the next packet, counted from 0 as the specification says.
    next_id: u64,
}

pub struct Host {
    codec: Codec,
    speed: Speed,
    device: Option<Device>,
    /// The control endpoint's, in bytes.
    max_packet_size_0: u16,
    configurations: Vec<Configuration>,
    /// The selected configuration's value; 0 until one is.
    active: u8,
    /// The interfaces' current alternate settings.
    alts: HashMap<u8, u8>,
    probed: bool,
    connected: bool,
    next_op: u64,
    pending: HashMap<u64, Pending>,
    /// The guest's data packets in flight, by their id, for `cancel_data_packet`.
    by_guest_id: HashMap<u64, u64>,
    receiving: HashMap<u8, Receiving>,
    closed: bool,
}

/// The most bytes the guest's bulk IN transfers in flight may ask for together. Each is a
/// buffer of that size on this side, and a disk keeps a few of a megabyte or so in flight: past
/// that, a transfer is refused rather than a guest making the client allocate without end.
const MAX_IN_FLIGHT: u64 = 64 * 1024 * 1024;

/// The bytes an endpoint of `wMaxPacketSize` moves per (micro)frame, as usbredir's ep_info
/// gives them (QEMU reads them as bytes): the size, times the transactions of a high-bandwidth
/// high-speed endpoint (bits 11 and 12, USB 2.0 §9.6.6).
fn packet_bytes(max_packet_size: u16) -> u16 {
    (max_packet_size & 0x7ff) * ((max_packet_size >> 11 & 3) + 1)
}

/// GET_DESCRIPTOR, standard, to the device.
fn get_descriptor(kind: u8, index: u8, length: u16) -> Request {
    Request::Control {
        request_type: 0x80,
        request: 6,
        value: u16::from(kind) << 8 | u16::from(index),
        index: 0,
        length,
        data: Vec::new(),
    }
}

impl Host {
    /// A host for a device of `speed`, and what to do first: our hello, the first descriptor
    /// read.
    pub fn new(speed: Speed) -> (Host, Vec<Action>) {
        let mut host = Host {
            codec: Codec::new(OUR_CAPS),
            speed,
            device: None,
            max_packet_size_0: 64,
            configurations: Vec::new(),
            active: 0,
            alts: HashMap::new(),
            probed: false,
            connected: false,
            next_op: 1,
            pending: HashMap::new(),
            by_guest_id: HashMap::new(),
            receiving: HashMap::new(),
            closed: false,
        };
        let hello = host.codec.write(
            0,
            &Packet::Hello {
                version: VERSION.into(),
                caps: OUR_CAPS,
            },
        );
        let mut actions = vec![Action::Guest(hello)];
        host.submit(
            Pending::Probe(Probe::Device),
            get_descriptor(descriptors::DEVICE, 0, 18),
            &mut actions,
        );
        (host, actions)
    }

    /// The device's ids, once its descriptor was read.
    pub fn device(&self) -> Option<&Device> {
        self.device.as_ref()
    }

    fn submit(&mut self, pending: Pending, request: Request, actions: &mut Vec<Action>) -> u64 {
        let op = self.next_op;
        self.next_op += 1;
        self.pending.insert(op, pending);
        actions.push(Action::Submit(op, request));
        op
    }

    /// The bytes the guest's bulk IN transfers in flight may read.
    fn reading(&self) -> u64 {
        self.pending
            .values()
            .map(|p| match p {
                Pending::Bulk(_, _, reading) => u64::from(*reading),
                _ => 0,
            })
            .sum()
    }

    fn send(&self, id: u64, packet: &Packet, actions: &mut Vec<Action>) {
        actions.push(Action::Guest(self.codec.write(id, packet)));
    }

    fn close(&mut self, why: String, actions: &mut Vec<Action>) {
        if !self.closed {
            self.closed = true;
            actions.push(Action::Close(why));
        }
    }

    /// Bytes of the stream from the guest.
    pub fn from_guest(&mut self, bytes: &[u8]) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.closed {
            return actions;
        }
        let packets = match self.codec.read(bytes) {
            Ok(packets) => packets,
            Err(e) => {
                self.close(format!("{e:#}"), &mut actions);
                return actions;
            }
        };
        for (id, packet) in packets {
            if let Err(e) = self.guest_packet(id, packet, &mut actions) {
                self.close(format!("{e:#}"), &mut actions);
                break;
            }
        }
        actions
    }

    fn guest_packet(&mut self, id: u64, packet: Packet, actions: &mut Vec<Action>) -> Result<()> {
        match packet {
            Packet::Hello { version, .. } => {
                info!("USB: the guest is {version:?}");
                self.connect(actions);
            }
            Packet::ControlPacket(control) => {
                let request =
                    if control.request_type == 0x02 && control.request == 1 && control.value == 0 {
                        Request::ClearHalt {
                            endpoint: control.index as u8,
                        }
                    } else {
                        Request::Control {
                            request_type: control.request_type,
                            request: control.request,
                            value: control.value,
                            index: control.index,
                            length: control.length,
                            data: control.data.clone(),
                        }
                    };
                let reply = Control {
                    data: Vec::new(),
                    ..control
                };
                let op = self.submit(Pending::Control(id, reply), request, actions);
                self.by_guest_id.insert(id, op);
            }
            Packet::BulkPacket(t) => {
                let reading = if t.endpoint & 0x80 != 0 { t.length } else { 0 };
                if u64::from(reading) + self.reading() > MAX_IN_FLIGHT {
                    warn!(
                        "USB: bulk IN of {reading} bytes on {:#04x} refused, {} in flight",
                        t.endpoint,
                        self.reading()
                    );
                    self.send(
                        id,
                        &Packet::BulkPacket(Transfer {
                            status: Status::Inval,
                            length: 0,
                            data: Vec::new(),
                            ..t
                        }),
                        actions,
                    );
                    return Ok(());
                }
                let request = Request::Bulk {
                    endpoint: t.endpoint,
                    length: t.length,
                    data: t.data,
                };
                let op = self.submit(Pending::Bulk(id, t.endpoint, reading), request, actions);
                self.by_guest_id.insert(id, op);
            }
            Packet::InterruptPacket(t) => {
                if t.endpoint & 0x80 != 0 {
                    // Interrupt IN goes through start_interrupt_receiving.
                    self.send(
                        id,
                        &Packet::InterruptPacket(Transfer {
                            status: Status::Inval,
                            length: 0,
                            data: Vec::new(),
                            ..t
                        }),
                        actions,
                    );
                    return Ok(());
                }
                let request = Request::Interrupt {
                    endpoint: t.endpoint,
                    length: t.length,
                    data: t.data,
                };
                let op = self.submit(Pending::InterruptOut(id, t.endpoint), request, actions);
                self.by_guest_id.insert(id, op);
            }
            Packet::StartInterruptReceiving { endpoint } => {
                let status =
                    if self.endpoint(endpoint).kind == ep_type::INTERRUPT && endpoint & 0x80 != 0 {
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            self.receiving.entry(endpoint)
                        {
                            entry.insert(Receiving {
                                op: None,
                                next_id: 0,
                            });
                            self.poll(endpoint, actions);
                        }
                        Status::Success
                    } else {
                        Status::Inval
                    };
                self.send(
                    id,
                    &Packet::InterruptReceivingStatus { status, endpoint },
                    actions,
                );
            }
            Packet::StopInterruptReceiving { endpoint } => {
                self.stop_receiving(endpoint, actions);
                self.send(
                    id,
                    &Packet::InterruptReceivingStatus {
                        status: Status::Success,
                        endpoint,
                    },
                    actions,
                );
            }
            Packet::SetConfiguration(0) => {
                self.stop_all_receiving(actions);
                self.submit(
                    Pending::SetConfiguration(id, 0),
                    Request::Unconfigure,
                    actions,
                );
            }
            Packet::SetConfiguration(value) => {
                match self
                    .configurations
                    .iter()
                    .find(|c| c.value == value)
                    .cloned()
                {
                    Some(configuration) => {
                        self.stop_all_receiving(actions);
                        self.submit(
                            Pending::SetConfiguration(id, value),
                            Request::SetConfiguration(configuration),
                            actions,
                        );
                    }
                    None => self.send(
                        id,
                        &Packet::ConfigurationStatus {
                            status: Status::Inval,
                            configuration: self.active,
                        },
                        actions,
                    ),
                }
            }
            Packet::GetConfiguration => self.send(
                id,
                &Packet::ConfigurationStatus {
                    status: Status::Success,
                    configuration: self.active,
                },
                actions,
            ),
            Packet::SetAltSetting { interface, alt } => {
                let exists = self
                    .configuration()
                    .is_some_and(|c| c.setting(interface, alt).is_some());
                if exists {
                    // Polls of the interface's endpoints stop: they may not exist any more.
                    let endpoints: Vec<u8> = self
                        .receiving
                        .keys()
                        .copied()
                        .filter(|&e| self.endpoint(e).interface == interface)
                        .collect();
                    for endpoint in endpoints {
                        self.stop_receiving(endpoint, actions);
                    }
                    self.submit(
                        Pending::SetAltSetting(id, interface, alt),
                        Request::SetAltSetting { interface, alt },
                        actions,
                    );
                } else {
                    self.send(
                        id,
                        &Packet::AltSettingStatus {
                            status: Status::Inval,
                            interface,
                            alt: self.alts.get(&interface).copied().unwrap_or(0xff),
                        },
                        actions,
                    );
                }
            }
            Packet::GetAltSetting { interface } => {
                let (status, alt) = match self.alts.get(&interface) {
                    Some(&alt) => (Status::Success, alt),
                    None => (Status::Inval, 0xff),
                };
                self.send(
                    id,
                    &Packet::AltSettingStatus {
                        status,
                        interface,
                        alt,
                    },
                    actions,
                );
            }
            Packet::Reset => {
                self.stop_all_receiving(actions);
                self.submit(Pending::Reset, Request::Reset, actions);
            }
            Packet::CancelDataPacket => {
                if let Some(&op) = self.by_guest_id.get(&id) {
                    actions.push(Action::Cancel(op));
                }
            }
            Packet::StartIsoStream { endpoint } => self.send(
                id,
                &Packet::IsoStreamStatus {
                    status: Status::Inval,
                    endpoint,
                },
                actions,
            ),
            Packet::StopIsoStream { endpoint } => self.send(
                id,
                &Packet::IsoStreamStatus {
                    status: Status::Success,
                    endpoint,
                },
                actions,
            ),
            Packet::AllocBulkStreams { endpoints, .. } => self.send(
                id,
                &Packet::BulkStreamsStatus {
                    endpoints,
                    streams: 0,
                    status: Status::Inval,
                },
                actions,
            ),
            Packet::FreeBulkStreams { endpoints } => self.send(
                id,
                &Packet::BulkStreamsStatus {
                    endpoints,
                    streams: 0,
                    status: Status::Success,
                },
                actions,
            ),
            Packet::FilterFilter(filter) => debug!("USB: the guest's filter is {filter:?}"),
            Packet::FilterReject => {
                self.close("the VM's USB filter refused the device".into(), actions)
            }
            Packet::DeviceDisconnectAck => {}
            other => anyhow::bail!("usbredir packet {other:?} from the guest"),
        }
        Ok(())
    }

    /// The device's completion of `op`.
    pub fn completed(&mut self, op: u64, completion: Completion) -> Vec<Action> {
        let mut actions = Vec::new();
        let Some(pending) = self.pending.remove(&op) else {
            return actions;
        };
        if self.closed {
            return actions;
        }
        let status = completion.status;
        match pending {
            Pending::Probe(step) => self.probed(step, completion, &mut actions),
            Pending::Control(id, mut reply) => {
                self.by_guest_id.remove(&id);
                reply.status = status;
                if reply.request_type & 0x80 != 0 {
                    reply.data = completion.data;
                    if status == Status::Success
                        && let Some(configuration) = self.configuration_read(&reply)
                    {
                        reply.data = configuration.guest.clone();
                    }
                    reply.data.truncate(usize::from(reply.length));
                    reply.length = reply.data.len() as u16;
                } else {
                    reply.length = completion.length.min(u32::from(reply.length)) as u16;
                }
                self.send(id, &Packet::ControlPacket(reply), &mut actions);
            }
            Pending::Bulk(id, endpoint, _) | Pending::InterruptOut(id, endpoint) => {
                self.by_guest_id.remove(&id);
                let (data, length) = if endpoint & 0x80 != 0 {
                    let length = completion.data.len() as u32;
                    (completion.data, length)
                } else {
                    (Vec::new(), completion.length)
                };
                let transfer = Transfer {
                    endpoint,
                    status,
                    length,
                    data,
                };
                let packet = if matches!(pending, Pending::Bulk(..)) {
                    Packet::BulkPacket(transfer)
                } else {
                    Packet::InterruptPacket(transfer)
                };
                self.send(id, &packet, &mut actions);
            }
            Pending::InterruptIn(endpoint) => {
                let Some(receiving) = self.receiving.get_mut(&endpoint) else {
                    // Stopped meanwhile: the guest wants no more.
                    return actions;
                };
                receiving.op = None;
                if status == Status::Success {
                    let id = receiving.next_id;
                    receiving.next_id += 1;
                    let length = completion.data.len() as u32;
                    self.send(
                        id,
                        &Packet::InterruptPacket(Transfer {
                            endpoint,
                            status,
                            length,
                            data: completion.data,
                        }),
                        &mut actions,
                    );
                    self.poll(endpoint, &mut actions);
                } else {
                    // Stopped otherwise than asked: the guest is told why, unless it was
                    // cancelled here, which only a reset or a new configuration does.
                    self.receiving.remove(&endpoint);
                    if status != Status::Cancelled {
                        self.send(
                            0,
                            &Packet::InterruptReceivingStatus { status, endpoint },
                            &mut actions,
                        );
                    }
                }
            }
            Pending::SetConfiguration(id, value) => {
                if status == Status::Success {
                    self.select(value);
                    self.describe(&mut actions);
                }
                self.send(
                    id,
                    &Packet::ConfigurationStatus {
                        status,
                        configuration: self.active,
                    },
                    &mut actions,
                );
            }
            Pending::SetAltSetting(id, interface, alt) => {
                if status == Status::Success {
                    self.alts.insert(interface, alt);
                    self.describe(&mut actions);
                }
                self.send(
                    id,
                    &Packet::AltSettingStatus {
                        status,
                        interface,
                        alt: self.alts.get(&interface).copied().unwrap_or(0xff),
                    },
                    &mut actions,
                );
            }
            Pending::Reset => {
                if status != Status::Success {
                    // The device did not come back.
                    self.send(0, &Packet::DeviceDisconnect, &mut actions);
                    self.close(
                        "the device did not come back from a reset".into(),
                        &mut actions,
                    );
                }
            }
        }
        actions
    }

    /// The configuration a guest's GET_DESCRIPTOR(CONFIGURATION) reads, if probed.
    fn configuration_read(&self, request: &Control) -> Option<&Configuration> {
        let get_configuration = request.request_type == 0x80
            && request.request == 6
            && request.value >> 8 == u16::from(descriptors::CONFIGURATION);
        get_configuration
            .then(|| self.configurations.get(usize::from(request.value as u8)))
            .flatten()
    }

    fn probed(&mut self, step: Probe, completion: Completion, actions: &mut Vec<Action>) {
        if completion.status != Status::Success {
            self.close(
                format!("reading the device's descriptors: {:?}", completion.status),
                actions,
            );
            return;
        }
        let data = completion.data;
        let next = match step {
            Probe::Device => match Device::parse(&data) {
                Ok(device) => {
                    self.max_packet_size_0 = u16::from(data[7]);
                    // A SuperSpeed device gives its control endpoint's size as a power of two,
                    // 2^9. RDPEUSB tells high speed at most: the descriptor is what tells.
                    if device.usb_bcd >= 0x0300 && data[7] == 9 {
                        self.speed = Speed::Super;
                        self.max_packet_size_0 = 1 << 9;
                    }
                    self.device = Some(device);
                    Some((
                        Probe::ConfigurationHead(0),
                        get_descriptor(descriptors::CONFIGURATION, 0, 9),
                    ))
                }
                Err(e) => {
                    self.close(format!("the device's descriptor: {e:#}"), actions);
                    return;
                }
            },
            Probe::ConfigurationHead(index) => {
                if data.len() < 9 {
                    self.close("a short configuration descriptor".into(), actions);
                    return;
                }
                let total = u16::from_le_bytes([data[2], data[3]]);
                Some((
                    Probe::Configuration(index),
                    get_descriptor(descriptors::CONFIGURATION, index, total),
                ))
            }
            Probe::Configuration(index) => match Configuration::parse(&data) {
                Ok(configuration) => {
                    self.configurations.push(configuration);
                    let count = self.device.map_or(1, |d| d.configurations).clamp(1, 8);
                    if index + 1 < count {
                        Some((
                            Probe::ConfigurationHead(index + 1),
                            get_descriptor(descriptors::CONFIGURATION, index + 1, 9),
                        ))
                    } else {
                        // The device is used configured, as an OS would.
                        let first = self.configurations[0].clone();
                        Some((Probe::Select, Request::SetConfiguration(first)))
                    }
                }
                Err(e) => {
                    self.close(format!("the device's configuration: {e:#}"), actions);
                    return;
                }
            },
            Probe::Select => {
                let value = self.configurations[0].value;
                self.select(value);
                self.probed = true;
                self.connect(actions);
                None
            }
        };
        if let Some((step, request)) = next {
            self.submit(Pending::Probe(step), request, actions);
        }
    }

    /// Describes the device to the guest, once both its hello and the descriptors came.
    fn connect(&mut self, actions: &mut Vec<Action>) {
        if self.connected || !self.probed || !self.codec.both_hellos() {
            return;
        }
        let Some(device) = self.device else { return };
        self.connected = true;
        self.describe(actions);
        let connect = Connect {
            speed: self.speed,
            class: device.class,
            subclass: device.subclass,
            protocol: device.protocol,
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            version_bcd: device.version_bcd,
        };
        self.send(0, &Packet::DeviceConnect(connect), actions);
        info!(
            "USB: {:04x}:{:04x} offered to the guest",
            device.vendor_id, device.product_id
        );
    }

    fn select(&mut self, value: u8) {
        self.active = value;
        self.alts = self
            .configuration()
            .map(|c| c.interfaces().into_iter().map(|i| (i, 0)).collect())
            .unwrap_or_default();
    }

    fn configuration(&self) -> Option<&Configuration> {
        self.configurations.iter().find(|c| c.value == self.active)
    }

    /// The endpoints and interfaces of the current settings: `ep_info`, then
    /// `interface_info`.
    fn describe(&self, actions: &mut Vec<Action>) {
        let mut endpoints = Box::new([Endpoint::INVALID; 32]);
        let control = Endpoint {
            kind: ep_type::CONTROL,
            interval: 0,
            interface: 0,
            max_packet_size: self.max_packet_size_0,
        };
        endpoints[0] = control;
        endpoints[16] = control;
        let mut interfaces = Vec::new();
        if let Some(configuration) = self.configuration() {
            for number in configuration.interfaces() {
                let alt = self.alts.get(&number).copied().unwrap_or(0);
                let Some(setting) = configuration.setting(number, alt) else {
                    continue;
                };
                interfaces.push(Interface {
                    number,
                    class: setting.class,
                    subclass: setting.subclass,
                    protocol: setting.protocol,
                });
                for e in &setting.endpoints {
                    endpoints[index(e.address)] = Endpoint {
                        kind: e.kind,
                        interval: e.interval,
                        interface: number,
                        max_packet_size: packet_bytes(e.max_packet_size),
                    };
                }
            }
        }
        self.send(0, &Packet::EpInfo(endpoints), actions);
        self.send(0, &Packet::InterfaceInfo(interfaces), actions);
    }

    /// The current description of `endpoint`.
    fn endpoint(&self, address: u8) -> Endpoint {
        let Some(configuration) = self.configuration() else {
            return Endpoint::INVALID;
        };
        for (&interface, &alt) in &self.alts {
            if let Some(e) = configuration
                .setting(interface, alt)
                .and_then(|s| s.endpoints.iter().find(|e| e.address == address))
            {
                return Endpoint {
                    kind: e.kind,
                    interval: e.interval,
                    interface,
                    max_packet_size: packet_bytes(e.max_packet_size),
                };
            }
        }
        Endpoint::INVALID
    }

    /// Polls `endpoint` once more.
    fn poll(&mut self, endpoint: u8, actions: &mut Vec<Action>) {
        let length = u32::from(self.endpoint(endpoint).max_packet_size.max(1));
        let op = self.submit(
            Pending::InterruptIn(endpoint),
            Request::Interrupt {
                endpoint,
                length,
                data: Vec::new(),
            },
            actions,
        );
        if let Some(receiving) = self.receiving.get_mut(&endpoint) {
            receiving.op = Some(op);
        }
    }

    fn stop_receiving(&mut self, endpoint: u8, actions: &mut Vec<Action>) {
        if let Some(Receiving { op: Some(op), .. }) = self.receiving.remove(&endpoint) {
            actions.push(Action::Cancel(op));
        }
    }

    fn stop_all_receiving(&mut self, actions: &mut Vec<Action>) {
        let endpoints: Vec<u8> = self.receiving.keys().copied().collect();
        for endpoint in endpoints {
            self.stop_receiving(endpoint, actions);
        }
    }

    /// The device went away on this side: the guest is told.
    pub fn unplugged(&mut self) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.connected && !self.closed {
            self.send(0, &Packet::DeviceDisconnect, &mut actions);
        }
        self.closed = true;
        if !self.pending.is_empty() {
            warn!("USB: {} requests left pending", self.pending.len());
        }
        actions
    }
}

/// The index of an endpoint address in `ep_info`: OUT 0 to 15, then IN.
fn index(address: u8) -> usize {
    usize::from(address & 0x0f) + if address & 0x80 != 0 { 16 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::super::descriptors::tests::{
        YUBIKEY_DEVICE, uas_disk_configuration, yubikey_configuration,
    };
    use super::super::redir::{Codec, cap};
    use super::*;

    /// QEMU's side, as far as the tests need it.
    struct Guest {
        codec: Codec,
    }

    impl Guest {
        fn new() -> Guest {
            Guest {
                codec: Codec::new(
                    1 << cap::CONNECT_DEVICE_VERSION
                        | 1 << cap::FILTER
                        | 1 << cap::EP_INFO_MAX_PACKET_SIZE
                        | 1 << cap::IDS_64_BITS
                        | 1 << cap::BULK_LENGTH_32_BITS,
                ),
            }
        }

        fn hello(&self) -> Vec<u8> {
            self.codec.write(
                0,
                &Packet::Hello {
                    version: "qemu 10.1".into(),
                    caps: 1 << cap::CONNECT_DEVICE_VERSION
                        | 1 << cap::FILTER
                        | 1 << cap::EP_INFO_MAX_PACKET_SIZE
                        | 1 << cap::IDS_64_BITS
                        | 1 << cap::BULK_LENGTH_32_BITS,
                },
            )
        }

        /// What the guest reads of `actions`.
        fn read(&mut self, actions: &[Action]) -> Vec<(u64, Packet)> {
            let mut packets = Vec::new();
            for action in actions {
                if let Action::Guest(bytes) = action {
                    packets.extend(self.codec.read(bytes).unwrap());
                }
            }
            packets
        }
    }

    fn submitted(actions: &[Action]) -> Vec<(u64, Request)> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Submit(op, r) => Some((*op, r.clone())),
                _ => None,
            })
            .collect()
    }

    fn read(data: &[u8]) -> Completion {
        Completion {
            status: Status::Success,
            data: data.to_vec(),
            length: data.len() as u32,
        }
    }

    /// A host past its probe of a YubiKey, the guest past the device's description.
    fn yubikey() -> (Host, Guest) {
        let (host, guest, description) = probed(&YUBIKEY_DEVICE, &yubikey_configuration());
        let Packet::EpInfo(endpoints) = &description[0].1 else {
            unreachable!()
        };
        assert_eq!(endpoints[0].max_packet_size, 64);
        assert_eq!(endpoints[16 + 4].kind, ep_type::INTERRUPT);
        assert_eq!(endpoints[16 + 4].max_packet_size, 64);
        assert_eq!(endpoints[2].kind, ep_type::BULK);
        assert_eq!(endpoints[2].interface, 2);
        let Packet::DeviceConnect(connect) = &description[2].1 else {
            unreachable!()
        };
        assert_eq!((connect.vendor_id, connect.product_id), (0x1050, 0x0407));
        assert_eq!(connect.speed, Speed::Full);
        (host, guest)
    }

    /// A host past its probe of a device with `device` and `configuration` as its descriptors,
    /// the guest past the device's description, which it returns.
    fn probed(device: &[u8; 18], configuration: &[u8]) -> (Host, Guest, Vec<(u64, Packet)>) {
        let (mut host, actions) = Host::new(Speed::Full);
        let mut guest = Guest::new();
        let packets = guest.read(&actions);
        assert!(matches!(packets[0].1, Packet::Hello { .. }));
        // The guest's hello comes before the descriptors are read: nothing is described yet.
        assert!(guest.read(&host.from_guest(&guest.hello())).is_empty());
        let mut next = submitted(&actions);
        let mut description = Vec::new();
        while let Some((op, request)) = next.pop() {
            let completion = match request {
                Request::Control {
                    value: 0x0100,
                    length,
                    ..
                } => {
                    assert_eq!(length, 18);
                    read(device)
                }
                Request::Control {
                    value: 0x0200,
                    length,
                    ..
                } => read(&configuration[..usize::from(length)]),
                Request::SetConfiguration(c) => {
                    assert_eq!(c.value, 1);
                    read(&[])
                }
                other => panic!("unexpected {other:?}"),
            };
            let actions = host.completed(op, completion);
            next.extend(submitted(&actions));
            description.extend(guest.read(&actions));
        }
        let kinds: Vec<&str> = description
            .iter()
            .map(|(_, p)| match p {
                Packet::EpInfo(_) => "ep_info",
                Packet::InterfaceInfo(_) => "interface_info",
                Packet::DeviceConnect(_) => "device_connect",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["ep_info", "interface_info", "device_connect"]);
        (host, guest, description)
    }

    #[test]
    fn a_superspeed_device_is_told_as_such() {
        // USB 3.2, its control endpoint 2^9 bytes.
        let mut device = YUBIKEY_DEVICE;
        device[2..4].copy_from_slice(&0x0320u16.to_le_bytes());
        device[7] = 9;
        let (_, _, description) = probed(&device, &yubikey_configuration());
        let Packet::EpInfo(endpoints) = &description[0].1 else {
            unreachable!()
        };
        assert_eq!(endpoints[0].max_packet_size, 512);
        assert_eq!(endpoints[16].max_packet_size, 512);
        let Packet::DeviceConnect(connect) = &description[2].1 else {
            unreachable!()
        };
        assert_eq!(connect.speed, Speed::Super);
    }

    #[test]
    fn the_guest_reads_a_disk_without_uas() {
        let raw = uas_disk_configuration();
        let (mut host, mut guest, _) = probed(&YUBIKEY_DEVICE, &raw);
        let guest_total = 9 + 9 + 2 * (7 + 6);
        for (id, length) in [(5, 9), (6, 255)] {
            let get = Packet::ControlPacket(Control {
                endpoint: 0x80,
                request: 6,
                request_type: 0x80,
                status: Status::Success,
                value: 0x0200,
                index: 0,
                length,
                data: Vec::new(),
            });
            let submitted = submitted(&host.from_guest(&guest.codec.write(id, &get)));
            // The device is read, what it gives replaced.
            let replies = guest.read(&host.completed(
                submitted[0].0,
                read(&raw[..usize::from(length).min(raw.len())]),
            ));
            let (_, Packet::ControlPacket(reply)) = &replies[0] else {
                panic!("{replies:?}")
            };
            let shown = usize::from(length).min(guest_total);
            assert_eq!(usize::from(reply.length), shown);
            assert_eq!(reply.data[2..4], (guest_total as u16).to_le_bytes());
            assert_eq!(reply.data[9..], raw[9..shown]);
        }
    }

    #[test]
    fn a_high_bandwidth_endpoint_keeps_its_transactions() {
        // The FIDO interrupt IN endpoint, 64 bytes twice per microframe.
        let mut configuration = yubikey_configuration();
        assert_eq!(configuration[61], 0x84);
        configuration[63..65].copy_from_slice(&0x0840u16.to_le_bytes());
        let (mut host, mut guest, description) = probed(&YUBIKEY_DEVICE, &configuration);
        let Packet::EpInfo(endpoints) = &description[0].1 else {
            unreachable!()
        };
        assert_eq!(endpoints[16 + 4].max_packet_size, 128);
        let start = Packet::StartInterruptReceiving { endpoint: 0x84 };
        let actions = host.from_guest(&guest.codec.write(7, &start));
        assert!(matches!(
            submitted(&actions)[..],
            [(
                _,
                Request::Interrupt {
                    endpoint: 0x84,
                    length: 128,
                    ..
                }
            )]
        ));
        guest.read(&actions);
    }

    #[test]
    fn bulk_reads_in_flight_are_bounded() {
        let (mut host, mut guest) = yubikey();
        let read = |length| {
            Packet::BulkPacket(Transfer {
                endpoint: 0x82,
                status: Status::Success,
                length,
                data: Vec::new(),
            })
        };
        let half = (MAX_IN_FLIGHT / 2) as u32;
        // Two halves fit, a byte more does not, nor one alone past the bound.
        for (id, length, taken) in [
            (8, half, true),
            (9, half, true),
            (10, 1, false),
            (11, MAX_IN_FLIGHT as u32 + 1, false),
        ] {
            let actions = host.from_guest(&guest.codec.write(id, &read(length)));
            assert_eq!(submitted(&actions).len(), usize::from(taken), "{id}");
            let replies = guest.read(&actions);
            if !taken {
                assert!(
                    matches!(
                        replies[..],
                        [(
                            i,
                            Packet::BulkPacket(Transfer {
                                status: Status::Inval,
                                ..
                            })
                        )] if i == id
                    ),
                    "{replies:?}"
                );
            }
        }
        // Writes take nothing of the bound.
        let write = Packet::BulkPacket(Transfer {
            endpoint: 0x02,
            status: Status::Success,
            length: 3,
            data: vec![1, 2, 3],
        });
        let actions = host.from_guest(&guest.codec.write(12, &write));
        assert_eq!(submitted(&actions).len(), 1);
    }

    #[test]
    fn a_device_is_described_once_both_sides_are_ready() {
        yubikey();
    }

    #[test]
    fn control_and_bulk_transfers_are_answered_as_they_complete() {
        let (mut host, mut guest) = yubikey();
        let get_string = Packet::ControlPacket(Control {
            endpoint: 0x80,
            request: 6,
            request_type: 0x80,
            status: Status::Success,
            value: 0x0302,
            index: 0x0409,
            length: 255,
            data: Vec::new(),
        });
        let bulk_out = Packet::BulkPacket(Transfer {
            endpoint: 0x02,
            status: Status::Success,
            length: 10,
            data: vec![0x62; 10],
        });
        let mut bytes = guest.codec.write(7, &get_string);
        bytes.extend(guest.codec.write(8, &bulk_out));
        let submitted = submitted(&host.from_guest(&bytes));
        assert_eq!(submitted.len(), 2);
        // The bulk transfer completes first.
        let replies = guest.read(&host.completed(
            submitted[1].0,
            Completion {
                status: Status::Success,
                data: Vec::new(),
                length: 10,
            },
        ));
        assert_eq!(
            replies,
            vec![(
                8,
                Packet::BulkPacket(Transfer {
                    endpoint: 0x02,
                    status: Status::Success,
                    length: 10,
                    data: Vec::new(),
                })
            )]
        );
        let replies = guest.read(&host.completed(submitted[0].0, read(b"\x0a\x03Y\0u\0b\0i\0")));
        let (id, Packet::ControlPacket(reply)) = &replies[0] else {
            panic!("{replies:?}")
        };
        assert_eq!((*id, reply.length, reply.data.len()), (7, 10, 10));
    }

    #[test]
    fn interrupt_endpoints_are_polled_until_the_guest_stops() {
        let (mut host, mut guest) = yubikey();
        let start = guest
            .codec
            .write(3, &Packet::StartInterruptReceiving { endpoint: 0x84 });
        let actions = host.from_guest(&start);
        assert_eq!(
            guest.read(&actions),
            vec![(
                3,
                Packet::InterruptReceivingStatus {
                    status: Status::Success,
                    endpoint: 0x84
                }
            )]
        );
        let (op, request) = submitted(&actions).remove(0);
        assert_eq!(
            request,
            Request::Interrupt {
                endpoint: 0x84,
                length: 64,
                data: Vec::new()
            }
        );
        // A report comes: it goes to the guest with id 0, and the endpoint is polled again.
        let actions = host.completed(op, read(&[1; 64]));
        let packets = guest.read(&actions);
        assert!(matches!(&packets[0], (0, Packet::InterruptPacket(t)) if t.length == 64));
        let (op, _) = submitted(&actions).remove(0);
        // The guest stops: the poll is cancelled, and its cancellation says nothing more.
        let actions = host.from_guest(
            &guest
                .codec
                .write(4, &Packet::StopInterruptReceiving { endpoint: 0x84 }),
        );
        assert!(actions.contains(&Action::Cancel(op)));
        assert!(
            host.completed(op, Completion::failed(Status::Cancelled))
                .is_empty()
        );
        // An endpoint that is not interrupt IN is refused.
        let actions = host.from_guest(
            &guest
                .codec
                .write(5, &Packet::StartInterruptReceiving { endpoint: 0x82 }),
        );
        assert!(matches!(
            guest.read(&actions)[0].1,
            Packet::InterruptReceivingStatus {
                status: Status::Inval,
                ..
            }
        ));
    }

    #[test]
    fn a_new_configuration_is_described_before_its_status() {
        let (mut host, mut guest) = yubikey();
        let actions = host.from_guest(&guest.codec.write(9, &Packet::SetConfiguration(1)));
        let (op, _) = submitted(&actions).remove(0);
        let packets = guest.read(&host.completed(op, read(&[])));
        assert!(matches!(packets[0].1, Packet::EpInfo(_)));
        assert!(matches!(packets[1].1, Packet::InterfaceInfo(_)));
        assert_eq!(
            packets[2],
            (
                9,
                Packet::ConfigurationStatus {
                    status: Status::Success,
                    configuration: 1
                }
            )
        );
        // An unknown configuration is refused without asking the device.
        let actions = host.from_guest(&guest.codec.write(10, &Packet::SetConfiguration(4)));
        assert!(submitted(&actions).is_empty());
    }

    #[test]
    fn configuration_zero_unconfigures_the_device() {
        let (mut host, mut guest) = yubikey();
        let start = guest
            .codec
            .write(3, &Packet::StartInterruptReceiving { endpoint: 0x84 });
        let (poll, _) = submitted(&host.from_guest(&start)).remove(0);
        // The poll is stopped and the device asked to drop its configuration.
        let actions = host.from_guest(&guest.codec.write(9, &Packet::SetConfiguration(0)));
        assert!(actions.contains(&Action::Cancel(poll)));
        let (op, request) = submitted(&actions).remove(0);
        assert_eq!(request, Request::Unconfigure);
        assert!(
            host.completed(poll, Completion::failed(Status::Cancelled))
                .is_empty()
        );
        let packets = guest.read(&host.completed(op, read(&[])));
        assert!(matches!(&packets[1].1, Packet::InterfaceInfo(i) if i.is_empty()));
        assert_eq!(
            packets[2],
            (
                9,
                Packet::ConfigurationStatus {
                    status: Status::Success,
                    configuration: 0
                }
            )
        );
    }

    #[test]
    fn an_interrupt_poll_that_fails_says_why() {
        let (mut host, mut guest) = yubikey();
        let start = guest
            .codec
            .write(3, &Packet::StartInterruptReceiving { endpoint: 0x84 });
        let (op, _) = submitted(&host.from_guest(&start)).remove(0);
        let packets = guest.read(&host.completed(op, Completion::failed(Status::IoError)));
        assert_eq!(
            packets,
            vec![(
                0,
                Packet::InterruptReceivingStatus {
                    status: Status::IoError,
                    endpoint: 0x84
                }
            )]
        );
    }

    #[test]
    fn a_cancelled_transfer_still_answers() {
        let (mut host, mut guest) = yubikey();
        let bulk_in = Packet::BulkPacket(Transfer {
            endpoint: 0x82,
            status: Status::Success,
            length: 64,
            data: Vec::new(),
        });
        let actions = host.from_guest(&guest.codec.write(11, &bulk_in));
        let (op, _) = submitted(&actions).remove(0);
        let actions = host.from_guest(&guest.codec.write(11, &Packet::CancelDataPacket));
        assert_eq!(actions, vec![Action::Cancel(op)]);
        let packets = guest.read(&host.completed(op, Completion::failed(Status::Cancelled)));
        assert!(matches!(
            &packets[0],
            (11, Packet::BulkPacket(t)) if t.status == Status::Cancelled
        ));
    }

    #[test]
    fn the_guest_s_filter_refusal_closes_the_device() {
        let (mut host, guest) = yubikey();
        let actions = host.from_guest(&guest.codec.write(0, &Packet::FilterReject));
        assert!(matches!(actions[..], [Action::Close(_)]));
    }
}
