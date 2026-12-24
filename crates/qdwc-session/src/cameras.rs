// SPDX-License-Identifier: GPL-3.0-only

//! The client's cameras, redirected to the guest as mstsc does, captured with Media
//! Foundation.
//!
//! Each camera is announced with every size and frame rate it captures natively (4K included)
//! and its controls (DirectShow's camera control and video processing amplifier, renumbered as
//! MS-RDPECAM numbers them). Started, a source reader converts what the camera sends (MJPEG,
//! YUY2...) to NV12 at the asked size and rate, and each frame goes to the camera's track.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use log::{debug, info, warn};
use qdwc_core::cameras::{Camera, CameraSystem, Capture, Control, Format, Frames};
use windows::Media::Capture::{
    MediaCapture, MediaCaptureInitializationSettings, MediaCaptureSharingMode, StreamingCaptureMode,
};
use windows::Media::Devices::{MediaDeviceControl, VideoDeviceController};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaSource, IMFSourceReader,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR,
    MF_VERSION, MFCreateAttributes, MFCreateDeviceSource, MFCreateMediaType,
    MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video, MFSTARTUP_LITE,
    MFStartup, MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_RGB24, MFVideoFormat_RGB32,
    MFVideoFormat_YUY2,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, HSTRING, Interface, PWSTR};

/// The stream a source reader reads.
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// MS-RDPECAM's controls, by (set, property): set 1 CameraControl (exposure, focus, pan, roll,
/// tilt, zoom), set 2 VideoProcAmp (backlight compensation, brightness, contrast, hue, white
/// balance). See `device_control`.
const CONTROLS: [(u32, u32); 11] = [
    (1, 1),
    (1, 2),
    (1, 3),
    (1, 4),
    (1, 5),
    (1, 6),
    (2, 1),
    (2, 2),
    (2, 3),
    (2, 4),
    (2, 5),
];
/// MS-RDPECAM's modes, and capability bits.
const MANUAL: u32 = 1;
const AUTO: u32 = 2;

fn com() {
    // SAFETY: joining the multithreaded apartment; a thread already in one stays there.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// A media source shared with the thread that reads it.
struct Source(IMFMediaSource);
// SAFETY: Media Foundation's sources are free-threaded.
unsafe impl Send for Source {}
unsafe impl Sync for Source {}

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: shutting down a source we opened, once.
        let _ = unsafe { self.0.Shutdown() };
    }
}

/// The client's cameras.
pub struct LocalCameras {
    listed: Mutex<Listed>,
    /// One rescan at a time: two would each add a camera plugged in.
    rescanning: Mutex<()>,
    /// The sources of the cameras streaming.
    open: Arc<Mutex<HashMap<u32, Arc<Source>>>>,
    /// The cameras whose controls the guest changed: their exclusive MediaCapture, kept.
    controlling: Mutex<HashMap<u32, SendCapture>>,
}

struct SendCapture(MediaCapture);
// SAFETY: WinRT's MediaCapture is agile.
unsafe impl Send for SendCapture {}

/// The cameras listed, each with the id it keeps while plugged in.
#[derive(Default)]
struct Listed {
    cameras: Vec<Camera>,
    /// The device each camera opens from, by id.
    links: HashMap<u32, String>,
    /// The devices that are no camera to share (infrared ones), not opened again.
    left_out: HashSet<String>,
    /// The id of the next camera plugged in: an id is never given to another camera.
    next: u32,
}

/// What a device is, once opened.
enum Described {
    Camera(Camera),
    LeftOut,
}

impl LocalCameras {
    /// The cameras of this machine with what they can send; `None` without any.
    pub fn new() -> Option<Self> {
        com();
        // SAFETY: plain startup.
        if unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.is_err() {
            return None;
        }
        let local = Self {
            listed: Mutex::new(Listed {
                next: 1,
                ..Listed::default()
            }),
            rescanning: Mutex::default(),
            open: Arc::default(),
            controlling: Mutex::default(),
        };
        local.rescan();
        let any = !local.listed.lock().unwrap().cameras.is_empty();
        any.then_some(local)
    }

