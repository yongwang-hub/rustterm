# RustTerm

一个用 Rust 编写的 Windows 桌面 SSH 客户端，界面基于 [Slint](https://slint.dev/)，终端仿真复用 [alacritty_terminal](https://github.com/alacritty/alacritty)，SSH 协议栈基于 [russh](https://github.com/Eugeny/russh)。

项目最初由 AI 辅助开发（CodeBuddy）完成，随后继续人工迭代维护。

## 功能特性

| 模块 | 说明 |
| --- | --- |
| 多标签会话 | 每个标签是一条独立 SSH 连接 + 独立终端实例，可同时连接多台服务器 |
| 认证方式 | 密码认证、私钥认证（含私钥口令），RSA 私钥自动协商最佳哈希算法 |
| 主机密钥校验 | 复用 `~/.ssh/known_hosts`，首次连接弹窗确认（仅本次 / 始终信任 / 拒绝），并能识别密钥变更 |
| 自动重连 | 断线后按 2/4/8/16/30 秒退避重连，可随时取消或手动触发 |
| 终端仿真 | 完整 ANSI/VT 处理、256 色、粗体/斜体/下划线、三种光标形态、备用屏幕（Vim/tmux 可用） |
| 滚动回滚 | 保留 10000 行历史，鼠标滚轮翻看，输入时自动回到底部 |
| 键盘编码 | Ctrl 组合键、方向键（自动区分应用光标模式）、功能键 F1–F12、Home/End/Insert/Delete 等 |
| 剪贴板 | `Ctrl+Shift+V` 或 `Shift+Insert` 粘贴，支持括号粘贴模式（bracketed paste） |
| SFTP 浏览 | 独立窗口浏览远程目录、上级跳转、手动输入路径、下载、上传 |
| 拖拽上传 | 把本地文件拖到终端区域即可通过 SFTP 上传到服务器主目录，带进度/速率显示与随时取消 |
| 连接配置 | 连接配置以 JSON 持久化，密码与私钥口令交给系统凭据库（Windows Credential Manager）保存 |
| 系统托盘 | 关闭窗口时最小化到托盘，托盘菜单可显示窗口或彻底退出 |

## 技术栈

| 依赖 | 版本 | 用途 |
| --- | --- | --- |
| `slint` | 1.19.1 | 声明式 UI（femtovg / software 渲染器） |
| `tokio` | 1.55.0 | 异步运行时（2 个工作线程） |
| `russh` | 0.67.1 | SSH 协议客户端 |
| `russh-sftp` | 4.0.0 | SFTP 子系统 |
| `alacritty_terminal` | 0.26.0 | VT/ANSI 终端仿真 |
| `keyring` | 4.2.0 | 系统凭据库 |
| `tray-icon` | 0.29.0 | 系统托盘图标 |
| `arboard` | 3.7.0 | 剪贴板读取 |
| `rfd` | 0.18.0 | 原生文件选择对话框 |
| `serde` / `serde_json` | 1.0 | 配置序列化 |
| `thiserror` / `anyhow` | 2.0 / 1.0 | 错误处理 |
| `simplelog` | 0.12.2 | 文件日志 |
| `resvg` / `usvg` / `tiny-skia` | 0.49 / 0.11 / 0.12 | 构建期把 SVG 图标光栅化（`[build-dependencies]`，不进最终二进制） |
| `png` | 0.18 | 构建期编码 256px PNG 条目写入 `.ico` |

## 目录结构

```
rustterm/
├── Cargo.toml
├── build.rs                    # 编译 Slint UI（slint-build）+ 光栅化图标并嵌入 exe 资源
├── ui/
│   └── app.slint               # 主窗口 / SFTP 窗口 / 传输窗口 三个 Slint 组件
├── src/
│   ├── main.rs                 # 入口：日志、tokio 运行时、托盘、Slint 事件循环
│   ├── lib.rs                  # 对外库导出（config / error / model / terminal）
│   ├── icon.rs                 # 图标定义（SVG 字符串常量，全项目唯一来源）
│   ├── config.rs               # 连接配置持久化 + 系统凭据库读写
│   ├── error.rs                # AppError 统一错误类型
│   ├── model.rs                # 数据模型：会话、终端快照、主机密钥提示
│   ├── session/
│   │   ├── messages.rs         # SessionCommand / SessionEvent 通道消息
│   │   └── worker.rs           # 单会话生命周期：连接、重连、读写、帧刷新
│   ├── ssh/
│   │   ├── client.rs           # 连接、认证、PTY/Shell 申请、错误信息友好化
│   │   ├── host_key.rs         # known_hosts 校验与主机密钥决策
│   │   └── sftp.rs             # SFTP 目录浏览、上传、下载
│   ├── terminal/
│   │   ├── emulator.rs         # alacritty_terminal 封装
│   │   ├── input.rs            # 键盘事件 → 终端字节序列编码
│   │   └── render.rs           # 网格 → 带样式的行/片段快照
│   ├── tray.rs                 # 托盘图标与菜单
│   └── ui/mod.rs               # Slint 回调绑定、事件泵、UI 状态维护
└── tests/
    ├── terminal_ansi.rs        # ANSI 解析与渲染集成测试
    ├── terminal_input.rs       # 键盘编码集成测试
    └── common/mod.rs
```

### 界面主题

界面没有使用 Slint 的 `std-widgets`（原生浅色样式与深色主题冲突），而是在 `ui/app.slint` 内自绘了一套深色组件：

| 组件 | 说明 |
| --- | --- |
| `DarkInput` | 输入框，`FocusScope` 整块可点击聚焦，带 placeholder 与聚焦高亮边框，支持密码 / 数字类型 |
| `DarkButton` | 按钮，含 `primary` 强调变体与 hover / pressed / disabled 状态 |
| `SegmentedSelector` | 分段选择器，用于「密码 / 私钥」这类互斥选项 |
| `DarkCheckBox` | 复选框，勾选标记由两个旋转矩形拼成，不依赖字体是否带 `✓` 字形 |

连接对话框、SFTP 窗口与传输窗口里的原生控件都已替换为这套组件，保证三个窗口观感统一。

## 快速开始

环境要求：Rust 工具链（edition 2024，`rust-version = 1.95`）、Windows 10/11。

```bash
# 开发模式运行
cargo run

# 打包发布版本（release 模式下不会弹出控制台窗口）
cargo build --release
# 可执行文件：target/release/rustterm.exe

# 运行全部测试
cargo test
```

首次运行会在 `%APPDATA%\RustTerm\` 下创建配置目录与日志文件。

### 图标

项目里没有任何二进制图标文件。图标以 SVG 字符串常量的形式写在 `src/icon.rs:10`，
构建脚本会把它光栅化后分三路使用：

- 渲染成 16/24/32/48/64/128/256 多尺寸 `.ico`，用 `rc.exe` 编译成 Windows 资源嵌入 exe，
  资源管理器与任务栏因此能显示图标（找不到 `rc.exe` 时只告警，exe 会没有图标但不影响运行）；
- 渲染成 32×32 RGBA，作为系统托盘图标；
- 同一份 SVG 交给 Slint，作为窗口标题栏与任务栏图标。

改 `src/icon.rs` 里的 SVG 即可一次性更新全部图标。构建产物中还会留下
`target/<profile>/build/rustterm-*/out/icon-256.png` 方便单独取用。

## 使用说明

### 建立连接

1. 左侧栏点击 **+ 新建**，填写主机、端口、用户名与认证方式。
2. 勾选「保存配置」即可把连接保存到左侧列表；之后 **双击**条目即可直接连接（单击只选中）。
3. 勾选「保存密码到 Windows 凭据管理器」后，密码与私钥口令会写入系统凭据库，下次连接自动回填。
4. 首次连接某台服务器时会弹出主机密钥确认框，核对指纹后选择「仅本次」或「始终信任」。
5. 连接对话框右下角的「日志目录」按钮可直接打开日志所在文件夹。

### 会话与标签

- 顶部标签栏显示每个会话的状态色点：绿色=已连接，黄色=连接中/重连中，灰色=已断开/失败。
- 右键标签可「重新连接」「取消重连」「关闭标签」。
- 关闭主窗口只会隐藏到托盘；从托盘菜单选择「退出 RustTerm」才真正结束进程。

### 键盘

| 快捷键 | 功能 |
| --- | --- |
| `Ctrl+Shift+V` / `Shift+Insert` | 从系统剪贴板粘贴 |
| `Ctrl+C` | 以 `0x03` 发送给远端（本地不中断，行为与 OpenSSH 一致） |
| `Ctrl+方向键` / `Alt+方向键` | 终端常规按键序列 |
| `Shift+PgUp` / `Shift+PgDn` | 整屏翻动回滚区（不带 Shift 时按键序列发给远端） |
| 鼠标滚轮 | 每次滚动 3 行回滚区，滚到底部后继续输入会自动回到最新位置 |

### 文件传输

- **SFTP 窗口**：在会话中打开后可以浏览远程目录、下载文件到本地、上传本地文件到当前目录。
- **拖拽上传**：直接把文件拖到终端区域，会通过 SFTP 上传到服务器主目录。传输窗口显示文件名、大小、已传字节与速率，可在传输过程中点击取消。
- 同名文件不会被覆盖：上传使用 `CREATE | EXCLUDE` 打开标志，若中途失败会清理本次新建的远程文件。

## 架构设计

### 线程模型

```
主线程 (Slint 事件循环)
  └── AppController：所有 UI 状态与回调绑定，通过 mpsc 接收会话事件
        │  tokio::sync::mpsc
        ▼
tokio 运行时（2 个工作线程，线程名 rustterm-io）
  └── 每个会话一个 SessionWorker 任务
        ├── SSH 读取任务 → 字节流
        ├── 终端仿真器（alacritty_terminal）
        └── 重连调度器
```

- 终端仿真与 SSH I/O 全部在 tokio 线程中完成，主线程只负责渲染，避免阻塞 UI。
- UI 层通过 `SessionCommand` 向会话下发输入、尺寸变化、重连等指令，通过 `SessionEvent` 接收状态、帧快照、标题和主机密钥提示。

### 渲染管线

```
服务器字节流 → 累积到 pending_output
  ├── 超过 512 KB：立即处理
  └── 否则：16 ms 定时器（≈60 FPS）统一处理
        → alacritty_terminal 解析 ANSI
        → render::snapshot() 生成「行 + 样式片段」
        → Slint VecModel 增量更新（内容未变的行会被跳过）
```

样式片段按「前景色 + 背景色 + 粗/斜/下划线」合并，行尾默认背景的空格会被裁剪，减少绘制元素数量。

### 终端尺寸同步

窗口尺寸变化 → `terminal-size-changed` → 按实测字符宽高换算行列数 → 去抖后发送给会话 → `window_change` 通知远端，同时驱动本地网格 resize。

## 配置与凭据

| 数据 | 位置 |
| --- | --- |
| 连接配置 | `%APPDATA%\RustTerm\sessions.json`（可用环境变量 `RUSTTERM_CONFIG_DIR` 覆盖根目录） |
| 日志 | `<配置目录>\logs\rustterm.log`，失败时回退到系统临时目录 |
| 密码 / 私钥口令 | 系统凭据库，服务名 `RustTerm`，条目名 `<连接配置 ID>:password` / `<连接配置 ID>:key-passphrase`（配置 ID 为创建时生成的十六进制时间戳） |
| 主机密钥 | `~/.ssh/known_hosts`，更新前自动备份为 `known_hosts.rustterm.bak` |

`sessions.json` 里**不包含**任何明文口令。配置解析失败时程序会报错但不会覆盖原文件，避免误伤。

## 测试

```bash
cargo test
```

覆盖范围：

- **单元测试**：`config.rs`（配置往返、坏 JSON 不被静默替换）、`host_key.rs`（known_hosts 行替换与 CRLF 保持）、`sftp.rs`（远程路径拼接）。
- **集成测试**：`tests/terminal_ansi.rs`（文本输出、颜色属性、备用屏幕、万行历史、非法 UTF-8 容错）、`tests/terminal_input.rs`（Ctrl 键、方向键的光标模式差异、修饰键忽略、粘贴编码）。

## 已知限制

- 目前仅面向 Windows；`tray-icon`、`arboard` 等依赖做了平台特定配置。
- SFTP 不支持整个目录的下载与上传，仅支持单文件。
- 尚未实现端口转发、密钥代理、命令记录、批量会话管理。
- 渲染使用 Slint 的文本元素逐片段绘制，极高刷新率场景不如 GPU 化的终端高效。

## 后续计划

- 端口转发（本地 / 远程）
- 目录级上传下载与传输队列
- 会话分组、批量执行命令
- 配置导入导出（OpenSSH config 兼容）
- 多平台构建（Linux / macOS）

## 许可证

暂未指定许可证协议。
