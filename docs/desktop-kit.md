# 桌面运维（Desktop Operations，安装形态）

公开产品装在 `C:\Program Files\gdut-net\`，配置与日志在 `C:\ProgramData\gdut-net\`。本机工具独立装在 `C:\Program Files\gdut-net-local\`，桌面旧工具包保留作离线应急。

## 开始菜单入口（10 项）

| 项 | 用途 |
|---|---|
| GDUT Net | 打开中文日常界面（左键托盘图标同效） |
| 状态查看 | 命令行看一次状态（`status.bat`）；`Connected` + IP 即在线 |
| 回校模式（管理员） | 服务设自动+启动，等拨号成功 + 30s 稳定检查；成功后写回托盘自启（HKCU Run）、经 explorer 去提权拉起托盘；失败自动停服务并提示 |
| 回家模式（管理员） | 停服务+设手动+退托盘+**摘 HKCU Run 自启**；不碰系统代理。托盘另带守卫：服务"按需+未运行"时启动即退出，所以就算被 Win11 的"重启后自动重新打开应用"之类拉起来也不会常驻；回校模式全部恢复 |
| 启动托盘 | 托盘被杀后重新拉起 |
| 无线体检（管理员） | 一次性校园 WiFi 认证实测（`wireless test`，约 40s，自断开不留状态） |
| 打开日志 | 打开 `C:\ProgramData\gdut-net\logs\` |
| 代理检查 | 打印系统代理，期望 `ProxyEnable=0` |
| 说明 | 打开 `说明.txt`（中文速查，装机自带） |
| 卸载 GDUT Net（管理员） | `gdut-net-setup.exe --uninstall`，维护页可选"同时删除配置与日志" |

管理员类快捷方式带盾牌（`SLDF_RUNAS_USER`），点开由 Shell 弹 UAC。

## 安装目录文件清单

`C:\Program Files\gdut-net\`

| 文件 | 用途 |
|---|---|
| `gdut-net.exe` | 主程序（服务 + 托盘/日常 GUI + CLI），portable 本体 |
| `gdut-net-setup.exe` | 安装器副本（修复/卸载/改密入口；即发布物） |
| `status.bat` / `campus.bat` / `home.bat` / `tray.bat` / `wireless-test.bat` / `open-logs.bat` / `proxy-check.bat` | 产品脚本 |
| `说明.txt` | 中文速查（装机自带） |

个人工具目录 `C:\Program Files\gdut-net-local\`

| 文件 | 用途 |
|---|---|
| `home-local.bat` / `campus-local.bat` | 管理员运行，先调用产品模式，成功后再调用同目录的 `clash-campus-dns.ps1`。完整重启 Verge 后 DNS 配置生效 |
| `switch-v4.ps1` | **个人**：gdut-net ↔ Dr.COM 完整切换（全自动+失败自回滚）；日志写 `C:\ProgramData\gdut-net\logs\switch-v4.log` |
| `rollback.bat` / `rollback-v4.ps1` | **个人**：一键换回旧版 gdut-net（不是 Dr.COM）+ 重起服务；switch 失败后的第二道防线 |
| `一键切换.bat` | **个人**：触发计划任务 `gdut-switch` 跑 `switch-v4.ps1`（免 UAC），随后 tail 日志；**脚本会弹第二个窗口，别关它**（关=杀脚本，退出码 `0xC000013A`，换装通常已完成但收尾检查缺失） |
| `tun-watch.ps1`（日志在 `%LOCALAPPDATA%\tun-watch.log`） | **个人**：TUN 断网飞行记录仪（只读，15s 一拍记录代理/TUN/路由/DNS/网页状态） |
| `gdut-net-bak.exe` | **个人**：回滚件（2026-09-03 稳定版，无无线功能）。出问题换回去就能活，别删 |

所有 `.bat` 内容保持纯英文（中文控制台 GBK 会乱码），文件名中文无妨。

## 日常场景

- **在校开机**：服务自启拨号，托盘自启（`HKCU\...\Run\gdut-net-tray` 指向安装目录）。开始菜单"状态查看"确认 `Connected`。
- **离校回家**：开始菜单"回家模式"（管理员）。回家后普通网络即用，gdut-net 静默（托盘退出且自启被摘，回家重启不会再冒出来；回校时自动恢复）。
- **返校**：插上网线，开始菜单"回校模式"（管理员）。成功后托盘/日常窗口自动回来；失败会停服务并提示下一步。
- **拔线改无线**：服务自动接管（默认"有线优先自动接管"）；日常界面可切"有线+无线备用"常备无缝。拔线期间程序不会拨号（link gate 防端口卡死），插回网线 1~2 秒自动拨上。
- **改账号密码 / 修复安装**：打开"GDUT Net" → 修改账号密码；或直接重跑 `gdut-net-setup.exe`（维护页，默认保留现有密码，也可换新）；或开始菜单安装器。
- **现场排障**：管理员 `.\gdut-net.exe wireless test` 打一次真实 portal 回包（自回滚，不留状态）；日志看 `C:\ProgramData\gdut-net\logs\`（服务 `gdut-net_r*.log`、托盘 `tray_r*.log`、安装器 `setup_r*.log`）。
- **网络炸了且 AI 不可达**：`switch-v4.log` 尾巴 → `rollback.bat`（回旧版 gdut-net）→ 最后 Dr.COM（`C:\Drcom\DrUpdateClient\DrMain.exe` 或 `rasdial 'Dr.COM'`）。

## 从旧版迁移

1. 安装新版公开包。开始菜单的回家、回校入口仅切换 gdut-net；即使旧安装目录还留着 DNS 脚本，也不会调用它。
2. 用管理员 PowerShell 运行仓库里的 `packaging/personal/install-tools.ps1`。它从旧产品目录复制离线备份，安装个人脚本，最后把已有的 `gdut-switch` 任务改指个人目录。若备份仅在桌面，请先将可信的 `gdut-net-bak.exe` 复制到个人目录。
3. 双击个人目录的 `一键切换.bat` 部署，或以管理员运行 `rollback.bat` 回旧版。桌面应急包保留至两条路径都通过实机演练；旧产品目录的个人文件可在演练后清理。

## 部署新版

将可信的新包以管理员身份复制到个人目录，命名为 `gdut-net-setup.exe`。双击 `一键切换.bat`，任务先把当前主程序备份为 `gdut-net-previous.exe`，再静默安装并验证拨号和 75 秒稳定性。安装或网络检查失败会自动恢复上一个主程序。独立保存的 `gdut-net-bak.exe` 用于手动应急回滚。

## 代理 / TUN 铁律（校园网双出口）

1. 查代理只信注册表（开始菜单"代理检查"），不信任何 GUI 开关。
2. FlClash 的 HelperService 会把代理写回 1——不要开 FlClash。
3. **不要给 Mihomo 设 `interface-name`**（2026-09-10 实证）：无线接管期间该接口不存在，mihomo 每个出站都硬错 `interface not found`，无回退 → Clash 全 timeout。mihomo 的 auto-detect 按"非虚拟 up 接口中总有效 metric 最低者"选路，本机有线自动选 `gdut`(PPP)、无线自动选 `WLAN`，四组合（有/无线 × TUN 开/关）均实测正确。
4. Clash Verge Rev ≥2.5.4：TUN MTU 与“排除自定义网段”在“系统设置 → 虚拟网卡模式 → 齿轮”弹窗维护，GUI 值优先于 `Merge.yaml`；保存热生效，勿点“恢复默认”。2026-09-20 DF ping 实测路径 MTU=1480，当前使用 1480（1481 即需分片）。排除段：`127/8`、`169.254/16`、`172.16/12`、`192.168/16`、`10/8`、`113.75.184.0/20`、Parsec STUN 三个 /32。
5. Verge 仍可用 `profiles/Merge.yaml` 注入 DNS 等 GUI 未管理字段，别手改生成的 `clash-verge.yaml`；改 Merge 后完整退出并重启 Verge。
6. WSL 是 mirror 模式跟主机路由；直连走 TUN 即可（fake-ip 已退役为 redir-host）。
8. **校园 DNS 策略随地点切换**：`Merge.yaml` 里 `# CAMPUS-DNS-BEGIN/END` 包着的 `dns.nameserver-policy`（腾讯域名→10.1.3.38、`+.gdut.edu.cn`→校内解析器）只在校内有效。mihomo 的 policy 列表**串行查询**，家里那台 10.1.3.38 不可达 → 每次查询先卡 ~5s（2026-09-25 实测）。个人入口会调 `clash-campus-dns.ps1 off|on`（给块内行加/去 `#OFF#` 前缀），但 **Verge 只在完整重启时重新合并**——切换后自己重启一次 Verge，或记着下次重启生效。
7. Google 会长期通告 QUIC Alt-Svc；本机 2026-09-20 实测 MTU=1480 后 TCP/H2 正常但 Google H3 仍超时。浏览器局部卡住先禁 `chrome://flags/#enable-quic`，同时用本地 mixed port 对照区分节点与 TUN 故障。

## 校园网反制（2026-09-16 实测）

- **不要开 Windows 移动热点**（ICS：`icssvc` + `SharedAccess`）共享 `gdut`：AP 正常起（`StartTetheringAsync` Success、`192.168.137.1`、Wi-Fi Direct 适配器 `本地连接* 9/10`），但校园侧 13s 内首次踢掉 PPPoE 会话，此后每 ~35s 一踢（重拨成功也再踢），**没有客户端连上也照踢**；关掉热点 30s 内会话恢复稳定（服务日志三次 `Probe … LinkDown` → 重拨循环）。疑似未授权 AP 检测。
- **物理以太网显示"无法访问 Internet"是双出口的正常判定**：NCSI 的"到 Internet 下一跳"是全系统选举，PPP（有效 metric 26）一上线就夺走它；伪探测只能换来 1–7 秒假 Internet。详见 ADR-0008 与 `CONTEXT.md` 实测陷阱。