    /// Lists the cameras again: those plugged in since are opened and added, those unplugged
    /// removed. The others keep their id, and are not opened again, whether streaming or not.
    pub fn rescan(&self) {
        let _one = self.rescanning.lock().unwrap();
        let devices = devices();
        let known: HashSet<String> = {
            let listed = self.listed.lock().unwrap();
            listed
                .links
                .values()
                .chain(&listed.left_out)
                .cloned()
                .collect()
        };
        // Opened unlocked: listing cameras meanwhile takes those known.
        let new: Vec<(String, Option<Described>)> = devices
            .iter()
            .filter(|(_, link)| !known.contains(link))
            .map(|(name, link)| (link.clone(), describe(name, link)))
            .collect();
        let plugged: HashSet<&String> = devices.iter().map(|(_, link)| link).collect();
        let mut listed = self.listed.lock().unwrap();
        let gone: Vec<u32> = listed
            .links
            .iter()
            .filter(|(_, link)| !plugged.contains(link))
            .map(|(&id, _)| id)
            .collect();
        for id in gone {
            listed.links.remove(&id);
            listed.cameras.retain(|c| c.id != id);
            self.controlling.lock().unwrap().remove(&id);
            info!("camera {id} unplugged");
        }
        listed.left_out.retain(|link| plugged.contains(link));
        for (link, described) in new {
            match described {
                Some(Described::Camera(mut camera)) => {
                    camera.id = listed.next;
                    listed.next += 1;
                    listed.links.insert(camera.id, link);
                    listed.cameras.push(camera);
                }
                Some(Described::LeftOut) => {
                    listed.left_out.insert(link);
                }
                // Not opened (busy, say): tried again at the next rescan.
                None => {}
            }
        }
    }

    /// The device camera `id` opens from.
    fn link(&self, id: u32) -> Option<String> {
        self.listed.lock().unwrap().links.get(&id).cloned()
    }
}

/// The camera at `link`, its formats and controls read; `None` when not opened.
fn describe(name: &str, link: &str) -> Option<Described> {
    let source = match open(link) {
        Ok(s) => s,
        Err(e) => {
            warn!("camera {name:?} not opened: {e}");
            return None;
        }
    };
    let formats = formats(&source.0);
    drop(source);
    if formats.is_empty() {
        // An infrared camera (Windows Hello) and the like: nothing a call can show.
        debug!("camera {name:?}: no colour format, left out");
        return Some(Described::LeftOut);
    }
    info!(
        "camera {name:?}: {} formats, the largest {}x{}",
        formats.len(),
        formats[0].width,
        formats[0].height
    );
    Some(Described::Camera(Camera {
        id: 0,
        name: name.to_owned(),
        controls: controls(link),
        formats,
    }))
}

/// The video capture devices: name and symbolic link.
fn devices() -> Vec<(String, String)> {
    let mut found = Vec::new();
    // SAFETY: the activation array is taken over and freed; strings are freed after reading.
    unsafe {
        let mut attributes: Option<IMFAttributes> = None;
        if MFCreateAttributes(&mut attributes, 1).is_err() {
            return found;
        }
        let Some(attributes) = attributes else {
            return found;
        };
        if attributes
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .is_err()
        {
            return found;
        }
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        if MFEnumDeviceSources(&attributes, &mut list, &mut count).is_err() || list.is_null() {
            return found;
        }
        let string = |a: &IMFActivate, key| {
            let mut text = PWSTR::null();
            let mut length = 0;
            a.GetAllocatedString(key, &mut text, &mut length).ok()?;
            let value = text.to_string().ok();
            CoTaskMemFree(Some(text.0.cast()));
            value
        };
        for i in 0..count as usize {
            if let Some(activate) = (*list.add(i)).take()
                && let (Some(name), Some(link)) = (
                    string(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME),
                    string(
                        &activate,
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                    ),
                )
            {
                found.push((name, link));
            }
        }
        CoTaskMemFree(Some(list.cast()));
    }
    found
}

