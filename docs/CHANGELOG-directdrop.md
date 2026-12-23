# DirectDrop changelog

Changes made in this fork. The root `CHANGELOG.md` is RQuickShare's history, kept as upstream
left it. Tags `v0.2.0`–`v0.11.5` and `v0.1.0` in this repository also belong to RQuickShare.

## 0.13.1 (2026-12-23)

### Security

- Received files are always written directly inside the download folder, whatever names the
  sender declares. Names are reduced to a plain file name (no folders, no `..`, no hidden files,
  at most 200 bytes), files are created only if the name is free (never replacing a file or
  following a symlink, `name (1).ext` otherwise), two files with the same name in one transfer get
  different names, and file data sent before you accept is rejected. Earlier versions trusted the
  sender's file names; this code came from RQuickShare.

### Fixed

- Sending from the desktop app now shows the 4-digit PIN while waiting for the phone to accept
  (`SentIntroduction` was rendered as 0% file progress instead of the waiting-for-accept row).
- Sending from the PC over Bluetooth LE to a OnePlus Nord 4 works: bluetoothd is kept off the
  L2CAP link (no pairing prompt), the FastInit beacon stays on while scanning, and the send
  connects to the address the phone advertised last.
- Bluetooth sends longer than about 30 s ended with "Link lost": our own scan kept re-arming
  BlueZ's 30 s `TemporaryTimeout` for the phone's private address, which then removed the device
  and its link. Discovery is now stopped before connecting.
- The progress of a Bluetooth send follows the link (32 KB pipe instead of 256 KB) and the card
  shows "Starting" and "Finishing" before the first and after the last byte.
- Transfers that lose their link no longer stay "in progress": a session ends after 30 s
  without traffic, cancelling closes it even when the link is stuck, and a dropped Bluetooth LE or
  RFCOMM link is reported as disconnected.
- `get-directdrop.sh --cli` failed on Fedora and Debian/Ubuntu (it looked for a daemon package that
  DirectDrop releases don't ship); it now installs the daemon from the release tarball.
- `sudo make install` in the release tarball stopped with "run 'make' first"; the Makefile now
  uses the prebuilt binary next to it.
- `sudo make install` with the default `/usr/local` prefix put the NetworkManager and firewalld
  drop-ins where those services never look; they now go under `/etc`.
- Installing the app now also turns off the daemon's system-wide enablement, which brought the
  daemon back at the next login.
- The installer says upfront that release builds are x86_64 only, and its prompts no longer abort
  when there is no terminal.
- The packages declared the wrong license: `Cargo.toml` still said AGPL-3.0, left over from before
  RQuickShare moved to GPL-3.0. They now say GPL-3.0-only, like `LICENSE`, and have a description, a
  home page and the Utilities menu category instead of Development.
- From an adversarial review of this release: sender file names like `. .bashrc` still produced a
  hidden file (dots and spaces are now stripped together); a negative or oversized byte payload
  could crash the sender or grow without limit; Cancel on a Bluetooth send never reached it before
  the handshake (`send_id` instead of Tauri's camelCase `sendId`); a failed LAN send was reported
  under the phone's address, leaving its card stuck, and LAN sends ran inside the TCP accept loop;
  the sender's frame reads were not cancel-safe; Scan was allowed during a Bluetooth send; the
  FastInit beacon stayed off for 2 minutes after a send, even for a new scan; Cancel was ignored
  while waiting for the phone to close; malformed ATT responses could panic or loop; notification
  waits blocked async workers; the GUI countdown ignored `QSD_CONSENT_TIMEOUT`; Copy link copied
  the page title; `open_path` refused names containing `..`; installer and Makefile fixes.
- Interface text: sentence case instead of all caps, no em dashes, middle dots or ellipsis
  characters, plainer wording.

### Added

- `make install-helpers`: installs only the Wi-Fi Direct helpers (root helpers, polkit rule,
  NetworkManager drop-in, Bluetooth unit) for the desktop app. `get-directdrop.sh` offers them
  after installing the app (`--no-helpers` to skip).

### Documentation

- New README: what the project is and where it comes from, install paths, requirements, known
  limitations and security notes. New `BUILD.md`, checked with a clean Fedora 44 build.

## 0.13.0 (2026-10-16)

- Redesigned desktop app: sidebar with the radar, PC name, visibility and download folder;
  activity list grouped into now / today / earlier, newest first; transfer rows with direction,
  the link in use, live and average speed; OPEN FILE / OPEN FOLDER on received files.
- Light and dark theme that follows the desktop (freedesktop `color-scheme`).
- The app shows which link a transfer uses and warns once when it falls back to a slower one.
- Engine: the mDNS and Bluetooth LE announcements restart themselves after an error and
  re-announce on new addresses or after a resume; the Bluetooth LE receiver re-registers when the
  adapter comes back; the GATT service check no longer restarts the server in a loop; partial files
  of a failed or cancelled transfer are deleted.

## 0.12.0 (2026-10-14)

- Sending to a phone over Bluetooth LE from the desktop app, like `quickshare-direct send`.

## 0.1.6 – 0.1.8 (2026-10-14)

First DirectDrop releases (tag numbers from the release pipeline; the app itself was 0.11.x).

- Desktop app in `app/main` (Tauri 2, Vue 3, Pinia, Tailwind) running the engine in-process,
  with a versioned DTO bridge (`dto.rs` / `bridge.rs` / `qsd.ts`) and a Vitest suite.
- GitHub release workflow: `.deb`, `.rpm`, AppImage and the daemon tarball on every `v*` tag.
- `get-directdrop.sh` one-line installer with a GUI / daemon choice; installing the app disables
  the daemon so only one receiver runs.
