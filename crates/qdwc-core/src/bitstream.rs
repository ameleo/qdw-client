// SPDX-License-Identifier: GPL-3.0-only

//! Reads what the session needs from the encoded access units themselves, without decoding: the
//! profile (hence the chroma format) and the picture size of VP9, AV1 and HEVC. libwebrtc does not
//! always know the size of a passed-through frame (never for AV1), so this is the reference.

/// Reads bits most significant first, as VP9, AV1 and HEVC headers are written.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let bit = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(bit))
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0u32, |v, _| Some((v << 1) | self.bit()?))
    }

    fn flag(&mut self) -> Option<bool> {
        self.bit().map(|b| b == 1)
    }

    /// AV1 `uvlc()`. The bit that ends the leading zeros is read whatever their count, or the
    /// fields after would be read one bit off.
    fn uvlc(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while !self.flag()? {
            leading_zeros = leading_zeros.saturating_add(1);
        }
        if leading_zeros >= 32 {
            return Some(u32::MAX);
        }
        Some(self.bits(leading_zeros)? + ((1u32 << leading_zeros) - 1))
    }

    /// HEVC `ue(v)`, unsigned Exp-Golomb (H.265 9.2). No syntax element read here needs more
    /// than 31 leading zeros: more is a broken stream.
    fn ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while !self.flag()? {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        Some(self.bits(leading_zeros)? + ((1u32 << leading_zeros) - 1))
    }
}

/// Profile of a VP9 frame (0: 4:2:0 8-bit, 1: 4:4:4 8-bit, 2 and 3: their 10/12-bit versions),
/// from the first byte of its uncompressed header; `None` if it is not a VP9 frame.
pub fn vp9_profile(unit: &[u8]) -> Option<u8> {
    let &b = unit.first()?;
    if b >> 6 != 2 {
        return None; // frame_marker
    }
    let low = (b >> 5) & 1;
    let high = (b >> 4) & 1;
    Some((high << 1) | low)
}

/// Picture size of a VP9 keyframe, from its uncompressed header; `None` for other frames.
pub fn vp9_keyframe_size(unit: &[u8]) -> Option<(u32, u32)> {
    let mut r = Bits::new(unit);
    if r.bits(2)? != 2 {
        return None; // frame_marker
    }
    let profile = r.bit()? | (r.bit()? << 1);
    if profile == 3 {
        r.bit()?; // reserved_zero
    }
    if r.flag()? {
        return None; // show_existing_frame
    }
    if r.bit()? != 0 {
        return None; // frame_type: not a keyframe
    }
    r.bit()?; // show_frame
    r.bit()?; // error_resilient_mode
    if r.bits(24)? != 0x49_83_42 {
        return None; // frame_sync_code
    }
    // color_config
    if profile >= 2 {
        r.bit()?; // ten_or_twelve_bit
    }
    const CS_RGB: u32 = 7;
    if r.bits(3)? != CS_RGB {
        r.bit()?; // color_range
        if profile == 1 || profile == 3 {
            r.bits(3)?; // subsampling_x, subsampling_y, reserved_zero
        }
    } else if profile == 1 || profile == 3 {
        r.bit()?; // reserved_zero
    }
    let width = r.bits(16)? + 1;
    let height = r.bits(16)? + 1;
    Some((width, height))
}

/// The payload of the first sequence header OBU in an AV1 temporal unit; most delta frames
/// have none.
fn av1_sequence_header(mut unit: &[u8]) -> Option<&[u8]> {
    const OBU_SEQUENCE_HEADER: u8 = 1;
    while let Some(&header) = unit.first() {
        let obu_type = (header >> 3) & 0xf;
        let has_extension = header & 0b100 != 0;
        let has_size = header & 0b10 != 0;
        let mut pos = 1 + usize::from(has_extension);
        let size = if has_size {
            let mut size = 0usize;
            for i in 0..8 {
                let byte = *unit.get(pos)?;
                pos += 1;
                size |= usize::from(byte & 0x7f) << (7 * i);
                if byte & 0x80 == 0 {
                    break;
                }
            }
            size
        } else {
            unit.len().checked_sub(pos)?
        };
        let end = pos.checked_add(size)?;
        if obu_type == OBU_SEQUENCE_HEADER {
            return unit.get(pos..end.min(unit.len()));
        }
        unit = unit.get(end..)?;
    }
    None
}

/// `seq_profile` of the first sequence header in an AV1 temporal unit (0 Main: 4:2:0, 1 High:
/// 4:4:4, 2 Professional); `None` if there is none, which is the case of most delta frames.
pub fn av1_seq_profile(unit: &[u8]) -> Option<u8> {
    av1_sequence_header(unit)?.first().map(|b| b >> 5)
}

