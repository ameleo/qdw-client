// SPDX-License-Identifier: GPL-3.0-only

//! The client's USB devices, taken from Windows for the guest, with the drivers mstsc
//! redirects USB devices with: the RemoteFX USB redirection filter (TsUsbFlt) claims them, and
//! its generic driver (TsUsbGD) then runs the requests (`TS_URB`s, MS-RDPEUSB's form) as they
//! come. IronRDP's URBDRC client drives them (`ironrdp-rdpeusb-native`).
//!
//! That client expects an RDP server across a URBDRC channel: here it gets one in this
//! process, IronRDP's own (`ironrdp_rdpeusb::server`), its messages handed over in memory.
//! What the guest asks a device ([`Request`], from QEMU's usbredir) becomes that server's
//! requests through IronRDP's translation (`ironrdp_rdpeusb::usb`), and their completions come
//! back the same way.
//!
//! Windows lets a process claim devices only where the policy "Allow RDP redirection of other
//! supported RemoteFX USB devices from this computer" says so (`fUsbRedirectionEnableMode`,
//! 2 for every user); without it, only devices that already have the WinUSB driver can be taken,
//! which no security key has. The policy must be applied through Group Policy, whose extension
//! installs the hub filter (TsUsbFlt), and takes effect after a restart.

use qdwc_core::t;
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_rdpeusb::client::{UrbdrcControlClient, UrbdrcDeviceClient};
use ironrdp_rdpeusb::io::{
    CompletionData, DeviceAnnounce, DeviceText, IoControlCompletionResult, RequestId,
    TransferInCompletionResult, TransferInPacket, TransferOutCompletionResult, TsUrbInKind,
    TsUrbInPacket, UrbFunction,
};
use ironrdp_rdpeusb::pdu::header::InterfaceId;
use ironrdp_rdpeusb::pdu::sink::DeviceSpeed;
use ironrdp_rdpeusb::pdu::usb_dev::ts_urb::TsUrbSelectConfig;
use ironrdp_rdpeusb::pdu::utils::PipeHandle;
use ironrdp_rdpeusb::server::{
    UrbdrcControlServer, UrbdrcControlServerBackend, UrbdrcDeviceServer, UrbdrcDeviceServerBackend,
};
use ironrdp_rdpeusb::usb::{self as translate, TransferRequest};
use ironrdp_rdpeusb_native::{UrbdrcEvent, UrbdrcEventKind, UsbDeviceMatch, UsbRedirectionConfig};
use ironrdp_usb::InterfaceSelection;
use ironrdp_usb::control::SetupPacket;
use ironrdp_usb::descriptor::ConfigurationDescriptorSet;
use ironrdp_usb::endpoint::EndpointAddress;
use ironrdp_usb::transfer::{DataTransferRequest, UsbError, UsbResult};
use log::{debug, info, warn};
use qdwc_core::usb::{
    Completion, DeviceInfo, Request, Speed, Status, UsbDevice, UsbEvents, UsbSystem,
};

/// The client's USB redirection: the devices the user chose in the session's menu, now or always
/// (remembered per model in `HKCU\Software\Ameleo\qdwc\Usb`), and those of `--usb`.
///
/// Each choice runs its own listener, with its own claim on the hub filter: one for the devices
/// redirected always (present at connection or plugged in later), one per device redirected now.
pub struct WindowsUsb {
    /// `--usb`'s rules, in FreeRDP's `/usb` syntax (`id:VID:PID[#VID:PID…]`), for this run.
    extra: Option<UsbRedirectionConfig>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    /// While a session takes USB devices: where they go.
    events: Option<UsbEvents>,
    /// The listeners running, to stop with the session.
    bridges: Vec<mpsc::Sender<Command>>,
    /// The devices in the guest, by id.
    redirected: std::collections::BTreeMap<u32, Redirected>,
    /// Whether the settings let USB devices go to the guest.
    enabled: bool,
}

/// A device redirected to the guest.
#[derive(Debug, Clone)]
pub struct Redirected {
    pub id: u32,
    pub vendor_id: u16,
    pub product_id: u16,
    pub name: String,
}

/// A device of this machine the user may redirect: never a hub, a mouse, a keyboard (a security
/// key's keyboard aside) nor a Bluetooth adapter, which would take this machine's own input.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub instance_id: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub name: String,
}

/// Vendors of security keys, whose OTP interface is a keyboard: Yubico, Google (Titan), Feitian,
/// Nitrokey, SoloKeys (pid.codes), Token2.
const SECURITY_KEY_VENDORS: [u16; 6] = [0x1050, 0x18d1, 0x096e, 0x20a0, 0x1209, 0x349e];

const CLASS_AUDIO: u8 = 0x01;
const CLASS_VIDEO: u8 = 0x0e;
const CLASS_HID: u8 = 0x03;
const CLASS_SMART_CARD: u8 = 0x0b;
const CLASS_HUB: u8 = 0x09;
const CLASS_WIRELESS: u8 = 0xe0;

/// Whether a device with these interfaces (class, subclass, protocol) may be offered to the
/// user: what would take this machine's mouse, keyboard or Bluetooth is not, nor audio and video,
/// whose isochronous transfers usbredir does not carry here (the cameras and the microphone have
/// their own redirection).
fn redirectable(vendor_id: u16, device_class: u8, interfaces: &[(u8, u8, u8)]) -> bool {
    let has = |class: u8| device_class == class || interfaces.iter().any(|i| i.0 == class);
    if [CLASS_HUB, CLASS_WIRELESS, CLASS_AUDIO, CLASS_VIDEO]
        .into_iter()
        .any(has)
    {
        return false;
    }
    // HID boot interfaces: protocol 1 a keyboard, 2 a mouse.
    let boot = |protocol: u8| interfaces.contains(&(CLASS_HID, 1, protocol));
    if boot(2) {
        return false;
    }
    !boot(1) || has(CLASS_SMART_CARD) || SECURITY_KEY_VENDORS.contains(&vendor_id)
}

