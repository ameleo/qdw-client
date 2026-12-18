// SPDX-License-Identifier: GPL-3.0-only

//! The USB descriptors the usbredir host reads to describe a device to the guest: the device
//! descriptor, and a configuration's interfaces and endpoints (USB 2.0, chapter 9).

use anyhow::{Result, ensure};

pub const DEVICE: u8 = 1;
pub const CONFIGURATION: u8 = 2;
const INTERFACE: u8 = 4;
const ENDPOINT: u8 = 5;

/// The fields of a device descriptor the host needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Device {
    pub usb_bcd: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub version_bcd: u16,
    pub configurations: u8,
}

impl Device {
    pub fn parse(bytes: &[u8]) -> Result<Device> {
        ensure!(
            bytes.len() >= 18 && bytes[1] == DEVICE,
            "not a device descriptor"
        );
        let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        Ok(Device {
            usb_bcd: u16_at(2),
            class: bytes[4],
            subclass: bytes[5],
            protocol: bytes[6],
            vendor_id: u16_at(8),
            product_id: u16_at(10),
            version_bcd: u16_at(12),
            configurations: bytes[17],
        })
    }
}

/// An endpoint of an interface's alternate setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    /// The address, the direction in bit 7.
    pub address: u8,
    /// The transfer type: control, iso, bulk, interrupt (0 to 3).
    pub kind: u8,
    pub max_packet_size: u16,
    pub interval: u8,
}

/// An alternate setting of an interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltSetting {
    pub interface: u8,
    pub alt: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<Endpoint>,
}

/// A configuration: its value, and every alternate setting of every interface, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configuration {
    pub value: u8,
    pub settings: Vec<AltSetting>,
    /// The whole descriptor, as the device gave it.
    pub raw: Vec<u8>,
}

impl Configuration {
    /// The configuration descriptor and its interfaces' and endpoints' descriptors, as
    /// GET_DESCRIPTOR(CONFIGURATION) returns them whole. Descriptors of other kinds (class,
    /// vendor) are skipped.
    pub fn parse(bytes: &[u8]) -> Result<Configuration> {
        ensure!(
            bytes.len() >= 9 && bytes[1] == CONFIGURATION,
            "not a configuration descriptor"
        );
        let total = usize::from(u16::from_le_bytes([bytes[2], bytes[3]]));
        ensure!(
            total >= 9 && bytes.len() >= total,
            "configuration descriptor shorter than it says"
        );
        let bytes = &bytes[..total];
        let mut settings: Vec<AltSetting> = Vec::new();
        let mut at = usize::from(bytes[0]).max(9);
        while at + 2 <= bytes.len() {
            let length = usize::from(bytes[at]);
            ensure!(
                length >= 2 && at + length <= bytes.len(),
                "broken descriptor in a configuration"
            );
            let d = &bytes[at..at + length];
            match d[1] {
                INTERFACE if length >= 9 => settings.push(AltSetting {
                    interface: d[2],
                    alt: d[3],
                    class: d[5],
                    subclass: d[6],
                    protocol: d[7],
                    endpoints: Vec::new(),
                }),
                ENDPOINT if length >= 7 => {
                    if let Some(setting) = settings.last_mut() {
                        setting.endpoints.push(Endpoint {
                            address: d[2],
                            kind: d[3] & 3,
                            max_packet_size: u16::from_le_bytes([d[4], d[5]]),
                            interval: d[6],
                        });
                    }
                }
                _ => {}
            }
            at += length;
        }
        Ok(Configuration {
            value: bytes[5],
            settings,
            raw: bytes.to_vec(),
        })
    }

    /// The interfaces' numbers, each once, in order.
    pub fn interfaces(&self) -> Vec<u8> {
        let mut numbers: Vec<u8> = Vec::new();
        for setting in &self.settings {
            if !numbers.contains(&setting.interface) {
                numbers.push(setting.interface);
            }
        }
        numbers
    }

    pub fn setting(&self, interface: u8, alt: u8) -> Option<&AltSetting> {
        self.settings
            .iter()
            .find(|s| s.interface == interface && s.alt == alt)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A YubiKey 5 in its OTP+FIDO+CCID mode, as it describes itself: its device descriptor.
    pub(crate) const YUBIKEY_DEVICE: [u8; 18] = [
        18, 1, 0x00, 0x02, 0, 0, 0, 64, 0x50, 0x10, 0x07, 0x04, 0x43, 0x05, 1, 2, 3, 1,
    ];

    /// Its configuration: a keyboard (OTP) and a FIDO HID interface, each with an interrupt IN
    /// endpoint (the FIDO one an OUT too), and a CCID interface with bulk OUT, bulk IN and
    /// interrupt IN.
    pub(crate) fn yubikey_configuration() -> Vec<u8> {
        let mut c = vec![9, 2, 0, 0, 3, 1, 0, 0x80, 15];
        // Interface 0: HID keyboard, interrupt IN 0x81.
        c.extend([9, 4, 0, 0, 1, 3, 1, 1, 0]);
        c.extend([9, 0x21, 0x11, 1, 0, 1, 0x22, 71, 0]);
        c.extend([7, 5, 0x81, 3, 8, 0, 10]);
        // Interface 1: FIDO HID, interrupt OUT 0x04 and IN 0x84.
        c.extend([9, 4, 1, 0, 2, 3, 0, 0, 0]);
        c.extend([9, 0x21, 0x11, 1, 0, 1, 0x22, 34, 0]);
        c.extend([7, 5, 0x04, 3, 64, 0, 2]);
        c.extend([7, 5, 0x84, 3, 64, 0, 2]);
        // Interface 2: CCID, bulk OUT 0x02, bulk IN 0x82, interrupt IN 0x83.
        c.extend([9, 4, 2, 0, 3, 0x0b, 0, 0, 0]);
        c.extend([54, 0x21]);
        c.extend([0; 52]);
        c.extend([7, 5, 0x02, 2, 64, 0, 0]);
        c.extend([7, 5, 0x82, 2, 64, 0, 0]);
        c.extend([7, 5, 0x83, 3, 8, 0, 32]);
        let total = c.len() as u16;
        c[2..4].copy_from_slice(&total.to_le_bytes());
        c
    }

    #[test]
    fn a_yubikey_reads_as_it_describes_itself() {
        let device = Device::parse(&YUBIKEY_DEVICE).unwrap();
        assert_eq!((device.vendor_id, device.product_id), (0x1050, 0x0407));
        let configuration = Configuration::parse(&yubikey_configuration()).unwrap();
        assert_eq!(configuration.value, 1);
        assert_eq!(configuration.interfaces(), vec![0, 1, 2]);
        let ccid = configuration.setting(2, 0).unwrap();
        assert_eq!(ccid.class, 0x0b);
        assert_eq!(
            ccid.endpoints
                .iter()
                .map(|e| (e.address, e.kind))
                .collect::<Vec<_>>(),
            vec![(0x02, 2), (0x82, 2), (0x83, 3)]
        );
    }

    #[test]
    fn a_broken_configuration_is_refused() {
        let mut c = yubikey_configuration();
        // A descriptor that runs past the end.
        let n = c.len();
        c[n - 7] = 40;
        assert!(Configuration::parse(&c).is_err());
        // Shorter than it says.
        let c = yubikey_configuration();
        assert!(Configuration::parse(&c[..c.len() - 1]).is_err());
    }
}
