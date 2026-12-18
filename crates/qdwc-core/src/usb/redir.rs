// SPDX-License-Identifier: GPL-3.0-only

//! The usbredir protocol, version 0.7, as the spice project specifies it
//! (`docs/usb-redirection-protocol.md` of <https://gitlab.freedesktop.org/spice/usbredir>):
//! its packets, read and written. Written from the specification, sharing no code with the
//! LGPL library.
//!
//! Every packet is a header (`type`, `length`, `id`, little-endian) followed by a header of its
//! type and data. Some fields exist only when both sides announced a capability in their hello:
//! the 64-bit ids, the device version in `device_connect`, the endpoints' packet sizes in
//! `ep_info`, the high half of a bulk length.

use anyhow::{Result, bail, ensure};

/// What we announce in our hello.
pub const VERSION: &str = "qdwc usb-host 0.1";

/// The capabilities, by bit number.
pub mod cap {
    pub const BULK_STREAMS: u32 = 0;
    pub const CONNECT_DEVICE_VERSION: u32 = 1;
    pub const FILTER: u32 = 2;
    pub const DEVICE_DISCONNECT_ACK: u32 = 3;
    pub const EP_INFO_MAX_PACKET_SIZE: u32 = 4;
    pub const IDS_64_BITS: u32 = 5;
    pub const BULK_LENGTH_32_BITS: u32 = 6;
    pub const BULK_RECEIVING: u32 = 7;
}

/// Our capabilities: neither USB 3 bulk streams nor buffered bulk input, which the devices we
/// carry (security keys, smart card readers) do not use.
pub const OUR_CAPS: u32 = 1 << cap::CONNECT_DEVICE_VERSION
    | 1 << cap::FILTER
    | 1 << cap::DEVICE_DISCONNECT_ACK
    | 1 << cap::EP_INFO_MAX_PACKET_SIZE
    | 1 << cap::IDS_64_BITS
    | 1 << cap::BULK_LENGTH_32_BITS;

/// The largest packet taken from the guest: a bulk transfer of 16 MiB and its headers. Anything
/// longer is a broken or hostile peer.
const MAX_PACKET: u32 = 16 * 1024 * 1024 + 64;

/// The status of a request, in replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Success = 0,
    Cancelled = 1,
    Inval = 2,
    IoError = 3,
    Stall = 4,
    Timeout = 5,
    Babble = 6,
}

impl Status {
    fn of(value: u8) -> Status {
        match value {
            0 => Status::Success,
            1 => Status::Cancelled,
            2 => Status::Inval,
            4 => Status::Stall,
            5 => Status::Timeout,
            6 => Status::Babble,
            // Unknown statuses are errors, says the specification.
            _ => Status::IoError,
        }
    }
}

/// A device's speed, in `device_connect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Speed {
    Low = 0,
    Full = 1,
    High = 2,
    Super = 3,
    Unknown = 255,
}

/// An endpoint's transfer type, in `ep_info`; the USB values.
pub mod ep_type {
    pub const CONTROL: u8 = 0;
    pub const ISO: u8 = 1;
    pub const BULK: u8 = 2;
    pub const INTERRUPT: u8 = 3;
    pub const INVALID: u8 = 255;
}

/// One endpoint in `ep_info`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    pub kind: u8,
    pub interval: u8,
    pub interface: u8,
    pub max_packet_size: u16,
}

impl Endpoint {
    pub const INVALID: Endpoint = Endpoint {
        kind: ep_type::INVALID,
        interval: 0,
        interface: 0,
        max_packet_size: 0,
    };
}

/// One interface in `interface_info`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interface {
    pub number: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

/// The device's identity, in `device_connect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connect {
    pub speed: Speed,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub version_bcd: u16,
}

