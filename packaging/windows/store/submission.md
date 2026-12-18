# Submission to the Microsoft Store

Texts: [listing.fr.md](listing.fr.md) and [listing.en.md](listing.en.md).

## Before the first submission

- [ ] Name reserved; `msix.ps1 -Name … -Publisher …` with the identity Partner Center gives, and
      its publisher display name in `AppxManifest.xml`.
- [ ] Version 1.0.0 or later: the Store refuses a first number of 0, and keeps the fourth.
- [ ] The repository public: the listing links to the source code, which the GPL requires.
- [ ] The privacy policy: <https://github.com/ameleo/qdw-client/blob/main/PRIVACY.md>, once the
      repository is public.
- [ ] A demonstration server for the testers, reachable from the Internet, with its own account.
- [ ] The final icon, and screenshots of a session without personal data.

## Why runFullTrust

> QDW Client is a native Win32 desktop application (Rust, Direct3D 11) with no UWP equivalent. It
> needs full trust for: a low-level keyboard hook, so that Windows key combinations reach the
> remote desktop in full screen; Raw Input and cursor control for the remote pointer; Media
> Foundation decoding on the window's Direct3D device; delayed rendering of files on the
> clipboard; and Windows' USB redirection driver for the security keys the user chooses. It does
> not elevate, installs no driver or service, and runs only while the user has a session open.

## Notes for certification

> QDW Client is a client for remote desktops: it needs a server. Without one, starting it from the
> Start menu only shows its settings, which is expected.
>
> To test a session:
> 1. Open <ADDRESS OF THE DEMONSTRATION SERVER'S PAGE> in the browser.
> 2. Click the link that opens the desktop in the application, and allow the browser to open it.
> 3. Confirm the connection to the server.
> 4. Sign in with user <USER> and password <PASSWORD>.
>
> The interface is in English, or in French on a French Windows. Every device is off by default: the gear button of the bar at the
> top, in full screen, opens the settings.
