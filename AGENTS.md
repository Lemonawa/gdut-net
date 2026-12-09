# AGENTS.md — gdut-net

> Windows PPPoE 拨号守护服务（可选无线接管）+ 用户态托盘/GUI + 单文件安装器 `gdut-net-setup.exe`。
> 领域规则与真机陷阱见 [`CONTEXT.md`](CONTEXT.md)；ADR 在 [`docs/adr/`](docs/adr/)；运维与验收见 [`docs/desktop-kit.md`](docs/desktop-kit.md)、[`docs/acceptance.md`](docs/acceptance.md)。

## 架构

- **crate 结构**：`lib gdut_net`（`src/lib.rs`）+ 三个 bin：`gdut-net`、`gdut-net-setup`（Windows 安装 GUI）、`gdut-net-pack`（把 payload 追加到 setup 尾部，magic `GDUTPAK1`）。
- **平台分层**：纯逻辑与状态机无 `windows::` 依赖，在 Linux 跑 `cargo test`；Win32 胶水归 `#[cfg(windows)]`，靠 Windows target 交叉检查验证。
- **运行拓扑**：`SYSTEM` 服务（Session 0）+ 普通用户会话托盘，经命名管道 `\\.\pipe\gdut-net` JSON-line 通信。服务主循环只在唤醒时刻到点或显式命令时步进状态机，事件唤醒只推快照。

## 核心约定

- **源地址绑定**：有线拨号/心跳/探测绑物理网卡，无线接管发包绑 WLAN 源 IP，绝不走 TUN。
- **拔线不拨号**：无载波拨号会把 PPPoE 端口卡死在 756；无线接管规则详见 `CONTEXT.md`。
- **掉线判定**：以两级流量探针（ICMP + HTTP）为准，连续 2 次失败才重拨。
- **语言**：控制台/日志/脚本输出英文（防 GBK 乱码）；GUI（安装器、日常窗口、托盘菜单、`说明.txt`）用中文。
- **凭据脱敏**：含明文密码的 portal URL 永不落日志。

## 常用命令

```bash
cargo test
cargo clippy -- -D warnings
cargo clippy --target x86_64-pc-windows-msvc --all-targets -- -D warnings
cargo fmt --check
```

本地交叉打包（需 `cargo-xwin`）：

```bash
cargo xwin build --target x86_64-pc-windows-msvc --release
cargo build --release --bin gdut-net-pack
./target/release/gdut-net-pack \
  --setup target/x86_64-pc-windows-msvc/release/gdut-net-setup.exe \
  --file target/x86_64-pc-windows-msvc/release/gdut-net.exe \
  --payload-dir packaging/payload \
  --out dist/gdut-net-setup.exe
```

## 本机部署

- 安装目录：`C:\Program Files\gdut-net\`；个人工具：`C:\Program Files\gdut-net-local\`；配置/日志：`C:\ProgramData\gdut-net\`。
- 更新：把 `dist/gdut-net-setup.exe` 拷到 `C:\Program Files\gdut-net-local\gdut-net-setup.exe` 后触发计划任务 `gdut-switch` 或双击 `一键切换.bat`。
- 改动真机网络配置（路由、metric、DNS、代理）或替换运行中服务时，操作必须自带还原/回滚路径（如 `switch-v4.ps1`、`wireless test`），避免改断网后失联；不要把这条泛化成业务代码里的多层冗余备份。
- WSL 调 Windows 命令（`powershell.exe` / `schtasks.exe` / `sc.exe`）加 `< /dev/null`。
