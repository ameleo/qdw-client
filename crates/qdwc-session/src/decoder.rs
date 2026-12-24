// SPDX-License-Identifier: GPL-3.0-only

//! Hardware video decoding with Media Foundation.
//!
//! libwebrtc's pass-through decoder hands over complete access units (AV1 temporal units, VP9
//! frames, HEVC access units in Annex B); a Media Foundation decoder (the system's AV1, VP9 and
//! HEVC decoders, which decode on the GPU through DXVA) turns them into NV12 textures (AYUV for
//! HEVC in 4:4:4) on the device the window draws with, so a
//! picture never goes through the CPU. Only decoders able to use a Direct3D 11 device are taken:
//! a codec without one is left to libwebrtc's software decoder.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use libwebrtc::video_frame::EncodedVideoCodec;
use log::{debug, info, warn};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_AYUV;
use windows::Win32::Media::MediaFoundation::{
    D3D12_VIDEO_DECODE_PROFILE_HEVC_MAIN_444, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager,
    IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_VERSION, MFCreateDXGIDeviceManager, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_LITE, MFStartup,
    MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_AV1,
    MFVideoFormat_AYUV, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoFormat_VP90,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, Interface, PWSTR};

/// The layout of a decoded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// 4:2:0: luma, then interleaved chroma at half size.
    Nv12,
    /// 4:4:4, one packed plane: V, U, Y, A in each pixel (read as R, G, B, A).
    Ayuv,
}

/// A decoded picture: a slice of the decoder's texture, kept by its sample until drawn.
pub struct Decoded {
    pub texture: ID3D11Texture2D,
    pub subresource: u32,
    pub layout: Layout,
    pub width: u32,
    pub height: u32,
    _sample: IMFSample,
}

// SAFETY: Media Foundation's samples and Direct3D's resources are free-threaded; the device is
// multithread protected.
unsafe impl Send for Decoded {}

fn subtype(codec: EncodedVideoCodec) -> Option<GUID> {
    match codec {
        EncodedVideoCodec::AV1 => Some(MFVideoFormat_AV1),
        EncodedVideoCodec::VP9 => Some(MFVideoFormat_VP90),
        // The HEVC Video Extensions' decoder: Annex B in, its parameter sets in band.
        EncodedVideoCodec::H265 => Some(MFVideoFormat_HEVC),
        _ => None,
    }
}

fn startup() -> Result<()> {
    static STARTED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    STARTED
        // SAFETY: plain startup, once per process.
        .get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|e| e.to_string()))
        .clone()
        .map_err(|e| anyhow!("Media Foundation not started: {e}"))
}

/// The system's decoders for `codec`, best first.
fn decoders(codec: EncodedVideoCodec) -> Result<Vec<IMFActivate>> {
    startup()?;
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec).context("codec not decoded by Media Foundation")?,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: valid in and out pointers; the array is taken over and freed below.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        let found = (0..count as usize)
            .filter_map(|i| (*list.add(i)).take())
            .collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(found)
    }
}

fn name(activate: &IMFActivate) -> String {
    let mut text = PWSTR::null();
    let mut length = 0;
    // SAFETY: the string is allocated for us and freed after reading.
    unsafe {
        if activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut length)
            .is_err()
        {
            return "unnamed decoder".into();
        }
        let name = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0.cast()));
        name
    }
}

/// The first system decoder for `codec` that decodes on a Direct3D 11 device, made, and its
/// name. Whether a decoder can is known once it is made.
fn d3d11_decoder(codec: EncodedVideoCodec) -> Result<(IMFTransform, String)> {
    let list = decoders(codec)?;
    if list.is_empty() {
        bail!("no system decoder");
    }
    for activate in list {
        // SAFETY: COM calls on the activation object and the transform it makes.
        unsafe {
            let Ok(transform) = activate.ActivateObject::<IMFTransform>() else {
                continue;
            };
            let aware = transform
                .GetAttributes()
                .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE))
                .unwrap_or(0)
                != 0;
            if aware {
                return Ok((transform, name(&activate)));
            }
            debug!(
                "{codec:?}: {} cannot decode on Direct3D 11",
                name(&activate)
            );
            let _ = activate.ShutdownObject();
        }
    }
    bail!("no system decoder for Direct3D 11")
}