/// A control transfer: the setup packet's fields and, out or in, its data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Control {
    pub endpoint: u8,
    pub request: u8,
    pub request_type: u8,
    pub status: Status,
    pub value: u16,
    pub index: u16,
    /// What the guest sends or wants; in a reply, what moved.
    pub length: u16,
    pub data: Vec<u8>,
}

/// A bulk or interrupt transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    pub endpoint: u8,
    pub status: Status,
    /// What the guest sends or wants; in a reply, what moved.
    pub length: u32,
    pub data: Vec<u8>,
}

/// The packets. Iso streams, bulk streams and buffered bulk input are read only to be refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Hello {
        version: String,
        caps: u32,
    },
    DeviceConnect(Connect),
    DeviceDisconnect,
    Reset,
    InterfaceInfo(Vec<Interface>),
    EpInfo(Box<[Endpoint; 32]>),
    SetConfiguration(u8),
    GetConfiguration,
    ConfigurationStatus {
        status: Status,
        configuration: u8,
    },
    SetAltSetting {
        interface: u8,
        alt: u8,
    },
    GetAltSetting {
        interface: u8,
    },
    AltSettingStatus {
        status: Status,
        interface: u8,
        alt: u8,
    },
    StartIsoStream {
        endpoint: u8,
    },
    StopIsoStream {
        endpoint: u8,
    },
    IsoStreamStatus {
        status: Status,
        endpoint: u8,
    },
    StartInterruptReceiving {
        endpoint: u8,
    },
    StopInterruptReceiving {
        endpoint: u8,
    },
    InterruptReceivingStatus {
        status: Status,
        endpoint: u8,
    },
    AllocBulkStreams {
        endpoints: u32,
        streams: u32,
    },
    FreeBulkStreams {
        endpoints: u32,
    },
    BulkStreamsStatus {
        endpoints: u32,
        streams: u32,
        status: Status,
    },
    CancelDataPacket,
    FilterReject,
    FilterFilter(String),
    DeviceDisconnectAck,
    StartBulkReceiving {
        endpoint: u8,
    },
    StopBulkReceiving {
        endpoint: u8,
    },
    BulkReceivingStatus {
        stream_id: u32,
        endpoint: u8,
        status: Status,
    },
    ControlPacket(Control),
    BulkPacket(Transfer),
    IsoPacket {
        endpoint: u8,
    },
    InterruptPacket(Transfer),
    BufferedBulkPacket {
        endpoint: u8,
    },
}

mod kind {
    pub const HELLO: u32 = 0;
    pub const DEVICE_CONNECT: u32 = 1;
    pub const DEVICE_DISCONNECT: u32 = 2;
    pub const RESET: u32 = 3;
    pub const INTERFACE_INFO: u32 = 4;
    pub const EP_INFO: u32 = 5;
    pub const SET_CONFIGURATION: u32 = 6;
    pub const GET_CONFIGURATION: u32 = 7;
    pub const CONFIGURATION_STATUS: u32 = 8;
    pub const SET_ALT_SETTING: u32 = 9;
    pub const GET_ALT_SETTING: u32 = 10;
    pub const ALT_SETTING_STATUS: u32 = 11;
    pub const START_ISO_STREAM: u32 = 12;
    pub const STOP_ISO_STREAM: u32 = 13;
    pub const ISO_STREAM_STATUS: u32 = 14;
    pub const START_INTERRUPT_RECEIVING: u32 = 15;
    pub const STOP_INTERRUPT_RECEIVING: u32 = 16;
    pub const INTERRUPT_RECEIVING_STATUS: u32 = 17;
    pub const ALLOC_BULK_STREAMS: u32 = 18;
    pub const FREE_BULK_STREAMS: u32 = 19;
    pub const BULK_STREAMS_STATUS: u32 = 20;
    pub const CANCEL_DATA_PACKET: u32 = 21;
    pub const FILTER_REJECT: u32 = 22;
    pub const FILTER_FILTER: u32 = 23;
    pub const DEVICE_DISCONNECT_ACK: u32 = 24;
    pub const START_BULK_RECEIVING: u32 = 25;
    pub const STOP_BULK_RECEIVING: u32 = 26;
    pub const BULK_RECEIVING_STATUS: u32 = 27;
    pub const CONTROL_PACKET: u32 = 100;
    pub const BULK_PACKET: u32 = 101;
    pub const ISO_PACKET: u32 = 102;
    pub const INTERRUPT_PACKET: u32 = 103;
    pub const BUFFERED_BULK_PACKET: u32 = 104;
}