/// Largest picture size of the stream (`max_frame_width`, `max_frame_height`), from the first
/// sequence header in an AV1 temporal unit; a desktop stream codes every frame at that size.
pub fn av1_max_frame_size(unit: &[u8]) -> Option<(u32, u32)> {
    let mut r = Bits::new(av1_sequence_header(unit)?);
    r.bits(3)?; // seq_profile
    r.bit()?; // still_picture
    if r.flag()? {
        r.bits(5)?; // reduced_still_picture_header: seq_level_idx[0]
    } else {
        let mut buffer_delay_length = 0;
        let decoder_model_info_present;
        if r.flag()? {
            // timing_info
            r.bits(32)?; // num_units_in_display_tick
            r.bits(32)?; // time_scale
            if r.flag()? {
                r.uvlc()?; // num_ticks_per_picture_minus_1
            }
            decoder_model_info_present = r.flag()?;
            if decoder_model_info_present {
                buffer_delay_length = r.bits(5)? + 1;
                r.bits(32)?; // num_units_in_decoding_tick
                r.bits(5)?; // buffer_removal_time_length_minus_1
                r.bits(5)?; // frame_presentation_time_length_minus_1
            }
        } else {
            decoder_model_info_present = false;
        }
        let initial_display_delay_present = r.flag()?;
        let operating_points = r.bits(5)? + 1;
        for _ in 0..operating_points {
            r.bits(12)?; // operating_point_idc
            if r.bits(5)? > 7 {
                r.bit()?; // seq_tier
            }
            if decoder_model_info_present && r.flag()? {
                r.bits(buffer_delay_length)?; // decoder_buffer_delay
                r.bits(buffer_delay_length)?; // encoder_buffer_delay
                r.bit()?; // low_delay_mode_flag
            }
            if initial_display_delay_present && r.flag()? {
                r.bits(4)?; // initial_display_delay_minus_1
            }
        }
    }
    let width_bits = r.bits(4)? + 1;
    let height_bits = r.bits(4)? + 1;
    let width = r.bits(width_bits)? + 1;
    let height = r.bits(height_bits)? + 1;
    Some((width, height))
}

/// What an HEVC sequence parameter set says of the pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HevcSps {
    /// `general_profile_idc`: 1 Main, 2 Main 10, 4 format range extensions (4:4:4).
    pub profile: u8,
    /// `chroma_format_idc`: 1 for 4:2:0, 3 for 4:4:4.
    pub chroma_format: u32,
    /// The picture size, its conformance window cropped (1920x1080 of a 1920x1088 coding).
    pub width: u32,
    pub height: u32,
}

/// The payload of the first sequence parameter set (NAL unit type 33) in an HEVC access unit in
/// Annex B, its emulation prevention bytes taken out; most delta frames have none.
fn hevc_sps_payload(unit: &[u8]) -> Option<Vec<u8>> {
    const SPS_NUT: u8 = 33;
    let starts: Vec<usize> = unit
        .windows(3)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 1])
        .map(|(i, _)| i + 3)
        .collect();
    for (n, &start) in starts.iter().enumerate() {
        if (unit.get(start)? >> 1) & 0x3f != SPS_NUT {
            continue;
        }
        // Up to the next start code; a four-byte one leaves a zero, which ends any payload.
        let end = starts.get(n + 1).map_or(unit.len(), |&next| next - 3);
        // After the two bytes of the NAL unit header.
        let nal = unit.get(start + 2..end)?;
        let mut payload = Vec::with_capacity(nal.len());
        let mut zeros = 0;
        for &b in nal {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            payload.push(b);
        }
        return Some(payload);
    }
    None
}