/// What the hardware decodes: the codecs for the pass-through decoder, and those of them it
/// decodes in 4:4:4 too.
#[derive(Debug, Clone, Default)]
pub struct Hardware {
    pub codecs: Vec<EncodedVideoCodec>,
    pub full_chroma: Vec<EncodedVideoCodec>,
}

/// The codecs a Media Foundation decoder decodes on a Direct3D 11 device, for the pass-through
/// decoder; the others stay with libwebrtc. HEVC has no software decoder in libwebrtc: without
/// the system's (the HEVC Video Extensions), the client does not offer it, and its 4:4:4 profile
/// only where the GPU decodes it (DXVA's HEVC Main 4:4:4, into AYUV).
pub fn hardware_codecs() -> Hardware {
    let codecs: Vec<_> = [
        EncodedVideoCodec::AV1,
        EncodedVideoCodec::VP9,
        EncodedVideoCodec::H265,
    ]
    .into_iter()
    .filter(|&codec| match d3d11_decoder(codec) {
        Ok((_, name)) => {
            info!("{codec:?}: decoded by {name}");
            true
        }
        Err(e) => {
            info!("{codec:?}: decoded by libwebrtc in software ({e:#})");
            false
        }
    })
    .collect();
    let mut full_chroma = Vec::new();
    if codecs.contains(&EncodedVideoCodec::H265) {
        match hevc_444_on_gpu() {
            Ok(true) => {
                info!("H265 4:4:4: decoded on the GPU");
                full_chroma.push(EncodedVideoCodec::H265);
            }
            Ok(false) => info!("H265 4:4:4: not decoded by this GPU, not offered"),
            Err(e) => info!("H265 4:4:4: not offered ({e:#})"),
        }
    }
    Hardware {
        codecs,
        full_chroma,
    }
}

/// Whether the GPU decodes HEVC Main 4:4:4 into AYUV.
fn hevc_444_on_gpu() -> Result<bool> {
    let (device, _) = crate::renderer::shared_device()?;
    let video = device.cast::<ID3D11VideoDevice>()?;
    // SAFETY: plain queries of the video device.
    unsafe {
        let profile = D3D12_VIDEO_DECODE_PROFILE_HEVC_MAIN_444;
        let listed = (0..video.GetVideoDecoderProfileCount())
            .filter_map(|i| video.GetVideoDecoderProfile(i).ok())
            .any(|p| p == profile);
        Ok(listed
            && video
                .CheckVideoDecoderFormat(&profile, DXGI_FORMAT_AYUV)?
                .as_bool())
    }
}

/// Whether the keyframe of `codec` is coded in 4:4:4 and decoded as such (HEVC into AYUV);
/// `None` when it says nothing of it.
fn full_chroma(codec: EncodedVideoCodec, keyframe: &[u8]) -> Option<bool> {
    match codec {
        EncodedVideoCodec::H265 => {
            qdwc_core::bitstream::hevc_sps(keyframe).map(|sps| sps.chroma_format == 3)
        }
        _ => None,
    }
}

/// The picture size a keyframe of `codec` gives.
fn picture_size(codec: EncodedVideoCodec, keyframe: &[u8]) -> Option<(u32, u32)> {
    match codec {
        EncodedVideoCodec::AV1 => qdwc_core::bitstream::av1_max_frame_size(keyframe),
        EncodedVideoCodec::VP9 => qdwc_core::bitstream::vp9_keyframe_size(keyframe),
        EncodedVideoCodec::H265 => {
            qdwc_core::bitstream::hevc_sps(keyframe).map(|sps| (sps.width, sps.height))
        }
        _ => None,
    }
}

/// The size of the picture of sample time `time`, among `sizes` (each from a keyframe's
/// time on, in time order); the sizes of older keyframes, of no use any more, are dropped.
fn visible_at(sizes: &mut Vec<(i64, (u32, u32))>, time: i64) -> (u32, u32) {
    let Some(at) = sizes.iter().rposition(|&(from, _)| from <= time) else {
        // Older than any keyframe known: the oldest size is the closest.
        return sizes.first().map_or((0, 0), |&(_, size)| size);
    };
    sizes.drain(..at);
    sizes[0].1
}