/// One side's view of a usbredir stream: our capabilities, the peer's once its hello came, and
/// the bytes of a packet not whole yet.
pub struct Codec {
    ours: u32,
    theirs: Option<u32>,
    pending: Vec<u8>,
}

impl Codec {
    pub fn new(ours: u32) -> Codec {
        Codec {
            ours,
            theirs: None,
            pending: Vec::new(),
        }
    }

    /// Whether both sides announced `capability`.
    pub fn both(&self, capability: u32) -> bool {
        self.theirs
            .is_some_and(|theirs| self.ours & theirs & (1 << capability) != 0)
    }

    /// Whether the peer's hello came (ours goes first, as the codec is made).
    pub fn both_hellos(&self) -> bool {
        self.theirs.is_some()
    }

    fn id_size(&self) -> usize {
        if self.both(cap::IDS_64_BITS) { 8 } else { 4 }
    }

    /// The whole packets `bytes` completes, with their ids, in order. Fails on a packet that
    /// breaks the protocol: the stream cannot be read further.
    pub fn read(&mut self, bytes: &[u8]) -> Result<Vec<(u64, Packet)>> {
        self.pending.extend_from_slice(bytes);
        let mut packets = Vec::new();
        let mut start = 0;
        loop {
            // The hello, always first, has a 32-bit id: the caps are not known before it.
            let id_size = self.id_size();
            let rest = &self.pending[start..];
            if rest.len() < 8 + id_size {
                break;
            }
            let kind = u32::from_le_bytes(rest[0..4].try_into().unwrap());
            let length = u32::from_le_bytes(rest[4..8].try_into().unwrap());
            ensure!(length <= MAX_PACKET, "usbredir packet of {length} bytes");
            let total = 8 + id_size + length as usize;
            if rest.len() < total {
                break;
            }
            let id = if id_size == 8 {
                u64::from_le_bytes(rest[8..16].try_into().unwrap())
            } else {
                u64::from(u32::from_le_bytes(rest[8..12].try_into().unwrap()))
            };
            let body = rest[8 + id_size..total].to_vec();
            start += total;
            let packet = self.parse(kind, &body)?;
            if let Packet::Hello { caps, .. } = &packet {
                ensure!(self.theirs.is_none(), "a second usbredir hello");
                self.theirs = Some(*caps);
            } else {
                ensure!(
                    self.theirs.is_some(),
                    "usbredir packet {kind} before the hello"
                );
            }
            packets.push((id, packet));
        }
        self.pending.drain(..start);
        Ok(packets)
    }

