# Architecture

Two parts:

| Part | Crate | Language |
|---|---|---|
| Core, shared by every platform | `crates/qdwc-core` | Rust |
| Session host, one per platform | `crates/qdwc-session` (Windows) | Rust, `windows-rs` |

There is no shell application: the broker's portal and the server's page open sessions through
`qdwc://` links, which start the session host.

## Core (`qdwc-core`)

Platform-agnostic:

- signalling with the server (WebSocket, SDP offer and answer, ICE candidates), the server's
  user and password, sign-in to the broker and its connection tickets;
- WebRTC through **libwebrtc**, with LiveKit's prebuilt binaries and Rust crates (BSD and
  Apache-2.0): NetEQ, GCC congestion control, NACK, RTX and FEC;
- the data channels: control, clipboard, USB, IPP printers and scanners, cameras, input;
- sound (Opus playback and microphone), statistics and reconnection.

It never creates a window nor decodes video: the session host does.

### Codecs

The server encodes **AV1**, **VP9** or **HEVC**, in 4:2:0 or 4:4:4. The browser client takes the
royalty-free ones; the native client adds **HEVC**. Each codec's 4:4:4 profile is preferred when
the client can decode it: VP9 profile 1, AV1 High, HEVC Range Extensions (`profile-id=4`).

Video goes through a pass-through decoder in the vendored `webrtc-sys` (see
`third_party/README.md`): for the codecs the machine decodes in hardware, libwebrtc hands over
each complete access unit and the session host decodes it, zero-copy to the window. The others
stay with libwebrtc's software decoders (libvpx for VP9, dav1d for AV1), switched to without
reconnecting. HEVC has no software decoder there: it is offered only where the machine decodes
it.

| Platform | Hardware decoder | Surface |
|---|---|---|
| Windows | Media Foundation on Direct3D 11: AV1 Main, VP9 profile 0, HEVC Main, HEVC 4:4:4 where the GPU has DXVA's HEVC Main 4:4:4 (Intel Arc does). HEVC needs the Store's paid extension. VP9 profile 1 and AV1 High in software | swap chain on the session window |
| Linux (to come) | VA-API | dmabuf imported into the window's surface |
| macOS (to come) | VideoToolbox | `CAMetalLayer` |

A client advertises a profile only where it decodes it, and the server chooses from that. The
software fallback is libwebrtc's own.

## Windows session host (`qdwc-session`)

One process per session, started by a `qdwc://` link or a command line:

- one Win32 window per guest screen, full screen per monitor, D3D11 swap chain on the window;
- local input capture: low-level keyboard hook (Windows key, Alt+Tab), Raw Input and
  `ClipCursor` for the relative pointer;
- the connection bar, drawn with GDI, and the dialogs (credentials, certificate, settings,
  connection details);
- the devices of this machine: cameras (MS-RDPECAM), USB devices (RemoteFX USB redirection,
  through IronRDP), printers and scanners found on the network.

## Other platforms

- **Linux:** a session host as on Windows, opened the same way; for the thin clients of VDI
  fleets.
- **macOS:** a session host in Swift, the core through UniFFI.
- Phones, tablets and Chromebooks use the browser client.

## Order

1. Windows (done): core and session host, against the server.
2. Microsoft Store package.
3. Linux.
4. macOS, once a Mac is available for development; until then CI builds the core for macOS.