/// The devices of this machine the user may redirect, by name.
pub fn candidates() -> Vec<Candidate> {
    use nusb::MaybeFuture as _;
    let devices = match nusb::list_devices().wait() {
        Ok(devices) => devices,
        Err(e) => {
            warn!("USB: devices not listed: {e}");
            return Vec::new();
        }
    };
    let mut candidates: Vec<Candidate> = devices
        .filter(|d| {
            let interfaces: Vec<(u8, u8, u8)> = d
                .interfaces()
                .map(|i| (i.class(), i.subclass(), i.protocol()))
                .collect();
            let instance_id = d.instance_id().to_string_lossy();
            // A device taken for the guest comes back as `TS_USB\…`, RemoteFX's generic
            // driver's: it is listed among the redirected, not as this machine's.
            instance_id.to_ascii_uppercase().starts_with("USB\\")
                && redirectable(d.vendor_id(), d.class(), &interfaces)
                && !built_in(&instance_id)
        })
        .map(|d| {
            let instance_id = d.instance_id().to_string_lossy().into_owned();
            let name = d
                .product_string()
                .or(d.manufacturer_string())
                .map(str::to_owned)
                .or_else(|| windows_name(&instance_id))
                .unwrap_or_else(|| format!("{:04x}:{:04x}", d.vendor_id(), d.product_id()));
            Candidate {
                instance_id,
                vendor_id: d.vendor_id(),
                product_id: d.product_id(),
                name,
            }
        })
        .collect();
    candidates.sort_by(|a, b| a.name.cmp(&b.name));
    candidates
}

/// A property of the device `instance_id`, as Windows keeps it.
fn device_property(
    instance_id: &str,
    key: &windows::Win32::Foundation::DEVPROPKEY,
) -> Option<Vec<u8>> {
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_DevNode_PropertyW, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS,
    };
    use windows::Win32::Devices::Properties::DEVPROPTYPE;
    let mut node = 0u32;
    let mut kind = DEVPROPTYPE::default();
    let mut buffer = vec![0u8; 512];
    let mut size = buffer.len() as u32;
    // SAFETY: valid out-pointers, the buffer as long as `size` says.
    unsafe {
        if CM_Locate_DevNodeW(
            &mut node,
            &windows::core::HSTRING::from(instance_id),
            CM_LOCATE_DEVNODE_NORMAL,
        ) != CR_SUCCESS
            || CM_Get_DevNode_PropertyW(
                node,
                key,
                &mut kind,
                Some(buffer.as_mut_ptr()),
                &mut size,
                0,
            ) != CR_SUCCESS
        {
            return None;
        }
    }
    buffer.truncate(size as usize);
    Some(buffer)
}

/// Whether Windows counts the device as part of this machine (a laptop's camera, its
/// fingerprint reader): never given away.
fn built_in(instance_id: &str) -> bool {
    use windows::Win32::Devices::Properties::DEVPKEY_Device_InLocalMachineContainer;
    // A DEVPROP_BOOLEAN: 0xFF true, 0 false.
    device_property(instance_id, &DEVPKEY_Device_InLocalMachineContainer)
        .is_some_and(|value| value.first().is_some_and(|&b| b != 0))
}

/// The device's name as Windows shows it, for a device that does not give its own.
fn windows_name(instance_id: &str) -> Option<String> {
    use windows::Win32::Devices::Properties::{
        DEVPKEY_Device_DeviceDesc, DEVPKEY_Device_FriendlyName,
    };
    [DEVPKEY_Device_FriendlyName, DEVPKEY_Device_DeviceDesc]
        .iter()
        .find_map(|key| {
            let value = device_property(instance_id, key)?;
            let text: Vec<u16> = value
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .take_while(|&c| c != 0)
                .collect();
            (!text.is_empty()).then(|| String::from_utf16_lossy(&text))
        })
}

/// Why USB devices cannot be taken from this machine, for the user; `None` when they can.
pub fn unavailable() -> Option<&'static str> {
    match policy() {
        Some(2) if hub_filter_installed() => None,
        Some(2) => Some(t!("devices.usb_unavailable")),
        _ => Some(t!("devices.usb_not_allowed")),
    }
}

impl WindowsUsb {
    /// `rules`: `--usb`'s, if given.
    pub fn new(rules: Option<&str>) -> Result<Self> {
        let extra = rules
            .map(|rules| {
                UsbRedirectionConfig::parse_cli(rules)
                    .map_err(|e| anyhow!("USB devices to redirect {rules:?}: {e}"))
            })
            .transpose()?;
        Ok(Self {
            extra,
            state: Arc::default(),
        })
    }

    /// Whether a session takes USB devices now.
    pub fn in_session(&self) -> bool {
        self.state.lock().unwrap().events.is_some()
    }

    /// The devices in the guest.
    pub fn redirected(&self) -> Vec<Redirected> {
        self.state
            .lock()
            .unwrap()
            .redirected
            .values()
            .cloned()
            .collect()
    }

    /// Takes `device` from this machine for the guest, for this session.
    pub fn redirect(&self, device: &Candidate) {
        info!("USB: {:?} chosen for the guest", device.name);
        let config = UsbRedirectionConfig {
            devices: vec![UsbDeviceMatch::InstanceId(device.instance_id.clone())],
            ..UsbRedirectionConfig::default()
        };
        spawn(&self.state, config, true);
    }

    /// Redirects the model `vendor_id:product_id` from now on in this session, plugged in
    /// already or later: what "always" adds while connected.
    pub fn redirect_model(&self, vendor_id: u16, product_id: u16) {
        let config = UsbRedirectionConfig {
            devices: vec![UsbDeviceMatch::VidPid {
                vendor_id,
                product_id,
            }],
            ..UsbRedirectionConfig::default()
        };
        spawn(&self.state, config, false);
    }

