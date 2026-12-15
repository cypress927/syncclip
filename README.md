# SyncClip

[简体中文](#简体中文) · [English](#english) · [Build & test](#build-and-test)

在一台 Windows 电脑上复制，在同一局域网的另一台电脑上粘贴。文字和截图随记录同步，文件按需传输。

Copy on one Windows PC and paste on another over your LAN. Text and screenshots travel with each entry. Files transfer on demand.

## 简体中文

SyncClip 是用 Rust 编写的 Windows x64 托盘应用。设备直接通过局域网通信，无需账号或中转服务器。你可以在面板里搜索群组记录，也可以让其他设备刚复制的内容直接出现在本机系统剪贴板中。

> [!IMPORTANT]
> **程序运行时，本机新复制的内容会自动共享给同组设备。** 关闭「自动同步到系统剪贴板」只影响本机接收方式。密码等敏感内容也可能被共享，请只加入可信群组。关闭窗口后程序仍在托盘运行，选择「退出 SyncClip」可停止监听。

### 连接两台电脑

1. 按[构建说明](#build-and-test)生成 `syncclip.exe`，将它放到两台电脑各自的可写目录并运行。首次启动时，每台电脑都有自己的群组。
2. 在电脑 A 查看「本机邀请码」。在电脑 B 点击「加入群组」，输入 A 显示的 4 位数字，点击「请求加入」。核对两端的设备名称和验证码，在 A 上同意。B 成功加入后会退出原群组。
3. 在 A 复制一段文字，打开 B 的托盘面板，找到这条记录并点击「复制」。此时可在 B 的任意文本编辑器中粘贴。
4. 如果希望以后直接按 **Ctrl+V**，在 B 的「设置」里开启「自动同步到系统剪贴板」。如果希望双向直接粘贴，两台都开启。

每台设备独立设置，默认关闭。开启时不会把已有历史或离线补齐的记录写入系统剪贴板。

| 仅电脑 B 开启自动同步 | 电脑 A | 电脑 B |
| --- | --- | --- |
| A 复制文字 | 正常本机复制 | 收到记录，可直接粘贴 |
| B 复制文件 | 收到记录，本机剪贴板保持原样 | 正常本机复制 |

### 文件什么时候开始传输

复制文件时，其他设备先收到文件名、大小、SHA-256 摘要和可用的缩略图。来源电脑需要先读取文件计算摘要，大文件可能稍后才出现在列表里。请在拉取完成前保留原文件，并保持来源设备在线。

| 操作 | 结果 |
| --- | --- |
| 复制引用 | 将尚未缓存的文件放入系统剪贴板，目标应用读取时才开始拉取 |
| 拉取 | 提前缓存文件，保留当前系统剪贴板内容 |
| 复制 | 文件已缓存，直接复用本地副本。文字可复制全文或选区，截图按原图复制 |

同一文件版本的手动拉取和粘贴共用一个任务。可从托盘面板或传输窗口查看进度、暂停、继续或取消。短暂断网后会重试，手动暂停的任务会保持暂停。缓存完成后，「复制引用」原位变为「复制」。只接受本地文件路径的应用可先拉取再复制。

### 连接、存储与限制

- **找不到设备时**，在邀请端的「成员」中查看 IPv4 地址和端口，填入加入窗口的可选地址栏。自动发现使用 UDP `47865`，数据传输使用动态 TCP 端口。邀请码在 10 分钟后或接受申请后刷新。
- **设备配对**使用 SPAKE2，组内通信使用 AES-256-GCM。获准的成员共享组密钥。本机历史、身份和群组凭据保存在 `%LOCALAPPDATA%\SyncClip`，记录可能包含明文和源文件路径。请勿分发该目录。
- **文件缓存**默认存放在程序旁的 `Files` 目录。目录不可写时会改用本机用户数据目录。在「设置 → 打开接收目录」可查看实际位置。「清空剪贴板」清理本机记录和受管缓存，未完成任务可选保留或取消。原文件及已粘贴到其他目录的副本会保留。来源端清空记录可能中断其他设备尚未完成的拉取。
- 每条记录最多支持 **128 个普通文件**。同批重名文件请分开复制，文件夹请先打包。文字、PNG 截图或文件信息及缩略图所在的单条记录上限为 30 MiB，文件正文分块传输，不受此限制。

[使用说明](./使用说明.txt) · [桌面端产品方案](./SyncClip-桌面端产品方案.md) · [Windows 传输验证与实现说明](./docs/windows-verification.md)

## English

SyncClip is a Rust system tray app for Windows x64. Your PCs communicate directly over the local network without an account or relay server. Search the group's clipboard history, or let a receiving PC put new entries straight onto its Windows clipboard. The desktop interface currently uses Simplified Chinese.

> [!IMPORTANT]
> **While SyncClip is running, it automatically shares new local copies with the group.** Turning off automatic clipboard updates only changes how this PC receives entries. Sensitive text such as passwords may still be shared. Pair only with trusted devices. Closing the window keeps the app running in the tray. Choose **退出 SyncClip** (Quit) to stop monitoring.

### Connect two PCs

1. [Build the app](#build-and-test). Place `syncclip.exe` in a writable folder on each PC and run it. Each PC starts in its own group.
2. Find the four-digit invitation code (**本机邀请码**) on PC A. On PC B, choose **加入群组** (Join group) and enter the code. Select **请求加入** (Request to join). Check the device names and matching verification digits, then approve the request on A. B leaves its previous group once pairing succeeds.
3. Copy some text on A. Open SyncClip from the tray on B, find the entry and click **复制** (Copy). Paste into a text editor on B.
4. To paste directly with **Ctrl+V** next time, enable **设置 → 自动同步到系统剪贴板** (Settings → Automatically update the system clipboard) on B. Enable it on both PCs for direct paste in both directions.

Each PC controls its own setting. It defaults to off. Only new, live entries update the system clipboard. Older entries stay in history, including those received after reconnecting.

| Only B has automatic updates enabled | PC A | PC B |
| --- | --- | --- |
| A copies text | Copies locally as usual | Receives the entry, ready to paste |
| B copies a file | Receives the entry and keeps its current clipboard | Copies locally as usual |

### When files transfer

Other PCs first receive the file name, size, SHA-256 digest and a thumbnail when available. Large files may take a moment to appear while the sender computes the digest. Keep the source PC online and the original file in place until the transfer finishes.

| Action | Result |
| --- | --- |
| 复制引用 · Copy reference | Places a virtual file on the clipboard. The transfer starts when the destination app reads it. |
| 拉取 · Fetch | Downloads the file into the cache and leaves the current clipboard unchanged. |
| 复制 · Copy | Reuses a cached file, copies all or part of a text entry, or copies a full-resolution screenshot. |

Fetching and pasting the same file version share one transfer. View progress, pause, resume or cancel from the tray panel or transfer window. SyncClip retries after brief network interruptions and respects manual pauses. **Copy reference** changes to **Copy** when the file is cached. For apps that require a local path, fetch first and then copy.

### Connectivity, storage and limits

- **Device discovery** uses IPv4 UDP port `47865`. Data travels over a dynamic TCP port. If discovery fails, open **成员** (Members) on the inviting PC and enter its IPv4 address and port in the optional address field on the joining PC. Codes refresh after ten minutes or an accepted request.
- **Device pairing** uses SPAKE2. Group traffic uses AES-256-GCM, and approved members share a group key. Local history, device identity and group credentials live in `%LOCALAPPDATA%\SyncClip`. History can contain plaintext and local file paths. Keep that directory private.
- **Cached files** go into `Files` beside the executable, with a fallback to local app data if the folder is read-only. Open **设置 → 打开接收目录** to see the active folder. **清空剪贴板** (Clear clipboard) clears local history and managed cache files. You can keep or cancel unfinished transfers. Originals and copies pasted elsewhere remain intact. Clearing a source entry can interrupt an unfinished fetch on another PC.
- Each entry supports up to **128 regular files**. Send files with identical names separately and archive folders first. The 30 MiB entry limit applies to text, PNG screenshots or file metadata with thumbnails. File contents transfer separately in chunks.

## Build and test

在 Windows x64 上安装 Rust 稳定版 MSVC 工具链、Visual Studio C++ 生成工具和 Windows SDK。以下命令在仓库根目录运行。

On Windows x64, install stable Rust with the MSVC toolchain, the Visual Studio C++ Build Tools and the Windows SDK. Run these commands from the repository root.

```powershell
cargo build --locked --release --bin syncclip
.\target\release\syncclip.exe
```

用 PowerShell 7 运行打包脚本，生成 `dist/SyncClip-Windows-x64.zip`。压缩包仅含可执行文件和中文使用说明。

Run the packaging script in PowerShell 7 to create `dist/SyncClip-Windows-x64.zip`. The archive contains the executable and a Simplified Chinese user guide.

```powershell
.\package.ps1
```

### 验证 · Verification

```powershell
cargo test --locked --workspace --all-targets
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo run --locked --example loopback
```

网络测试在本机通过回环 TCP 运行。资源管理器粘贴使用本机生成的测试文件验证。两台实体电脑之间的传输和登录自启仍待实测。

Network tests use loopback TCP on one machine. File Explorer paste was tested with a locally generated file. Transfers between two physical PCs and launch at Windows sign-in still need verification.

- [`syncclip-core`](./crates/syncclip-core/src) — 局域网配对、传输和缓存 · LAN pairing, transfers and cache
- [`syncclip-windows`](./crates/syncclip-windows/src) — 系统剪贴板、虚拟文件和托盘界面 · Windows clipboard, virtual files and tray UI
- [Windows 验证指南](./docs/windows-verification.md) — 复测传输和资源管理器粘贴 · Transfer and File Explorer test procedures in Chinese
