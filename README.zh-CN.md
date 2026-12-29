<p align="center">
  <img src="assets/brand/icon.svg" width="112" height="112" alt="ResiliSSH 图标" />
</p>

<h1 align="center">ResiliSSH</h1>

<p align="center">
  <b>把文件可靠地送到服务器，并确认送到了。</b><br />
  一个专注的 macOS SFTP 传输工具：断了接着传，传完逐字节校验。
</p>

<p align="center">
  <a href="https://github.com/dushuning/ResiliSSH/actions/workflows/ci.yml"><img src="https://github.com/dushuning/ResiliSSH/actions/workflows/ci.yml/badge.svg" alt="CI" /></a><br />
  <a href="./README.md">English</a> · 简体中文
</p>

<p align="center">
  <img src="docs/screenshots/zh-transfer.png" width="720" alt="传输进行中：分块地图显示续传部分、已校验的块和断线重连位置" />
</p>

## 为什么

用 SFTP 传个大文件听起来很简单——直到 VPN 在 87% 时断开、酒店 Wi‑Fi 卡住一分钟，或者传完之后你根本不确定服务器上的文件和本地是不是同一个。

ResiliSSH 把每一次传输都当成**必须正确完成**的事：

- **网络问题永不放弃。** 超时、连接重置、长时间无响应都会自动退避重连，一直到传完或你主动取消。
- **从有效断点继续。** 进度按 1 MB 块保存。崩溃、重启或取消后，若源文件未改变且断点仍有效，下次可接着传。
- **明确展示校验结果。** 弱网可靠模式逐块校验。服务器能计算 SHA-256 时，再比对两端的整文件摘要。若服务器不能计算摘要，只有从头连续传完且所有块均已校验时才省略整文件比对。

## 功能

**传输**
- 单个或**批量**传输：可一次拖入多个文件或**整个文件夹**，也可在远端浏览中多选文件和文件夹批量下载（上传、下载都保留目录结构）。清单会标出重名目标，以及文件与目录同名的冲突。批量下载还会检查 Unicode 等价名称，并在不区分大小写的卷上拦截大小写冲突。
- **并发保护**。桌面端和命令行使用同一数据目录时，共享目标路径锁。若目标正在传输，其他任务写入或清理其断点时会收到提示，待传输结束后可重试。不同机器、不同 SSH 别名或指向同一文件的不同远端路径可能绕过此检查。
- **传输前预检**：目标磁盘（服务器或本地）空间不足时提前拦下；目标端已是完全相同的文件（SHA-256 一致）则直接跳过，上传下载都适用
- **安全替换**：上传和下载都先写到目标旁边的隐藏临时文件，校验通过后才换成正式文件。服务器和本地「下载」文件夹里都不会出现半截文件，传输失败时旧版本仍在原处，替换远端文件时尝试保留原权限，失败时显示警告
- **多连接并行**：大文件拆给最多 8 条 SSH 连接同时传（默认 4 条）。丢包链路上单条连接跑不快，多条加起来才快
- **只传变了的部分**：目标位置已有旧版本时，按 1 MB 块比对哈希，没变的块不再传
- **校验不再把数据读回来**：服务器允许执行命令时由它自己算 SHA-256，校验几乎不占带宽（只开放 SFTP 的服务器自动退回读回比对）
- 块级断点续传，续传前校验断点边界；批量传输到一半退出应用，下次可以整批继续
- 两种模式：弱网可靠（逐块读回比对）、快速（只在最后整体校验）
- 实时**分块地图**：哪些是之前续传的、哪些已校验、在哪里断过线，一眼可见
- **传完后执行**：上传校验通过后可在服务器上执行命令（如 `sudo systemctl restart app`），支持 `{remote_dir}` `{file_name}` `{remote_path}` `{files}` 变量；变量的值作为数据传给 shell，不拼进命令文本，无论变量写在哪里，文件名都无法注入命令

**可信与安全**
- **服务器指纹校验**：对照 `~/.ssh/known_hosts`；首次连接需核对指纹确认，指纹变化直接拒绝
- 密码与私钥口令保存在 **macOS 钥匙串**，不写入任何配置文件；也可按服务器选择完全不保存
- 私钥文件保持原位，支持 `ssh-agent`
- **传输凭证**：记录服务器和跳板机、时间、重连次数及每个文件的路径、大小和实际校验方式。整文件比对或预检确认相同时，凭证会保存匹配的 SHA-256。复制和保存时不会重新读取文件。

**日常顺手**
- 保存服务器、从 `~/.ssh/config` 导入、测试连接
- **跳板机**（相当于 `ssh -J`）：经堡垒机访问内网服务器，支持多级，导入时识别 `ProxyJump`；指纹逐跳确认，断线后同样自动重连续传
- 每台服务器的收藏目录与最近使用目录
- 传输历史一键复用；未完成的传输集中列出，可一键继续，启动时也会主动提示
- **活动日志**：连接、认证、重连、权限错误、校验的每一步，可筛选、可复制
- 传输期间阻止 Mac 因空闲自动睡眠（合盖仍会照常睡眠）
- 系统通知、浅色 / 深色主题、中英文界面