    /// Turns the redirection on as the settings say, the models chosen always taken at once;
    /// or off, every device given back to this machine.
    pub fn set_enabled(&self, on: bool) {
        let in_session = {
            let mut state = self.state.lock().unwrap();
            if state.enabled == on {
                return;
            }
            state.enabled = on;
            if !on {
                // Each listener gives its devices back as it stops.
                for bridge in state.bridges.drain(..) {
                    let _ = bridge.send(Command::Stop);
                }
                info!("USB: turned off, every device given back to this machine");
            }
            state.events.is_some()
        };
        if on && in_session {
            self.take_remembered();
        }
    }

    /// Takes the models chosen always, and those of `--usb`, now and when plugged in later.
    fn take_remembered(&self) {
        let mut config = UsbRedirectionConfig {
            devices: always::list()
                .into_iter()
                .map(|(vendor_id, product_id, _)| UsbDeviceMatch::VidPid {
                    vendor_id,
                    product_id,
                })
                .collect(),
            ..UsbRedirectionConfig::default()
        };
        if let Some(extra) = &self.extra {
            config.merge(extra.clone());
        }
        if config.is_enabled() {
            spawn(&self.state, config, false);
        }
    }

    /// Gives the device `id` back to this machine: out of the guest first.
    pub fn give_back(&self, id: u32) {
        if let Some(events) = self.state.lock().unwrap().events.clone() {
            events.left(id);
        }
    }
}

/// Starts a listener for `config` while a session takes devices; `single` stops it once its
/// device is given back.
fn spawn(state: &Arc<Mutex<State>>, config: UsbRedirectionConfig, single: bool) {
    let mut guard = state.lock().unwrap();
    let Some(events) = guard.events.clone().filter(|_| guard.enabled) else {
        return;
    };
    let (tx, rx) = mpsc::channel();
    let sink = tx.clone();
    let commands = tx.clone();
    let shared = state.clone();
    let spawned = std::thread::Builder::new()
        .name("usb".into())
        .spawn(move || {
            let listener = ironrdp_rdpeusb_native::urbdrc_listener(
                config,
                Arc::new(move |event| {
                    let _ = sink.send(Command::Urbdrc(event));
                }),
            );
            if let Err(e) = Bridge::new(listener, events, commands, shared, single).run(rx) {
                warn!("USB redirection stopped: {e:#}");
            }
        });
    match spawned {
        Ok(_) => guard.bridges.push(tx),
        Err(e) => warn!("USB: no thread: {e}"),
    }
}

/// The models redirected always, as the user chose: `HKCU\Software\Ameleo\qdwc\Usb`, one value
/// per model, named `vvvv:pppp`, its data the device's name.
pub mod always {
    const KIND: &str = "Usb";

    /// The models, with their names.
    pub fn list() -> Vec<(u16, u16, String)> {
        crate::remembered::list(KIND)
            .into_iter()
            .filter_map(|(model, name)| {
                let (vendor, product) = parse(&model)?;
                Some((vendor, product, name))
            })
            .collect()
    }

    /// Remembers the model, or forgets it.
    pub fn set(vendor_id: u16, product_id: u16, name: &str, on: bool) {
        let model = format!("{vendor_id:04x}:{product_id:04x}");
        crate::remembered::set(KIND, &model, name, on);
    }

    fn parse(name: &str) -> Option<(u16, u16)> {
        let (vendor, product) = name.split_once(':')?;
        Some((
            u16::from_str_radix(vendor, 16).ok()?,
            u16::from_str_radix(product, 16).ok()?,
        ))
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn names_give_the_models() {
            assert_eq!(super::parse("1050:0407"), Some((0x1050, 0x0407)));
            assert_eq!(super::parse("ffff:5678"), Some((0xffff, 0x5678)));
            assert_eq!(super::parse("1050"), None);
            assert_eq!(super::parse("zz:0407"), None);
        }
    }
}

/// The policy that lets a process claim USB devices, as `fUsbRedirectionEnableMode` says: 0
/// (or none) nobody, 1 administrators, 2 every user.
fn policy() -> Option<u32> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the buffer is a u32 and `size` says so.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Policies\\Microsoft\\Windows NT\\Terminal Services\\Client"),
            w!("fUsbRedirectionEnableMode"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    (read == ERROR_SUCCESS).then_some(value)
}

/// Whether the RemoteFX USB hub filter is installed on the USB class. The Group Policy extension
/// installs it when the policy is applied, so writing the policy's value alone leaves it out.
fn hub_filter_installed() -> bool {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RegGetValueW};
    use windows::core::w;
    let mut buffer = [0u16; 1024];
    let mut size = size_of_val(&buffer) as u32;
    // SAFETY: the buffer is `size` bytes long.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Control\\Class\\{36fc9e60-c465-11cf-8056-444553540000}"),
            w!("UpperFilters"),
            RRF_RT_REG_MULTI_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    read == ERROR_SUCCESS
        && buffer[..size as usize / 2]
            .split(|&c| c == 0)
            .any(|name| String::from_utf16_lossy(name).eq_ignore_ascii_case("TsUsbFlt"))
}

impl UsbSystem for WindowsUsb {
    fn start(&self, events: UsbEvents) -> Box<dyn Send> {
        self.state.lock().unwrap().events = Some(events);
        let session = Box::new(Stop(self.state.clone()));
        match policy() {
            Some(2) if !hub_filter_installed() => warn!(
                "USB: the RemoteFX USB hub filter (TsUsbFlt) is not installed: set the policy \
                 \"Allow RDP redirection of other supported RemoteFX USB devices from this \
                 computer\" with the Group Policy editor, then restart: security keys and smart \
                 card readers stay on this machine"
            ),
            Some(2) => {}
            mode => warn!(
                "USB: Windows lets only some processes take USB devices \
                 (fUsbRedirectionEnableMode {mode:?}, 2 lets every user): \
                 security keys and smart card readers stay on this machine"
            ),
        }
        self.take_remembered();
        session
    }
}

