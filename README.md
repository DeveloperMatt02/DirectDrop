<div align="center">
  <img src="app/main/src-tauri/icons/128x128.png" width="112" alt="DirectDrop icon" />
  <h1>DirectDrop</h1>
  <p><strong>Quick Share for Linux: send files between Android phones and your PC, even when they are not on the same Wi-Fi.</strong></p>

  <a href="https://github.com/DeveloperMatt02/DirectDrop/releases/latest"><img src="https://img.shields.io/github/v/release/DeveloperMatt02/DirectDrop?style=flat-square" alt="latest release" /></a>
  <img src="https://img.shields.io/badge/license-GPL--3.0-blue?style=flat-square" alt="license GPL-3.0" />
  <img src="https://img.shields.io/badge/platform-Linux%20x86__64-blue?style=flat-square" alt="platform Linux x86_64" />
  <a href="https://github.com/DeveloperMatt02/DirectDrop/actions/workflows/release.yml"><img src="https://github.com/DeveloperMatt02/DirectDrop/actions/workflows/release.yml/badge.svg" alt="release CI" /></a>

  <p><sub>English · <a href="README.it.md">Italiano</a> · <a href="README.es.md">Español</a> · <a href="README.fr.md">Français</a> · <a href="README.de.md">Deutsch</a> · <a href="README.pt.md">Português</a> · <a href="README.ru.md">Русский</a> · <a href="README.zh.md">中文</a> · <a href="README.ja.md">日本語</a> (translations may lag behind this page)</sub></p>
</div>

DirectDrop is a Linux desktop app for Google's **Quick Share** (formerly Nearby Share). A phone
finds the PC over Bluetooth LE, both screens show the same PIN, and the files travel over the
fastest link available: the Wi-Fi network both devices are on, a Wi-Fi Direct link the PC creates
on the spot, or Bluetooth as a last resort.