<table>
  <tr>
    <td><img src="docs/screenshots/zh-compose.png" alt="填写一次传输" /></td>
    <td><img src="docs/screenshots/zh-result.png" alt="校验通过后执行重启命令" /></td>
  </tr>
  <tr>
    <td align="center">选服务器、选文件、填目标目录</td>
    <td align="center">校验通过，随后重启服务</td>
  </tr>
  <tr>
    <td colspan="2"><img src="docs/screenshots/zh-activity.png" alt="活动日志" /></td>
  </tr>
  <tr>
    <td colspan="2" align="center">活动日志告诉你到底发生了什么</td>
  </tr>
</table>

## 它不是什么

ResiliSSH 刻意保持小而专注，它**不是**：

- 双栏文件管理器，也不打算替代 FileZilla
- SSH 终端或端口转发工具
- 部署 / CI 系统（不做多服务器分发、流水线、监视文件夹自动上传）

这些需求已有很好的工具。ResiliSSH 只做一件事：把文件完好地送到。

## 与其他工具对比

| | ResiliSSH | scp | rsync -P | 常见 SFTP 客户端 |
|---|---|---|---|---|
| 自动重连并续传 | ✅ 不限次数 | ❌ | 需手动重跑 | 因工具而异 |
| 逐块校验 | ✅ | ❌ | ❌ | 少见 |
| 单个文件多连接并行 | ✅ | ❌ | ❌ | 部分支持 |
| 跳过没变的块 | ✅ 同位置的块 | ❌ | ✅ 滚动校验 | 少见 |
| 传完整体校验 | SHA-256（见上文例外） | ❌ | ✅ 内置校验和 | 少见 |
| 指纹确认界面 | ✅ | 终端提示 | 终端提示 | ✅ |
| 上手成本 | 填表即用 | 命令行 | 命令行 | 功能多、偏重 |

## 到底有没有用？

用 [`scripts/bench-weak-network.sh`](./scripts/bench-weak-network.sh) 在同一台机器上实测：48 MB 的文件，经过一个代理，往返延迟 100 ms、**每条连接**限速 8 Mbit/s——这是对丢包链路的一种近似：单条 TCP 跑不快，但多开几条各自都能跑到差不多的速度。故障场景每项跑 4–10 次，表里是耗时范围。

| | `scp` / `rsync` | ResiliSSH 1 连接 | ResiliSSH 4 连接（默认） |
|---|---|---|---|
| 上传，稳定但慢的链路 | 55 秒 | 63 秒 | **26 秒** |
| 下载，稳定但慢的链路 | 55 秒 | 56 秒 | **22 秒** |
| 上传，每条连接约每 20 秒断一次 | `rsync --partial --append` 断了重跑：57–65 秒 · `scp`：传不完 | 70–94 秒 | **25–33 秒** |
| 上传，每条连接约每 30 秒卡死一次（不通也不断） | `rsync` 加 ssh 保活探测：55–151 秒 | 62–195 秒 | **29–73 秒** |

这些数字说明了什么、没说明什么：

- 用默认的并行连接时，这里比 `scp` / `rsync` 快一倍以上，断线和卡死几乎不拖慢它。
- **只用一条连接**时它没有速度优势：上传比 `scp` 慢约 15%（每一轮数据要等确认并校验后才传下一轮），下载持平。连接卡死后约 12 秒没有进展就会被打断重连，但只有一条连接时，它重连期间没有别的连接顶上。如果你的网络很好、一条连接就能跑满，`rsync` 是更合适的工具。
- 让服务器自己算哈希很关键：只开放 SFTP 的服务器上校验只能把数据读回来，上传耗时接近翻倍（120 秒对 63 秒）。
- 代理模拟不了真实的丢包，所以这些数字只是对引擎的一次检验，不是对你的网络的承诺。脚本不需要管理员权限、只在 `/tmp` 下读写，可以自己跑一遍。

## 安装

**系统要求：** macOS 10.15 及以上（Apple 芯片或 Intel）。在较新的 macOS 版本上开发和测试，旧版本未经测试。

### 下载