/// Ends the session's redirection when dropped: every device goes back to this machine.
struct Stop(Arc<Mutex<State>>);

impl Drop for Stop {
    fn drop(&mut self) {
        let mut state = self.0.lock().unwrap();
        state.events = None;
        for bridge in state.bridges.drain(..) {
            let _ = bridge.send(Command::Stop);
        }
        state.redirected.clear();
    }
}

/// The device channels' ids, unique in the process: they are the devices' ids too, and each
/// listener opens its own.
static NEXT_CHANNEL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(CONTROL + 1);

enum Command {
    Stop,
    Urbdrc(UrbdrcEvent),
    Submit(u32, u64, Request),
    Cancel(u32, u64),
    /// The device is given back to this machine.
    Release(u32),
}

/// The URBDRC control channel's id; device channels follow.
const CONTROL: u32 = 1;

/// What the in-process server's backends report, read after each message they process.
#[derive(Default)]
struct Reports {
    /// `ADD_VIRTUAL_CHANNEL`s to answer with a device channel.
    channels_wanted: usize,
    announced: Option<DeviceAnnounce>,
    text: Option<DeviceText>,
    completions: VecDeque<(RequestId, CompletionData)>,
}

type Shared = Arc<Mutex<Reports>>;

struct ControlBackend(Shared);

impl UrbdrcControlServerBackend for ControlBackend {
    fn create_device_chan(&mut self) -> ironrdp_pdu::PduResult<()> {
        self.0.lock().unwrap().channels_wanted += 1;
        Ok(())
    }
}

struct DeviceBackend(Shared);

impl UrbdrcDeviceServerBackend for DeviceBackend {
    fn add_device(&mut self, device: DeviceAnnounce) -> ironrdp_pdu::PduResult<()> {
        self.0.lock().unwrap().announced = Some(device);
        Ok(())
    }

    fn device_text(&mut self, device_text: DeviceText) {
        self.0.lock().unwrap().text = Some(device_text);
    }

    fn io_control_completed(
        &mut self,
        _channel_id: u32,
        request_id: RequestId,
        completion: IoControlCompletionResult,
    ) -> ironrdp_pdu::PduResult<()> {
        self.0
            .lock()
            .unwrap()
            .completions
            .push_back((request_id, CompletionData::IoControl(completion)));
        Ok(())
    }

    fn internal_io_control_completed(
        &mut self,
        _channel_id: u32,
        request_id: RequestId,
        completion: IoControlCompletionResult,
    ) -> ironrdp_pdu::PduResult<()> {
        self.0
            .lock()
            .unwrap()
            .completions
            .push_back((request_id, CompletionData::InternalIoControl(completion)));
        Ok(())
    }

    fn transfer_in_completed(
        &mut self,
        _channel_id: u32,
        request_id: RequestId,
        completion: TransferInCompletionResult,
    ) -> ironrdp_pdu::PduResult<()> {
        self.0
            .lock()
            .unwrap()
            .completions
            .push_back((request_id, CompletionData::TransferIn(completion)));
        Ok(())
    }

    fn transfer_out_completed(
        &mut self,
        _channel_id: u32,
        request_id: RequestId,
        completion: TransferOutCompletionResult,
    ) -> ironrdp_pdu::PduResult<()> {
        self.0
            .lock()
            .unwrap()
            .completions
            .push_back((request_id, CompletionData::TransferOut(completion)));
        Ok(())
    }
}

/// What a request of the in-process server was for.
enum Kind {
    Transfer,
    /// Selecting a configuration: its descriptor, kept for later interface selections, none
    /// when unconfiguring.
    Configuration(Option<Vec<u8>>),
    Interface(u8),
    ClearHalt,
    Reset,
}

/// A device channel: IronRDP's client with the device, and the server facing it.
struct Channel {
    client: Box<dyn DvcClientProcessor>,
    server: UrbdrcDeviceServer,
    reports: Shared,
    /// Told to the guest's side once announced and named.
    info: Option<DeviceInfo>,
    speed: Speed,
    ids: (u16, u16),
    /// The server's requests in flight: our op, and what for.
    requests: HashMap<RequestId, (u64, Kind)>,
    ops: HashMap<u64, RequestId>,
    /// The selected configuration: its handle and descriptor, the pipes of its endpoints.
    configuration: Option<(u32, Vec<u8>)>,
    pipes: HashMap<u8, (u8, PipeHandle)>,
}

struct Bridge {
    listener: ironrdp_rdpeusb::client::UrbdrcListener,
    control_client: Option<Box<dyn DvcClientProcessor>>,
    control_server: UrbdrcControlServer,
    control_reports: Shared,
    channels: HashMap<u32, Channel>,
    events: UsbEvents,
    commands: mpsc::Sender<Command>,
    /// Where the devices in the guest are listed, for the menu.
    state: Arc<Mutex<State>>,
    /// Ends once its device is given back.
    single: bool,
    /// A device came: a single listener's job is then done when it goes.
    had_device: bool,
}

/// Encodes IronRDP's messages for the other side.
fn bytes(messages: Vec<DvcMessage>) -> Result<Vec<Vec<u8>>> {
    messages
        .into_iter()
        .map(|m| ironrdp_core::encode_vec(m.as_ref()).map_err(|e| anyhow!("URBDRC message: {e}")))
        .collect()
}

impl Bridge {
    fn new(
        listener: ironrdp_rdpeusb::client::UrbdrcListener,
        events: UsbEvents,
        commands: mpsc::Sender<Command>,
        state: Arc<Mutex<State>>,
        single: bool,
    ) -> Bridge {
        let control_reports = Shared::default();
        Bridge {
            listener,
            control_client: None,
            control_server: UrbdrcControlServer::new(Box::new(ControlBackend(
                control_reports.clone(),
            ))),
            control_reports,
            channels: HashMap::new(),
            events,
            commands,
            state,
            single,
            had_device: false,
        }
    }