    fn parse(&self, kind: u32, body: &[u8]) -> Result<Packet> {
        let mut r = Reader { body, at: 0 };
        let packet = match kind {
            kind::HELLO => {
                ensure!(body.len() >= 64, "short usbredir hello");
                let version = &body[..64];
                let end = version.iter().position(|&b| b == 0).unwrap_or(64);
                let version = String::from_utf8_lossy(&version[..end]).into_owned();
                // Capabilities past ours are ignored: we know none of them.
                let caps = body
                    .get(64..68)
                    .map_or(0, |c| u32::from_le_bytes(c.try_into().unwrap()));
                return Ok(Packet::Hello { version, caps });
            }
            kind::DEVICE_CONNECT => {
                let connect = Connect {
                    speed: match r.u8()? {
                        0 => Speed::Low,
                        1 => Speed::Full,
                        2 => Speed::High,
                        3 => Speed::Super,
                        _ => Speed::Unknown,
                    },
                    class: r.u8()?,
                    subclass: r.u8()?,
                    protocol: r.u8()?,
                    vendor_id: r.u16()?,
                    product_id: r.u16()?,
                    version_bcd: if self.both(cap::CONNECT_DEVICE_VERSION) {
                        r.u16()?
                    } else {
                        0
                    },
                };
                Packet::DeviceConnect(connect)
            }
            kind::DEVICE_DISCONNECT => Packet::DeviceDisconnect,
            kind::RESET => Packet::Reset,
            kind::INTERFACE_INFO => {
                let count = r.u32()? as usize;
                ensure!(count <= 32, "usbredir interface_info of {count} interfaces");
                let table = r.bytes(128)?;
                Packet::InterfaceInfo(
                    (0..count)
                        .map(|i| Interface {
                            number: table[i],
                            class: table[32 + i],
                            subclass: table[64 + i],
                            protocol: table[96 + i],
                        })
                        .collect(),
                )
            }
            kind::EP_INFO => {
                let table = r.bytes(96)?;
                let mut endpoints = Box::new([Endpoint::INVALID; 32]);
                for (i, endpoint) in endpoints.iter_mut().enumerate() {
                    endpoint.kind = table[i];
                    endpoint.interval = table[32 + i];
                    endpoint.interface = table[64 + i];
                }
                if self.both(cap::EP_INFO_MAX_PACKET_SIZE) {
                    for endpoint in endpoints.iter_mut() {
                        endpoint.max_packet_size = r.u16()?;
                    }
                }
                Packet::EpInfo(endpoints)
            }
            kind::SET_CONFIGURATION => Packet::SetConfiguration(r.u8()?),
            kind::GET_CONFIGURATION => Packet::GetConfiguration,
            kind::CONFIGURATION_STATUS => Packet::ConfigurationStatus {
                status: Status::of(r.u8()?),
                configuration: r.u8()?,
            },
            kind::SET_ALT_SETTING => Packet::SetAltSetting {
                interface: r.u8()?,
                alt: r.u8()?,
            },
            kind::GET_ALT_SETTING => Packet::GetAltSetting { interface: r.u8()? },
            kind::ALT_SETTING_STATUS => Packet::AltSettingStatus {
                status: Status::of(r.u8()?),
                interface: r.u8()?,
                alt: r.u8()?,
            },
            kind::START_ISO_STREAM => Packet::StartIsoStream { endpoint: r.u8()? },
            kind::STOP_ISO_STREAM => Packet::StopIsoStream { endpoint: r.u8()? },
            kind::ISO_STREAM_STATUS => Packet::IsoStreamStatus {
                status: Status::of(r.u8()?),
                endpoint: r.u8()?,
            },
            kind::START_INTERRUPT_RECEIVING => {
                Packet::StartInterruptReceiving { endpoint: r.u8()? }
            }
            kind::STOP_INTERRUPT_RECEIVING => Packet::StopInterruptReceiving { endpoint: r.u8()? },
            kind::INTERRUPT_RECEIVING_STATUS => Packet::InterruptReceivingStatus {
                status: Status::of(r.u8()?),
                endpoint: r.u8()?,
            },
            kind::ALLOC_BULK_STREAMS => Packet::AllocBulkStreams {
                endpoints: r.u32()?,
                streams: r.u32()?,
            },
            kind::FREE_BULK_STREAMS => Packet::FreeBulkStreams {
                endpoints: r.u32()?,
            },
            kind::BULK_STREAMS_STATUS => Packet::BulkStreamsStatus {
                endpoints: r.u32()?,
                streams: r.u32()?,
                status: Status::of(r.u8()?),
            },
            kind::CANCEL_DATA_PACKET => Packet::CancelDataPacket,
            kind::FILTER_REJECT => Packet::FilterReject,
            kind::FILTER_FILTER => {
                let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
                return Ok(Packet::FilterFilter(
                    String::from_utf8_lossy(&body[..end]).into_owned(),
                ));
            }
            kind::DEVICE_DISCONNECT_ACK => Packet::DeviceDisconnectAck,
            kind::START_BULK_RECEIVING => {
                r.u32()?;
                r.u32()?;
                Packet::StartBulkReceiving { endpoint: r.u8()? }
            }
            kind::STOP_BULK_RECEIVING => {
                r.u32()?;
                Packet::StopBulkReceiving { endpoint: r.u8()? }
            }
            kind::BULK_RECEIVING_STATUS => Packet::BulkReceivingStatus {
                stream_id: r.u32()?,
                endpoint: r.u8()?,
                status: Status::of(r.u8()?),
            },
            kind::CONTROL_PACKET => {
                let mut control = Control {
                    endpoint: r.u8()?,
                    request: r.u8()?,
                    request_type: r.u8()?,
                    status: Status::of(r.u8()?),
                    value: r.u16()?,
                    index: r.u16()?,
                    length: r.u16()?,
                    data: Vec::new(),
                };
                control.data = r.rest().to_vec();
                // Data goes one way only: out from the guest, in from the device.
                ensure!(
                    control.data.is_empty() || control.data.len() == usize::from(control.length),
                    "usbredir control packet of {} bytes for {}",
                    control.data.len(),
                    control.length
                );
                return Ok(Packet::ControlPacket(control));
            }
            kind::BULK_PACKET => {
                let endpoint = r.u8()?;
                let status = Status::of(r.u8()?);
                let low = r.u16()?;
                let _stream_id = r.u32()?;
                let high = if self.both(cap::BULK_LENGTH_32_BITS) {
                    r.u16()?
                } else {
                    0
                };
                let length = u32::from(high) << 16 | u32::from(low);
                let data = r.rest().to_vec();
                ensure!(
                    data.is_empty() || data.len() == length as usize,
                    "usbredir bulk packet of {} bytes for {length}",
                    data.len()
                );
                return Ok(Packet::BulkPacket(Transfer {
                    endpoint,
                    status,
                    length,
                    data,
                }));
            }
            kind::ISO_PACKET => Packet::IsoPacket { endpoint: r.u8()? },
            kind::INTERRUPT_PACKET => {
                let endpoint = r.u8()?;
                let status = Status::of(r.u8()?);
                let length = u32::from(r.u16()?);
                let data = r.rest().to_vec();
                ensure!(
                    data.is_empty() || data.len() == length as usize,
                    "usbredir interrupt packet of {} bytes for {length}",
                    data.len()
                );
                return Ok(Packet::InterruptPacket(Transfer {
                    endpoint,
                    status,
                    length,
                    data,
                }));
            }
            kind::BUFFERED_BULK_PACKET => {
                r.u32()?;
                r.u32()?;
                Packet::BufferedBulkPacket { endpoint: r.u8()? }
            }
            other => bail!("unknown usbredir packet type {other}"),
        };
        Ok(packet)
    }

