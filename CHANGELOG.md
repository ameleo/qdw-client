# Changelog

This file lists the changes in each release. The builds are available on the
[releases page](https://github.com/ameleo/qdw-client/releases).

## 0.1.10 — 2026-12-28

- A guest pointer that is transparent all over, as some guest drivers send to hide it, no longer
  shows as a black square.

It installs as 0.1.3 does, in the
[changelog](https://github.com/ameleo/qdw-client/blob/main/CHANGELOG.md#013--2026-12-18).

## 0.1.9 — 2026-12-28

- When the broker withdraws the user's access during a session, the client says so, rather than
  only that the session has ended.
- Updated libraries, among them IronRDP's for USB devices.

It installs as 0.1.3 does, in the
[changelog](https://github.com/ameleo/qdw-client/blob/main/CHANGELOG.md#013--2026-12-18).

## 0.1.8 — 2026-12-24

What a code review found, security, bugs and conformance, fixed:

- USB: turning USB off detaches the devices from the guest. Bulk reads in flight are bounded,
  high-bandwidth endpoints keep their transactions per microframe, a device can be unconfigured
  (SET_CONFIGURATION 0), and an interrupt endpoint that fails says why.
- Printers and scanners: an IPP address without a port is on 631, texts keep their language, the
  printers' answers are read up to a bound. A request to a printer is never redirected, a printer
  that wants TLS is asked again with `ipps://`, and discovery asks a few printers at a time.
- Clipboard: the guest's images, file locks and reads are bounded, and file names Windows does not
  take are refused.
- Video: a decoder failure no longer turns the software decoder on for good, and the picture is
  drawn again when a modal loop held it.
- Cameras: a camera opens once at a time, NV12 copies stay within the frame, and cameras plugged
  in or out during a session reach the guest, or leave it.
- The window keeps its place under a task bar on the top or left of the screen.
- The connection details show how the sound kept time, the ciphers, and the picture's pauses.
- Signing in to the broker no longer waits on a browser connection that sends nothing.
- A `qdwc://` link's broker is recognised whatever the way its address is written (`:443`, final
  dot), and a `ws://` broker only on this machine.
- Copied Windows images in every DIB layout reach the guest as PNG.
- The USB debug log tells where a transfer's time goes inside the client.

It installs as 0.1.3 does, in the
[changelog](https://github.com/ameleo/qdw-client/blob/main/CHANGELOG.md#013--2026-12-18).

## 0.1.7 — 2026-12-23

- Smooth video above the screen's rate: a picture is drawn when the screen takes one, always the
  latest, and the window no longer waits for the screen. The picture no longer freezes for a
  second every few seconds, and the mouse and keyboard no longer queue behind the pictures.
- A decoder that falls behind starts again from the next keyframe, without asking for a second
  one.

It installs as 0.1.3 does, in the
[changelog](https://github.com/ameleo/qdw-client/blob/main/CHANGELOG.md#013--2026-12-18).

## 0.1.6 — 2026-12-22

- The microphone asks Windows for its consent when it is turned on, as the cameras do: the
  package was refused it silently, its switch off in the privacy settings.

It installs as 0.1.3 does, in the
[changelog](https://github.com/ameleo/qdw-client/blob/main/CHANGELOG.md#013--2026-12-18).

## 0.1.5 — 2026-12-21

- Faster data channels: USB devices, the clipboard, printers and scanners. libwebrtc no longer
  writes a log nobody reads, which took most of a core: a USB disk goes from about 6 to 10 MB/s,
  and more with Windows set to its best performance.

It installs as 0.1.3 does, in the
[changelog](https://github.com/ameleo/qdw-client/blob/main/CHANGELOG.md#013--2026-12-18).

## 0.1.4 — 2026-12-21

USB 3 devices, and USB 3 disks in particular:

- A USB 3 device is given to the virtual machine as such (SuperSpeed).
- A USB 3 disk works in its classic mode (bulk-only): its UAS mode needs what RDPEUSB cannot
  carry.
- A device that refuses a command, as disks do, is no longer reset by the virtual machine.

It installs as 0.1.3 does, below, or in the
[changelog](https://github.com/ameleo/qdw-client/blob/main/CHANGELOG.md#013--2026-12-18).

## 0.1.3 — 2026-12-18

The first release, for tests: the Windows client, in English and French. The
[README](README.md) lists its features.

Two ways to run it on Windows 10 (2004) or later, x64:

- **The archive** (`.zip`): unpack it and run `qdwc-session.exe --register` once, for the
  `qdwc://` links.
- **The package** (`.msix`), which registers the links by itself. It is signed with a test
  certificate: as an administrator, first import the `.cer` file in the *Trusted People* store of
  the *local machine*. Windows then accepts any package signed with that certificate: keep it
  for test machines, and remove it after the tests.
