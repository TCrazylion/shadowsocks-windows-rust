<img src="assets/ss32Fill.png" alt="[logo]" width="48"/> Shadowsocks for Windows (Rust)
=======================

简体中文 | [English](README.en.md)

使用 Rust 与 [GPUI (gpui-kit)](https://github.com/longbridge/gpui-kit) 重写的 Shadowsocks Windows 客户端，界面布局、交互逻辑与配置文件均参考并兼容 [shadowsocks-windows](https://github.com/shadowsocks/shadowsocks-windows)（C# 版 4.4.1.0），底层代理协议直接复用成熟的 [shadowsocks-rust](https://github.com/shadowsocks/shadowsocks-rust) 引擎。

> **注意**：除基础功能外，本项目的很多功能尚未经过实际测试，可能存在问题，敬请知悉。

## 特性

1. **系统代理管理**：支持禁用 / PAC 模式 / 全局模式，直接调用 Windows WinINET API（无需外部 `sysproxy.exe`），自动备份并在退出或崩溃重启后还原用户原有代理设置
2. **同端口多协议代理**：本地端口（默认 `1080`）自动识别 SOCKS5、SOCKS4、HTTP 与 HTTPS CONNECT，无需捆绑 Privoxy
3. **PAC 与用户规则**：支持本地 PAC、在线 PAC、用户自定义规则（`user-rule.txt`）与安全本地 PAC
4. **服务器自动切换**：支持「高可用」与「负载均衡」两种策略
5. **在线配置（订阅）**：支持 SIP008 JSON 订阅（含流量与到期展示）及 base64 `ss://` 列表
6. **正向代理设置**：支持通过 SOCKS5 / HTTP 上游代理连接 Shadowsocks 服务器
7. **UDP 转发与 IPv6**：支持 UDP 中继及 IPv6 双栈监听
8. **SIP003 插件支持**：托管插件子进程并在宿主退出时自动回收
9. **便捷导入与分享**：支持二维码分享、屏幕扫码、剪贴板导入、`ss://` 协议关联、全局快捷键、开机自启与 GitHub Releases 更新检查
10. **绿色单文件**：免安装、无需 .NET 运行时，可直接复用 C# 版的 `gui-config.json`

## 下载

请前往 [Releases 页面](https://github.com/TCrazylion/shadowsocks-windows-rust/releases) 下载最新的 Windows x64 绿色压缩包（`ss-rust-<version>-x86_64-pc-windows-msvc.zip`），解压后运行 `ss-rust.exe` 即可。

## 运行要求

- Windows 10 / 11（x64）
- 绿色单文件可执行程序，无需安装 .NET Framework 或额外运行库

## 快速上手

1. 运行 `ss-rust.exe`，在任务栏通知区域找到 Shadowsocks 纸飞机图标（首次运行或尚未配置服务器时会自动弹出「编辑服务器」窗口）
2. 在「编辑服务器」窗口中添加服务器信息并点击「确定」；也可通过托盘菜单「服务器 -> 从剪贴板导入URL... / 扫描屏幕上的二维码...」或「在线配置...」导入节点
3. 右键托盘图标，在「系统代理」中选择「PAC 模式」或「全局模式」。请关闭浏览器中的其他代理扩展，或将其设为使用系统代理
4. 如不希望启用系统代理，也可在浏览器或应用中手动设置 SOCKS5 / HTTP 代理为 `127.0.0.1:1080`（可在「服务器 -> 编辑服务器」中修改本地代理端口）

> 快捷操作：左键双击托盘图标打开「编辑服务器」窗口，中键单击打开「日志查看器」。

## 便携模式与文件说明

所有运行时文件均保存在 `ss-rust.exe` 所在目录，可直接将 C# 版的 `gui-config.json` 复制到程序目录使用：

| 文件 / 路径 | 说明 |
|---|---|
| `gui-config.json` | 配置文件（与 C# 版字段级兼容） |
| `pac.txt` | 本地 PAC 脚本文件 |
| `user-rule.txt` | 用户自定义规则，修改后会自动合并到 `pac.txt` |
| `ss_win_temp/shadowsocks.log` | 运行日志（超过 50 MB 自动轮转为 `shadowsocks.log.1`） |
| `ss_win_temp/user-wininet.json` | 启用系统代理前的系统原设置备份 |

> 界面语言默认跟随系统 UI 语言（支持简体中文与英文），也可在 `gui-config.json` 中设置 `"language": "zh-CN"` 或 `"language": "en"` 后重启生效。

## PAC

- 本客户端的 PAC HTTP 服务独立监听在 `pacPort`（默认 `8090`，可在 `gui-config.json` 中修改），与 C# 版共用配置时互不冲突。
- 托盘「PAC」子菜单支持切换「使用本地 PAC / 使用在线 PAC」、编辑本地 PAC 文件、编辑用户规则文件、复制本地 PAC 网址、开启「安全本地 PAC」以及「更新时重新生成 PAC」。

### 用户自定义规则

- 推荐在 `user-rule.txt` 中编写自定义规则（ABP 语法），保存后程序会自动合并生成 `pac.txt`。
- 也可以直接使用自定义 `pac.txt`。PAC 服务在返回内容前会自动注入 `var __PROXY__ = 'PROXY <地址>:<本地端口>;';`，将自定义 `pac.txt` 中的代理地址改为引用 `__PROXY__` 即可随 `localPort` 自动同步：

```js
var __addr = __PROXY__.replace(/^PROXY\s+/i, '').replace(/;+\s*$/, '');
var proxy = 'SOCKS5 ' + __addr + '; SOCKS ' + __addr + '; DIRECT;';
```

> 注意：若自定义 `pac.txt` 不含标准标记（`var __USERRULES__ = ` 与 `var __RULES__ = `），当 `user-rule.txt` 发生变化时会被模板覆盖，请做好备份；版本升级迁移时，程序会自动保护与模板不一致的自定义 `pac.txt` 不被删除。

如需让 Windows 应用商店（UWP）及相关系统应用走系统代理，请以管理员身份运行：

```cmd
netsh winhttp import proxy source=ie
```

## 服务器自动切换

托盘「服务器」子菜单顶部提供两种自动切换策略：

1. **负载均衡（Load Balance）**：每 10 秒对各服务器做轻量探测，结合延迟、抖动与失败率采用平滑加权轮询自动切换出口服务器（失败率 ≥ 50% 自动跳过，热切换不打断已有连接）
2. **高可用（High Availability）**：由 `shadowsocks-rust` 内置均衡器实时探测并自动选择最优服务器

点击列表中的任意单台服务器即可切回单服模式。

## 在线配置（订阅）

在托盘菜单打开「在线配置...」，粘贴 SIP008 JSON 订阅地址（或 base64 编码的 `ss://` 列表地址）并点击「添加」，程序会立即拉取并导入节点。后续每次启动 10 秒后会自动静默更新全部来源，也可随时手动点击「更新 / 全部更新」。

## 正向代理设置

在托盘菜单打开「正向代理设置...」，可配置通过前置 SOCKS5 或 HTTP 代理连接 Shadowsocks 服务器：

- 当所选服务器启用了插件时，正向代理不会生效（直连插件端点）
- 上游为 HTTP 正向代理时，UDP 流量不经过上游

## UDP 与 IPv6

- **UDP**：本地 SOCKS5 端口默认支持 UDP 转发，配合支持 SOCKS5 UDP 代理的客户端工具（如 SocksCap、ProxyCap 等）即可代理 UDP 流量。
- **IPv6**：在 `gui-config.json` 中将 `"isIPv6Enabled": true` 即可启用 IPv6 监听（本地模式下同时监听 `127.0.0.1` 与 `[::1]`；开启「允许其他设备连入」时自动使用 `[::]` 双栈监听）。

## 多实例运行

如需同时运行多个 Shadowsocks 实例（例如配合 SwitchyOmega 管理不同节点），请将 `ss-rust.exe` 复制到另一个目录，并在「编辑服务器」中设置不同的本地代理端口（`localPort`）与 `pacPort` 以避免冲突。

## 插件

如需通过 SIP003 插件连接服务器，请在「编辑服务器」中填写「插件程序」、「插件选项」与（可选的）「插件参数」。

- **安全限制**：出于安全考虑，插件程序必须放置在 `ss-rust.exe` 所在目录（填写文件名即可，可省略 `.exe`），不会从系统 `PATH` 或任意绝对路径执行；来自在线订阅的 `plugin_args` 会被自动忽略。
- 可在「帮助 -> 显示插件输出」中控制是否将插件输出转发至日志。
- 注意：启用插件时正向代理设置不生效。

## 分享、扫码与 `ss://` 协议关联

- **分享与扫码**：在「服务器 -> 分享服务器配置...」中查看当前节点的二维码与 `ss://` 链接；使用「服务器 -> 扫描屏幕上的二维码...」可直接识别屏幕上的节点二维码并导入。
- **`ss://` 链接关联**：勾选托盘菜单中的「关联 `ss://` 链接」后，在浏览器等应用中点击 `ss://` 链接会自动转发给正在运行的实例，经确认后导入节点。

## 全局快捷键

在托盘菜单打开「编辑快捷键...」，可为以下操作绑定全局快捷键：开关系统代理、切换系统代理模式、开关局域网共享、显示日志、切换到上一个/下一个服务器。

- **录入**：点击对应输入框后直接按下组合键
- **清空 / 停用**：点击右侧「清空」按钮并保存
- **试用与生效**：点击「全部注册」可立即测试是否与系统或其他软件冲突；勾选「启动时注册快捷键」可在程序启动时自动注册
- 多实例运行时请为每个实例设置互不冲突的组合键

## 更新检查与帮助

托盘菜单中的「帮助」子菜单集中了排错与维护入口：

- **显示日志... / 详细记录日志 / 显示插件输出**：查看运行日志与调整日志级别
- **更新...**：支持手动「检查更新」、开启「启动时检查更新」及「检查测试版更新」；发现新版本后会展示更新说明，点击「更新」将 `.zip` 发布包下载至 `ss_win_temp/` 并在资源管理器中定位
- **关于...**：查看当前版本、开源协议、致谢信息与 GitHub 仓库入口

## 从源码构建

需要稳定版 Rust 工具链（`x86_64-pc-windows-msvc`）与 Visual Studio C++ 生成工具（已为 `aws-lc-sys` 启用预编译 NASM 对象，本机无需单独安装 NASM）：

```sh
# 编译发布版
cargo build --release
# 产物：target/release/ss-rust.exe

# 打包绿色发布压缩包
bash scripts/package.sh
# 产物：dist/ss-rust-<version>-x86_64-pc-windows-msvc.zip

# 运行测试与静态检查
cargo test
cargo clippy --workspace --all-targets
```

## 许可证

本项目基于 [GNU General Public License v3.0 (GPL-3.0)](LICENSE) 开源。

## 致谢与开源组件（Credits）

特别致谢以下项目使本项目得以实现：

- **[shadowsocks-windows](https://github.com/shadowsocks/shadowsocks-windows)**（GPL-3.0）— 本项目的 C# 参考实现，界面交互设计、图标素材与 `abp.js` PAC 模板均源自该项目
- **[shadowsocks-rust](https://github.com/shadowsocks/shadowsocks-rust)**（MIT）— 提供高性能、稳定的 Rust Shadowsocks 协议与本地代理引擎
- **[gpui-kit](https://github.com/longbridge/gpui-kit)**（Apache-2.0）— 提供现代化的 GPUI 桌面界面与组件库

本项目使用的主要开源组件 / 依赖库：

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