/// How long the access units of each guest screen took in the hardware decoder, from the unit
/// handed to it to its picture out, since the last [`take_decode_times`]: the sum, the count and
/// the longest.
static DECODE_TIMES: Mutex<Vec<(Duration, u32, Duration)>> = Mutex::new(Vec::new());

fn record_decode_time(screen: usize, took: Duration) {
    let mut times = DECODE_TIMES.lock().unwrap();
    if times.len() <= screen {
        times.resize(screen + 1, (Duration::ZERO, 0, Duration::ZERO));
    }
    let (sum, count, max) = &mut times[screen];
    *sum += took;
    *count += 1;
    *max = (*max).max(took);
}

/// Each guest screen's decoding time since the last call: the mean and the longest, `None` for a
/// screen nothing was decoded for in hardware.
pub fn take_decode_times() -> Vec<Option<(Duration, Duration)>> {
    std::mem::take(&mut *DECODE_TIMES.lock().unwrap())
        .into_iter()
        .map(|(sum, count, max)| (count > 0).then(|| (sum / count, max)))
        .collect()
}

/// No system decoder decodes the codec on a Direct3D 11 device: the stream is for libwebrtc's
/// software decoder, if it has one.
#[derive(Debug)]
struct NoDecoder;

impl std::fmt::Display for NoDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no hardware decoder")
    }
}

/// One stream's decoder, on its own thread.
pub struct Decoder {
    units: mpsc::Sender<(Vec<u8>, bool)>,
    /// The access units sent and not yet taken by the decoder's thread.
    pending: Arc<AtomicUsize>,
    /// Set when the decoder fell behind: its thread drops the units until the next keyframe.
    skipping: Arc<AtomicBool>,
    /// The keyframes sent.
    keyframes: Arc<AtomicU64>,
    /// The keyframe after which the stream failed, counted as `keyframes` (0: none): it stays
    /// failed until a later one is sent. A failure the thread meets in units older than the last
    /// keyframe sent is thus none any more.
    failed_at: Arc<AtomicU64>,
    device: SendDevice,
}

/// The most access units waiting for a decoder that falls behind (half a second at 60 frames
/// a second): beyond, the stream waits for a keyframe instead of growing late without end.
pub const MAX_PENDING: usize = 30;

impl Decoder {
    /// Starts decoding `codec` on `device`; pictures go to `picture`. An access unit that
    /// cannot be decoded fails the stream until the next keyframe (see [`Self::failed`]), and
    /// `unsupported` is called when the system has no decoder for it at all.
    pub fn start(
        codec: EncodedVideoCodec,
        screen: usize,
        device: ID3D11Device,
        mut picture: impl FnMut(Decoded) + Send + 'static,
        mut unsupported: impl FnMut() + Send + 'static,
    ) -> Self {
        let (units, received) = mpsc::channel::<(Vec<u8>, bool)>();
        let ours = SendDevice(device.clone());
        let device = SendDevice(device);
        let pending = Arc::new(AtomicUsize::new(0));
        let taken = pending.clone();
        let skipping = Arc::new(AtomicBool::new(false));
        let skip = skipping.clone();
        let keyframes = Arc::new(AtomicU64::new(0));
        let failed_at = Arc::new(AtomicU64::new(0));
        let fail = failed_at.clone();
        let _ = std::thread::Builder::new()
            .name("video-decoder".into())
            .spawn(move || {
                let device = device;
                let mut session: Option<Session> = None;
                let mut time = 0i64;
                // The keyframes taken: a failure is after the last of them.
                let mut keyframes_taken = 0u64;
                let mut failed = |e: &anyhow::Error, keyframes_taken: u64| {
                    fail.fetch_max(keyframes_taken, Ordering::Relaxed);
                    // Only for want of a decoder does the stream leave the hardware: any other
                    // failure (a lost device, a decoder refusing a size) is tried again at the
                    // next keyframe.
                    if e.downcast_ref::<NoDecoder>().is_some() {
                        unsupported();
                    }
                };
                while let Ok((unit, keyframe)) = received.recv() {
                    taken.fetch_sub(1, Ordering::Relaxed);
                    if keyframe {
                        keyframes_taken += 1;
                    }
                    // Fallen behind: what waits is late, the stream goes on from its keyframe.
                    if keyframe {
                        skip.store(false, Ordering::Relaxed);
                    } else if skip.load(Ordering::Relaxed) {
                        continue;
                    }
                    if session.is_none() {
                        if !keyframe {
                            continue;
                        }
                        match Session::new(codec, screen, &device.0, &unit) {
                            Ok(s) => session = Some(s),
                            Err(e) => {
                                warn!("{codec:?} decoder not made: {e:#}");
                                failed(&e, keyframes_taken);
                                continue;
                            }
                        }
                    }
                    // HEVC from 4:2:0 to 4:4:4 or back: the decoder is set up again for the
                    // other output.
                    if keyframe
                        && let Some(s) = session.as_ref()
                        && full_chroma(codec, &unit)
                            .is_some_and(|full| full != (s.layout == Layout::Ayuv))
                    {
                        session = None;
                        match Session::new(codec, screen, &device.0, &unit) {
                            Ok(s) => session = Some(s),
                            Err(e) => {
                                warn!("{codec:?} decoder not made: {e:#}");
                                failed(&e, keyframes_taken);
                                continue;
                            }
                        }
                    }
                    let Some(s) = session.as_mut() else { continue };
                    time += 166_667;
                    if keyframe && let Some(size) = picture_size(codec, &unit) {
                        s.visible.push((time, size));
                    }
                    if let Err(e) = s.decode(&unit, time, &mut picture) {
                        warn!("{codec:?} access unit not decoded: {e:#}");
                        // Start over from the next keyframe.
                        session = None;
                        failed(&e, keyframes_taken);
                    }
                }
                debug!("{codec:?} decoder stopped");
            });
        Self {
            units,
            pending,
            skipping,
            keyframes,
            failed_at,
            device: ours,
        }
    }

