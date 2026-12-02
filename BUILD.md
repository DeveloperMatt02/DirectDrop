# Building DirectDrop from source

Two things can be built from this repository:

- the **desktop app** (`app/main`, Tauri 2 + Vue 3), which embeds the engine;
- the **headless daemon** `quickshare-direct` (`core_lib`), plus the root helpers in `packaging/`.

Both need Rust 1.85 or newer (edition 2024) and `protoc`. The app also needs Node.js 20+, pnpm 9
and the WebKitGTK development files.

## 1. System packages

**Fedora** (checked in a clean `fedora:44` container: daemon, tests, `.rpm` and `.deb`; the AppImage
was built on a full Fedora desktop):

```bash
sudo dnf install gcc make cargo rust protobuf-compiler pkgconf-pkg-config dbus-devel openssl-devel \
  webkit2gtk4.1-devel libsoup3-devel librsvg2-devel gtk3-devel \
  perl libappindicator-gtk3-devel nodejs npm file rpm-build
sudo npm install -g pnpm@9
```

The full `perl` package is needed to build the bundled OpenSSL (a minimal Fedora fails with
`Can't locate lib.pm`), `libappindicator-gtk3-devel` by the bundler for the tray icon ("Can't detect
any appindicator library"), `rpm-build` only for the `.rpm`.

**Debian / Ubuntu** (the list the release CI uses on Ubuntu 22.04):

```bash
sudo apt install build-essential pkg-config protobuf-compiler libdbus-1-dev libssl-dev \
  libwebkit2gtk-4.1-dev libjavascriptcoregtk-4.1-dev libsoup-3.0-dev libappindicator3-dev \
  librsvg2-dev libgtk-3-dev libglib2.0-dev patchelf file rpm
```

Distribution Rust is often older than 1.85 there: install it with [rustup](https://rustup.rs).
Node.js 20+ from your distribution or [nodejs.org](https://nodejs.org), then
`sudo npm install -g pnpm@9`.

## 2. The desktop app

```bash
cd app/main
pnpm install --frozen-lockfile
pnpm tauri dev        # run it against the local core_lib
pnpm tauri build      # release bundles in src-tauri/target/release/bundle/{deb,rpm,appimage}
```

Notes:

- **AppImage on Fedora, Arch and other recent distributions:** linuxdeploy's bundled `strip`
  doesn't understand the system libraries (`unknown type [0x13] section .relr.dyn`) and the
  AppImage step fails. Build with `NO_STRIP=true pnpm tauri build`. In a container without FUSE
  also set `APPIMAGE_EXTRACT_AND_RUN=1`.
- Only one receiver should run per machine: stop the installed app (`pkill directdrop`; closing the
  window only hides it in the tray) or the daemon (`systemctl --user stop quickshare-direct`)
  before `pnpm tauri dev`.
- If the checkout path contains spaces and the Rust build fails, point the build elsewhere:
  `CARGO_TARGET_DIR=$HOME/directdrop-target pnpm tauri dev`.
- `RQS_LOG=debug` makes the app log the engine in detail.

## 3. The headless daemon and the helpers

```bash
make                          # core_lib/target/release/quickshare-direct
sudo make install             # daemon + helpers, under /usr/local (drop-ins under /etc)
sudo make install-helpers     # only the Wi-Fi Direct helpers, for the desktop app
```

After installing, as root: `systemctl daemon-reload`,
`systemctl enable --now quickshare-bt-connectable.service` and
`systemctl try-reload-or-restart NetworkManager.service`; then, for the daemon only, as your user:
`systemctl --user enable --now quickshare-direct`. `sudo make uninstall` removes everything.
Distribution packages: `make install DESTDIR=... PREFIX=/usr` (see `packaging/build-packages.sh`).
NixOS: the flake's module (`flake.nix`).

## 4. Tests and checks

```bash
cd core_lib && cargo test --locked                  # engine (protocol, received-file handling, ...)
cd app/main && pnpm vitest run                       # GUI unit tests (`pnpm test` stays in watch mode)
cd app/main && pnpm ts-check && pnpm lint            # vue-tsc and eslint
cd app/main/src-tauri && cargo test --locked         # Rust bridge and DTO wire format (run `pnpm vite:build` once first)
```

## 5. Releases

Pushing a `vX.Y.Z` tag runs `.github/workflows/release.yml` on Ubuntu 22.04: it builds the
`.deb`, `.rpm` and AppImage with Tauri and the `directdrop-cli-linux-x86_64.tar.gz` daemon tarball,
and publishes them as a GitHub release. The app version is the `version` in
`app/main/src-tauri/Cargo.toml`. Don't change the root `VERSION` file: on `main` it publishes the
upstream-style `qsd-v*` daemon release (`packages.yml`).
