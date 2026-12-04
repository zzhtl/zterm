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

窗口顶部的**主机下拉列表**可以在已打开的桌面和终端间切换。打开列表后输入主机名、IP、账户或协议，可同时筛选已打开会话和最近连接。选择「新建连接」打开另一台主机。切换时原会话继续运行，上传、下载和已开始的剪贴板文件传输也会继续。切回来可继续使用同一终端 Shell、桌面和文件面板。只有「断开」会关闭当前连接。

成功连接的主机会出现在「最近连接」。重启后可以选中记录，补充密码或私钥口令再连接。记录存放在用户配置目录的 `zterm/hosts.json`，保存协议、地址、账户及非敏感连接选项。密码、私钥口令和本地共享目录授权不会写入记录。后台主机的剪贴板更新会等到切回时显示。跨主机粘贴可在目标桌面使用 Ctrl+V。

Linux 使用系统的 Vulkan 或 OpenGL 驱动。若精简系统缺少运行依赖，Ubuntu 24.04 可安装发行版更新源的 `libfreerdp-client3-3`。H.264 会话需要 FreeRDP SDK 本身带有 H.264 解码支持。X11 上使用软件 GPU 时，桌面画面通过 X11 子窗口只更新变化区域。Wayland 上使用 wgpu。中文界面优先使用系统的中文字体，Linux 可安装 Noto Sans CJK。

## 连接远端

| 被控系统 | 桌面服务 | 终端和 SFTP |
| --- | --- | --- |
| Windows | 在专业版、企业版、教育版或 Windows Server 上启用远程桌面，并授权远端账户。家庭版可以运行客户端。 | 在 Windows 可选功能中安装并启用 OpenSSH Server。 |
| Ubuntu / 桌面 Linux | 安装并启用 xrdp、xorgxrdp 和图形桌面。使用 Xorg 会话。启用 xrdp-chansrv、cliprdr 和 rdpdr 后可使用文件剪贴板和目录重定向。 | 启用 OpenSSH Server 和 SFTP 子系统。 |
| Apple Silicon Mac | 安装 macrdp，在已登录的图形会话中授予它屏幕录制和辅助功能权限。 | 在系统设置中启用「远程登录」，并授权目标用户。 |

