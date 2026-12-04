<img src="assets/ss32Fill.png" alt="[logo]" width="48"/> Shadowsocks for Windows (Rust)
=======================

[简体中文](README.md) | English

A Windows Shadowsocks client rewritten in Rust with [GPUI (gpui-kit)](https://github.com/longbridge/gpui-kit). Its UI layout, behavior, and `gui-config.json` format are modeled after and compatible with [shadowsocks-windows](https://github.com/shadowsocks/shadowsocks-windows) (C# 4.4.1.0), while reusing the battle-tested [shadowsocks-rust](https://github.com/shadowsocks/shadowsocks-rust) engine for all proxy protocols.

> **Note**: Many features beyond the basics have not been tested in practice and may have issues. Please keep this in mind.

## Features

1. **System proxy management**: Disable / PAC / Global modes using native Windows WinINET APIs directly (no external `sysproxy.exe`), with automatic backup and crash-safe restoration of prior user settings
2. **Multi-protocol single local port**: Native SOCKS5, SOCKS4, HTTP, and HTTPS CONNECT auto-detection on `localPort` (default `1080`) without bundling Privoxy
3. **PAC & user rules**: Local PAC, Online PAC, user-defined rules (`user-rule.txt`), and Secure Local PAC
4. **Server auto switching**: High Availability and Load Balance strategies
5. **Online configuration (subscriptions)**: SIP008 JSON subscriptions (with usage & expiry info) and base64 `ss://` server lists
6. **Forward proxy**: Route Shadowsocks traffic through an upstream SOCKS5 or HTTP proxy
7. **UDP relay & IPv6**: Built-in UDP relay and IPv6 dual-stack listening
8. **SIP003 plugins**: Managed plugin subprocesses tied to a Windows Job Object for clean shutdown
9. **Import, share & utilities**: QR code sharing, screen QR scanning, clipboard import, `ss://` protocol association, global hotkeys, Start on Boot, and GitHub Releases update checker
10. **Portable single executable**: No installation or .NET runtime required; drop-in compatible with C# `gui-config.json`

## Downloads

Download the latest Windows x64 portable archive (`ss-rust-<version>-x86_64-pc-windows-msvc.zip`) from the [Releases page](https://github.com/TCrazylion/shadowsocks-windows-rust/releases), extract it, and run `ss-rust.exe`.

## Requirements

- Windows 10 / 11 (x64)
- Standalone portable executable; no .NET Framework or external runtime required

## Basics

1. Run `ss-rust.exe` and locate the Shadowsocks icon in the notification tray (on first run or when no server is configured, the **Edit Servers** window opens automatically)
2. Add your server in **Edit Servers** and click **OK**, or import servers via **Servers -> Import URL from Clipboard... / Scan QRCode from Screen...** or **Online Config...**
3. Right-click the tray icon and choose **System Proxy -> PAC** or **Global**. Disable other proxy extensions in your browser or set them to use the system proxy
4. Alternatively, configure your browser or application manually to use SOCKS5 or HTTP proxy `127.0.0.1:1080` (you can change the local port in **Servers -> Edit Servers**)

> Tip: Double-click the tray icon to open **Edit Servers**; middle-click to open **Log Viewer**.

## Portable Mode & Files

All runtime files live alongside `ss-rust.exe`. You can copy your existing `gui-config.json` from `shadowsocks-windows` directly into the same folder:

| File / Path | Description |
|---|---|
| `gui-config.json` | Configuration file (field-compatible with the C# client) |
| `pac.txt` | Local PAC script |
| `user-rule.txt` | User-defined ABP rules, automatically merged into `pac.txt` |
| `ss_win_temp/shadowsocks.log` | Log file (auto-rotates to `shadowsocks.log.1` at 50 MB) |
| `ss_win_temp/user-wininet.json` | Backup of original Windows proxy settings before takeover |

> UI language follows your Windows UI language automatically (English / Simplified Chinese). You can override it by setting `"language": "en"` or `"language": "zh-CN"` in `gui-config.json` and restarting.

## PAC

- The local PAC HTTP server listens on a dedicated `pacPort` (default `8090`, configurable in `gui-config.json`), so both clients can safely share the same config file.
- Use the **PAC** tray submenu to switch between **Local PAC** and **Online PAC**, edit `pac.txt` or `user-rule.txt`, copy the local PAC URL, toggle **Secure Local PAC**, or enable **Regenerate PAC on Update**.

### User-defined rules

- Add custom ABP-format rules to `user-rule.txt`; changes are merged into `pac.txt` automatically.
- You can also provide a custom `pac.txt`. The PAC server automatically prepends `var __PROXY__ = 'PROXY <host>:<localPort>;';` when serving the file. Reference `__PROXY__` in your custom script so port changes apply automatically:

```js
var __addr = __PROXY__.replace(/^PROXY\s+/i, '').replace(/;+\s*$/, '');
var proxy = 'SOCKS5 ' + __addr + '; SOCKS ' + __addr + '; DIRECT;';
```

> Note: Keep a backup of custom `pac.txt` files — if `user-rule.txt` changes and `pac.txt` lacks the standard `var __USERRULES__ = ` / `var __RULES__ = ` markers, it will be regenerated from the template. During version upgrades, custom `pac.txt` files are preserved automatically.

For Windows Store (UWP) apps, run the following command in an elevated Command Prompt:

```cmd
netsh winhttp import proxy source=ie
```

## Server Auto Switching

Two strategies are available at the top of the **Servers** tray submenu:

1. **Load Balance**: Lightweight probes run every 10 seconds to score servers by latency, jitter, and failure rate, rotating the active server with smooth weighted round-robin without interrupting existing connections
2. **High Availability**: Delegates all configured servers to `shadowsocks-rust`'s built-in balancer to automatically pick the best server

Selecting any individual server switches back to single-server mode.

## Online Config (Subscriptions)

Open **Online Config...** from the tray menu, paste a SIP008 JSON subscription URL (or a base64 `ss://` list URL), and click **Add**. Subscriptions update immediately when added and refresh silently 10 seconds after each startup; you can also trigger **Update** or **Update All** manually at any time.

## Forward Proxy

Open **Forward Proxy...** from the tray menu to route outbound connections to your Shadowsocks server through an upstream SOCKS5 or HTTP proxy:

- Forward proxy is bypassed when the active server uses a plugin
- UDP traffic does not traverse an HTTP forward proxy

## UDP & IPv6

- **UDP**: The local SOCKS5 listener supports UDP relay out of the box. Use tools such as SocksCap or ProxyCap to tunnel UDP applications through Shadowsocks.
- **IPv6**: Set `"isIPv6Enabled": true` in `gui-config.json` to enable IPv6 listening (`127.0.0.1` + `[::1]` locally, or dual-stack `[::]` when **Allow other Devices to connect** is enabled).

## Multiple Instances

To run multiple instances simultaneously (for example with SwitchyOmega), copy `ss-rust.exe` into another directory and configure different `localPort` and `pacPort` values to avoid port conflicts.

## Plugins

Configure SIP003 plugins via **Plugin Program**, **Plugin Options**, and optional **Plugin Arguments** in **Edit Servers**.

- **Security note**: Plugins must reside in the same directory as `ss-rust.exe` (specify the filename; `.exe` may be omitted). Arbitrary paths and `PATH` lookup are disallowed, and `plugin_args` from online subscriptions are ignored for safety.
- Toggle **Help -> Show Plugin Output** to forward plugin output into the log viewer.
- Note: Forward proxy does not apply while a plugin is active.

## Sharing, QR Scanning & `ss://` Links

- **Share & Scan**: Open **Servers -> Share Server Config...** to view a QR code and copy the `ss://` URI, or use **Servers -> Scan QRCode from Screen...** to detect and import a QR code directly from any monitor.
- **`ss://` Protocol Association**: Check **Associate ss:// Links** in the tray menu to register the `ss://` URI handler; opening a link forwards it to the running instance for confirmation and import.

## Global Hotkeys

Open **Edit Hotkeys...** from the tray menu to bind global shortcuts for toggling the system proxy, switching proxy modes, toggling LAN sharing, opening logs, and switching to the previous/next server.

- **Record**: Click a slot and press your desired key combination
- **Clear / Disable**: Click **Clear** next to a slot and save
- **Test & Startup**: Click **Reg All** to test registration immediately; check **Register hotkeys at startup** to apply automatically on launch
- When running multiple instances, assign distinct key combinations to each instance

## Updates & Help

The **Help** tray submenu groups diagnostic and maintenance items:

- **Show Logs... / Verbose Logging / Show Plugin Output**: Inspect logs and adjust verbosity
- **Updates...**: Manually **Check for Updates**, toggle **Check for Updates at Startup**, or opt into **Check Pre-release Version**; when a release is found, clicking **Update** downloads the `.zip` asset into `ss_win_temp/` and reveals it in Explorer
- **About...**: Displays version, license, credits, and a link to the GitHub repository

## Development & Building

Requires a stable Rust toolchain (`x86_64-pc-windows-msvc`) and Visual Studio C++ Build Tools (`aws-lc-sys` uses prebuilt NASM objects, so NASM is not required):

```sh
# Release build
cargo build --release
# Output: target/release/ss-rust.exe

# Build portable release archive
bash scripts/package.sh
# Output: dist/ss-rust-<version>-x86_64-pc-windows-msvc.zip

# Tests & linting
cargo test
cargo clippy --workspace --all-targets
```

## License

Licensed under the [GNU General Public License v3.0 (GPL-3.0)](LICENSE).

## Credits & Open Source Components

Special thanks to the projects that made this client possible:

- **[shadowsocks-windows](https://github.com/shadowsocks/shadowsocks-windows)** (GPL-3.0) — The C# reference implementation; UI conventions, icon assets, and the `abp.js` PAC template derive from this project
- **[shadowsocks-rust](https://github.com/shadowsocks/shadowsocks-rust)** (MIT) — Provides the fast, reliable Rust Shadowsocks protocol and local proxy engine
- **[gpui-kit](https://github.com/longbridge/gpui-kit)** (Apache-2.0) — Powers the native GPUI desktop interface and UI components

Key open source libraries used:

```text
shadowsocks / shadowsocks-service (MIT)         https://github.com/shadowsocks/shadowsocks-rust
gpui-kit (Apache-2.0)                           https://github.com/longbridge/gpui-kit
tray-icon / muda (Apache-2.0 OR MIT)            https://github.com/tauri-apps/tray-icon
tokio (MIT)                                     https://github.com/tokio-rs/tokio
ureq (MIT OR Apache-2.0)                        https://github.com/algesten/ureq
rustls (Apache-2.0 OR ISC OR MIT)               https://github.com/rustls/rustls
aws-lc-rs (ISC / Apache-2.0)                    https://github.com/aws/aws-lc-rs
serde / serde_json (MIT OR Apache-2.0)          https://github.com/serde-rs/serde
tracing (MIT)                                   https://github.com/tokio-rs/tracing
qrcode (MIT OR Apache-2.0)                      https://github.com/kennytm/qrcode-rust
rqrr (MIT OR Apache-2.0)                        https://github.com/WanzenBug/rqrr
rust-i18n (MIT)                                 https://github.com/longbridge/rust-i18n
windows-sys (MIT OR Apache-2.0)                 https://github.com/microsoft/windows-rs
winreg (MIT)                                    https://github.com/gentoo90/winreg-rs
```
