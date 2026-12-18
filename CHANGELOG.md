# Changelog

This file lists the changes in each release. The builds are available on the
[releases page](https://github.com/ameleo/qdw-client/releases).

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