    /// `packet` with `id`, as bytes for the peer.
    pub fn write(&self, id: u64, packet: &Packet) -> Vec<u8> {
        let mut w = Vec::new();
        let kind = match packet {
            Packet::Hello { version, caps } => {
                let mut name = [0u8; 64];
                let bytes = version.as_bytes();
                let n = bytes.len().min(63);
                name[..n].copy_from_slice(&bytes[..n]);
                w.extend_from_slice(&name);
                w.extend_from_slice(&caps.to_le_bytes());
                // The hello always has a 32-bit id.
                return frame(kind::HELLO, 0, false, &w);
            }
            Packet::DeviceConnect(c) => {
                w.extend_from_slice(&[c.speed as u8, c.class, c.subclass, c.protocol]);
                w.extend_from_slice(&c.vendor_id.to_le_bytes());
                w.extend_from_slice(&c.product_id.to_le_bytes());
                if self.both(cap::CONNECT_DEVICE_VERSION) {
                    w.extend_from_slice(&c.version_bcd.to_le_bytes());
                }
                kind::DEVICE_CONNECT
            }
            Packet::DeviceDisconnect => kind::DEVICE_DISCONNECT,
            Packet::Reset => kind::RESET,
            Packet::InterfaceInfo(interfaces) => {
                let mut table = [0u8; 128];
                for (i, interface) in interfaces.iter().take(32).enumerate() {
                    table[i] = interface.number;
                    table[32 + i] = interface.class;
                    table[64 + i] = interface.subclass;
                    table[96 + i] = interface.protocol;
                }
                w.extend_from_slice(&(interfaces.len().min(32) as u32).to_le_bytes());
                w.extend_from_slice(&table);
                kind::INTERFACE_INFO
            }
            Packet::EpInfo(endpoints) => {
                w.extend(endpoints.iter().map(|e| e.kind));
                w.extend(endpoints.iter().map(|e| e.interval));
                w.extend(endpoints.iter().map(|e| e.interface));
                if self.both(cap::EP_INFO_MAX_PACKET_SIZE) {
                    for e in endpoints.iter() {
                        w.extend_from_slice(&e.max_packet_size.to_le_bytes());
                    }
                }
                kind::EP_INFO
            }
            Packet::SetConfiguration(c) => {
                w.push(*c);
                kind::SET_CONFIGURATION
            }
            Packet::GetConfiguration => kind::GET_CONFIGURATION,
            Packet::ConfigurationStatus {
                status,
                configuration,
            } => {
                w.extend_from_slice(&[*status as u8, *configuration]);
                kind::CONFIGURATION_STATUS
            }
            Packet::SetAltSetting { interface, alt } => {
                w.extend_from_slice(&[*interface, *alt]);
                kind::SET_ALT_SETTING
            }
            Packet::GetAltSetting { interface } => {
                w.push(*interface);
                kind::GET_ALT_SETTING
            }
            Packet::AltSettingStatus {
                status,
                interface,
                alt,
            } => {
                w.extend_from_slice(&[*status as u8, *interface, *alt]);
                kind::ALT_SETTING_STATUS
            }
            Packet::StartIsoStream { endpoint } => {
                w.extend_from_slice(&[*endpoint, 0, 0]);
                kind::START_ISO_STREAM
            }
            Packet::StopIsoStream { endpoint } => {
                w.push(*endpoint);
                kind::STOP_ISO_STREAM
            }
            Packet::IsoStreamStatus { status, endpoint } => {
                w.extend_from_slice(&[*status as u8, *endpoint]);
                kind::ISO_STREAM_STATUS
            }
            Packet::StartInterruptReceiving { endpoint } => {
                w.push(*endpoint);
                kind::START_INTERRUPT_RECEIVING
            }
            Packet::StopInterruptReceiving { endpoint } => {
                w.push(*endpoint);
                kind::STOP_INTERRUPT_RECEIVING
            }
            Packet::InterruptReceivingStatus { status, endpoint } => {
                w.extend_from_slice(&[*status as u8, *endpoint]);
                kind::INTERRUPT_RECEIVING_STATUS
            }
            Packet::AllocBulkStreams { endpoints, streams } => {
                w.extend_from_slice(&endpoints.to_le_bytes());
                w.extend_from_slice(&streams.to_le_bytes());
                kind::ALLOC_BULK_STREAMS
            }
            Packet::FreeBulkStreams { endpoints } => {
                w.extend_from_slice(&endpoints.to_le_bytes());
                kind::FREE_BULK_STREAMS
            }
            Packet::BulkStreamsStatus {
                endpoints,
                streams,
                status,
            } => {
                w.extend_from_slice(&endpoints.to_le_bytes());
                w.extend_from_slice(&streams.to_le_bytes());
                w.push(*status as u8);
                kind::BULK_STREAMS_STATUS
            }
            Packet::CancelDataPacket => kind::CANCEL_DATA_PACKET,
            Packet::FilterReject => kind::FILTER_REJECT,
            Packet::FilterFilter(filter) => {
                w.extend_from_slice(filter.as_bytes());
                w.push(0);
                kind::FILTER_FILTER
            }
            Packet::DeviceDisconnectAck => kind::DEVICE_DISCONNECT_ACK,
            Packet::StartBulkReceiving { endpoint } => {
                w.extend_from_slice(&[0; 8]);
                w.extend_from_slice(&[*endpoint, 0]);
                kind::START_BULK_RECEIVING
            }
            Packet::StopBulkReceiving { endpoint } => {
                w.extend_from_slice(&[0; 4]);
                w.push(*endpoint);
                kind::STOP_BULK_RECEIVING
            }
            Packet::BulkReceivingStatus {
                stream_id,
                endpoint,
                status,
            } => {
                w.extend_from_slice(&stream_id.to_le_bytes());
                w.extend_from_slice(&[*endpoint, *status as u8]);
                kind::BULK_RECEIVING_STATUS
            }
            Packet::ControlPacket(c) => {
                w.extend_from_slice(&[c.endpoint, c.request, c.request_type, c.status as u8]);
                w.extend_from_slice(&c.value.to_le_bytes());
                w.extend_from_slice(&c.index.to_le_bytes());
                w.extend_from_slice(&c.length.to_le_bytes());
                w.extend_from_slice(&c.data);
                kind::CONTROL_PACKET
            }
            Packet::BulkPacket(t) => {
                w.extend_from_slice(&[t.endpoint, t.status as u8]);
                w.extend_from_slice(&(t.length as u16).to_le_bytes());
                w.extend_from_slice(&0u32.to_le_bytes());
                if self.both(cap::BULK_LENGTH_32_BITS) {
                    w.extend_from_slice(&((t.length >> 16) as u16).to_le_bytes());
                }
                w.extend_from_slice(&t.data);
                kind::BULK_PACKET
            }
            Packet::IsoPacket { endpoint } => {
                w.extend_from_slice(&[*endpoint, Status::Inval as u8, 0, 0]);
                kind::ISO_PACKET
            }
            Packet::InterruptPacket(t) => {
                w.extend_from_slice(&[t.endpoint, t.status as u8]);
                w.extend_from_slice(&(t.length as u16).to_le_bytes());
                w.extend_from_slice(&t.data);
                kind::INTERRUPT_PACKET
            }
            Packet::BufferedBulkPacket { endpoint } => {
                w.extend_from_slice(&[0; 8]);
                w.extend_from_slice(&[*endpoint, Status::Inval as u8]);
                kind::BUFFERED_BULK_PACKET
            }
        };
        frame(kind, id, self.both(cap::IDS_64_BITS), &w)
    }
}