    pub fn decode(&self, unit: &[u8], keyframe: bool) {
        if keyframe {
            self.keyframes.fetch_add(1, Ordering::Relaxed);
        }
        self.pending.fetch_add(1, Ordering::Relaxed);
        if self.units.send((unit.to_vec(), keyframe)).is_err() {
            self.pending.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Whether more than [`MAX_PENDING`] access units wait for the decoder, not counting those
    /// it drops after [`Self::skip_to_keyframe`].
    pub fn behind(&self) -> bool {
        !self.skipping.load(Ordering::Relaxed) && self.pending.load(Ordering::Relaxed) > MAX_PENDING
    }

    /// Drops the access units waiting, and those to come, until the next keyframe: after
    /// falling behind, the stream starts again from the first keyframe, without the late
    /// units before it making it fall behind once more. The stream fails until then.
    pub fn skip_to_keyframe(&self) {
        self.skipping.store(true, Ordering::Relaxed);
        self.failed_at
            .fetch_max(self.keyframes.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// Whether the stream failed since the last keyframe sent: its deltas are of no use until
    /// the next one.
    pub fn failed(&self) -> bool {
        let at = self.failed_at.load(Ordering::Relaxed);
        at != 0 && at == self.keyframes.load(Ordering::Relaxed)
    }

    /// Whether the system removed the device this decodes on: a new decoder is then due.
    pub fn lost(&self) -> bool {
        crate::renderer::removed(&self.device.0).is_err()
    }
}

struct SendDevice(ID3D11Device);
// SAFETY: the device is multithread protected (see `Session::new`).
unsafe impl Send for SendDevice {}

/// A Media Foundation decoder set up for one stream.
struct Session {
    transform: IMFTransform,
    _manager: IMFDXGIDeviceManager,
    /// The size of the decoder's pictures, from its output type: aligned (to 16 pixels, often)
    /// beyond the picture, the margin holding nothing.
    size: (u32, u32),
    /// What the decoder is to make: NV12, or AYUV for HEVC in 4:4:4.
    layout: Layout,
    /// What it makes now: NV12 while a 4:4:4 stream waits for the decoder to offer AYUV, which
    /// it does once it read the stream's parameter sets.
    output: Layout,
    /// The guest screen it decodes, for its decoding times.
    screen: usize,
    /// When each access unit still in the decoder went in, by sample time, oldest first.
    inputs: VecDeque<(i64, Instant)>,
    /// The picture's own sizes, read in keyframes: each from the sample time of its keyframe
    /// on, so that pictures of the old size still in the decoder keep theirs.
    visible: Vec<(i64, (u32, u32))>,
}

impl Session {
    /// A decoder for `codec`, set up from its first keyframe.
    fn new(
        codec: EncodedVideoCodec,
        screen: usize,
        device: &ID3D11Device,
        keyframe: &[u8],
    ) -> Result<Self> {
        // The decoders want the picture size up front: read in the keyframe.
        let (width, height) =
            picture_size(codec, keyframe).context("no picture size in the keyframe")?;
        let layout = if full_chroma(codec, keyframe) == Some(true) {
            Layout::Ayuv
        } else {
            Layout::Nv12
        };
        let (transform, name) = d3d11_decoder(codec).map_err(|e| e.context(NoDecoder))?;
        // SAFETY: COM calls on objects we own, with valid arguments.
        unsafe {
            let attributes = transform.GetAttributes()?;
            attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
            // The decoder and the window share the device: its calls must be serialised.
            let _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("no device manager")?;
            manager.ResetDevice(device, token)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype(codec).context("codec")?)?;
            input.SetUINT64(
                &MF_MT_FRAME_SIZE,
                (u64::from(width) << 32) | u64::from(height),
            )?;
            transform.SetInputType(0, &input, 0)?;
            let mut session = Self {
                transform,
                _manager: manager,
                size: (0, 0),
                layout,
                output: Layout::Nv12,
                screen,
                inputs: VecDeque::new(),
                visible: vec![(i64::MIN, (width, height))],
            };
            session.set_output()?;
            session
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            session
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            info!("{codec:?}: hardware decoding with {name}, {layout:?}");
            Ok(session)
        }
    }

    /// Picks the session's layout (NV12, or AYUV) among the output types the decoder offers.
    /// A decoder offers AYUV only once it read a 4:4:4 stream's parameter sets: until then NV12
    /// is taken, a picture with its colour subsampled, and AYUV when it comes (see
    /// [`Self::upgrade`]).
    fn set_output(&mut self) -> Result<()> {
        let offered = self.offered()?;
        let take = |layout: Layout| {
            let subtype = match layout {
                Layout::Nv12 => MFVideoFormat_NV12,
                Layout::Ayuv => MFVideoFormat_AYUV,
            };
            offered
                .iter()
                .find(|(s, _)| *s == subtype)
                .map(|(_, t)| (layout, t.clone()))
        };
        let Some((layout, chosen)) = take(self.layout).or_else(|| take(Layout::Nv12)) else {
            bail!(
                "the decoder offers no {:?} output (it offers {})",
                self.layout,
                fourccs(&offered)
            );
        };
        if layout != self.layout {
            debug!(
                "the decoder offers no {:?} yet ({}): {layout:?} meanwhile",
                self.layout,
                fourccs(&offered)
            );
        }
        // SAFETY: COM calls on our transform with a type it offered.
        unsafe {
            self.transform.SetOutputType(0, &chosen, 0)?;
            let packed = chosen.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            self.size = ((packed >> 32) as u32, packed as u32);
        }
        self.output = layout;
        Ok(())
    }

    /// The output types the decoder offers now, with their subtypes.
    fn offered(&self) -> Result<Vec<(GUID, IMFMediaType)>> {
        let mut offered = Vec::new();
        // SAFETY: COM calls on our transform.
        unsafe {
            for index in 0.. {
                let Ok(t): Result<IMFMediaType, _> =
                    self.transform.GetOutputAvailableType(0, index)
                else {
                    break;
                };
                offered.push((t.GetGUID(&MF_MT_SUBTYPE)?, t));
            }
        }
        Ok(offered)
    }

    /// A 4:4:4 stream still decoded into NV12: AYUV as soon as the decoder offers it.
    fn upgrade(&mut self) -> Result<()> {
        if self.output == self.layout {
            return Ok(());
        }
        if self
            .offered()?
            .iter()
            .any(|(s, _)| *s == MFVideoFormat_AYUV)
        {
            self.set_output()?;
            info!("decoder output now {:?}", self.output);
        }
        Ok(())
    }

    fn decode(&mut self, unit: &[u8], time: i64, picture: &mut impl FnMut(Decoded)) -> Result<()> {
        // SAFETY: COM calls on our transform; the buffer is locked while written.
        unsafe {
            let buffer = MFCreateMemoryBuffer(unit.len() as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(unit.as_ptr(), data, unit.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(unit.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            // A decoder that drops a unit leaves its time behind: a few seconds' worth at most.
            if self.inputs.len() >= 256 {
                self.inputs.pop_front();
            }
            self.inputs.push_back((time, Instant::now()));
            loop {
                match self.transform.ProcessInput(0, &sample, 0) {
                    Ok(()) => break,
                    // Pictures to take first.
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {
                        if self.drain(picture)? == 0 {
                            bail!("the decoder takes no input and gives no output");
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            self.drain(picture)?;
        }
        Ok(())
    }

    /// Takes every picture the decoder has ready; how many.
    fn drain(&mut self, picture: &mut impl FnMut(Decoded)) -> Result<usize> {
        let mut count = 0;
        // SAFETY: COM calls on our transform; the output sample is taken over.
        unsafe {
            let info = self.transform.GetOutputStreamInfo(0)?;
            if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                bail!("the decoder does not provide its samples (no Direct3D output)");
            }
            loop {
                let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
                let mut status = 0;
                let result = self.transform.ProcessOutput(0, &mut output, &mut status);
                let sample = std::mem::ManuallyDrop::take(&mut output[0].pSample);
                drop(std::mem::ManuallyDrop::take(&mut output[0].pEvents));
                match result {
                    Ok(()) => {
                        let sample = sample.context("no output sample")?;
                        let decoded = self.decoded(sample)?;
                        picture(decoded);
                        count += 1;
                        self.upgrade()?;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(count),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.set_output()?;
                        debug!("decoder output now {}x{}", self.size.0, self.size.1);
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }

    fn decoded(&mut self, sample: IMFSample) -> Result<Decoded> {
        // SAFETY: COM calls on the decoder's sample and its Direct3D buffer.
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?.cast::<IMFDXGIBuffer>()?;
            let mut texture: *mut core::ffi::c_void = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut texture)?;
            let texture = ID3D11Texture2D::from_raw(texture);
            // The picture, without the decoder's alignment margin, at the size of its keyframe.
            let time = sample.GetSampleTime().unwrap_or(i64::MAX);
            // From the unit in to its picture out. The unit of the same sample time, units older
            // than it having left no picture; a decoder that stamps its pictures itself gives
            // them in the order the units went in (no B-frames): the oldest unit then.
            let unit = match self.inputs.iter().position(|&(went_in, _)| went_in == time) {
                Some(at) => {
                    let unit = self.inputs[at];
                    self.inputs.drain(..=at);
                    Some(unit)
                }
                None => self.inputs.pop_front(),
            };
            if let Some((_, went_in)) = unit {
                record_decode_time(self.screen, went_in.elapsed());
            }
            let (w, h) = match visible_at(&mut self.visible, time) {
                (0, _) | (_, 0) => self.size,
                (w, h) => (w.min(self.size.0), h.min(self.size.1)),
            };
            Ok(Decoded {
                texture,
                subresource: buffer.GetSubresourceIndex()?,
                layout: self.output,
                width: w,
                height: h,
                _sample: sample,
            })
        }
    }
}

/// The four-character codes of the offered subtypes ("NV12, AYUV"), for the log.
fn fourccs(offered: &[(GUID, IMFMediaType)]) -> String {
    offered
        .iter()
        .map(|(s, _)| {
            String::from_utf8_lossy(&s.data1.to_le_bytes())
                .trim_end_matches('\0')
                .to_string()
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::visible_at;

    #[test]
    fn a_picture_keeps_the_size_of_its_keyframe() {
        let mut sizes = vec![(i64::MIN, (2560, 1440))];
        assert_eq!(visible_at(&mut sizes, 10), (2560, 1440));
        // A smaller keyframe at 30: a picture of 20 still in the decoder keeps the old size.
        sizes.push((30, (1280, 720)));
        assert_eq!(visible_at(&mut sizes, 20), (2560, 1440));
        assert_eq!(visible_at(&mut sizes, 30), (1280, 720));
        assert_eq!(sizes, vec![(30, (1280, 720))]);
        assert_eq!(visible_at(&mut sizes, 40), (1280, 720));
        assert_eq!(visible_at(&mut sizes, 0), (1280, 720));
    }
}
