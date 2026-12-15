# SyncClip

SyncClip 是一款 Windows x64 局域网剪贴板工具。实际用法见[使用说明](./使用说明.txt)。[产品方案](./SyncClip-桌面端产品方案.md)保留了交互目标和后续验收项。

## 使用桌面版

解压发布包，在每台电脑启动 `syncclip.exe`。首次运行建立个人群组，接入系统剪贴板和开机自启均默认关闭。用另一台电脑显示的四位码申请加入，双方核对设备与验证码，邀请端确认。两端分别开启「接入系统剪贴板」后，从下一次系统复制起自动收发。关闭接入时可手动分享当前剪贴板、拖入文件、在面板内粘贴或浏览本机历史。

- 文字保留原文，截图同步 PNG，图片文件仍按文件处理。多文件保留一条记录，按项控制拉取。
- 每个文件版本共用一个拉取任务。未缓存时显示「复制引用」，完成后原位切换为「复制」。程序在可执行文件旁的 `Files` 目录保存校验后的文件，按内容摘要分目录。目录不可写时会提示并回退到用户数据目录。
- 传输支持暂停、继续、取消、短暂断连重试和重启后按偏移恢复。托盘和传输框控制同一任务。关闭窗口收起到托盘，再次启动会唤醒原面板。设置或托盘菜单可以彻底退出。
- 清空针对本机。未完成的接收任务可选保留或取消。清空本机源记录后不再接受相应的新文件读取，其他设备未完成的拉取可能因此中断。已粘贴到其他位置的文件保留。
- 配对使用 SPAKE2，每台邀请设备的四位码独立刷新。组内连接使用 AES-GCM。发现使用 IPv4 UDP 47865，数据连接使用动态 TCP 端口。自动发现不可用时，在加入窗口填写邀请端成员页的 IPv4 地址和端口。
- 只在可信设备之间使用。已批准成员共享组密钥。历史记录、设备身份和组凭据保存在 `%LOCALAPPDATA%\SyncClip`，本机记录包含明文及本机源路径。不要复制此目录给其他设备。应用尊重支持的禁止同步和禁止留史标记，未标记的内容仍可能包含敏感信息。

## 构建和分发

在项目根目录使用 Windows MSVC Rust 工具链。运行 `cargo run --locked --release --bin syncclip` 启动桌面版，或使用 PowerShell 7 运行 `./package.ps1`。发布脚本只打包程序及使用说明，排除源码、历史记录、设备密钥和缓存。

| 产物 | 位置 |
| --- | --- |
| Windows 程序 | `target/release/syncclip.exe` |
| 可分发压缩包 | `dist/SyncClip-Windows-x64.zip` |
| 开发验证工具 | `cargo run --locked --example transfer_probe` |

## 已验证范围

1. 本机使用独立的两至三个实例，通过实际回环 TCP 连接验证配对、入组确认、拒绝、过期码、离组、记录同步、离线补齐、断网重连和组隔离。桌面集成测试覆盖从文件元数据、OLE 读取、暂停继续到离线缓存、重启和清空后保留副本。
2. 在 Windows 实际启动桌面版并检查成员、加入、设置、默认开关、关闭到托盘和重复启动唤醒。多网卡场景从虚拟默认路由切换到局域网地址。
3. 在资源管理器中使用真实 Ctrl+V。验证程序复用桌面版的 `Clipboard`、`IDataObject`、`IStream` 和共享任务，以本机限速生成的数据替代远端设备。首次粘贴前进度为零，从原生弹窗在 17% 暂停、托盘继续，再从托盘在 42% 暂停，两处均显示 7,077,888 字节。恢复完成后，同一引用分别粘贴到两个空目录。每份 16,777,216 字节，SHA-256 均为 `BA29BC6E972E5C2870FD5470D9FA02766B4C51EBFFF88982F8452C61EC655292`。

## 当前边界

- 实际两台物理电脑、跨路由网络和登录后的开机自启尚未联合验证。网络测试仅在本机回环进行，第三方程序是否接收虚拟文件取决于该程序。
- 支持普通文件，不支持文件夹。单条至多 128 个文件，同批同名文件需分开分享。记录包上限 30 MiB，包括截图或文件信息及缩略图，文件正文走分块传输。首次分享需通读源文件计算 SHA-256。大文件缓存启动时会重新核验，可能延长启动时间。
- 缓存完成表示本机文件可用，目标应用能否写出副本需独立判断。资源管理器以外的应用可能提前读取、另行弹窗或仅支持本地路径。必要时先拉取再复制。

## 开发验证工具

运行 `cargo run --locked --example transfer_probe`，或打开构建好的 `target\release\examples\transfer_probe.exe`。启动只显示一条 16 MiB 的测试记录，不读取或替换剪贴板。程序用本机生成的字节模拟限速来源。选择一个入口后，点窗口右上角的关闭按钮可收起面板，单击托盘图标可重新打开。点「退出验证」结束本轮测试。

| 测试入口 | 行为 | 对系统剪贴板的影响 |
| --- | --- | --- |
| 手动拉取 | 通过文件流填充本地缓存 | 无 |
| 系统写入 | 通过 [Windows 文件夹接收接口](./crates/syncclip-windows/examples/transfer_probe/shell_drop.rs) 把虚拟文件写入新建的空临时目录，另行逐字节校验输出 | 无 |
| 复制引用 | 确认后发布虚拟文件「项目素材.bin」，供资源管理器或其他应用粘贴 | **替换当前内容，原内容不会恢复** |

