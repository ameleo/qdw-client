// SPDX-License-Identifier: GPL-3.0-only

//! Lists the video decoding profiles the GPU's driver offers through DXVA (Direct3D 11), which
//! Media Foundation's decoders use: which codecs and chroma formats decode in hardware here.

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11VideoDevice,
};
use windows::core::{GUID, Interface};

/// Known DXVA decoder profiles (d3d11.h, dxva.h).
const KNOWN: &[(u128, &str)] = &[
    (
        0x463707f8_a1d0_4585_876d_83aa6d60b89e,
        "VP9 profile 0 (4:2:0 8-bit)",
    ),
    (
        0xa4c749ef_6ecf_48aa_8448_50a7a1165ff7,
        "VP9 profile 2 (4:2:0 10-bit)",
    ),
    (
        0xb8be4ccb_cf53_46ba_8d59_d6b8a6da5d2a,
        "AV1 profile 0 / Main (4:2:0)",
    ),
    (
        0x6936ff0f_45b1_4163_9cc1_646ef6946108,
        "AV1 profile 1 / High (4:4:4)",
    ),
    (
        0x0c5f2aa1_e541_4089_bb7b_98110a19d7c8,
        "AV1 profile 2 / Professional (4:2:2, 12-bit)",
    ),
    (
        0x5b11d51b_2f4c_4452_bcc3_09f2a1160cc0,
        "HEVC Main (4:2:0 8-bit)",
    ),
    (
        0x107af0e0_ef1a_4d19_aba8_67a163073d13,
        "HEVC Main10 (4:2:0 10-bit)",
    ),
    (
        0xd6f2d8e3_ae3a_4ce4_b6ea_4b2f3e4c9e83,
        "HEVC Main 4:2:2 10 (RExt)",
    ),
    (
        0x0d5b5ae1_3f16_43c4_a1d8_dbe9da0b42d6,
        "HEVC Main 4:4:4 (RExt)",
    ),
    (
        0x2bc9e3b3_d4a4_4ce2_ae1d_e13c28d6fe4d,
        "HEVC Main 4:4:4 10 (RExt)",
    ),
    (0x1b81be68_a0c7_11d3_b984_00c04f2e73c5, "H.264 VLD"),
];

fn main() -> windows::core::Result<()> {
    let mut device: Option<ID3D11Device> = None;
    // SAFETY: plain creation and queries with valid out-pointers.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
        let video: ID3D11VideoDevice = device.expect("no device").cast()?;
        for i in 0..video.GetVideoDecoderProfileCount() {
            let profile: GUID = video.GetVideoDecoderProfile(i)?;
            let name = KNOWN
                .iter()
                .find(|(g, _)| GUID::from_u128(*g) == profile)
                .map_or("", |(_, n)| n);
            println!("{profile:?} {name}");
        }
    }
    Ok(())
}
