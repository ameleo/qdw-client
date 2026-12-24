# qdw-client

Native client for [qemu-dbus-webrtc](https://github.com/ameleo/qemu-dbus-webrtc): Windows, Linux
and macOS. The browser client is part of the server project.
Phones, tablets and Chromebooks use the browser client.

Status: **early development**.

## Features

✅ done, 🚧 partial, ⬜ not started.

| Area | Feature | Windows | Linux | macOS | Notes |
|---|---|:-:|:-:|:-:|---|
| Connection | Signalling (`qdw.v1` over WebSocket) | ✅ | ⬜ | ⬜ | IPv6/IPv4 racing |
| | HTTPS with a self-signed certificate | ✅ | ⬜ | ⬜ | warning, certificate pinned |
| | Server user and password | ✅ | ⬜ | ⬜ | Windows' credentials window, Credential Manager |
| | Connection broker (qdw-broker) | ✅ | ⬜ | ⬜ | sign-in in the browser |
| | `qdwc://` links | ✅ | ⬜ | ⬜ | from the broker's portal or the server's page |
| | STUN and TURN | ✅ | ⬜ | ⬜ | from the offer, relay only when asked |
| | Reconnection after a loss | ✅ | ⬜ | ⬜ | 5 attempts |
| Video | AV1 and VP9 4:2:0 | ✅ | ⬜ | ⬜ | hardware, Media Foundation |
| | HEVC 4:2:0 and 4:4:4 | ✅ | ⬜ | ⬜ | hardware, needs the paid "HEVC Video Extensions" |
| | VP9 and AV1 4:4:4 | 🚧 | ⬜ | ⬜ | software only |
| | Guest follows the window size | ✅ | ⬜ | ⬜ | |
| | Pause while minimised | ✅ | ⬜ | ⬜ | |
| | Several guest screens | ✅ | ⬜ | ⬜ | one per monitor in full screen |
| Sound | Guest sound | ✅ | ⬜ | ⬜ | |
| | Microphone | ✅ | ⬜ | ⬜ | no echo cancellation yet |
| Input | Keyboard and mouse | ✅ | ⬜ | ⬜ | |
| | Windows keys, Alt+Tab | ✅ | ⬜ | ⬜ | Ctrl+Alt+End sends Ctrl+Alt+Del |
| | Guest pointer | ✅ | ⬜ | ⬜ | a local cursor, no video latency |
| | Relative pointer | ✅ | ⬜ | ⬜ | for a guest without tablet nor agent |
| Clipboard | Text and images | ✅ | ⬜ | ⬜ | both ways |
| | Files and folders | ✅ | ⬜ | ⬜ | both ways |
| Devices | Cameras | ✅ | ⬜ | ⬜ | MS-RDPECAM, H.264 |
| | USB devices | ✅ | ⬜ | ⬜ | RemoteFX USB redirection (security keys, FIDO), needs a group policy |
| | Network printers | ✅ | ⬜ | ⬜ | driverless (IPP), found on the network or added by address |
| | Scanners | ✅ | ⬜ | ⬜ | the printers' own (eSCL) |
| Window | Full screen and connection bar | ✅ | ⬜ | ⬜ | |
| | Connection details | ✅ | ⬜ | ⬜ | network, rates, codec, latency per screen |
| | Per-monitor DPI | ✅ | ⬜ | ⬜ | |
| | Settings | ✅ | ⬜ | ⬜ | redirections, all off by default, applied live |
| | English and French | ✅ | ⬜ | ⬜ | Windows' display language |
| Packaging | Microsoft Store package | 🚧 | – | – | MSIX built and signed for tests, Store listing pending |

## Layout

```
crates/qdwc-core      shared Rust core (signalling, WebRTC, data channels, input)
crates/qdwc-session   Windows session host (windows, decoding, input, devices)
locales               texts of the interface, a file per language
```

The Linux and macOS clients come next, see
[ARCHITECTURE.md](ARCHITECTURE.md).

## Build and run

```
cargo build --workspace
.\run.ps1 https://host:8090/vm/<uuid>/
```

The address is the VM's page, as a browser opens it, or its signalling URL
(`wss://host:8090/vm/<uuid>/signal`). Through a connection broker, it is the desktop's page
on the broker:

```
.\run.ps1 https://broker.example/portal/desktop/<uuid>/
```

Options for one run:

| `run.ps1` | Session binary | Effect |
|---|---|---|
| `-NoCameras` | `--no-cameras` | the client cameras stay on this machine |
| `-SingleMonitor` | `--single-monitor` | full screen on one monitor only |
| `-Usb id:1050:0407` | `--usb id:1050:0407` | USB devices given to the guest (FreeRDP's `/usb` rules) |

Logs go to stderr, filtered by `RUST_LOG` (`info` by default).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Vulnerabilities are reported privately, see
[SECURITY.md](SECURITY.md).

## Privacy

The client sends nothing to Ameleo and has no telemetry; see [PRIVACY.md](PRIVACY.md).

## License

Copyright (C) 2026 Ameleo.

The client is free software under the GNU General Public License, version 3 only; see
[LICENSE](LICENSE). It comes without any warranty. The crates in [third_party](third_party) keep
their own license, the Apache License 2.0.
