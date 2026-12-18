# Third-party crates

| Directory | Upstream | Version | License |
|---|---|---|---|
| `webrtc-sys` | [livekit/rust-sdks](https://github.com/livekit/rust-sdks), crate `webrtc-sys` | 0.3.53 | Apache-2.0 |
| `libwebrtc` | [livekit/rust-sdks](https://github.com/livekit/rust-sdks), crate `libwebrtc` | 0.4.0 | Apache-2.0 |

Both are copied from the published crates and replace them through `[patch.crates-io]` in the
workspace `Cargo.toml`. The Apache License 2.0 text is in [LICENSE-APACHE-2.0](LICENSE-APACHE-2.0).

## Changes from upstream

The first commit that adds a directory holds the crate unmodified, but for the NVIDIA files left
out (see below); every change after it is ours and is listed here. Each upstream file we changed also says so in its licence header ("Modified by
Ameleo"), as section 4(b) of the Apache License asks; the files we added carry our own copyright.

### NVIDIA codecs removed (`webrtc-sys`)

`src/nvidia`, its loader stubs and their part of `build.rs` are removed: they were built on Linux
with CUDA only, and some of those files are under NVIDIA's EULA, which the GPL does not allow.