从 [Releases](https://github.com/dushuning/ResiliSSH/releases) 下载与你的 Mac 对应的 `.dmg`，把 ResiliSSH 拖进「应用程序」。每种处理器一个安装包，各约 3 MB：`arm64` 用于 Apple 芯片（M1 及以后），`x64` 用于 Intel。不确定是哪种？点  → **关于本机**，看到「芯片：Apple M…」或「处理器：Intel…」即可分辨。

> 安装包没有经过 Apple 签名和公证。首次打开如被系统拦截，请右键点击应用选择**打开**。每次更新后系统可能会再询问一次是否允许访问钥匙串，请选择**始终允许**。

### 从源码构建

```bash
git clone https://github.com/dushuning/ResiliSSH.git
cd ResiliSSH
npm install
npm run app            # 当前这台 Mac 的处理器对应的安装包，产物在 src-tauri/target/dist/
npm run app:all        # 两种都构建：Apple 芯片（arm64）和 Intel（x64）
```

## 使用

1. **服务器**页：添加服务器或从 `~/.ssh/config` 导入，点「测试连接」。首次连接会请你核对并确认服务器指纹。
2. **传输**页：选服务器，拖入一个或多个文件，填写远端目录（以 `/` 结尾）。
3. 需要的话在「传完后执行」里填写上传成功后要执行的命令。
4. 点「开始上传」（⌘↩）。网络断了不用管，它会自己重连续传。
5. 传输中关掉了应用？打开**历史**页，点「继续」。

快捷键：⌘1–⌘5 切换页面，⌘O 选择文件，⌘↩ 开始传输。

## 命令行

同一套传输引擎也提供命令行版本 `resiliss`，用于脚本、CI 和没有桌面的机器：

```bash
cargo install --path src-tauri/core --bin resiliss     # 从源码安装
# 应用本身以这个名字被调用时就是命令行工具，安装包里带着这个链接：
#   ln -s /Applications/ResiliSSH.app/Contents/MacOS/resiliss /usr/local/bin/resiliss

resiliss put app.jar deploy@prod.example.com:/opt/app/      # 上传、校验、原子替换
resiliss put dist @prod:/srv/www/ --then 'sudo systemctl reload nginx'   # 整个文件夹，传到应用里保存的服务器
resiliss get deploy@prod.example.com:/var/backups/db.dump ./backups/
```

文件夹保留目录结构，已经相同的文件自动跳过，`--then` 在全部传完后到服务器上执行一条命令（命令失败时 `resiliss` 以非零状态退出）。被打断了（Ctrl+C、断电、断网）？重新执行同一条命令即可续传。`resiliss --help` 查看全部选项（`-i` 私钥、`-J` 跳板机、`-c` 并行连接数、`--fast`、`--accept-new`）。密码来自环境变量 `RESILISS_PASSWORD`，已保存的服务器则从钥匙串读取，不会出现在命令行里。

批量恢复信息以完整快照原子保存到应用数据目录的 `saved-batch.json`；旧 WebView 数据在迁移成功后才删除。如果恢复状态提示保存失败，请勿依赖退出后整批恢复。

覆盖远端已有文件需要安全的服务端替换能力。无法执行所需命令时，应用会停止并保留原文件与已校验的暂存文件；可以改用新的目标文件名，或联系管理员开放所需命令。

## 数据存放位置

| 内容 | 位置 |
|---|---|
| 密码与私钥口令 | macOS 钥匙串（服务名 `com.resiliss.desktop`） |
| 已保存的服务器、断点、历史（最近 30 条） | `~/Library/Application Support/ResiliSSH/` |
| 在应用中信任的服务器指纹 | `~/Library/Application Support/ResiliSSH/known_hosts`（只读取你的 `~/.ssh/known_hosts`，从不修改） |
| 诊断日志 | `~/Library/Logs/com.resiliss.desktop/` |

ResiliSSH 不收集任何数据，除了你配置的服务器外不发起任何网络连接。

## 开发

需要 [Rust](https://www.rust-lang.org/tools/install)（stable）和 Node.js 20+。

```bash
npm install
npm run tauri dev       # 开发模式（热更新）
npm run check:i18n      # 检查界面文案是否都有英文翻译
npm run test:frontend   # 草稿保护与批量恢复回归测试
cd src-tauri && cargo test --workspace
```

端到端测试对着一个只监听 `127.0.0.1` 的临时 `sshd` 运行（无需管理员权限，不碰你的 `~/.ssh`）：先启动 `scripts/e2e-sshd.sh`，再按脚本开头注释里的命令运行。CI 会在每次推送时自动跑。

| 层 | 技术 |
|---|---|
| 桌面壳 | [Tauri 2](https://tauri.app/) |
| 后端 | Rust · [ssh2](https://crates.io/crates/ssh2)（libssh2，内置 OpenSSL）· keyring |
| 前端 | TypeScript · Vite，无框架 |

**多语言**采用 gettext 风格，以中文原文作为 key：`t("开始上传")` → `src/i18n/en.ts`。新增语言只需在 `en.ts` 旁边加一份字典；后端文案在 `src-tauri/core/src/i18n.rs` 中用 `tr!(中文, English)`。

欢迎贡献——开发与提交说明见 [CONTRIBUTING.md](./CONTRIBUTING.md)（英文），较大的改动请先开 issue 讨论。安全问题的报告方式见 [SECURITY.md](./SECURITY.md)。发展方向见 [ROADMAP.md](./ROADMAP.md)，版本历史见 [CHANGELOG.md](./CHANGELOG.md)。

## 许可证

[MIT](./LICENSE)
