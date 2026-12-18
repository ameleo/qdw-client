# Privacy policy of QDW Client

*Version of 18 December 2026. [Version française](PRIVACY.fr.md).*

QDW Client shows on your computer a desktop that runs on a server. Ameleo publishes the client.
It does not run the servers you connect to: your organization, or you, choose and run them.

## In short

- Ameleo receives no data from the client. It has no telemetry, no advertising, no crash report
  and no account with Ameleo.
- The client exchanges data only with the servers you connect to, and with the devices you choose
  to use.
- Cameras, microphone, sound, clipboard, printers, scanners and USB devices are all off until you
  turn them on in the settings.

## What the client sends to the server you connect to

| Data | When |
|---|---|
| User name and password, or the sign-in to the connection broker in your browser | when you connect |
| Keyboard and mouse input, size and scale of the window or screens, video formats your computer decodes | during the session |
| Network addresses of your computer, needed to set up the connection | when you connect |
| Names and formats of your cameras | if you turned cameras on |
| Camera images | if you turned cameras on, while an application of the remote desktop uses the camera |
| Microphone sound | if you turned the microphone on, while the remote desktop records |
| Text, images and files you copy | if you turned the clipboard on |
| Names of your printers and scanners, documents printed or scanned | if you turned printers on, for the devices you choose |
| Exchanges with a USB device | if you turned USB devices on, for the devices you choose |

The session is encrypted: the video, the sound and the devices always (DTLS and SRTP), the
connection by HTTPS. If you open an unencrypted address (`http://` or `ws://`), the client does
not send your password, except to your own computer.

The server may name helper servers for the connection: a STUN server sees your network address, and
a relay (TURN), which may carry the session, sees the addresses and the volume of data, not the
content.

The organization that runs the server is responsible for what it does with this data. Ask it for
its own policy.

## What stays on your computer

- In the Windows registry, for your account: the settings, the place of the windows, the servers
  and brokers you approved, the certificates you accepted, and the printers and USB models you
  chose to use always.
- In the Windows Credential Manager, protected by Windows: the password, if you tick the box to
  remember it, and the token that keeps you signed in to the broker.

The client writes no log file. When it is started from a terminal, it shows its log there.

When printers are on, the client looks for printers and scanners on your local network and asks
them for their name and features.

## Deleting this data

- Uninstalling the Microsoft Store version deletes what it kept in the registry.
- Passwords and tokens stay in Windows' Credential Manager: delete there the entries whose name
  starts with `qdwc/` or `qdwc-broker/`.

## Microsoft

If you install the client from the Microsoft Store, Microsoft processes data under
[its own privacy statement](https://privacy.microsoft.com/privacystatement), and may give Ameleo
aggregated statistics, such as the number of installations.

## Contact

Ameleo, opensource@ameleo.fr. Ameleo holds no data from the client about you, so it has none to
show, correct or delete. You may also contact your data protection authority, in France the
[CNIL](https://www.cnil.fr/).

Changes to this policy are dated above, and their history is public with the source code.