/// Opens the camera at `link`.
fn open(link: &str) -> windows::core::Result<Source> {
    // SAFETY: plain creations with valid attributes.
    unsafe {
        let mut attributes: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attributes, 2)?;
        let attributes = attributes.ok_or(windows::core::Error::empty())?;
        attributes.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        attributes.SetString(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
            &HSTRING::from(link),
        )?;
        Ok(Source(MFCreateDeviceSource(&attributes)?))
    }
}

/// A source reader over `source`, converting to NV12 when asked.
fn reader(source: &IMFMediaSource) -> windows::core::Result<IMFSourceReader> {
    // SAFETY: plain creations with valid attributes.
    unsafe {
        let mut attributes: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or(windows::core::Error::empty())?;
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        MFCreateSourceReaderFromMediaSource(source, &attributes)
    }
}

/// The sizes and frame rates the camera captures in colour, largest first, each once.
fn formats(source: &IMFMediaSource) -> Vec<Format> {
    let colour = [
        MFVideoFormat_NV12,
        MFVideoFormat_YUY2,
        MFVideoFormat_MJPG,
        MFVideoFormat_RGB24,
        MFVideoFormat_RGB32,
    ];
    let Ok(reader) = reader(source) else {
        return Vec::new();
    };
    let mut formats: Vec<Format> = Vec::new();
    // SAFETY: queries on the reader's native types.
    unsafe {
        for i in 0.. {
            let Ok(native) = reader.GetNativeMediaType(VIDEO, i) else {
                break;
            };
            let Ok(subtype) = native.GetGUID(&MF_MT_SUBTYPE) else {
                continue;
            };
            if !colour.contains(&subtype) {
                continue;
            }
            let size = native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let rate = native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            let format = Format {
                width: (size >> 32) as u32,
                height: size as u32,
                fps_numerator: (rate >> 32) as u32,
                fps_denominator: (rate as u32).max(1),
            };
            if format.width > 0 && format.height > 0 && !formats.contains(&format) {
                formats.push(format);
            }
        }
    }
    let fps = |f: &Format| f64::from(f.fps_numerator) / f64::from(f.fps_denominator);
    formats.sort_by(|a, b| {
        (b.width * b.height)
            .cmp(&(a.width * a.height))
            .then(fps(b).total_cmp(&fps(a)))
    });
    formats
}

/// A MediaCapture on the camera at `link`, for its controls: shared and read-only to read
/// them, exclusive to change them (Windows 11's camera frame server offers them only this
/// way: neither DirectShow's interfaces nor the driver's properties are reachable).
fn media_capture(link: &str, exclusive: bool) -> windows::core::Result<MediaCapture> {
    let settings = MediaCaptureInitializationSettings::new()?;
    settings.SetVideoDeviceId(&HSTRING::from(link))?;
    settings.SetStreamingCaptureMode(StreamingCaptureMode::Video)?;
    settings.SetSharingMode(if exclusive {
        MediaCaptureSharingMode::ExclusiveControl
    } else {
        MediaCaptureSharingMode::SharedReadOnly
    })?;
    let capture = MediaCapture::new()?;
    capture.InitializeWithSettingsAsync(&settings)?.join()?;
    Ok(capture)
}

/// MS-RDPECAM's control (set, property) on the camera's controller.
fn device_control(
    c: &VideoDeviceController,
    set: u32,
    property: u32,
) -> Option<MediaDeviceControl> {
    match (set, property) {
        (1, 1) => c.Exposure(),
        (1, 2) => c.Focus(),
        (1, 3) => c.Pan(),
        (1, 4) => c.Roll(),
        (1, 5) => c.Tilt(),
        (1, 6) => c.Zoom(),
        (2, 1) => c.BacklightCompensation(),
        (2, 2) => c.Brightness(),
        (2, 3) => c.Contrast(),
        (2, 4) => c.Hue(),
        (2, 5) => c.WhiteBalance(),
        _ => return None,
    }
    .ok()
}