    /// A single listener's device went: nothing left to do.
    fn done(&self) -> bool {
        self.single && self.had_device && self.channels.is_empty()
    }

    /// The device is no longer in the guest.
    fn forget(&self, id: u32) {
        self.state.lock().unwrap().redirected.remove(&id);
    }

    fn run(mut self, commands: mpsc::Receiver<Command>) -> Result<()> {
        use ironrdp_dvc::DvcChannelListener as _;
        // The control channel opens: the server starts the capability exchange; once done, the
        // client looks for the devices to redirect.
        self.control_client = Some(
            self.listener
                .create(CONTROL)
                .context("no URBDRC control channel")?,
        );
        let start = self.control_server.start(CONTROL)?;
        self.control_exchange(bytes(start)?)?;
        while let Ok(command) = commands.recv() {
            let result = match command {
                Command::Stop => break,
                Command::Urbdrc(event) => match event.into_current() {
                    Some(kind) => self.urbdrc(kind),
                    None => Ok(()),
                },
                Command::Submit(id, op, request) => self.submit(id, op, request),
                Command::Cancel(id, op) => self.cancel(id, op),
                Command::Release(id) => {
                    self.release(id);
                    Ok(())
                }
            };
            if let Err(e) = result {
                warn!("USB: {e:#}");
            }
            if self.done() {
                break;
            }
        }
        // Stopped (USB turned off, or the session over): each device in the guest leaves it
        // first, as when the user gives it back, or the guest would keep a device that answers
        // nothing, and the server its slot.
        for id in self.channels.keys().copied().collect::<Vec<_>>() {
            if self.channels.get(&id).is_some_and(|c| c.info.is_some()) {
                self.events.left(id);
            }
            self.release(id);
        }
        Ok(())
    }

    fn control_exchange(&mut self, messages: Vec<Vec<u8>>) -> Result<()> {
        let mut queue: VecDeque<(bool, Vec<u8>)> =
            messages.into_iter().map(|m| (true, m)).collect();
        while let Some((to_client, message)) = queue.pop_front() {
            let replies = if to_client {
                let client = self.control_client.as_mut().context("no control client")?;
                client.process(CONTROL, &message)?
            } else {
                self.control_server.process(CONTROL, &message)?
            };
            queue.extend(bytes(replies)?.into_iter().map(|m| (!to_client, m)));
        }
        self.open_channels()
    }

    /// Opens a device channel for each `ADD_VIRTUAL_CHANNEL` the server took.
    fn open_channels(&mut self) -> Result<()> {
        use ironrdp_dvc::DvcChannelListener as _;
        loop {
            {
                let mut reports = self.control_reports.lock().unwrap();
                if reports.channels_wanted == 0 {
                    return Ok(());
                }
                reports.channels_wanted -= 1;
            }
            let id = NEXT_CHANNEL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(client) = self.listener.create(id) else {
                // The device went before its channel.
                continue;
            };
            let reports = Shared::default();
            let completion = InterfaceId::try_from(0x2000_0000 + id)
                .map_err(|e| anyhow!("completion interface: {e}"))?;
            let server =
                UrbdrcDeviceServer::new(Box::new(DeviceBackend(reports.clone())), completion)
                    .map_err(|_| anyhow!("completion interface"))?;
            self.channels.insert(
                id,
                Channel {
                    client,
                    server,
                    reports,
                    info: None,
                    speed: Speed::Full,
                    ids: (0, 0),
                    requests: HashMap::new(),
                    ops: HashMap::new(),
                    configuration: None,
                    pipes: HashMap::new(),
                },
            );
            let channel = self.channels.get_mut(&id).unwrap();
            let mut queue = start_queue(bytes(channel.server.start(id)?)?);
            queue.extend(
                bytes(channel.client.start(id)?)?
                    .into_iter()
                    .map(|m| (false, m)),
            );
            self.exchange(id, queue)?;
        }
    }

    /// Hands messages between a device channel's client and server until both are done.
    fn exchange(&mut self, id: u32, mut queue: VecDeque<(bool, Vec<u8>)>) -> Result<()> {
        let Some(channel) = self.channels.get_mut(&id) else {
            return Ok(());
        };
        while let Some((to_client, message)) = queue.pop_front() {
            let replies = if to_client {
                channel.client.process(id, &message)?
            } else {
                channel.server.process(id, &message)?
            };
            queue.extend(bytes(replies)?.into_iter().map(|m| (!to_client, m)));
        }
        self.reports(id)
    }

    /// Acts on what the channel's server reported.
    fn reports(&mut self, id: u32) -> Result<()> {
        let Some(channel) = self.channels.get_mut(&id) else {
            return Ok(());
        };
        let (announced, text, completions) = {
            let mut reports = channel.reports.lock().unwrap();
            (
                reports.announced.take(),
                reports.text.take(),
                std::mem::take(&mut reports.completions),
            )
        };
        if let Some(device) = announced {
            channel.ids = ids_of(&device.hw_ids);
            channel.speed = if device.usb_device_caps.device_speed.to_u32()
                == DeviceSpeed::HIGH_SPEED.to_u32()
            {
                Speed::High
            } else {
                Speed::Full
            };
            debug!(
                "USB: {} announced ({:?})",
                device.device_instance_id, device.hw_ids
            );
            // Its description, for people, before it is offered.
            let query = channel.server.query_device_text(0, 0x0409)?;
            self.exchange(id, start_queue(bytes(vec![query])?))?;
            return Ok(());
        }
        if let Some(text) = text {
            let name = text.description.trim_end_matches('\0').to_owned();
            let info = DeviceInfo {
                id,
                vendor_id: channel.ids.0,
                product_id: channel.ids.1,
                name,
                speed: channel.speed,
            };
            info!(
                "USB: {:04x}:{:04x} {:?} taken from this machine",
                info.vendor_id, info.product_id, info.name
            );
            channel.info = Some(info.clone());
            self.had_device = true;
            self.state.lock().unwrap().redirected.insert(
                id,
                Redirected {
                    id,
                    vendor_id: info.vendor_id,
                    product_id: info.product_id,
                    name: info.name.clone(),
                },
            );
            self.events.arrived(Box::new(Handle {
                info,
                commands: self.commands.clone(),
            }));
        }
        for (request_id, completion) in completions {
            let Some((op, kind)) = channel.requests.remove(&request_id) else {
                continue;
            };
            channel.ops.remove(&op);
            let done = complete(channel, kind, completion);
            self.events.completed(id, op, done);
        }
        Ok(())
    }

