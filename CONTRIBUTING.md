# Contributing

Thank you for your interest. The project is at an early stage, so please open an issue to
discuss a large change before you start on it.

This project follows the [Contributor Covenant](CODE_OF_CONDUCT.md). Please report unacceptable
behavior to opensource@ameleo.fr.

## Developer Certificate of Origin

Every commit must be signed off, to certify that you wrote it or have the right to submit it
under the project's license ([Developer Certificate of Origin](https://developercertificate.org/)):

    git commit -s

This adds a `Signed-off-by: Your Name <you@example.com>` line with your real name. A check on
every pull request rejects commits without it. No contributor license agreement is needed.

## License of contributions

The client is distributed under the GNU General Public License, version 3 only, and
contributions are accepted under the same license. New source files start with this line:

```rust
// SPDX-License-Identifier: GPL-3.0-only
```

The exception is [third_party](third_party): its crates stay under the Apache License 2.0, and so
do changes to them. List each change in [third_party/README.md](third_party/README.md).

A new dependency must have a license compatible with the GPL, version 3: MIT, BSD, ISC, Zlib,
Apache-2.0, MPL-2.0 or LGPL, for example. Code under GPL-2.0-only or a proprietary license cannot
be used. Continuous integration checks it, with the list in [deny.toml](deny.toml).

## Commits and pull requests

- Write code comments, documentation, commit messages and pull request descriptions in plain
  English.
- Keep each pull request to one topic. Describe why the change is needed, what it does, and how
  it was tested.
- Run these on Windows before each commit, and keep them clean; continuous integration runs
  them too:

      cargo fmt --all
      cargo clippy --workspace --all-targets -- -D warnings
      cargo test --workspace

Commit messages have a subject line of about 50 characters, in the imperative mood and without a
trailing period, then a blank line and a body wrapped at 72 characters that explains why the
change is needed.

Changes to the messages exchanged with the server go to
[qemu-dbus-webrtc](https://github.com/ameleo/qemu-dbus-webrtc) first.

## Releases

1. Set the version in `Cargo.toml`, and give it a section in [CHANGELOG.md](CHANGELOG.md)
   (`## 0.1.0 — 2026-12-31`): it becomes the release's notes.
2. Once that is in `main`, push the tag `v<version>`. The release workflow builds the archive and
   publishes it, as a pre-release before 1.0.
3. The MSIX package for tests is signed on the maintainer's machine, whose key never goes to
   GitHub: unpack the archive, run `packaging\windows\msix.ps1 -From <folder> -SelfSign`, then add
   the package and the `.cer` file to the release with `gh release upload`.

## AI-assisted contributions

You may use AI coding assistants, as in the Linux kernel and LLVM, under these conditions:

- A human reviews, understands and tests everything submitted, and answers for it in review.
- Substantial AI assistance is disclosed with an `Assisted-by:` trailer that names the assistant
  and model, and any tools it ran:

      Assisted-by: Claude:claude-opus-5-5
      Signed-off-by: Your Name <you@example.com>

- Only the human contributor signs off: an assistant cannot certify the Developer Certificate of
  Origin, and is not credited as a co-author.

Routine tools, such as editor completion of a few words, formatters and compilers, need no
mention.

## Reporting security issues

Do not open a public issue for a vulnerability; see [SECURITY.md](SECURITY.md).