服务端准备步骤见 [Microsoft 远程桌面](https://learn.microsoft.com/windows-server/remote/remote-desktop-services/remotepc/remote-desktop-allow-access)、[xrdp](https://github.com/neutrinolabs/xrdp) 和 [macrdp](https://github.com/clintcan/macrdp)。

桌面会先直连目标 RDP 端口。如果 TCP 连接被拒绝、超时或目标网络不可达，客户端会使用同一台主机的 SSH，并由它转发到远端回环地址上的 RDP 服务。SSH 默认使用上方的用户名和密码。SSH 和 RDP 账户不同时，可在「高级选项」中单独设置目标 SSH 账户、私钥或端口。勾选「使用指定 SSH 跳板」会直接通过指定跳板访问目标。

Windows 域账号可以输入 `域\用户名`，也可以在高级选项单独填写域。`用户名@域` 会作为完整用户名发送。RDP 已经应答后出现的认证或证书错误会直接显示。服务端明确报告密码错误时，界面会提示「RDP 密码错误」。服务端只报告通用登录拒绝时，请核对远程桌面的用户名、密码和域。在「错误详情」中可以查看或复制目标地址、连接方式以及 FreeRDP 返回的错误名和十六进制代码。桌面通过 SSH 转发时仍需要有效的 RDP 账户。

第一次连接会展示 SSH 主机密钥或不受系统 CA 信任的 RDP 证书指纹，核对后可保存。更换密钥或证书时，应先核对新的服务器身份。SSH 主机记录在应用配置目录的 `known_hosts`，RDP 证书由 FreeRDP 管理。隧道模式使用目标主机名和端口进行 RDP 身份校验。

SSH 在 TCP 连通后开始等待握手响应。每次收到服务器的握手数据都会重新计时，连续 5 秒没有响应就显示「SSH 握手超时」并关闭本次连接。首次核对主机指纹时暂停计时，确认后重新计时。

通过 SSH 访问 RDP 会话代理时，重定向后的桌面连接继续走同一条 SSH 连接，使用 FreeRDP 请求的目标地址和端口。只有跳板能解析的后端主机名由跳板解析。首次验证后端证书时，提示框显示实际后端主机和端口。文件面板使用连接表单里配置的 SSH 主机。

桌面默认按视图区实际像素请求分辨率，也可以选 720p、1080p、1440p 或 4K。底栏显示远端的实际尺寸。对于未提供动态显示通道的服务端，窗口按比例缩放。旧版 xrdp 如果在调整尺寸时中断协议协商，客户端会按所请求的尺寸重连一次，随后使用本地缩放。

## 剪贴板和文件

- 桌面中可双向复制 Unicode 文本、位图和普通文件。在本地文件管理器复制后，切到远端文件夹，使用远端系统的粘贴快捷键或菜单。**每个剪贴板文件最多 50 MiB**。远端文件按块接收到本地私有临时目录后进入系统剪贴板，应用运行期间可以粘贴到本地文件管理器。
- 传输区域显示文件名、方向、已传字节、总大小和结果。发送侧的「已发送」表示该文件的全部字节范围已交付协议栈。接收侧的「已接收」表示可从本地剪贴板粘贴。
- 桌面和终端会话默认展开「文件」面板，左栏显示本机目录，右栏显示目标机的 SFTP 目录。双击文件夹进入目录，单击选中文件或整个文件夹，再用「上传 →」或「← 下载」传入对侧当前目录。目录会保留子目录和空目录，符号链接和特殊文件会提示错误。只有传输成功才会显示最终名称，已有同名文件或目录会保留。手动刷新或传输完成后，同一目录中仍可见的原选中项会保持选中。切换主机时文件面板保留当前目录，正常退出程序时会等待已取消的上传清理临时文件。
- 文件面板的上传和下载支持大文件，跨栏复制粘贴普通文件沿用 50 MiB 单文件上限。同机 SSH 隧道和 SSH 终端会复用已登录的 SSH 连接。远端未开启 SFTP 时，左栏仍可浏览，启用服务后点「刷新」可重新连接。工具栏的「文件」按钮可收起面板。
- 只有 RDP 时，连接前选择本地共享目录，或从「文件」页选择目录并重连。远端文件管理器中的 `zterm` 驱动器可双向读写大文件。Windows 上可打开 `\\tsclient\zterm`。服务器策略须允许驱动器重定向。
- 点击「查找文件」，在本地或远端栏输入部分文件名可筛选当前目录，支持中文和英文大小写忽略。点击「搜索子目录」从该栏当前路径递归查找文件和文件夹，双击结果会打开所在目录并选中条目。收起「查找文件」会停止搜索并恢复目录列表。搜索跳过符号链接，达到 1,000 个结果时停止。

## SSH 终端与脚本

- 终端支持 PTY、窗口缩放、中文、ANSI 颜色和全屏终端程序。拖选文字后松开鼠标即可复制，Ctrl+Shift+C 可再次复制。
- 在普通终端中，用滚轮或触控板翻看历史输出，也可用 Shift+PageUp / Shift+PageDown 翻页。Shift+Home 跳到最早保留的输出，Shift+End 回到最新输出。使用备用屏幕的全屏程序仍会收到这些按键。
- 点「查找」或按 Ctrl+Shift+F（macOS 也可用 Command+F）搜索当前终端的回滚历史。在查找框用 Enter / Shift+Enter 跳到下一处或上一处，Esc 返回终端。
- Ctrl+Shift+V 粘贴命令，macOS 也可用 Command+C/V。复制一条命令时，末尾附带的换行会被去掉，按 Enter 才会执行。多行内容先进入可编辑预览，点「发送到终端」后按远端程序的粘贴模式处理。在启用了括号粘贴的 Shell 中可以继续编辑并按 Enter 执行。Ctrl+C 仍然传给远端进程。
- 连接 SSH 终端后，点「运行脚本」，核对目标主机，粘贴 Shell 正文或选择本地 UTF-8 脚本，选择 sh 或 bash 后点「执行」。脚本在该账户的新进程中运行，解释器需已安装。执行期间可以继续使用原终端、传输文件或切换主机，每个会话可同时运行一个脚本。
- 结果显示退出码或终止原因，标准输出和标准错误按到达顺序写入本机私有临时文件。预览可翻阅末尾 1 MiB，点「完整日志」可从头分页查看，结束后可「另存完整输出」。收起面板会保留任务和结果，「关闭结果」或关闭会话会清理临时日志。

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
| `automatic_ssh_desktop_and_file_panel_share_connection` | 配置仅监听远端回环地址的 RDP，并把 `ZTERM_TEST_SSH_HOST` 设为该机 SSH 可达、RDP 不可直连的地址。验证桌面回退和 SFTP 连接复用。 |
| `wrong_rdp_password_reports_code_without_trying_ssh` | 为隔离测试账户显式设置 `ZTERM_TEST_BAD_RDP_PASSWORD`，验证认证被拒时的提示和原始错误码。 |
| `transfer_selected_folders_both_ways` | 使用上述 SSH 测试账户和可写目录，检查整目录上传、下载、空目录和同名保护。 |
| `background_transfer_navigation_and_shutdown_cleanup` | 使用本机隔离的 SSH/SFTP 测试服务，并设置同一文件系统上可写的 `ZTERM_TEST_REMOTE_DIR`，验证后台上传期间的目录切换和退出清理。 |
| `sftp_recursive_search_reuses_connection_and_locates` | 使用回环 SSH/SFTP 测试账户和同一文件系统上的 `ZTERM_TEST_REMOTE_DIR`，核对递归结果的父目录与选中名称。 |
| `script_exec_duplex_complete_output_and_disconnect` | 使用带 sh、bash 的回环 SSH 测试账户，验证 stdout、stderr、非零退出、100 MiB 完整日志、另存内容和中断状态。 |
| `ssh_silent_banner_times_out` | 在本机临时端口接受 TCP、读完客户端标识后保持静默，检查约 5 秒后出现超时提示、服务端读到连接关闭。 |
| `ssh_slow_host_confirmation_can_still_login` | 在全新的测试配置目录中设置 SSH 测试账户及已核对的 `ZTERM_TEST_SSH_FP`，等待 17 秒再接受指纹，验证远端命令能够执行。 |
| `rdp_broker_redirect_via_ssh` | 使用下述单次重定向代理、SSH 跳板和后端桌面，检查两个证书的目标、指纹及后端画面。 |
| `changed_port_over_real_ssh` | 在跳板的 `127.0.0.3:3391` 提供连接后返回 `zterm alternate port` 加换行的测试服务，验证两种隧道都能使用变更后的端口。 |

```sh
cc tests/fixtures/echo.c -lX11 -o /tmp/zterm-echo
# 在远端测试显示器中运行 /tmp/zterm-echo
cargo test --locked rdp_input_to_decoded_pixel -- --ignored --nocapture
```

要包含窗口呈现时间，可在隔离的 X11 客户端显示器上编译 `tests/fixtures/window_latency.c`（链接 `-lX11 -lXtst`），连接该测试桌面，并以黑白方块内部的本地屏幕坐标为参数运行。它发送 64 次按键并读取客户端实际窗口像素。测量 SSH 窗口回显时，可在隔离的远端终端运行 `python3 tests/fixtures/terminal_echo.py`，将同一测量工具的坐标放在终端首行前 32 个字符内，避开工具栏。需要先让客户端窗口获得键盘焦点。每组预热两次并采样 64 次，重复三组，比较各组 P95 的中位数。按 Ctrl+C 退出终端夹具。物理键盘、显示器扫描输出及面板响应时间需通过高速录像另测。

### Ubuntu 重定向测试夹具

客户端与跳板放在不同网络命名空间。跳板上同时运行 OpenSSH、监听 `127.0.0.1:3390` 的测试代理，以及监听 `127.0.0.3:3390` 的后端 RDP 桌面。后端用独立证书和测试账户，在测试显示器运行 `echo.c`。代理每次只处理一个连接，使用 FreeRDP 的服务端 API 发送标准重定向。

```sh
cc tests/fixtures/redirect_broker.c -o /tmp/zterm-broker $(pkg-config --cflags --libs freerdp-server3 freerdp3 winpr3)
/tmp/zterm-broker broker.crt broker.key test.sam
```

为每次试验使用全新的 `XDG_CONFIG_HOME`，在其 `zterm/known_hosts` 中预置测试跳板的可信公钥。设定 SSH、RDP 测试账户和 `ZTERM_TEST_RDP_PORT=3390`。将 `ZTERM_TEST_BROKER_FP`、`ZTERM_TEST_BACKEND_FP` 设为各测试证书的 SHA-256 指纹（冒号分隔的十六进制），`ZTERM_TEST_REDIRECT_BACKEND` 设为 `127.0.0.3:3390`。显式跳板模式使用 `ZTERM_TEST_RDP_HOST=127.0.0.1`。自动回退模式使用跳板主机名和 `ZTERM_TEST_AUTO_TUNNEL=1`。设置 `ZTERM_TEST_REJECT_BACKEND=1` 可检查拒绝后端证书会终止连接。

代理末尾加 `--dns` 可测试仅跳板可解析的域名。此时在跳板将 `backend.zterm.test` 指向上述后端，后端证书应包含该 DNS 名，客户端把预期后端设为 `backend.zterm.test:3390`。标准重定向报文提供后端地址，更换端口的测试单独覆盖 SSH 转发调用。[微软 RDP 重定向报文说明](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/df3d59e6-30a8-4a36-bd2d-9d11bcd96c3e)

### 文件查找与脚本执行的回显测试

Ubuntu 24.04 x86-64、本机回环、1120×760 的 Xvfb 客户端窗口，文件面板展开。两版均使用 Release 构建，每组采样 64 次，表中为三组窗口 P95 的中位数。SSH 空闲对照交替切换前台窗口。递归测试通过同一 SSH 连接搜索包含 10 万个文件的目录树。脚本测试通过独立通道持续写入 100 MiB 输出。

| 窗口回显场景 | 改动前 `51cee4d` | 本次实测 |
| --- | ---: | ---: |
| SSH 空闲 | 25.27 ms | 27.92 ms |
| SSH，同时递归查找远端文件 | — | 26.04 ms |
| SSH，同时运行脚本并显示输出 | — | 30.14 ms |
| SSH，同时运行脚本并收起输出面板 | — | 26.77 ms |
| RDP 直连 xrdp / xorgxrdp，1920×1080 | 42.07 ms | 41.73 ms |
| RDP 直连 xrdp / VNC，1920×1080 | 74.38 ms | 74.30 ms |

同机 Release 测试对 10 万条已加载的文件名完成一次子串筛选耗时 11.3 ms。脚本集成测试逐字节检查了另存的 100 MiB 输出和末尾标记。另测 FreeRDP Shadow，32 次按键到解码像素的 P95 为 188.60 ms。该后端与 xrdp / VNC 均超过 70 ms 目标。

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