/// The first sequence parameter set in an HEVC access unit in Annex B (H.265 7.3.2.2); `None`
/// if there is none, which is the case of most delta frames.
pub fn hevc_sps(unit: &[u8]) -> Option<HevcSps> {
    let payload = hevc_sps_payload(unit)?;
    let mut r = Bits::new(&payload);
    r.bits(4)?; // sps_video_parameter_set_id
    let sub_layers = r.bits(3)? as usize; // sps_max_sub_layers_minus1
    r.bit()?; // sps_temporal_id_nesting_flag
    // profile_tier_level(1, sps_max_sub_layers_minus1), 7.3.3
    r.bits(2)?; // general_profile_space
    r.bit()?; // general_tier_flag
    let profile = r.bits(5)? as u8;
    r.bits(32)?; // general_profile_compatibility_flag[32]
    r.bits(4)?; // progressive, interlaced, non-packed, frame-only
    r.bits(32)?;
    r.bits(11)?; // the 43 bits of constraint flags
    r.bit()?; // general_inbld_flag or reserved
    r.bits(8)?; // general_level_idc
    let mut present = [(false, false); 8];
    for p in present.iter_mut().take(sub_layers) {
        *p = (r.flag()?, r.flag()?); // sub_layer_profile_present, sub_layer_level_present
    }
    if sub_layers > 0 {
        for _ in sub_layers..8 {
            r.bits(2)?; // reserved_zero_2bits
        }
    }
    for &(profile_present, level_present) in present.iter().take(sub_layers) {
        if profile_present {
            // The sub-layer's profile: 88 bits, as the general one's.
            r.bits(32)?;
            r.bits(32)?;
            r.bits(24)?;
        }
        if level_present {
            r.bits(8)?; // sub_layer_level_idc
        }
    }
    r.ue()?; // sps_seq_parameter_set_id
    let chroma_format = r.ue()?;
    if chroma_format == 3 {
        r.bit()?; // separate_colour_plane_flag
    }
    let mut width = r.ue()?; // pic_width_in_luma_samples
    let mut height = r.ue()?; // pic_height_in_luma_samples
    if r.flag()? {
        // conformance_window_flag: offsets in chroma samples (SubWidthC, SubHeightC, 6.2)
        let (sub_width, sub_height) = match chroma_format {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        let (left, right, top, bottom) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
        let horizontal = left.checked_add(right)?.checked_mul(sub_width)?;
        let vertical = top.checked_add(bottom)?.checked_mul(sub_height)?;
        width = width.checked_sub(horizontal)?;
        height = height.checked_sub(vertical)?;
    }
    if width == 0 || height == 0 {
        return None;
    }
    Some(HevcSps {
        profile,
        chroma_format,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes bits most significant first, to build headers in tests.
    #[derive(Default)]
    struct Writer {
        bytes: Vec<u8>,
        bits: usize,
    }

    impl Writer {
        fn put(&mut self, value: u32, n: u32) -> &mut Self {
            for i in (0..n).rev() {
                if self.bits.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                let bit = ((value >> i) & 1) as u8;
                *self.bytes.last_mut().unwrap() |= bit << (7 - self.bits % 8);
                self.bits += 1;
            }
            self
        }
    }

    #[test]
    fn uvlc_reads_its_ending_bit_past_32_leading_zeros() {
        let mut w = Writer::default();
        // 2^32 - 1: 32 zeros and the ending 1; then 1 (0, 1, 0) and a marker bit.
        w.put(0, 16).put(0, 16).put(1, 1).put(0b010, 3).put(1, 1);
        let mut r = Bits::new(&w.bytes);
        assert_eq!(r.uvlc(), Some(u32::MAX));
        assert_eq!(r.uvlc(), Some(1));
        assert_eq!(r.bit(), Some(1));
        // Leading zeros up to the end of the data: no value.
        assert_eq!(Bits::new(&[0, 0, 0, 0, 0]).uvlc(), None);
    }

    #[test]
    fn vp9_profiles() {
        assert_eq!(vp9_profile(&[0b1000_0000]), Some(0));
        assert_eq!(vp9_profile(&[0b1010_0000]), Some(1));
        assert_eq!(vp9_profile(&[0b1001_0000]), Some(2));
        assert_eq!(vp9_profile(&[0b0010_0000]), None);
        assert_eq!(vp9_profile(&[]), None);
    }

    #[test]
    fn vp9_keyframe_sizes() {
        // Profile 1 (4:4:4) keyframe, 3440x1440, BT.709.
        let mut w = Writer::default();
        w.put(2, 2).put(1, 1).put(0, 1); // frame_marker, profile 1
        w.put(0, 1).put(0, 1).put(1, 1).put(0, 1); // existing, keyframe, show, resilient
        w.put(0x49_83_42, 24);
        w.put(2, 3).put(0, 1).put(0, 3); // BT.709, studio range, 4:4:4, reserved
        w.put(3439, 16).put(1439, 16);
        assert_eq!(vp9_keyframe_size(&w.bytes), Some((3440, 1440)));
        assert_eq!(vp9_profile(&w.bytes), Some(1));

        // A delta frame has no size.
        let mut d = Writer::default();
        d.put(2, 2).put(0, 2).put(0, 1).put(1, 1).put(0, 22);
        assert_eq!(vp9_keyframe_size(&d.bytes), None);
    }

    /// A temporal delimiter, then a sequence header OBU around `payload`.
    fn av1_unit(payload: &[u8]) -> Vec<u8> {
        let mut unit = vec![0x12, 0x00, 0x0a, payload.len() as u8];
        unit.extend_from_slice(payload);
        unit
    }

    #[test]
    fn av1_sequence_headers() {
        // Main profile, no timing info, one operating point at level 5.1, 3440x1440.
        let mut w = Writer::default();
        w.put(0, 3).put(0, 1).put(0, 1); // seq_profile, still_picture, reduced header
        w.put(0, 1).put(0, 1).put(0, 5); // timing info, initial display delay, 1 point
        w.put(0, 12).put(13, 5).put(0, 1); // operating_point_idc, seq_level_idx 5.1, seq_tier
        w.put(11, 4).put(10, 4); // 12 and 11 bits
        w.put(3439, 12).put(1439, 11);
        let unit = av1_unit(&w.bytes);
        assert_eq!(av1_seq_profile(&unit), Some(0));
        assert_eq!(av1_max_frame_size(&unit), Some((3440, 1440)));

        // A frame OBU (type 6) alone.
        assert_eq!(av1_seq_profile(&[0x32, 0x01, 0xff]), None);
        assert_eq!(av1_max_frame_size(&[0x32, 0x01, 0xff]), None);
        // Truncated size: no panic.
        assert_eq!(av1_seq_profile(&[0x0a, 0x80]), None);
        assert_eq!(av1_max_frame_size(&av1_unit(&[0x00])), None);
    }

    impl Writer {
        /// Exp-Golomb, as `ue(v)`.
        fn ue(&mut self, value: u32) -> &mut Self {
            let x = value + 1;
            let bits = 32 - x.leading_zeros();
            self.put(0, bits - 1).put(x, bits)
        }
    }

    /// An HEVC sequence parameter set in Annex B (a four-byte start code, its NAL unit header,
    /// emulation prevention bytes put in), for a picture coded `coded` and cropped by `crop`
    /// (left, right, top, bottom, in chroma samples), with `sub_layers` sub-layers.
    fn hevc_sps_unit(
        profile: u32,
        chroma: u32,
        coded: (u32, u32),
        crop: Option<(u32, u32, u32, u32)>,
        sub_layers: u32,
    ) -> Vec<u8> {
        let mut w = Writer::default();
        w.put(0, 4).put(sub_layers, 3).put(1, 1);
        // profile_tier_level: profile, compatibility, constraints, level 6.2 (186).
        w.put(0, 2).put(0, 1).put(profile, 5);
        w.put(1 << (31 - profile), 32);
        w.put(0b1001, 4).put(0, 32).put(0, 11).put(0, 1);
        w.put(186, 8);
        for _ in 0..sub_layers {
            w.put(1, 1).put(1, 1); // the sub-layer's profile and level are given
        }
        if sub_layers > 0 {
            for _ in sub_layers..8 {
                w.put(0, 2);
            }
        }
        for _ in 0..sub_layers {
            w.put(0, 32).put(0, 32).put(0, 24).put(120, 8);
        }
        w.ue(0).ue(chroma);
        if chroma == 3 {
            w.put(0, 1);
        }
        w.ue(coded.0).ue(coded.1);
        match crop {
            Some((l, r, t, b)) => {
                w.put(1, 1).ue(l).ue(r).ue(t).ue(b);
            }
            None => {
                w.put(0, 1);
            }
        }
        w.put(1, 1); // the rest of the set, whose fields are not read
        let mut unit = vec![0, 0, 0, 1, 33 << 1, 1];
        let mut zeros = 0;
        for &b in &w.bytes {
            if zeros >= 2 && b <= 3 {
                unit.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            unit.push(b);
        }
        unit
    }

    #[test]
    fn hevc_sequence_parameter_sets() {
        // Main, 1920x1080 coded 1920x1088: 4 chroma rows (8 luma) cropped at the bottom.
        let main = hevc_sps_unit(1, 1, (1920, 1088), Some((0, 0, 0, 4)), 0);
        // The zeros of the compatibility and constraint flags needed emulation prevention.
        assert!(main.windows(3).skip(1).any(|w| w == [0, 0, 3]));
        assert_eq!(
            hevc_sps(&main),
            Some(HevcSps {
                profile: 1,
                chroma_format: 1,
                width: 1920,
                height: 1080,
            })
        );
        // Range extensions in 4:4:4, uncropped, with sub-layers whose profiles are given.
        let rext = hevc_sps_unit(4, 3, (3440, 1440), None, 2);
        assert_eq!(
            hevc_sps(&rext),
            Some(HevcSps {
                profile: 4,
                chroma_format: 3,
                width: 3440,
                height: 1440,
            })
        );
        // After a VPS, in the middle of an access unit with three-byte start codes.
        let mut unit = vec![0, 0, 1, 32 << 1, 1, 0x0c, 0x01];
        unit.extend_from_slice(&main[1..]);
        unit.extend_from_slice(&[0, 0, 1, 34 << 1, 1, 0xc1]);
        assert_eq!(
            hevc_sps(&unit).map(|s| (s.width, s.height)),
            Some((1920, 1080))
        );
        // A delta frame has none; a crop larger than the picture is broken.
        assert_eq!(hevc_sps(&[0, 0, 1, 1 << 1, 1, 0xaf]), None);
        let broken = hevc_sps_unit(1, 1, (16, 16), Some((0, 0, 0, 9)), 0);
        assert_eq!(hevc_sps(&broken), None);
    }
}