/// A control's mode and value now: auto (2) or manual (1).
fn read_control(control: &MediaDeviceControl) -> Option<(u32, i32)> {
    let mut value = 0.0;
    if !control.TryGetValue(&mut value).ok()? {
        return None;
    }
    let mut auto = false;
    let auto = control.TryGetAuto(&mut auto).unwrap_or(false) && auto;
    Some((if auto { AUTO } else { MANUAL }, value.round() as i32))
}

/// The camera's controls, with their ranges and values now.
fn controls(link: &str) -> Vec<Control> {
    let capture = match media_capture(link, false) {
        Ok(c) => c,
        Err(e) => {
            debug!("camera controls not read: {e}");
            return Vec::new();
        }
    };
    let Ok(controller) = capture.VideoDeviceController() else {
        return Vec::new();
    };
    let found = CONTROLS
        .iter()
        .filter_map(|&(set, property)| {
            let control = device_control(&controller, set, property)?;
            let caps = control.Capabilities().ok()?;
            if !caps.Supported().ok()? {
                return None;
            }
            let (mode, value) = read_control(&control)?;
            let auto = caps.AutoModeSupported().unwrap_or(false);
            Some(Control {
                set,
                property,
                capabilities: MANUAL | if auto { AUTO } else { 0 },
                min: caps.Min().ok()?.round() as i32,
                max: caps.Max().ok()?.round() as i32,
                step: (caps.Step().ok()?.round() as i32).max(1),
                default: caps.Default().ok()?.round() as i32,
                mode,
                value,
            })
        })
        .collect();
    let _ = capture.Close();
    found
}

/// A camera streaming: its reading thread stops when this goes.
struct Streaming {
    id: u32,
    stop: Arc<AtomicBool>,
    open: Arc<Mutex<HashMap<u32, Arc<Source>>>>,
}

impl Capture for Streaming {}

impl Drop for Streaming {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.open.lock().unwrap().remove(&self.id);
    }
}

/// The client's cameras as the settings share them: none while they are off, and not even
/// opened to be listed until the user turns them on. Listed once some are found: a search that
/// found none (no camera plugged in yet, or one busy) is made again at the next need.
#[derive(Default)]
pub struct SharedCameras(Mutex<Option<Arc<LocalCameras>>>);

impl SharedCameras {
    fn local(&self) -> Option<Arc<LocalCameras>> {
        if !crate::settings::current().cameras {
            return None;
        }
        let mut local = self.0.lock().unwrap();
        if local.is_none() {
            *local = LocalCameras::new().map(Arc::new);
            if local.is_none() {
                info!("no camera redirected");
            }
        }
        local.clone()
    }
}

impl CameraSystem for SharedCameras {
    fn cameras(&self) -> Vec<Camera> {
        self.local().map(|l| l.cameras()).unwrap_or_default()
    }

    fn rescan(&self) {
        // Made just now when there was none.
        let existed = crate::settings::current().cameras && self.0.lock().unwrap().is_some();
        if let Some(local) = self.local()
            && existed
        {
            local.rescan();
        }
    }

    fn start(&self, id: u32, format: &Format, frames: Frames) -> Result<Box<dyn Capture>, String> {
        self.local()
            .ok_or("cameras turned off in the settings")?
            .start(id, format, frames)
    }

    fn set_control(
        &self,
        id: u32,
        set: u32,
        property: u32,
        mode: u32,
        value: i32,
    ) -> Option<(u32, i32)> {
        self.local()?.set_control(id, set, property, mode, value)
    }
}

impl CameraSystem for LocalCameras {
    fn cameras(&self) -> Vec<Camera> {
        self.listed.lock().unwrap().cameras.clone()
    }

    fn rescan(&self) {
        LocalCameras::rescan(self);
    }