    fn urbdrc(&mut self, event: UrbdrcEventKind) -> Result<()> {
        match event {
            UrbdrcEventKind::AddVirtualChannel { announcement, .. } => {
                let client = self.control_client.as_mut().context("no control client")?;
                let message = client
                    .as_any()
                    .downcast_ref::<UrbdrcControlClient>()
                    .context("not the control client")?
                    .add_virtual_channel()?;
                let message = bytes(vec![message])?;
                announcement.sent();
                // To the server, which asks for the device's channel.
                let replies = self.control_server.process(CONTROL, &message[0])?;
                self.control_exchange(bytes(replies)?)
            }
            UrbdrcEventKind::Completion {
                channel_id,
                request_id,
                completion,
            } => {
                let Some(channel) = self.channels.get_mut(&channel_id) else {
                    return Ok(());
                };
                let Some(client) = channel
                    .client
                    .as_any_mut()
                    .downcast_mut::<UrbdrcDeviceClient>()
                else {
                    return Ok(());
                };
                let message = match completion {
                    CompletionData::IoControl(c) => client.io_ctl_completion(request_id, c),
                    CompletionData::InternalIoControl(c) => {
                        client.internal_io_ctl_completion(request_id, c)
                    }
                    CompletionData::TransferIn(c) => client.transfer_in_completion(request_id, c),
                    CompletionData::TransferOut(c) => client.transfer_out_completion(request_id, c),
                };
                match message {
                    Ok(message) => {
                        let queue = bytes(vec![message])?
                            .into_iter()
                            .map(|m| (false, m))
                            .collect();
                        self.exchange(channel_id, queue)
                    }
                    // A completion for a request no longer pending (a cancelled one).
                    Err(e) => {
                        debug!("USB: completion dropped: {e}");
                        Ok(())
                    }
                }
            }
            UrbdrcEventKind::CloseChannel { channel_id } => {
                if let Some(mut channel) = self.channels.remove(&channel_id) {
                    channel.client.close(channel_id);
                    channel.server.close(channel_id);
                    if channel.info.is_some() {
                        self.forget(channel_id);
                        self.events.left(channel_id);
                    }
                }
                Ok(())
            }
        }
    }

    fn submit(&mut self, id: u32, op: u64, request: Request) -> Result<()> {
        let Some(channel) = self.channels.get_mut(&id) else {
            self.events
                .completed(id, op, Completion::failed(Status::IoError));
            return Ok(());
        };
        let built = build(channel, request);
        let (transfer, kind) = match built {
            Ok(built) => built,
            Err(status) => {
                self.events.completed(id, op, Completion::failed(status));
                return Ok(());
            }
        };
        let sent = match transfer {
            Built::In(p) => channel.server.transfer_in(p),
            Built::Out(p) => channel.server.transfer_out(p),
            Built::IoControl(p) => channel.server.io_control(p),
        };
        let sent = match sent {
            Ok(sent) => sent,
            Err(e) => {
                debug!("USB: request not built: {e}");
                self.events
                    .completed(id, op, Completion::failed(Status::Inval));
                return Ok(());
            }
        };
        channel.requests.insert(sent.request_id, (op, kind));
        channel.ops.insert(op, sent.request_id);
        let queue = bytes(vec![sent.message])?
            .into_iter()
            .map(|m| (true, m))
            .collect();
        self.exchange(id, queue)
    }

    fn cancel(&mut self, id: u32, op: u64) -> Result<()> {
        let Some(channel) = self.channels.get_mut(&id) else {
            return Ok(());
        };
        let Some(&request_id) = channel.ops.get(&op) else {
            return Ok(());
        };
        let message = channel.server.cancel_request(request_id)?;
        let queue = bytes(vec![message])?
            .into_iter()
            .map(|m| (true, m))
            .collect();
        self.exchange(id, queue)
    }

    /// Gives the device back to Windows: the server retracts it, and the client releases its
    /// claim.
    fn release(&mut self, id: u32) {
        let Some(channel) = self.channels.get_mut(&id) else {
            return;
        };
        if let Ok(message) = channel
            .server
            .retract_device(ironrdp_rdpeusb::io::UsbRetractReason::BlockedByPolicy)
            && let Ok(queue) = bytes(vec![message])
        {
            let _ = self.exchange(id, queue.into_iter().map(|m| (true, m)).collect());
        }
        if let Some(mut channel) = self.channels.remove(&id) {
            channel.client.close(id);
            channel.server.close(id);
            self.forget(id);
            info!("USB: device {id} given back to this machine");
        }
    }
}

/// Messages of the server, for the client.
fn start_queue(messages: Vec<Vec<u8>>) -> VecDeque<(bool, Vec<u8>)> {
    messages.into_iter().map(|m| (true, m)).collect()
}

/// The vendor and product ids of `USB\VID_xxxx&PID_yyyy...`.
fn ids_of(hw_ids: &[String]) -> (u16, u16) {
    let field = |id: &str, key: &str| {
        id.to_ascii_uppercase()
            .split(['\\', '&'])
            .find_map(|part| part.strip_prefix(key).map(str::to_owned))
            .and_then(|hex| u16::from_str_radix(&hex, 16).ok())
    };
    hw_ids
        .iter()
        .find_map(|id| Some((field(id, "VID_")?, field(id, "PID_")?)))
        .unwrap_or((0, 0))
}