也可在 Cargo 命令后追加 `-- --pull`、`-- --shell-drop` 或 `-- --clipboard` 直接进入对应模式。命令行指定 `--clipboard` 就会直接替换系统剪贴板。退出时仅在仍拥有该剪贴板内容时解除引用，保留用户后来复制的新内容。验证程序退出时释放临时缓存与「系统写入」的临时目标。用户通过粘贴自行保存的文件仍然保留。正式产品的缓存策略见产品方案。

### 已在本机验证

- 在「系统写入」中，Windows 文件夹接收虚拟文件时只出现一个传输框。原生框在 23% 暂停，托盘显示已暂停。托盘继续后进度增长。在 37% 从托盘暂停，两处同时显示 6,356,992 字节。从暂停窗口继续后，16,777,216 字节全部写出并通过校验。
- 分别从原生框取消，以及原生框暂停后从托盘取消，传输窗口均关闭，托盘显示「已取消」。自动化测试另行覆盖取消后重新粘贴、旧流和旧取消回执失效、暂停时重复请求、重复输出复用缓存。
- 「手动拉取」也通过了交叉暂停、继续与取消验证。缓存就绪后传输控件收起。进度按本机已接收的字节计算，缓存完成与目标落盘分别判断。

### 为什么只有一个任务

三个入口都使用相同的 `Session` 逻辑，记录和进度窗口只读取状态、提交命令。发布引用、枚举格式、打开流都不会预取文件。发生实际读取才开始拉取。已有缓存直接供给目标，用户暂停后重复请求不触发继续，取消后要有新请求才会重新拉取。

本机对照测试中，给虚拟文件设置 [FD_PROGRESSUI](https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/ns-shlobj_core-filedescriptorw) 会让文件夹弹出只能取消的进度框。原型省略此标记，在传输开始时通过 [IOperationsProgressDialog](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-ioperationsprogressdialog) 创建一个能暂停的 Windows 原生框。原生框主动暂停时保留它。托盘主动暂停时，Shell 没有直接设置暂停按钮的接口，因此暂时换成 SyncClip 的 Win32 暂停窗口，显示相同的进度、继续和取消。恢复时重新显示原生框，底层任务和文件流保持不变。

### 如何复测资源管理器 Ctrl+V

「系统写入」直接调用文件夹的 `IDropTarget`。验证系统剪贴板请使用「复制引用」。选「复制引用」并确认后，在空目录粘贴。检查是否只出现一个进度框、交叉控制、取消后重新粘贴、再次粘贴是否复用缓存，以及中途复制其他内容后退出是否保留新内容。

其他目标应用可能自行显示界面或提前请求内容。程序无法接管其他进程已有的窗口。数据源依照 [IStream 读取请求](https://learn.microsoft.com/en-us/windows/win32/api/objidl/nf-objidl-isequentialstream-read)供给字节，不能仅凭停读推断暂停。协商使用 [IDataObjectAsyncCapability](https://learn.microsoft.com/en-us/windows/win32/api/shldisp/nn-shldisp-idataobjectasynccapability) 的目标可以在结束时报告取消。

## 复现验证

在项目根目录使用 Rust 稳定版和 Windows MSVC 工具链运行。已在本机 Rust 1.100.1、x86_64-pc-windows-msvc 下通过。

```powershell
cargo run --locked --example loopback
cargo test --locked --workspace --all-targets
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
```

依赖已缓存时可给 Cargo 命令加 `--offline`。loopback 示例只使用本机回环地址、临时目录和生成的 1 MiB 数据。第一条 TCP 连接传输一半后关闭，第二条连接按偏移量补齐。来源断开后从缓存生成两个独立文件，清空缓存后再次校验输出。退出时清除演示临时目录。自动化测试不读取或改写当前系统剪贴板。

## 代码边界

- [syncclip-core](./crates/syncclip-core/src/transfers.rs) 负责同一文件版本的唯一拉取任务。面板与系统粘贴共用 `request`。只有收到 `Access::Read` 时才发起对应的数据读取。已有任务返回 `Pending`，完整缓存返回 `Local`。只有手动暂停的任务响应 `resume`，只有等待来源的任务响应 `reconnected`。
- [磁盘缓存](./crates/syncclip-core/src/cache.rs) 以 SHA-256 标识内容，断点由临时文件长度确定。完整校验通过后才发布为可用缓存。文件内容与用户粘贴位置独立。一个运行实例应持有一个 `Transfers`，不要在窗口或剪贴板回调中重复创建。
- [Session](./crates/syncclip-core/src/session.rs) 提供进度快照、共享控制和按需读取。每份测试文件创建一次，进度框、托盘和每个粘贴流使用同一份句柄。短暂断连时重试当前偏移量，暂停和取消可打断重试等待。
- [syncclip-windows](./crates/syncclip-windows/src/lib.rs) 提供单文件的 Shell 描述符、IDataObject、IStream 和 Windows 原生进度框。[传输验证程序](./crates/syncclip-windows/examples/transfer_probe/probe.rs) 让托盘消息和文件读取分别运行在独立线程。
- [局域网](./crates/syncclip-core/src/lan.rs) 负责发现、配对、加密连接、离线队列和按摘要读取分块。
- [系统剪贴板](./crates/syncclip-windows/src/clipboard.rs) 负责系统格式、异步文件引用和自写入抑制。[桌面程序](./crates/syncclip-windows/src/desktop/app.rs) 协调记录、群组、传输和设置，[文件任务](./crates/syncclip-windows/src/desktop/jobs.rs) 按摘要共享会话。