    fn start(&self, id: u32, format: &Format, frames: Frames) -> Result<Box<dyn Capture>, String> {
        com();
        let link = self.link(id).ok_or("no such camera")?;
        let (source, reader) = streaming(&link, format)?;
        let source = Arc::new(source);
        let stop = Arc::new(AtomicBool::new(false));
        self.open.lock().unwrap().insert(id, source.clone());
        let (running, size) = (stop.clone(), (format.width, format.height));
        let reading = SendReader(reader);
        std::thread::Builder::new()
            .name(format!("camera-{id}"))
            .spawn(move || {
                com();
                let reader = reading;
                read(&reader.0, size, &frames, &running);
                drop(source);
            })
            .map_err(|e| e.to_string())?;
        Ok(Box::new(Streaming {
            id,
            stop,
            open: self.open.clone(),
        }))
    }

    fn set_control(
        &self,
        id: u32,
        set: u32,
        property: u32,
        mode: u32,
        value: i32,
    ) -> Option<(u32, i32)> {
        let link = self.link(id)?;
        let mut controlling = self.controlling.lock().unwrap();
        let capture = match controlling.entry(id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => match media_capture(&link, true) {
                Ok(c) => e.insert(SendCapture(c)),
                Err(err) => {
                    warn!("camera {id}: controls not taken: {err}");
                    return None;
                }
            },
        };
        let controller = capture.0.VideoDeviceController().ok()?;
        let control = device_control(&controller, set, property)?;
        let done = if mode == AUTO {
            control.TrySetAuto(true).unwrap_or(false)
        } else {
            let _ = control.TrySetAuto(false);
            control.TrySetValue(f64::from(value)).unwrap_or(false)
        };
        let now = read_control(&control);
        info!(
            "camera {id}: control {set}.{property} asked mode {mode} value {value}: {}, now {now:?}",
            if done { "set" } else { "refused" }
        );
        now
    }
}

struct SendReader(IMFSourceReader);
// SAFETY: a source reader in synchronous mode may be used from another thread, one at a time.
unsafe impl Send for SendReader {}

/// Sets the reader to the camera's native type of `format`, and its output to NV12 at that
/// size.
fn choose(reader: &IMFSourceReader, format: &Format) -> windows::core::Result<()> {
    let wanted_size = (u64::from(format.width) << 32) | u64::from(format.height);
    let wanted_rate = (u64::from(format.fps_numerator) << 32) | u64::from(format.fps_denominator);
    // SAFETY: queries and settings on the reader's types.
    unsafe {
        // Of the camera's types at that size and rate, the least to convert: NV12, then YUY2,
        // then the others; MJPEG last, its decoder (often a hardware one) may not start.
        let rank = |subtype: GUID| match subtype {
            s if s == MFVideoFormat_NV12 => 0,
            s if s == MFVideoFormat_YUY2 => 1,
            s if s == MFVideoFormat_MJPG => 3,
            _ => 2,
        };
        let mut best: Option<(u32, windows::Win32::Media::MediaFoundation::IMFMediaType)> = None;
        for i in 0.. {
            let Ok(native) = reader.GetNativeMediaType(VIDEO, i) else {
                break;
            };
            if native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0) == wanted_size
                && native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0) == wanted_rate
            {
                let r = rank(native.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default());
                if best.as_ref().is_none_or(|(b, _)| r < *b) {
                    best = Some((r, native));
                }
            }
        }
        if let Some((_, native)) = &best {
            debug!(
                "camera format {}x{}: native {:?}",
                format.width,
                format.height,
                native.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default()
            );
            reader.SetCurrentMediaType(VIDEO, None, native)?;
        }
        let output = MFCreateMediaType()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        output.SetUINT64(&MF_MT_FRAME_SIZE, wanted_size)?;
        reader.SetCurrentMediaType(VIDEO, None, &output)?;
    }
    Ok(())
}

