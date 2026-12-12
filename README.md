# PortWeave

PortWeave 是一个轻量、现代的 Windows SSH 端口映射管理器。它使用
[Iced](https://github.com/iced-rs/iced) 构建原生界面，直接管理系统 OpenSSH
进程，不内置浏览器运行时，也不保存密码或私钥内容。

![Rust](https://img.shields.io/badge/Rust-1.88%2B-000000?logo=rust)
![Iced](https://img.shields.io/badge/Iced-0.14-2f81f7)
![License](https://img.shields.io/badge/license-MIT-green)

## 功能

- 支持远程转发 `RemoteForward` / `ssh -R`
- 支持本地转发 `LocalForward` / `ssh -L`
- 从当前用户的 `~/.ssh/config` 导入连接，支持递归发现 `Include` 文件
- 支持 `ProxyJump` / `ssh -J`，包括逗号分隔的多级跳板链
- 一键启动、停止单个或全部隧道
- 提供中文主界面、状态提示和系统托盘菜单
- 支持随 Windows 登录自动启动 PortWeave
- PortWeave 启动后自动启动指定隧道
- SSH 异常退出或启动失败后自动重连，采用有上限的指数退避
- 自动重连全部失败后强制发送 Windows 系统通知
- 关闭窗口后继续在系统托盘运行
- 实时显示 SSH 错误和异常退出状态
- 配置仅保存在本机 JSON 文件中
- 使用 Iced `tiny-skia` 软件渲染，避免引入 WGPU

## 配置示例

下面的 OpenSSH 配置：

```ssh-config
Host example-remote
  HostName 203.0.113.10
  User developer
  Port 2222
  ProxyJump bastion
  RemoteForward 127.0.0.1:7897 127.0.0.1:7897
```

在 PortWeave 中对应为：

| 字段 | 值 |
|---|---|
| 名称 | `example-remote` |
| 服务器 | `203.0.113.10` |
| 用户名 | `developer` |
| SSH 端口 | `2222` |
| 跳板机 | `bastion` |
| 方向 | `远程转发 (-R)` |
| 监听 | `127.0.0.1:7897` |
| 目标 | `127.0.0.1:7897` |

应用实际执行等价于：

```powershell
ssh -N -T -o ExitOnForwardFailure=yes -o BatchMode=yes `
  -o ServerAliveInterval=30 -o ServerAliveCountMax=3 `
  -p 2222 -J bastion `
  -R 127.0.0.1:7897:127.0.0.1:7897 developer@203.0.113.10
```

`203.0.113.10` 属于 RFC 5737 文档专用地址，请在本机界面中填写真实服务器信息；
不要把真实基础设施配置提交到 Git。

## 从 SSH config 导入

在隧道页点击 **导入 SSH 配置**。PortWeave 会读取当前用户的
`~/.ssh/config`，递归发现 `Include` 中的文件，并列出不含通配符的具体 `Host`
别名。选择一个连接后，再填写本地或远程端口映射即可保存。

普通 Host 解析完成后即可在列表顶部选择。可能触发 `Match exec` 的别名会列在后面，
点击 **解析并使用** 时才调用 OpenSSH。

连接参数通过 `ssh -G -F <config> <alias>` 交给系统 OpenSSH 解析，因此
`HostName`、`User`、`Port` 和 `ProxyJump` 会遵循 OpenSSH 的实际匹配结果。保存时
仍保留 `Host` 别名，使该别名下的 `IdentityFile` 等认证设置继续由 OpenSSH 管理；
导入后若修改了 SSH config 中的用户、端口或跳板链，请重新导入或在 PortWeave 中
同步编辑。

也可以不导入，直接在编辑页的 **跳板机（可选）** 中填写 `bastion`、
`user@bastion:2222`，或 `bastion-1,bastion-2`。PortWeave 将整个值作为一个 `-J`
参数传给 OpenSSH，不经过 shell 拼接。

## 运行

### Windows 安装包（推荐）

在 [GitHub Releases](https://github.com/yulianjie/ssh-port-mapping/releases) 下载
`PortWeave-<版本>-windows-x86_64-Setup.exe`，双击进入安装向导。
安装到当前用户的 `%LOCALAPPDATA%\Programs\PortWeave`，无需管理员权限，
创建开始菜单入口，并可选择创建桌面快捷方式。安装后可从开始菜单启动，
在 Windows **设置 → 应用 → 已安装的应用** 中卸载。

升级前请从托盘菜单退出 PortWeave（关闭窗口只会最小化到托盘），然后运行新版安装包。
升级与卸载均保留用户配置；卸载会移除指向该安装位置的开机启动项。
从便携版迁移后，如需开机启动，请在安装版设置中重新启用该选项。
安装包不捆绑 OpenSSH，仍需满足下方环境要求。

`PortWeave-windows-x86_64.zip` 是可选的免安装便携版。
`SHA256SUMS.txt` 同时提供安装包与 ZIP 的 SHA-256 校验值。

### 应用图标

窗口、系统托盘和 Windows EXE 使用统一的 PortWeave 图标，并在编译时内嵌，
运行时无需携带 `assets` 目录。SVG 源文件为 `assets/portweave.svg`，
Windows 图标为 `assets/portweave.ico`（16–256px，共 9 档尺寸）。

修改 SVG 后，运行以下命令同步生成 ICO、PNG、预览和窗口/托盘使用的 RGBA 数据，
然后重新构建应用。生成文件应一并提交；正常 Rust 构建无需 Python。

```powershell
python -m pip install resvg-py==0.5.0 Pillow
python scripts/convert_icon.py
```

Windows 构建通过 `winresource` 调用 Windows SDK 资源编译器嵌入 ICO。

### 环境要求

要求：

- Windows 10/11
- Rust 1.88 或更高版本（仅从源码构建时需要）
- Windows OpenSSH Client，且 `ssh.exe` 可从 `PATH` 找到
- 已配置的 SSH 密钥或 `ssh-agent`

```powershell
git clone https://github.com/yulianjie/ssh-port-mapping.git
cd ssh-port-mapping
cargo run --release
```

首次连接新服务器时，请先在终端中手动运行一次 `ssh user@host -p port`，核对并接受
服务器主机密钥。PortWeave 使用 `BatchMode=yes`，不会弹出密码或主机密钥输入框。

## 开机启动

在 **设置 → 应用行为** 中启用 **登录 Windows 时自动启动 PortWeave**。该选项写入
当前用户的 Windows 启动项，不需要管理员权限，也不会影响其他用户。若同时启用
**启动时隐藏窗口**，PortWeave 会在登录后直接进入系统托盘。

开机启动记录的是当前 `portweave.exe` 的完整路径。便携版解压后请先放到固定目录；
如果之后移动了程序，请在新位置运行 PortWeave，并将开机启动选项关闭后重新开启。
隧道编辑页中的 **PortWeave 启动时自动启动此隧道** 是独立设置，只有勾选的隧道
才会在应用启动后建立连接。

## 断线重连与通知

新建隧道和从旧版配置载入的隧道默认启用自动重连：总共重试 10 次，初始间隔 5 秒。
等待时间采用指数退避，每次翻倍并将单次等待限制在 5 分钟；默认序列为
`5、10、20、40、80、160、300、300、300、300` 秒。可以在隧道编辑页的
**断线恢复** 区域单独修改初始间隔、次数或关闭自动重连。SSH 异常退出以及无法启动
`ssh.exe` 都会进入同一套重试流程；用户手动停止隧道、删除隧道或退出 PortWeave
会立即取消待执行的重试。

如果一次重连后的连接连续运行至少 30 秒，本轮失败计数会视为已经恢复；以后再次断线
时重新获得完整的重试次数。等待期间，隧道卡片会显示下一次重试的倒计时和当前次数，
活动日志会保留每次调度、启动与最终失败结果。

所有重试均失败后，PortWeave 会在界面顶部和隧道卡片中保留错误，并强制请求发送
Windows 系统通知；此行为没有关闭开关，即使主窗口已经隐藏到托盘也会执行。可以在
**设置 → 应用行为** 中点击 **发送测试通知** 检查当前 Windows 通知环境。Windows
仍可能根据用户的勿扰或系统通知策略决定通知的最终呈现方式。

### 检查并手动释放远端端口

远程转发报告 `remote port forwarding failed for listen port ...` 时，应用会暂停该
隧道的自动重试。此错误也可能由远端转发策略造成，因此不会直接认定端口被占用。
在隧道卡片点击 **检查远端端口**，查看实际监听地址、进程 PID、启动时间和连接数。
检查通过当前隧道的 SSH 配置连接，检查连接本身不会创建端口转发。

如果占用者可识别为当前登录用户的单个 SSH 转发会话，且没有任务子进程或其他监听
端口，卡片会显示 **确认关闭并重连**。只有手动点击这个按钮，应用才会重新核对
远端机器、进程启动标识和监听 socket，然后正常终止该会话并重连原端口。
占用信息不能证明会话已经失效，关闭会中断该会话的全部转发连接，请先核对。
取消、重新检查、应用启动和自动重连都不会自行关闭远端进程。

此功能目前支持 Linux 远端，需要 `python3`；安全关闭还需要 Python 3.9+ 及内核
提供的 pidfd。进程信息不可见时，需要远端允许当前账户免交互执行 `sudo python3`。
应用不会询问或保存 sudo 密码，不会关闭业务进程、SSH 主服务或其他用户的会话，
也不会使用按端口批量终止进程的命令。权限不足、进程已变化或操作结果不明时，
必须重新检查并取得新的手动确认；不会自动重复关闭或升级为强制终止。

## 数据与安全

配置文件位于 Windows 用户配置目录：

```text
%APPDATA%\PortWeave\PortWeave\config\config.json
```

开发或集成测试时，可以只为测试进程设置 `PORTWEAVE_CONFIG_DIR`，将 `config.json`
重定向到隔离目录；未设置时始终使用上面的正常用户路径。

- 不保存密码、口令、私钥内容或 SSH agent 凭证。
- 私钥字段只保存用户选择的本地文件路径。
- SSH 参数通过 `Command` 参数数组传递，不经过 shell 拼接。
- SSH config 导入只保存连接字段和本地私钥路径引用，不复制私钥内容。
- 默认绑定地址为 `127.0.0.1`，避免无意暴露到所有网络接口。
- 远程转发是否能绑定非回环地址仍受服务器 `GatewayPorts` 设置约束。
- 退出应用时会停止所有由本次 PortWeave 会话创建的 SSH 子进程。

## 开发与验证

Windows 安装包使用 Inno Setup 6（CI 固定为 6.7.3）：

```powershell
cargo build --release --locked --target-dir target/installer-build
./scripts/package-windows.ps1 -BinaryDir target/installer-build/release
```

默认输出到 `dist/`。可通过 `-IsccPath` 指定 `ISCC.exe`，通过 `-OutputDir`
指定输出目录。CI 编译并保存安装包和便携包；推送与 Cargo 版本一致的 `v*` 标签
时，Release 工作流自动发布两种包和校验文件。安装向导目前为英文。

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
python -B -m unittest discover -s tests -p test_remote_port.py
cargo build --release
```

项目使用 `default-features = false` 引入 Iced，并仅启用 `tiny-skia`、`tokio` 和
`crisp`。可以使用下面的命令确认依赖树中没有 `wgpu`：

```powershell
cargo tree | Select-String wgpu
```

在 Windows x86_64、Rust 1.95 的一次 0.1.0 release 空闲首屏实测中，二进制为
3.16 MiB，工作集为 24.20 MiB，私有内存为 8.77 MiB。该数字是开发机快照，不是对
所有系统、字体缓存或已运行隧道数量的保证。

## 当前范围

0.6 版本聚焦 Windows 桌面使用。核心配置与 SSH 进程管理代码保持平台无关；macOS
已启用托盘依赖但尚未完成发布验收，Linux 托盘和窗口后端暂未打包。

## License

[MIT](LICENSE)
