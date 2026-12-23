# Changelog

This file lists the changes in each release. The builds are available on the
[releases page](https://github.com/ameleo/qdw-client/releases).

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
