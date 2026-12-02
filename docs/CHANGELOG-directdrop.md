# DirectDrop changelog

Changes made in this fork. The root `CHANGELOG.md` is RQuickShare's history, kept as upstream
left it. Tags `v0.2.0`–`v0.11.5` and `v0.1.0` in this repository also belong to RQuickShare.

## 0.13.1 (unreleased)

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