enum Built {
    In(ironrdp_rdpeusb::io::TransferInPacket),
    Out(ironrdp_rdpeusb::io::TransferOutPacket),
    IoControl(ironrdp_rdpeusb::io::IoControlPacket),
}

impl From<TransferRequest> for Built {
    fn from(request: TransferRequest) -> Built {
        match request {
            TransferRequest::In(p) => Built::In(p),
            TransferRequest::Out(p) => Built::Out(p),
        }
    }
}

/// The server's request for `request`, or the status it fails with at once.
fn build(channel: &Channel, request: Request) -> Result<(Built, Kind), Status> {
    let pipe = |endpoint: u8| {
        channel
            .pipes
            .get(&endpoint)
            .map(|&(_, handle)| handle)
            .ok_or(Status::Stall)
    };
    let invalid = |e: translate::ConversionError| {
        debug!("USB: request not translated: {e}");
        Status::Inval
    };
    Ok(match request {
        Request::Control {
            request_type,
            request,
            value,
            index,
            length,
            data,
        } => {
            let [v0, v1] = value.to_le_bytes();
            let [i0, i1] = index.to_le_bytes();
            let [l0, l1] = length.to_le_bytes();
            let setup = SetupPacket::from_bytes([request_type, request, v0, v1, i0, i1, l0, l1]);
            let built = translate::control_transfer(setup, data).map_err(invalid)?;
            (built.into(), Kind::Transfer)
        }
        Request::Bulk {
            endpoint,
            length,
            data,
        }
        | Request::Interrupt {
            endpoint,
            length,
            data,
        } => {
            let handle = pipe(endpoint)?;
            let endpoint = EndpointAddress::from_raw(endpoint).map_err(|_| Status::Inval)?;
            let built = translate::bulk_or_interrupt(
                handle,
                DataTransferRequest {
                    endpoint,
                    length,
                    data,
                },
            )
            .map_err(invalid)?;
            (built.into(), Kind::Transfer)
        }
        Request::SetConfiguration(configuration) => {
            let raw = configuration.raw.clone();
            let set = ConfigurationDescriptorSet::parse(&raw)
                .and_then(|s| s.validate())
                .map_err(|e| {
                    debug!("USB: configuration descriptor: {e}");
                    Status::Inval
                })?;
            let selections: Vec<InterfaceSelection> = configuration
                .interfaces()
                .into_iter()
                .map(|interface| InterfaceSelection {
                    interface,
                    alternate_setting: 0,
                })
                .collect();
            let built = translate::select_configuration(set, &selections).map_err(invalid)?;
            (Built::In(built), Kind::Configuration(Some(raw)))
        }
        // A select-configuration without a descriptor is the URB for SET_CONFIGURATION(0).
        Request::Unconfigure => (
            Built::In(TransferInPacket {
                ts_urb: TsUrbInPacket {
                    kind: TsUrbInKind::SelectConfig(TsUrbSelectConfig {
                        usbd_ifaces: Vec::new(),
                        desc: None,
                    }),
                    func: UrbFunction::URB_FUNCTION_SELECT_CONFIGURATION,
                },
                output_buffer_size: 0,
            }),
            Kind::Configuration(None),
        ),
        Request::SetAltSetting { interface, alt } => {
            let Some((handle, raw)) = &channel.configuration else {
                return Err(Status::Inval);
            };
            let set = ConfigurationDescriptorSet::parse(raw)
                .and_then(|s| s.validate())
                .map_err(|_| Status::Inval)?;
            let built = translate::select_interface(
                *handle,
                set,
                InterfaceSelection {
                    interface,
                    alternate_setting: alt,
                },
            )
            .map_err(invalid)?;
            (Built::In(built), Kind::Interface(interface))
        }
        Request::ClearHalt { endpoint } => (
            Built::In(translate::reset_pipe_and_clear_stall(pipe(endpoint)?)),
            Kind::ClearHalt,
        ),
        Request::Reset => (Built::IoControl(translate::reset_device()), Kind::Reset),
    })
}

fn status_of(result: UsbResult<()>) -> Status {
    match result {
        Ok(()) => Status::Success,
        Err(UsbError::Cancelled) => Status::Cancelled,
        Err(UsbError::Stall) => Status::Stall,
        Err(UsbError::Timeout) => Status::Timeout,
        Err(UsbError::Overflow) => Status::Babble,
        Err(_) => Status::IoError,
    }
}

/// A transfer's status, from the USBD_STATUS Windows gives: a stalled endpoint fails the
/// request's HRESULT too, which must not hide the stall the guest's driver expects and clears,
/// as a bulk-only disk's after a command it refuses or a short reply.
fn transfer_status(hresult: u32, usbd_status: u32) -> Status {
    const STALL_PID: u32 = 0xc000_0004;
    const DATA_OVERRUN: u32 = 0xc000_0008;
    const BABBLE_DETECTED: u32 = 0xc000_0012;
    const ENDPOINT_HALTED: u32 = 0xc000_0030;
    const TIMEOUT: u32 = 0xc000_6000;
    const CANCELED: u32 = 0xc001_0000;
    let status = match usbd_status {
        0 if hresult & 0x8000_0000 == 0 => Status::Success,
        STALL_PID | ENDPOINT_HALTED => Status::Stall,
        DATA_OVERRUN | BABBLE_DETECTED => Status::Babble,
        TIMEOUT => Status::Timeout,
        CANCELED => Status::Cancelled,
        _ => Status::IoError,
    };
    if status != Status::Success {
        info!("USB: transfer {status:?}: HRESULT {hresult:#010x}, USBD_STATUS {usbd_status:#010x}");
    }
    status
}