fn frame(kind: u32, id: u64, wide_id: bool, body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(16 + body.len());
    bytes.extend_from_slice(&kind.to_le_bytes());
    bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
    if wide_id {
        bytes.extend_from_slice(&id.to_le_bytes());
    } else {
        bytes.extend_from_slice(&(id as u32).to_le_bytes());
    }
    bytes.extend_from_slice(body);
    bytes
}

/// Reads a packet's type header, each field checked against its end.
struct Reader<'a> {
    body: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let Some(bytes) = self.body.get(self.at..self.at + n) else {
            bail!("short usbredir packet");
        };
        self.at += n;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    fn rest(&mut self) -> &'a [u8] {
        let rest = &self.body[self.at..];
        self.at = self.body.len();
        rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two codecs past their hellos, as the guest's and ours.
    fn pair(guest_caps: u32) -> (Codec, Codec) {
        let mut host = Codec::new(OUR_CAPS);
        let mut guest = Codec::new(guest_caps);
        let hello = |caps| Packet::Hello {
            version: "x".into(),
            caps,
        };
        let to_guest = host.write(0, &hello(OUR_CAPS));
        let to_host = guest.write(0, &hello(guest_caps));
        guest.read(&to_guest).unwrap();
        host.read(&to_host).unwrap();
        (host, guest)
    }

    #[test]
    fn packets_cross_whole_or_in_pieces() {
        let (mut host, guest) = pair(OUR_CAPS);
        assert!(host.both(cap::IDS_64_BITS));
        let control = Packet::ControlPacket(Control {
            endpoint: 0x80,
            request: 6,
            request_type: 0x80,
            status: Status::Success,
            value: 0x0100,
            index: 0,
            length: 18,
            data: Vec::new(),
        });
        let bulk = Packet::BulkPacket(Transfer {
            endpoint: 0x02,
            status: Status::Success,
            length: 70_000,
            data: vec![7; 70_000],
        });
        let mut bytes = guest.write(1 << 40, &control);
        bytes.extend(guest.write(2, &bulk));
        // Byte by byte for a start, then the rest.
        let mut got = Vec::new();
        for b in &bytes[..30] {
            got.extend(host.read(std::slice::from_ref(b)).unwrap());
        }
        got.extend(host.read(&bytes[30..]).unwrap());
        assert_eq!(got, vec![(1 << 40, control), (2, bulk)]);
    }

    #[test]
    fn fields_follow_the_capabilities_both_announced() {
        // A guest of version 0.3: 32-bit ids and lengths, no device version, no packet sizes.
        let (host, mut guest) = pair(0);
        let mut endpoints = Box::new([Endpoint::INVALID; 32]);
        endpoints[0] = Endpoint {
            kind: ep_type::CONTROL,
            interval: 0,
            interface: 0,
            max_packet_size: 64,
        };
        let bytes = host.write(0, &Packet::EpInfo(endpoints.clone()));
        assert_eq!(bytes.len(), 12 + 96);
        let (_, packet) = guest.read(&bytes).unwrap().remove(0);
        endpoints[0].max_packet_size = 0;
        assert_eq!(packet, Packet::EpInfo(endpoints));
        let connect = Connect {
            speed: Speed::Full,
            class: 0,
            subclass: 0,
            protocol: 0,
            vendor_id: 0x1050,
            product_id: 0x0407,
            version_bcd: 0x0543,
        };
        let bytes = host.write(0, &Packet::DeviceConnect(connect));
        assert_eq!(bytes.len(), 12 + 8);
        let (_, packet) = guest.read(&bytes).unwrap().remove(0);
        assert_eq!(
            packet,
            Packet::DeviceConnect(Connect {
                version_bcd: 0,
                ..connect
            })
        );
    }

    #[test]
    fn a_broken_stream_is_refused() {
        let mut host = Codec::new(OUR_CAPS);
        // A packet before the hello.
        assert!(host.read(&frame(kind::RESET, 0, false, &[])).is_err());
        let mut host = Codec::new(OUR_CAPS);
        // A length past any sense.
        let mut bytes = kind::HELLO.to_le_bytes().to_vec();
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        assert!(host.read(&bytes).is_err());
        // Control data that is not the length it says.
        let (mut host, guest) = pair(OUR_CAPS);
        let mut control = guest.write(
            3,
            &Packet::ControlPacket(Control {
                endpoint: 0,
                request: 9,
                request_type: 0,
                status: Status::Success,
                value: 1,
                index: 0,
                length: 4,
                data: vec![1, 2, 3, 4],
            }),
        );
        control[4] -= 1;
        control.pop();
        assert!(host.read(&control).is_err());
    }
}