DirectDrop is a fork of [quickshare-direct](https://github.com/papshmeare/quickshare-direct),
which builds on [RQuickShare](https://github.com/Martichou/rquickshare). The protocol and
networking engine come from those projects; DirectDrop adds a desktop app on top of the same
engine, plus fixes and a release pipeline. See [Credits](#credits).

<!--
  Screenshot / demo: add the files and remove this comment.
  <p align="center"><img src="docs/screenshots/directdrop.png" width="820" alt="DirectDrop: receiving a file from an Android phone" /></p>
  <p align="center"><img src="docs/screenshots/demo.gif" width="820" alt="Sending a photo from a phone to DirectDrop" /></p>
-->

## Features

- **Receive from Android.** Your PC appears in the phone's share sheet. DirectDrop shows the sender,
  the files and the PIN, and writes nothing until you accept (auto-decline after 60 s).
- **Send to Android.** Add files (or drag them in) and pick a phone that is on its Quick Share
  *Receive* screen, found over Bluetooth or on the local network.
- **No shared Wi-Fi needed.** First contact is over Bluetooth LE. With the optional Wi-Fi Direct
  helpers the PC hosts a direct Wi-Fi link next to its normal connection, which stays up.
- **Text, links and Wi-Fi networks** shared from the phone appear in the app with copy/open
  buttons; nothing is written to disk.
- **Visibility:** visible, visible for 60 s, or hidden. Light and dark theme follow the desktop.
- **Headless daemon** (`quickshare-direct`) with desktop notifications, for setups without the app.

## How it works

1. **Discovery and first contact over Bluetooth LE**, so it works with the phone off Wi-Fi.
2. **Encrypted handshake** (UKEY2) over that link; both screens show the same PIN.
3. **Upgrade to Wi-Fi speed:** if both devices are on the same network the transfer moves there;
   otherwise the PC creates a Wi-Fi Direct group (or a hotspot) and gives the phone its
   credentials over the encrypted channel. Without either, the transfer stays on Bluetooth.
4. **You accept or decline** in the app; files land in your Downloads folder.

## Install

Release builds are for **x86_64** Linux. On other architectures, [build from source](BUILD.md).

### Quick install

```bash
curl -fsSL https://raw.githubusercontent.com/DeveloperMatt02/DirectDrop/main/get-directdrop.sh | bash
```

This installs the desktop app (`.rpm` with dnf on Fedora/RHEL, `.deb` with apt on Debian/Ubuntu,
the AppImage in `~/.local/bin` elsewhere) and then asks whether to add the
[Wi-Fi Direct helpers](#the-wi-fi-direct-helpers). You can read
[the script](get-directdrop.sh) first. Options: `--no-helpers`, or `--cli` for the headless
daemon instead of the app.

### Manual install

1. Download the package for your distribution from the
   [latest release](https://github.com/DeveloperMatt02/DirectDrop/releases/latest) and install it:

   ```bash
   sudo dnf install ./DirectDrop-*.x86_64.rpm       # Fedora / RHEL
   sudo apt install ./DirectDrop_*_amd64.deb        # Debian / Ubuntu
   chmod +x DirectDrop_*_amd64.AppImage             # anything else: run it directly
   ```

2. Optional, for Wi-Fi speed when the phone is not on your network: download
   `directdrop-cli-linux-x86_64.tar.gz` from the same release and install the helpers
   (they need `iw` and `dnsmasq`: `sudo dnf install iw dnsmasq` or
   `sudo apt install iw dnsmasq-base`):

   ```bash
   tar xzf directdrop-cli-linux-x86_64.tar.gz && cd directdrop-cli
   sudo make install-helpers
   sudo systemctl daemon-reload
   sudo systemctl enable --now quickshare-bt-connectable.service
   sudo systemctl try-reload-or-restart NetworkManager.service
   ```

### The Wi-Fi Direct helpers

Two small root scripts, started on demand through systemd: `quickshare-ap@USER` creates the
Wi-Fi Direct group when receiving, `quickshare-join@USER` joins the phone's group when sending.
A polkit rule lets an active local user start and stop only their own two instances, a
NetworkManager drop-in keeps NetworkManager off the temporary interfaces, and
`quickshare-bt-connectable` keeps the Bluetooth adapter connectable for phones. Without the
helpers DirectDrop still works, over the shared Wi-Fi or Bluetooth. To remove them, run
`sudo make uninstall` in the same folder.

The helpers come from quickshare-direct, where the Wi-Fi Direct path was tested with a Pixel 10;
they have not been tested together with the desktop app yet, so the installer only adds them
when you say yes. Reports are welcome.

### Headless daemon

`get-directdrop.sh --cli` installs `quickshare-direct` from the release tarball
(`sudo make install` in `directdrop-cli/` does the same by hand, then
`systemctl --user enable --now quickshare-direct`). It runs as a user service, asks for consent
through desktop notifications and sends with `quickshare-direct send FILE...`. Settings go in
`~/.config/quickshare-direct/env` (`QSD_NAME=...`, `QSD_DIR=...`). Run either the daemon or the
app, not both: they would advertise the PC twice.

### Requirements

- systemd, BlueZ, and NetworkManager with wpa_supplicant (the default on Fedora, Ubuntu and
  Debian desktops; iwd is not supported).
- For Wi-Fi Direct: a Wi-Fi card that can run a second interface next to the normal connection
  (`iw list`, "valid interface combinations" listing `P2P-GO`; most Intel, MediaTek and Qualcomm
  cards), and your regulatory domain set (`sudo iw reg set IT`, with your country code): with the
  default world domain Linux won't start a group owner on 5 GHz.
- Polkit 0.106 or newer for the helpers. On Ubuntu 22.04 users can't start them, so only Bluetooth
  and same-network transfers work there.
- The phone: Android with Quick Share (Google Play services), or Samsung Quick Share.

## Usage

**Receive.** On the phone: Share → Quick Share → pick your PC (its hostname, unless you renamed it
in the app). Check that the PIN matches and press Accept in DirectDrop. Files go to your Downloads
folder (configurable); OPEN FILE / OPEN FOLDER appear when the transfer ends.

**Send.** On the phone, open Quick Share and tap Receive (on Samsung: Quick Share → "Everyone").
In DirectDrop add the files, press SCAN, pick the phone and press SEND, then accept on the phone.
From a terminal with the daemon installed:

```bash
quickshare-direct send photo.jpg notes.pdf      # to the one phone in Receive mode nearby
quickshare-direct send --to Pixel video.mp4     # pick by name when several are around
quickshare-direct devices                       # list phones in Receive mode
```

## Known limitations

- **Wi-Fi speed without a shared network needs the helpers**, which the `.rpm`/`.deb`/AppImage
  don't include: install them as shown above. Without them such transfers use Bluetooth LE, which
  is slow (roughly 5 to 50 KB/s): fine for a photo, not for a video.
- **Sending from the PC over Bluetooth fails with some phones.** It failed with a Samsung Galaxy
  S23 Ultra and a OnePlus Nord 4 (Android 16). Fixes are being tested on these phones. Sending over
  the local network works.
- **Tested hardware is limited.** This fork was tested on Fedora (GNOME, Intel Wi-Fi) with a
  Samsung Galaxy S23 Ultra and a OnePlus Nord 4; upstream tested the Wi-Fi Direct path with a
  Pixel 10. The `.deb` is built in CI but was not tested on real hardware. Reports are welcome.
- **A pairing request can appear when the phone sends to the PC**, if BlueZ runs with
  `Experimental = true` in `/etc/bluetooth/main.conf`: also set `Client = false` in its `[GATT]`
  section, then `sudo systemctl restart bluetooth`. Decline the pairing; Quick Share doesn't need it.
- **A transfer that loses its link can stay "in progress"** until you cancel it; an inactivity
  timeout is being tested.
- **Firewalls:** the app listens on a random TCP port. If your firewall blocks incoming
  connections (for example ufw enabled, or a firewalld zone without the 1025-65535 range that
  Fedora Workstation opens), same-network transfers fail; Bluetooth and Wi-Fi Direct are not
  affected. The headless daemon uses ports 46257/46258 and its installer opens them.
- **Bluetooth Classic** first contact is experimental and off (`QSD_BT_CLASSIC=1`).
- **x86_64 only** for release builds; aarch64 builds from source but is untested.
- **The AppImage** doesn't add itself to the app menu (use Gear Lever, appimaged or a `.desktop`
  file) and can't carry the root helpers.

## Security

- Nothing is written before you accept. Received files can only land directly in the download
  folder: the sender's file names are reduced to a plain name, existing files are never
  overwritten (`name (1).ext` instead), and partial files are deleted when a transfer fails.
- The connection is encrypted and authenticated with UKEY2 (the PIN lets you check it). Like on
  Android, any nearby device can *ask* to send while the PC is visible: choose Hidden when you
  don't expect anything.
- The root helpers only run through systemd; the polkit rule lets a local user start and stop
  their own helper instances and nothing else. The values the phone provides (network name and
  password) are passed to wpa_supplicant as arguments, never through a shell.
- Found a vulnerability? Please report it privately through GitHub (Security → Report a
  vulnerability) rather than in a public issue.

## Configuration

The app keeps its settings (name, download folder, visibility) in its own store. The engine
also reads these environment variables (daemon: `~/.config/quickshare-direct/env`; helpers:
`/etc/default/quickshare-direct`):

| Variable | Default | Effect |
|---|---|---|
| `QSD_NAME` | hostname | device name shown on the phone (daemon) |
| `QSD_DIR` | XDG Downloads | download folder (daemon) |
| `QSD_PORT` / `QSD_BWU_PORT` | random (daemon unit: 46257 / 46258) | TCP ports for incoming transfers and the Wi-Fi upgrade |
| `QSD_CONSENT_TIMEOUT` | `60` | seconds to accept before auto-decline |
| `QSD_BWU` | `auto` | inbound upgrade: `lan` or `hotspot` forces one |
| `QSD_BLE_SCAN` | passive monitor | `discovery` = permanent LE discovery (can stop bonded LE mice/keyboards from reconnecting); `off` disables it |
| `QSD_BT_CLASSIC` | unset | `1` enables experimental Bluetooth Classic first contact |
| `QS_SINGLE_CHANNEL` | `auto` | helpers: when the direct link needs a second channel, `always` leaves your Wi-Fi network during the transfer (full speed), `never` keeps it (Bluetooth fallback) |
| `RUST_LOG` | `info` | log filter |

More options (link interfaces, unit names, BLE tuning) are documented in
`core_lib/src/bin/quickshare-direct.rs` and `core_lib/src/hdl/`.

## Build from source

See [BUILD.md](BUILD.md): system packages for Fedora and Debian/Ubuntu, then `make` for the
daemon and `pnpm install && pnpm tauri build` in `app/main` for the app.

## Project layout

```
Android phone ──BLE / Wi-Fi──▶ core_lib (rqs_lib + quickshare-direct daemon)
                                   ▲
                    in-process     │  app/main/src-tauri: dto.rs + bridge.rs
                                   ▼
                               Vue 3 GUI (app/main/src)
```

- `core_lib/`: the Quick Share engine (`rqs_lib`) and the `quickshare-direct` daemon.
- `app/main/`: the DirectDrop desktop app (Tauri 2, Vue 3, Pinia, Tailwind). It runs `rqs_lib`
  in-process; `src-tauri/src/dto.rs` is the only wire format between Rust and the UI, mirrored in
  `src/types/qsd.ts`.
- `packaging/`: root helpers, systemd units, polkit rule, NetworkManager/firewall drop-ins.
- `docs/DEV_NOTES.md`, `docs/BLE_RECEIVER_DISCOVERY.md`: protocol findings and measurements.
- `app/legacy/`, `snap/`, `CHANGELOG.md`, release-please and the `build`/`lint` workflows are
  RQuickShare leftovers, not used by DirectDrop. DirectDrop's changes are in
  [docs/CHANGELOG-directdrop.md](docs/CHANGELOG-directdrop.md).

## Credits

- **[RQuickShare](https://github.com/Martichou/rquickshare)** by Martin André (Martichou) and
  contributors such as nozwock and Martin Alderson: the Rust implementation of the Quick Share
  protocol (`rqs_lib`) and the original Tauri app.
- **[quickshare-direct](https://github.com/papshmeare/quickshare-direct)** by papshmeare: the
  Bluetooth LE receiver and sender, the Wi-Fi Direct and hotspot upgrade, the root helpers and
  polkit rule, the daemon and its packages.
- **DirectDrop** by [Matteo Trossi](https://github.com/DeveloperMatt02): the desktop app
  (`app/main`: Tauri 2 + Vue 3 GUI and the in-process Rust bridge), sending over Bluetooth from
  the app, engine fixes (mDNS/BLE announcements that restart themselves, cleanup of partial files,
  a GATT server restart loop, safe handling of received file names), the release workflow and the
  installer.
- The Quick Share protocol definitions come from Google's Nearby project (Apache-2.0).

DirectDrop is an independent project, not affiliated with or endorsed by Google. Quick Share is
a trademark of Google LLC.

## License

[GPL-3.0](LICENSE), like RQuickShare and quickshare-direct.