/// The device's completion of a request, as the guest's side wants it; keeps the pipes of a
/// configuration or interface selected.
fn complete(channel: &mut Channel, kind: Kind, completion: CompletionData) -> Completion {
    let unreadable = |e: translate::CompletionError| {
        warn!("USB: unreadable completion: {e:?}");
        Completion::failed(Status::IoError)
    };
    match kind {
        Kind::Transfer => {
            let raw = match &completion {
                CompletionData::TransferIn(c) => {
                    Some((c.hresult, c.ts_urb_result.header.usbd_status))
                }
                CompletionData::TransferOut(c) => {
                    Some((c.hresult, c.ts_urb_result.header.usbd_status))
                }
                _ => None,
            };
            match translate::transfer_completion(completion) {
                Ok(done) => Completion {
                    status: raw.map_or(status_of(done.status), |(hresult, usbd_status)| {
                        transfer_status(hresult, usbd_status)
                    }),
                    length: done.actual_length,
                    data: done.data,
                },
                Err(e) => unreadable(e),
            }
        }
        Kind::Configuration(raw) => match translate::select_configuration_completion(completion) {
            Ok(Ok(result)) => {
                channel.pipes = result
                    .interface
                    .iter()
                    .flat_map(|i| {
                        i.pipes
                            .iter()
                            .map(move |p| (p.endpoint_address, (i.interface_number, p.pipe_handle)))
                    })
                    .collect();
                channel.configuration = raw.map(|raw| (result.config_handle, raw));
                Completion::failed(Status::Success)
            }
            Ok(Err(e)) => Completion::failed(status_of(Err(e))),
            Err(e) => unreadable(e),
        },
        Kind::Interface(interface) => match translate::select_interface_completion(completion) {
            Ok(Ok(result)) => {
                channel.pipes.retain(|_, (owner, _)| *owner != interface);
                for p in &result.interface.pipes {
                    channel
                        .pipes
                        .insert(p.endpoint_address, (interface, p.pipe_handle));
                }
                Completion::failed(Status::Success)
            }
            Ok(Err(e)) => Completion::failed(status_of(Err(e))),
            Err(e) => unreadable(e),
        },
        Kind::ClearHalt => match translate::pipe_request_completion(completion) {
            Ok(result) => Completion::failed(status_of(result)),
            Err(e) => unreadable(e),
        },
        Kind::Reset => match translate::reset_device_completion(completion) {
            Ok(result) => Completion::failed(status_of(result)),
            Err(e) => unreadable(e),
        },
    }
}

/// A device the bridge holds for the guest; dropping it gives it back.
struct Handle {
    info: DeviceInfo,
    commands: mpsc::Sender<Command>,
}

impl UsbDevice for Handle {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn submit(&mut self, op: u64, request: Request) {
        let _ = self
            .commands
            .send(Command::Submit(self.info.id, op, request));
    }

    fn cancel(&mut self, op: u64) {
        let _ = self.commands.send(Command::Cancel(self.info.id, op));
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Release(self.info.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stall_is_told_as_such() {
        // What Windows gives for a stalled bulk endpoint: a failed HRESULT, USBD_STATUS_STALL_PID.
        assert_eq!(transfer_status(0x8007_001f, 0xc000_0004), Status::Stall);
        assert_eq!(transfer_status(0x8007_001f, 0xc000_0030), Status::Stall);
        assert_eq!(transfer_status(0, 0), Status::Success);
        assert_eq!(transfer_status(0x8007_001f, 0), Status::IoError);
        assert_eq!(transfer_status(0x8007_001f, 0xc000_0011), Status::IoError);
    }

    #[test]
    fn this_machine_keeps_its_mouse_keyboard_and_bluetooth() {
        // A wireless keyboard and mouse receiver (Logitech).
        let receiver = [(3, 1, 1), (3, 1, 2), (3, 0, 0)];
        assert!(!redirectable(0x046d, 0, &receiver));
        // A keyboard alone.
        assert!(!redirectable(0x046d, 0, &[(3, 1, 1)]));
        // A Bluetooth adapter, by its device class or its interfaces.
        assert!(!redirectable(0x8087, 0xe0, &[]));
        assert!(!redirectable(0x8087, 0, &[(0xe0, 1, 1)]));
        // A hub.
        assert!(!redirectable(0x05e3, 9, &[(9, 0, 0)]));
        // A webcam (video and its microphone), a headset (audio and its buttons).
        assert!(!redirectable(
            0x046d,
            0xef,
            &[(0x0e, 1, 0), (0x0e, 2, 0), (1, 1, 0)]
        ));
        assert!(!redirectable(0x046d, 0, &[(1, 1, 0), (1, 2, 0), (3, 0, 0)]));
    }

    /// Lists this machine's devices the menu would offer, without taking any.
    #[test]
    #[ignore = "this machine's devices"]
    fn this_machine_s_candidates() {
        for c in candidates() {
            println!(
                "{:04x}:{:04x} {:?} {}",
                c.vendor_id, c.product_id, c.name, c.instance_id
            );
        }
    }

    #[test]
    fn security_keys_and_storage_are_offered() {
        // A YubiKey: its OTP keyboard, FIDO, CCID.
        let yubikey = [(3, 1, 1), (3, 0, 0), (0x0b, 0, 0)];
        assert!(redirectable(0x1050, 0, &yubikey));
        // A YubiKey in OTP+FIDO alone: known by its vendor.
        assert!(redirectable(0x1050, 0, &[(3, 1, 1), (3, 0, 0)]));
        // A FIDO key without a keyboard.
        assert!(redirectable(0x32a3, 0, &[(3, 0, 0)]));
        // A keyboard with a smart card reader.
        assert!(redirectable(0x04e6, 0, &[(3, 1, 1), (0x0b, 0, 0)]));
        // A USB stick.
        assert!(redirectable(0xffff, 0, &[(8, 6, 0x50)]));
    }

    #[test]
    fn hardware_ids_give_the_device_s_ids() {
        assert_eq!(
            ids_of(&[
                "USB\\VID_1050&PID_0407&REV_0543".into(),
                "USB\\VID_1050&PID_0407".into()
            ]),
            (0x1050, 0x0407)
        );
        assert_eq!(ids_of(&["nothing".into()]), (0, 0));
    }
}