/// The camera at `link` opened in `format`, its first frame read. Just after another reading
/// of the camera (the controls are read when the cameras are listed), Windows' camera frame
/// server refuses to stream for a second or so ("lack of hardware resources"): tried again
/// then.
fn streaming(link: &str, format: &Format) -> Result<(Source, IMFSourceReader), String> {
    const BUSY: windows::core::HRESULT = windows::core::HRESULT(0xC00D3704_u32 as i32);
    let mut tries = 0;
    loop {
        let source = open(link).map_err(|e| e.to_string())?;
        let reader = reader(&source.0).map_err(|e| e.to_string())?;
        choose(&reader, format).map_err(|e| format!("format not taken: {e}"))?;
        match first_frame(&reader) {
            Ok(()) => return Ok((source, reader)),
            Err(e) if e.code() == BUSY && tries < 5 => {
                tries += 1;
                debug!("camera busy, tried again ({tries})");
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Reads until the camera gives a frame: the first reads may be stream ticks, without one.
fn first_frame(reader: &IMFSourceReader) -> windows::core::Result<()> {
    for _ in 0..30 {
        let (mut flags, mut sample) = (0u32, None);
        // SAFETY: a synchronous read with valid out-pointers.
        unsafe { reader.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))? };
        if sample.is_some() {
            return Ok(());
        }
    }
    Err(windows::core::Error::empty())
}

/// Reads frames until `stop`, handing them to `frames`.
fn read(reader: &IMFSourceReader, (width, height): (u32, u32), frames: &Frames, stop: &AtomicBool) {
    let mut count = 0u64;
    while !stop.load(Ordering::Relaxed) {
        let mut flags = 0u32;
        let mut sample = None;
        // SAFETY: a synchronous read with valid out-pointers.
        if let Err(e) =
            unsafe { reader.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample)) }
        {
            warn!("camera read failed: {e}");
            break;
        }
        // Ended or failed, the stream gives no frame anymore, each read returning at once.
        let over = (MF_SOURCE_READERF_ENDOFSTREAM.0 | MF_SOURCE_READERF_ERROR.0) as u32;
        if flags & over != 0 {
            warn!("camera stream over (flags {flags:#x})");
            break;
        }
        let Some(sample) = sample else {
            continue; // a gap or a format change
        };
        // SAFETY: the buffer is locked while its bytes are read.
        unsafe {
            let Ok(buffer) = sample.ConvertToContiguousBuffer() else {
                continue;
            };
            if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
                let (mut scan0, mut pitch) = (std::ptr::null_mut(), 0i32);
                if two_d.Lock2D(&mut scan0, &mut pitch).is_ok() {
                    let pitch = pitch.unsigned_abs();
                    let y = std::slice::from_raw_parts(scan0, (pitch * height) as usize);
                    let uv = std::slice::from_raw_parts(
                        scan0.add((pitch * height) as usize),
                        (pitch * height.div_ceil(2)) as usize,
                    );
                    frames.nv12(width, height, (y, pitch), (uv, pitch));
                    let _ = two_d.Unlock2D();
                    count += 1;
                    continue;
                }
            }
            let (mut data, mut length) = (std::ptr::null_mut(), 0u32);
            if buffer.Lock(&mut data, None, Some(&mut length)).is_ok() {
                let need = (width * height + width * height.div_ceil(2)) as usize;
                if length as usize >= need {
                    let bytes = std::slice::from_raw_parts(data, need);
                    let (y, uv) = bytes.split_at((width * height) as usize);
                    frames.nv12(width, height, (y, width), (uv, width));
                    count += 1;
                }
                let _ = buffer.Unlock();
            }
        }
    }
    info!("camera stopped after {count} frames");
}

#[cfg(test)]
mod probe {
    use super::*;

    /// Lists the cameras with their formats and controls: run by hand.
    #[test]
    #[ignore = "opens the cameras"]
    fn list_cameras() {
        let _ = env_logger::builder().is_test(true).try_init();
        let cameras = LocalCameras::new().expect("no camera");
        for c in cameras.cameras() {
            eprintln!("{} {:?}: {} formats", c.id, c.name, c.formats.len());
            for f in &c.formats {
                eprintln!(
                    "  {}x{} {}/{}",
                    f.width, f.height, f.fps_numerator, f.fps_denominator
                );
            }
            for k in &c.controls {
                eprintln!(
                    "  control {}.{}: {}..{} step {} default {} value {} mode {} caps {}",
                    k.set,
                    k.property,
                    k.min,
                    k.max,
                    k.step,
                    k.default,
                    k.value,
                    k.mode,
                    k.capabilities
                );
            }
        }
    }

