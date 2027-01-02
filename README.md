# Octelium Desktop

The [Octelium](https://github.com/octelium/octelium) desktop app for Linux, macOS and Windows.

## Screenshots

Native app screenshots with `example.com` demo data.

| Sign in | Connection |
| --- | --- |
| [![Sign in](unsorted/login-light.png)](unsorted/login-light.png) | [![Connection](unsorted/connection-light.png)](unsorted/connection-light.png) |
| **Services** | **Settings** |
| [![Services](unsorted/services-light.png)](unsorted/services-light.png) | [![Settings](unsorted/settings-application-light.png)](unsorted/settings-application-light.png) |
| **Sign in (dark)** | **Services (dark)** |
| [![Sign in in the dark theme](unsorted/login-token-dark.png)](unsorted/login-token-dark.png) | [![Services in the dark theme](unsorted/services-dark.png)](unsorted/services-dark.png) |

## Download

[Download Octelium Desktop](https://github.com/octelium/octelium-desktop/releases/).

## Build from source

Requires Node.js, Rust and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

```bash
npm install
npm run build
npm run tauri build -- --no-bundle
```

Run the executable in `src-tauri/target/release/` with an Octelium daemon running.

### Engines

The application is built with one of two engines:

| Engine | Default for | Connections |
| --- | --- | --- |
| `liboctelium` | macOS, Windows | [liboctelium](https://github.com/octelium/liboctelium), through a network extension or through `octelium-desktop-daemon` |
| `daemon` | Linux | `octelium daemon` of the [Octelium CLI](https://github.com/octelium/octelium) |

Set the engine explicitly with a Cargo feature. liboctelium supports macOS, Linux and Windows 10 and later.

```bash
npm run tauri build -- --no-bundle --features daemon
```

### Run on macOS without signing

macOS only runs a network extension that is signed with the provisioning profile of an Apple developer team. An unsigned build connects through a privileged daemon that uses liboctelium instead. This requires the liboctelium repository at `../liboctelium`, or at `LIBOCTELIUM_SOURCE_DIR`.

```bash
npm run sidecar
npm run tauri build -- --bundles app --config src-tauri/tauri.liboctelium.conf.json --config src-tauri/tauri.unsigned.conf.json
sudo "src-tauri/target/release/bundle/macos/Octelium Desktop.app/Contents/MacOS/octelium-desktop-daemon" daemon
```

Use `npm run sidecar -- --engine daemon`, `--features daemon` and `src-tauri/tauri.bundle.conf.json` in order to bundle `octelium daemon` instead.

### Run on Linux with liboctelium

The Linux application uses `octelium daemon` by default. The `liboctelium` engine requires the liboctelium repository at `../liboctelium`, or at `LIBOCTELIUM_SOURCE_DIR`.

```bash
npm run sidecar -- --engine liboctelium
npm run tauri build -- --bundles deb --features liboctelium --config src-tauri/tauri.liboctelium.conf.json --config src-tauri/tauri.unsigned.conf.json
```

The `Build desktop artifacts` workflow does the same for every package once its `linux_engine` input is set to `liboctelium`. The DEB, RPM and Arch Linux packages register `octelium-desktop-daemon` as the `octelium-desktop-daemon.service` systemd service. The AppImage and the standalone executable do not install any service and they require one of these packages or a daemon that runs as root. In order to run it without installing it, stop the service, then run the daemon as root. Use `npm run tauri dev -- --features liboctelium` for the application itself.

```bash
sudo "src-tauri/binaries/octelium-desktop-daemon-$(rustc --print host-tuple)" daemon --debug
```

WireGuard is implemented by the kernel and it falls back to a TUN device if the kernel does not support it. The implementation mode of the Domain settings enforces either of them. QUIC always uses a TUN device.

The DNS queries of the other domains are only kept out of the Cluster if systemd-resolved is used. Otherwise, `/etc/resolv.conf` is replaced while the Connection is active and the application shows a warning unless the DNS mode is `Full DNS`.

### Run on Windows with liboctelium

The Windows application uses the `liboctelium` engine by default. It requires the liboctelium repository at `..\liboctelium`, or at `LIBOCTELIUM_SOURCE_DIR`, and [Git for Windows](https://gitforwindows.org).

```powershell
npm run sidecar
npm run tauri build -- --config src-tauri/tauri.windows.liboctelium.conf.json
```

Use `npm run sidecar -- --engine daemon`, `--features daemon` and `src-tauri/tauri.windows.bundle.conf.json` in order to bundle `octelium daemon` instead. The `Build desktop artifacts` and `Test Windows signing` workflows do the same once their `windows_engine` input is set to `daemon`. The releases use the `engine` of the `package-windows` job of `release.yaml`.

The installers register `octelium-desktop-daemon` as the `OcteliumDaemon` service. In order to run it without installing it, stop the service, then run the daemon from an elevated terminal. Use `npm run tauri dev` for the application itself.

```powershell
$target = (rustc --print host-tuple)
& "src-tauri\binaries\octelium-desktop-daemon-$target.exe" daemon --homedir "$env:LOCALAPPDATA\octelium-daemon" --debug
```

The daemon listens at `\\.\pipe\octelium-daemon`. The state of the service is in `%ProgramData%\Octelium Desktop\daemon-state\liboctelium`, which is only accessible to administrators, along with its log `daemon.log`. The daemon and the installers refuse a state directory that is owned by an untrusted user. The application only uses a pipe that is owned by the system, the administrators or its own user. The credentials are encrypted with a key that is protected by the Data Protection API (DPAPI) of the Windows account of the daemon, hence the state of the service cannot be used by a daemon that runs from a terminal and vice versa.

### Update liboctelium

CI builds the liboctelium branch, tag or commit of `liboctelium.version`, which is `main` by default. Pin the commit of the local liboctelium repository once it is pushed and copy its C ABI:

```bash
./scripts/update-liboctelium.sh
```

The releases always use the latest release of liboctelium instead. The macOS packages build it from the source of that release while the Windows installers bundle its signed `octelium.dll`. They fail if its C ABI differs from `src-tauri/crates/client/src/liboctelium/abi.rs`, hence release liboctelium first whenever its C ABI changes.

### macOS products

| Product | Connections | State |
| --- | --- | --- |
| Installer package | `octelium-desktop-daemon`, a privileged LaunchDaemon | A file store of the daemon |
| App Store application | A sandboxed network extension | The App Group container and the Keychain |

Both have the same bundle ID and they do not share their state. Uninstall the package with `sudo "/Library/Application Support/Octelium Desktop/uninstall.sh"` before you install the App Store application, then sign in again. The App Store application never uses the daemon: it reports an error if its network extension is missing.

### Build for the App Store

The App Store application is sandboxed. It has no daemon: its Connections run in a packet tunnel network extension, its credentials are encrypted with a key that is stored in the Keychain and its sign in uses the system authentication session.

```bash
export OCTELIUM_TEAM_ID=...
export OCTELIUM_SIGNING_IDENTITY="Apple Distribution: ..."
export OCTELIUM_APP_PROFILE=path/to/app.provisionprofile
export OCTELIUM_TUNNEL_PROFILE=path/to/tunnel.provisionprofile
export OCTELIUM_INSTALLER_IDENTITY="3rd Party Mac Developer Installer: ..."
export OCTELIUM_BUILD_NUMBER=1
npm run appstore
```

The App IDs `com.octelium.desktop` and `com.octelium.desktop.tunnel` need the Network Extensions and App Groups capabilities. Use an `Apple Development` identity with development profiles in order to run the network extension on a registered Mac without publishing the application. The script builds and verifies the bundle without any identity as well, but macOS refuses to run its network extension.

Check out the latest release tag of liboctelium before you build the package of the App Store. The script refuses a revision that is not a release once `OCTELIUM_INSTALLER_IDENTITY` is set.

## License

Apache License 2.0. See [LICENSE](LICENSE).
