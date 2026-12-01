# zterm

zterm 把远程桌面、交互终端和文件传输放在同一个原生窗口中。桌面使用 RDP，可直连或经 SSH 跳板访问。终端使用 SSH。客户端基于 Rust、egui 和 eframe，连接凭据只在当前进程中使用。

## 下载与启动

选择下表中与你的系统匹配的发布包。版本说明和校验值见 [最新 Release](https://github.com/zzhtl/zterm/releases/latest) 和 [SHA256SUMS](https://github.com/zzhtl/zterm/releases/latest/download/SHA256SUMS)。

| 本机系统 | 发布包 | 启动方式 |
| --- | --- | --- |
| Ubuntu 24.04 x86-64 | [zterm-linux-x86_64.tar.gz](https://github.com/zzhtl/zterm/releases/latest/download/zterm-linux-x86_64.tar.gz) | 解压后进入目录，运行 `./zterm`。其他桌面 Linux 可从源码构建。 |
| Windows 10/11 x64 | [zterm-windows-x64.zip](https://github.com/zzhtl/zterm/releases/latest/download/zterm-windows-x64.zip) | 完整解压，双击 `zterm.exe`。将随附的 DLL 保留在同一目录。 |
| Apple Silicon Mac，macOS 15+ | [zterm-macos-arm64.zip](https://github.com/zzhtl/zterm/releases/latest/download/zterm-macos-arm64.zip) | 先运行 `brew install freerdp`，再解压并打开 `zterm.app`。应用使用本机签名（ad hoc），未进行 Developer ID 公证。 |

在「新建连接」中填写 **服务器 IP、用户名、密码**，点击「连接桌面」即可。需要命令行时切换到「SSH 终端」，同样只需这三项。服务器地址也支持主机名。RDP 默认端口为 3389，SSH 为 22。自定义端口、私钥、SSH 隧道、分辨率和文件共享可在「高级选项」中设置。

Linux 使用系统的 Vulkan 或 OpenGL 驱动。若精简系统缺少运行依赖，Ubuntu 24.04 可安装发行版更新源的 `libfreerdp-client3-3`。H.264 会话需要 FreeRDP SDK 本身带有 H.264 解码支持。X11 上使用软件 GPU 时，桌面画面通过 X11 子窗口只更新变化区域。Wayland 上使用 wgpu。中文界面优先使用系统的中文字体，Linux 可安装 Noto Sans CJK。

## 连接远端

| 被控系统 | 桌面服务 | 终端和 SFTP |
| --- | --- | --- |
| Windows | 在专业版、企业版、教育版或 Windows Server 上启用远程桌面，并授权远端账户。家庭版可以运行客户端。 | 在 Windows 可选功能中安装并启用 OpenSSH Server。 |
| Ubuntu / 桌面 Linux | 安装并启用 xrdp、xorgxrdp 和图形桌面。使用 Xorg 会话。启用 xrdp-chansrv、cliprdr 和 rdpdr 后可使用文件剪贴板和目录重定向。 | 启用 OpenSSH Server 和 SFTP 子系统。 |
| Apple Silicon Mac | 安装 macrdp，在已登录的图形会话中授予它屏幕录制和辅助功能权限。 | 在系统设置中启用「远程登录」，并授权目标用户。 |

服务端准备步骤见 [Microsoft 远程桌面](https://learn.microsoft.com/windows-server/remote/remote-desktop-services/remotepc/remote-desktop-allow-access)、[xrdp](https://github.com/neutrinolabs/xrdp) 和 [macrdp](https://github.com/clintcan/macrdp)。

只开放 SSH 端口的桌面主机可以通过 SSH 隧道连接，目标机需要已运行 RDP 服务。在「高级选项」中启用隧道，分别填写跳板账户和目标账户。同机隧道可以使用相同主机名。第一次连接会展示 SSH 主机密钥或不受系统 CA 信任的 RDP 证书指纹，核对后可保存。更换密钥或证书时，应先核对新的服务器身份。SSH 主机记录在应用配置目录的 `known_hosts`，RDP 证书由 FreeRDP 管理。隧道模式使用目标主机名和端口进行 RDP 身份校验。

桌面默认按视图区实际像素请求分辨率，也可以选 720p、1080p、1440p 或 4K。底栏显示远端的实际尺寸。对于未提供动态显示通道的服务端，窗口按比例缩放。旧版 xrdp 如果在调整尺寸时中断协议协商，客户端会按所请求的尺寸重连一次，随后使用本地缩放。

## 剪贴板和文件

- 桌面中可双向复制 Unicode 文本、位图和普通文件。在本地文件管理器复制后，切到远端文件夹，使用远端系统的粘贴快捷键或菜单。**每个剪贴板文件最多 50 MiB**。远端文件按块接收到本地私有临时目录后进入系统剪贴板，应用运行期间可以粘贴到本地文件管理器。
- 传输区域显示文件名、方向、已传字节、总大小和结果。发送侧的「已发送」表示该文件的全部字节范围已交付协议栈。接收侧的「已接收」表示可从本地剪贴板粘贴。
- 桌面连接可勾选 SFTP。终端连接自动提供 SFTP。打开「文件」后，双击目录进行浏览，用「上传」「下载」传输大文件。也可在一栏复制普通文件，再在另一栏粘贴。粘贴沿用 50 MiB 上限，上传和下载按钮采用流式传输。已有同名目标文件会保留。
- 只有 RDP 时，连接前选择本地共享目录，或从「文件」页选择目录并重连。远端文件管理器中的 `zterm` 驱动器可双向读写大文件。Windows 上可打开 `\\tsclient\zterm`。服务器策略须允许驱动器重定向。
- SSH 终端支持 PTY、窗口缩放、中文、ANSI 颜色和全屏终端程序。拖选后使用 Ctrl+Shift+C 复制，Ctrl+Shift+V 粘贴，macOS 也可用 Command+C/V。Ctrl+C 会传给远端进程。

## 从源码构建

使用支持 Rust 2024 的当前 stable 工具链、C 编译器和 FreeRDP 3.9 或更高版本的开发库。在 Ubuntu 24.04 启用发行版更新源后可运行以下命令。

```sh
sudo apt install build-essential pkg-config freerdp3-dev libxkbcommon-dev libwayland-dev fonts-noto-cjk
cargo run --release --locked
```

macOS 安装 Xcode Command Line Tools，再安装 `pkg-config` 和 `freerdp`。Windows 可在 MSYS2 UCRT64 使用匹配的 GCC、pkgconf、FreeRDP 开发包和 Rust GNU 工具链。SDK 提供 `lib`、`include/freerdp3` 和 `include/winpr3` 时也可直接设置 `FREERDP_DIR` 指向 SDK 前缀。运行时需能找到匹配的原生动态库。

```sh
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked
```

## 发布方式

GitHub Actions 在 Linux、Windows 和 Apple Silicon macOS 运行器上分别执行测试、构建 Release 并打包。向 `main` 推送代码时会运行该流程，也可在 Actions 的 **Build and release** 页面手动触发。三端成功后，流程读取 `Cargo.toml` 的版本号，为新版本发布三个发布包和 `SHA256SUMS`。已公开的版本会保留原有附件。发布下一个版本时同步更新 `Cargo.toml` 和 `Cargo.lock`。

## 真实服务验证

测试入口在 `src/live_tests.rs`。只在隔离的测试账户与显示器上运行显式标记的集成测试。它们会接受测试主机指纹、写入测试文件，并操作测试显示器的剪贴板。使用独立的应用配置目录。

| 测试 | 环境与操作 |
| --- | --- |
| `sftp_roundtrip_and_pty` | 设置 `ZTERM_TEST_SSH_HOST`、`ZTERM_TEST_SSH_PORT`、`ZTERM_TEST_SSH_USER`、`ZTERM_TEST_SSH_KEY` 和可写的 `ZTERM_TEST_REMOTE_DIR`。验证 PTY 尺寸和超过剪贴板上限的 SFTP 文件内容。 |
| `rdp_input_to_decoded_pixel` | 设置 `ZTERM_TEST_RDP_HOST`、`ZTERM_TEST_RDP_PORT`、`ZTERM_TEST_RDP_USER`、`ZTERM_TEST_RDP_PASSWORD`。在远端测试显示器运行下方的 echo 程序。设置 `ZTERM_TEST_INPUT=1` 可检查连续按键、拖动和滚轮，设置 `ZTERM_TEST_TUNNEL=1` 可经上述 SSH 地址转发，设置 `ZTERM_TEST_RESIZE=1` 可检查尺寸调整与旧服务端的恢复行为。 |
| `xrdp_native_clipboard` | Linux 上使用同一台测试机的两个隔离 X11 显示器，客户端使用 `DISPLAY`，远端使用 `ZTERM_TEST_REMOTE_DISPLAY`。指定 `ZTERM_TEST_MAPPED_DRIVE` 为远端挂载的 zterm 目录，安装 `xclip` 并启用 xrdp-chansrv 的 FUSE。验证两端系统剪贴板中的文字、像素、文件内容及共享目录双向读写。 |

```sh
cc tests/fixtures/echo.c -lX11 -o /tmp/zterm-echo
# 在远端测试显示器中运行 /tmp/zterm-echo
cargo test --locked rdp_input_to_decoded_pixel -- --ignored --nocapture
```

要包含窗口呈现时间，可在隔离的 X11 客户端显示器上编译 `tests/fixtures/window_latency.c`（链接 `-lX11 -lXtst`），连接该测试桌面，并以黑白方块内部的本地屏幕坐标为参数运行。它发送 64 次按键并读取客户端实际窗口像素。物理键盘、显示器扫描输出及面板响应时间需通过高速录像另测。

### v0.1.0 验收记录

Ubuntu 24.04 x86-64 上使用本地 OpenSSH 和独立的 xrdp 0.9.24 / xorgxrdp 图形会话。服务端输出 1920×1080，客户端为 Xvfb 中的 zterm Release 窗口。下面按窗口实际显示的黑白变化计时。每组包含 64 次按键，另外预热两次。受载测试期间，另一个 zterm 测试会话持续进行 50 MiB + 1 字节的 SFTP 往返传输。[v0.1.0 发行页](https://github.com/zzhtl/zterm/releases/tag/v0.1.0)

| 路径 | 窗口 P50 | 窗口 P95 |
| --- | ---: | ---: |
| 本机回环，RDP 直连 | 40.27 ms | 42.36 ms |
| 同上，同时传输文件 | 39.83 ms | 43.78 ms |
| SSH 隧道，双向各增加 20 ms 网络延时 | 55.77 ms | 59.25 ms |
| 同上，同时传输文件 | 55.85 ms | 58.49 ms |

同机实测还覆盖了连续按键、鼠标拖动和滚轮、分辨率重协商恢复、真实 PTY 尺寸调整、双向文字和位图、双向 50 MiB 文件剪贴板、共享目录双向读写，以及 SFTP 文件内容逐字节一致。Linux 原生 Wayland 窗口在隔离的 Weston 中完成启动和画面提交。Wayland 剪贴板需要合成器提供数据控制协议或可用的 XWayland 剪贴板。

另用 FreeRDP Shadow 的 X11 共享桌面验证了 NLA 登录和键鼠回显。该服务端 32 次按键到解码像素变化的 P95 为 157 ms，超过局域网 70 ms 目标，服务端采集与编码也会影响延迟。

以上数据来自 Linux 测试环境。Windows 和 macOS 客户端的跨系统桌面互操作、Wayland 系统文件管理器互粘，以及物理键盘到显示器的高速录像测量，仍待对应设备验收。