    /// Changes the brightness while the camera streams, reads it back, puts it back: run by
    /// hand.
    #[test]
    #[ignore = "opens the cameras"]
    fn set_brightness_while_streaming() {
        let _ = env_logger::builder().is_test(true).try_init();
        let cameras = LocalCameras::new().expect("no camera");
        let camera = cameras.cameras().remove(0);
        let brightness = camera
            .controls
            .iter()
            .find(|c| (c.set, c.property) == (2, 2))
            .copied()
            .expect("no brightness");
        eprintln!("brightness {brightness:?}");
        // Streaming meanwhile, as when the guest uses the camera, right after the listing.
        let _streaming = streaming(&cameras.link(camera.id).unwrap(), &camera.formats[4]).unwrap();
        let wanted = (brightness.value + brightness.step * 10).min(brightness.max);
        let set = cameras.set_control(camera.id, 2, 2, MANUAL, wanted);
        eprintln!("set {wanted}: now {set:?}");
        assert_eq!(set, Some((MANUAL, wanted)));
        let back = cameras.set_control(camera.id, 2, 2, brightness.mode, brightness.value);
        eprintln!("put back: {back:?}");
    }

    /// A frame's bytes, as the camera gives them.
    fn grab(reader: &IMFSourceReader) -> Vec<u8> {
        for _ in 0..60 {
            let (mut flags, mut sample) = (0u32, None);
            unsafe {
                reader
                    .ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))
                    .unwrap();
                let Some(sample) = sample else { continue };
                let buffer = sample.ConvertToContiguousBuffer().unwrap();
                let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
                buffer.Lock(&mut data, None, Some(&mut len)).unwrap();
                let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
                buffer.Unlock().unwrap();
                return bytes;
            }
        }
        panic!("no frame");
    }

    /// The mean absolute difference between two frames' luma.
    fn differ(a: &[u8], b: &[u8]) -> f64 {
        let n = (1280 * 720).min(a.len()).min(b.len());
        a[..n]
            .iter()
            .zip(&b[..n])
            .map(|(x, y)| x.abs_diff(*y) as f64)
            .sum::<f64>()
            / n as f64
    }

    /// Pan and tilt, with and without zoom: whether the picture moves. Run by hand.
    #[test]
    #[ignore = "opens the cameras"]
    fn pan_and_tilt() {
        let _ = env_logger::builder().is_test(true).try_init();
        let cameras = LocalCameras::new().expect("no camera");
        let camera = cameras.cameras().remove(0);
        let (_source, reader) =
            streaming(&cameras.link(camera.id).unwrap(), &camera.formats[4]).unwrap();
        let settle = |r: &IMFSourceReader| {
            for _ in 0..20 {
                grab(r);
            }
            grab(r)
        };
        let still = (settle(&reader), settle(&reader));
        eprintln!("noise: {:.2}", differ(&still.0, &still.1));
        for zoom in [100, 200] {
            eprintln!(
                "zoom {zoom}: {:?}",
                cameras.set_control(camera.id, 1, 6, MANUAL, zoom)
            );
            for (name, property) in [("pan", 3), ("tilt", 5)] {
                let before = settle(&reader);
                let set = cameras.set_control(camera.id, 1, property, MANUAL, 10);
                let after = settle(&reader);
                eprintln!("  {name} 10: {set:?}, moved {:.2}", differ(&before, &after));
                cameras.set_control(camera.id, 1, property, MANUAL, 0);
            }
        }
        cameras.set_control(camera.id, 1, 6, MANUAL, 100);
    }
}
