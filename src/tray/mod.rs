//! 托盘常驻图标（tray-icon）+ 常驻 egui 状态窗口（按需显示/隐藏）。
//!
//! 事件循环模型：**主线程裸 win32 消息泵**（GetMessageW /
//! MsgWaitForMultipleObjects + 命名唤醒事件），tray-icon 在 Windows 要求
//! 创建图标的线程跑 win32 事件循环，主线程恰好满足且无需引入 winit 依赖。
//!
//! 线程模型：所有 MenuItem 操作（含 set_text）都在主泵线程完成——
//! muda 的 MenuItem 内含 Rc，不可跨线程。后台 IPC 线程只经 std mpsc
//! 发送"status text to display"，泵线程每拍取来应用到菜单项。
//!
//! IPC 会话（`ipc::session`）的 async 方法由自建 current_thread runtime
//! 驱动——托盘线程没有全局 tokio executor，不能假设 runtime 存在；
//! `SyncSession` 每次自建，`ipc_loop` 整条回路复用一个。

mod billing;
mod campus_traffic;
mod gui;

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE};

use crate::ipc::commands;
use crate::ipc::protocol::{ClientMsg, Command, NetMode, StateSnapshot};
use crate::ipc::session::Session;
use crate::status::Light;
use crate::win32::{reg, wide};

use campus_traffic::{Reading, SharedTraffic};
use gui::{GuiShared, GuiState};

/// 后台线程 connect 失败后的重试间隔。
const CONNECT_RETRY: Duration = Duration::from_secs(3);

/// 共享快照缓存：None = 尚未收到（服务未运行/刚断开）。
pub(crate) type SharedSnapshot = Arc<Mutex<Option<StateSnapshot>>>;

/// 托盘单实例 mutex 名（内核对象；同一用户会话可见即可，无需 Global\ 前缀）。
const SINGLETON_NAME: &str = "gdut-net-tray-singleton";
/// 二次启动 → 主实例显示 GUI 的自动复位事件名。
const SHOW_EVENT_NAME: &str = "gdut-net-tray-show";

/// 单实例判定结果。
enum Singleton {
    /// 首个实例：持有内核 mutex，drop 时自动关闭。
    Primary(Option<OwnedHandle>),
    /// 已有托盘在跑：唤醒它的 GUI 后本进程退出。
    Secondary,
}

/// 单实例守卫；mutex 创建失败时降级为 Primary（无保护，不阻断托盘启动）。
fn acquire_singleton() -> Singleton {
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    let name = wide(SINGLETON_NAME);
    match unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) } {
        Ok(h) => {
            // CreateMutexW 成功但已存在同名对象：说明另一托盘持有它。
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                let _ = unsafe { CloseHandle(h) };
                Singleton::Secondary
            } else {
                Singleton::Primary(Some(unsafe { OwnedHandle::from_raw_handle(h.0) }))
            }
        }
        Err(_) => Singleton::Primary(None),
    }
}

/// 二次启动：置位命名事件，跨进程唤醒主实例显示 GUI。
///
/// 主实例未运行时事件不存在，本函数只创建后立即关闭（无副作用）。
fn signal_show() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};

    let name = wide(SHOW_EVENT_NAME);
    if let Ok(h) = unsafe { CreateEventW(None, false, false, PCWSTR(name.as_ptr())) } {
        let _ = unsafe { SetEvent(h) };
        let _ = unsafe { CloseHandle(h) };
    }
}

/// 从 cmd/PowerShell 启动时有控制台窗口；双击（windows 子系统）没有。
pub fn has_console() -> bool {
    let hwnd = unsafe { windows::Win32::System::Console::GetConsoleWindow() };
    !hwnd.0.is_null()
}

/// 双击 exe（无参数、无控制台）入口：已安装 → 托盘 + 弹 GUI；未安装 → 中文提示。
pub fn double_click_entry() -> Result<()> {
    match crate::service::install_state() {
        crate::service::InstallState::Installed { .. } => {
            if crate::service::home_mode_standby() == Some(true) {
                info_box(
                    "当前是回家模式：gdut-net 服务已停用，托盘不会常驻。\n\n回校后从开始菜单点\"回校模式\"，服务与托盘都会恢复。",
                );
                return Ok(());
            }
            run_tray_inner(true, false)
        }
        crate::service::InstallState::NotInstalled | crate::service::InstallState::Unknown => {
            info_box(
                "gdut-net 尚未安装。\n\n请运行安装包 gdut-net-setup.exe，或从开始菜单打开安装程序。",
            );
            Ok(())
        }
    }
}

/// GUI 场景中文提示框。
fn info_box(message: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};

    let text = wide(message);
    let title = wide("GDUT Net");
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

/// 32x32 RGBA 方块图标（代码生成，无需二进制图片资源）：2px 透明留白，
/// 托盘里不顶边。
fn icon_rgba(color: [u8; 3]) -> Vec<u8> {
    const S: usize = 32;
    let [r, g, b] = color;
    let mut rgba = Vec::with_capacity(S * S * 4);
    let inner = 2..S - 2;
    for y in 0..S {
        for x in 0..S {
            let a = if inner.contains(&x) && inner.contains(&y) {
                0xff
            } else {
                0x00
            };
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }
    rgba
}

/// 托盘图标语义：无线在线（蓝）/ 有线在线（绿）/ 重试中（黄）/ 掉线（灰）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IconKind {
    /// 有线 PPP 在线。
    WiredUp,
    /// 无线已接管在线。
    WirelessUp,
    /// 重拨退避/认证失败/拨号中。
    Backoff,
    /// 空闲或无快照。
    Down,
}

impl IconKind {
    /// 图标配色：绿 `2ec48a` / 蓝 `309cdc` / 黄 `e0b000` / 灰 `888888`。
    const ALL: [IconKind; 4] = [
        IconKind::WiredUp,
        IconKind::WirelessUp,
        IconKind::Backoff,
        IconKind::Down,
    ];

    fn color(self) -> [u8; 3] {
        match self {
            IconKind::WiredUp => [0x2e, 0xc4, 0x8a],
            IconKind::WirelessUp => [0x30, 0x9c, 0xdc],
            IconKind::Backoff => [0xe0, 0xb0, 0x00],
            IconKind::Down => [0x88, 0x88, 0x88],
        }
    }
}

/// 从快照推图标语义：判定在 `crate::status`，本函数只做图标适配。
fn icon_kind(s: Option<&StateSnapshot>) -> IconKind {
    match crate::status::view(s).light {
        Light::Wired => IconKind::WiredUp,
        Light::Wireless => IconKind::WirelessUp,
        Light::Busy => IconKind::Backoff,
        Light::Off => IconKind::Down,
    }
}

/// 按语义取预建图标（ALL 顺序与 `icons` 构建顺序一致）。
fn icon_for(icons: &[tray_icon::Icon], kind: IconKind) -> Option<&tray_icon::Icon> {
    IconKind::ALL
        .iter()
        .position(|k| *k == kind)
        .and_then(|idx| icons.get(idx))
}

/// 注册 AUMID（HKCU\Software\Classes\AppUserModelId\gdut-net，默认值
/// DisplayName=GDUT Net）。
///
/// tauri-winrt-notification 以 app_id "gdut-net" 弹 toast（Task 13）；
/// 未注册 AUMID 时部分（域策略受限的）系统会静默丢弃通知。写 HKCU 无需
/// 管理员权限，失败只记日志不阻断托盘启动（最坏情况回到不可见 toast）。
fn register_aumid() {
    const SUBKEY: &str = r"Software\Classes\AppUserModelId\gdut-net";
    // 默认值（值名为 null 的 REG_SZ）即通知中心显示的来源名。
    if let Err(e) = reg::set_string(HKEY_CURRENT_USER, SUBKEY, None, "GDUT Net") {
        log::warn!("Failed to register AUMID (toast may not show): {e:#}");
    }
}

const AUTOSTART_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_VALUE_NAME: &str = "gdut-net-tray";

/// 读取当前托盘自启注册表值（回滚用）。
pub fn read_autostart() -> Result<Option<String>> {
    reg::get_string(HKEY_CURRENT_USER, AUTOSTART_RUN_KEY, AUTOSTART_VALUE_NAME)
}

/// 恢复托盘自启注册表值；None 表示原本不存在，删除之。
pub fn restore_autostart(previous: Option<&str>) -> Result<()> {
    match previous {
        Some(value) => reg::set_string(
            HKEY_CURRENT_USER,
            AUTOSTART_RUN_KEY,
            Some(AUTOSTART_VALUE_NAME),
            value,
        ),
        None => unregister_autostart(),
    }
}

/// 注册托盘自启（HKCU Run）：值指向显式传入的托盘 exe（setup 场景 current_exe 是 setup 自己）。
pub fn register_autostart(tray_exe: &std::path::Path) -> Result<()> {
    let value = format!("\"{}\" tray", tray_exe.display());
    reg::set_string(
        HKEY_CURRENT_USER,
        AUTOSTART_RUN_KEY,
        Some(AUTOSTART_VALUE_NAME),
        &value,
    )
}

pub fn unregister_autostart() -> Result<()> {
    let subkey_w = wide(AUTOSTART_RUN_KEY);
    let name_w = wide(AUTOSTART_VALUE_NAME);
    let mut hkey = HKEY::default();
    let ret = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if ret != ERROR_SUCCESS {
        return Ok(());
    }
    let _ = unsafe { RegDeleteValueW(hkey, PCWSTR(name_w.as_ptr())) };
    let _ = unsafe { RegCloseKey(hkey) };
    Ok(())
}

/// 托盘主体：主线程建菜单/图标 → 起 IPC 线程 → 跑 win32 消息泵。
///
/// `show_gui_at_start=true`（双击入口）：托盘就绪后立刻弹出 GUI。
/// 已有实例在跑时改为置位命名事件唤出它的窗口，本进程直接退出。
pub fn run_tray(show_gui_at_start: bool) -> Result<()> {
    run_tray_inner(show_gui_at_start, true)
}

fn run_tray_inner(show_gui_at_start: bool, check_home_mode: bool) -> Result<()> {
    // 先拿单实例互斥量并创建唤醒事件，避免二次启动争抢 tray.log 或丢掉唤窗信号。
    let _singleton = match acquire_singleton() {
        Singleton::Primary(h) => h,
        Singleton::Secondary => {
            signal_show();
            return Ok(());
        }
    };
    let wake_event = {
        let name = wide(SHOW_EVENT_NAME);
        let raw = unsafe { CreateEventW(None, false, false, PCWSTR(name.as_ptr())) }
            .context("Failed to create tray show event")?;
        unsafe { OwnedHandle::from_raw_handle(raw.0) }
    };
    let _logger = crate::logging::init_tray_logging(crate::paths::LOGS_DIR, "tray");
    if check_home_mode && crate::service::home_mode_standby() == Some(true) {
        log::info!("Home mode (service on-demand & stopped): tray exits");
        return Ok(());
    }
    register_aumid();

    let snapshot: SharedSnapshot = Arc::new(Mutex::new(None));

    // 菜单在主线程创建；后台线程只经共享快照更新状态。
    let status_item = MenuItem::new(crate::status::status_line_zh(None), false, None);
    let sep1 = PredefinedMenuItem::separator();
    let mode_exclusive = CheckMenuItem::new(
        crate::status::mode_zh(NetMode::WiredExclusive),
        false,
        true,
        None,
    );
    let mode_standby = CheckMenuItem::new(
        crate::status::mode_zh(NetMode::WiredPlusStandby),
        false,
        false,
        None,
    );
    let sep2 = PredefinedMenuItem::separator();
    let redial_item = MenuItem::new("立即重拨", false, None);
    let panel_item = MenuItem::new("打开主界面", true, None);
    let sep3 = PredefinedMenuItem::separator();
    let quit_item = MenuItem::new("退出托盘", true, None);

    let menu = Menu::new();
    menu.append_items(&[
        &status_item,
        &sep1,
        &mode_exclusive,
        &mode_standby,
        &sep2,
        &redial_item,
        &panel_item,
        &sep3,
        &quit_item,
    ])
    .context("Failed to build tray menu")?;

    let icons: Vec<tray_icon::Icon> = IconKind::ALL
        .iter()
        .map(|kind| tray_icon::Icon::from_rgba(icon_rgba(kind.color()), 32, 32))
        .collect::<Result<_, _>>()
        .context("Failed to build tray icons")?;

    let initial_status = crate::status::status_line_zh(None);
    let initial_tooltip = format!("gdut-net — {initial_status}");
    let tray = tray_icon::TrayIconBuilder::new()
        .with_tooltip(&initial_tooltip)
        .with_icon(
            icon_for(&icons, IconKind::Down)
                .cloned()
                .context("Failed to pick initial tray icon")?,
        )
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_menu_on_right_click(true)
        .build()
        .map_err(|e| anyhow!("Failed to create tray icon: {e}"))?;
    let mut last_status = initial_status;
    let mut last_mode = NetMode::default();
    let mut last_service_up = false;
    let mut last_can_redial = false;
    let mut last_kind = IconKind::Down;
    let mut last_tooltip = initial_tooltip;

    let shared_traffic = SharedTraffic::default();
    let traffic_active = campus_traffic::start(&shared_traffic)
        .map_err(|e| {
            log::warn!("Failed to start campus traffic worker: {e:#}");
            if let Ok(mut shared) = shared_traffic.lock() {
                *shared = Reading::Unavailable;
            }
        })
        .ok();

    let (command_tx, command_rx) = commands::channel();
    std::thread::Builder::new()
        .name("gdut-net-tray-commands".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to create tray command runtime");
            while let Some(batch) = command_rx.recv() {
                for cmd in batch {
                    send_cmd_logged(&rt, cmd);
                }
            }
        })
        .context("Failed to start tray command worker")?;
    {
        let snapshot = Arc::clone(&snapshot);
        std::thread::Builder::new()
            .name("gdut-net-tray-ipc".into())
            .spawn(move || ipc_loop(snapshot))
            .context("Failed to start tray IPC thread")?;
    }

    let gui: GuiShared = Arc::new(Mutex::new(GuiState::Absent));
    let open_gui = || {
        gui::show_or_focus(
            Arc::clone(&gui),
            Arc::clone(&snapshot),
            command_tx.clone(),
            Arc::clone(&shared_traffic),
            traffic_active.clone(),
        );
    };
    if show_gui_at_start {
        open_gui();
    }

    let menu_rx = MenuEvent::receiver();
    let tray_rx = tray_icon::TrayIconEvent::receiver();
    let wake_handle = HANDLE(wake_event.as_raw_handle());

    loop {
        match pump_once(Duration::from_millis(250), &wake_handle)? {
            Pump::Woke => {
                log::info!("Show-GUI request received");
                open_gui();
            }
            Pump::Quit => break,
            Pump::Continue => {}
        }

        use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
        while let Ok(ev) = tray_rx.try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
            {
                open_gui();
            }
        }
        let mut quit = false;
        while let Ok(event) = menu_rx.try_recv() {
            if event.id == *mode_exclusive.id() || event.id == *mode_standby.id() {
                // CheckMenuItem auto-toggles on click; hold the confirmed service mode until echoed.
                mode_exclusive.set_checked(last_mode == NetMode::WiredExclusive);
                mode_standby.set_checked(last_mode == NetMode::WiredPlusStandby);
                let target = if event.id == *mode_exclusive.id() {
                    NetMode::WiredExclusive
                } else {
                    NetMode::WiredPlusStandby
                };
                if last_service_up && target != last_mode {
                    command_tx.send(Command::SetMode { mode: target });
                }
            } else if event.id == *redial_item.id() {
                if last_can_redial {
                    command_tx.send(Command::Redial);
                }
            } else if event.id == *panel_item.id() {
                open_gui();
            } else if event.id == *quit_item.id() {
                quit = true;
                break;
            }
        }
        if quit {
            break;
        }
        let reading = campus_traffic::read(&shared_traffic);
        if let Ok(guard) = snapshot.lock() {
            let service_up = guard.is_some();
            if service_up != last_service_up {
                mode_exclusive.set_enabled(service_up);
                mode_standby.set_enabled(service_up);
                last_service_up = service_up;
            }
            let want_status = crate::status::status_line_zh(guard.as_ref());
            if want_status != last_status {
                status_item.set_text(&want_status);
                last_status = want_status;
            }
            let mode = guard.as_ref().map_or_else(NetMode::default, |s| s.mode);
            if mode != last_mode {
                mode_exclusive.set_checked(mode == NetMode::WiredExclusive);
                mode_standby.set_checked(mode == NetMode::WiredPlusStandby);
                last_mode = mode;
            }
            let can_redial =
                service_up && !guard.as_ref().is_some_and(StateSnapshot::wired_link_down);
            if can_redial != last_can_redial {
                redial_item.set_enabled(can_redial);
                last_can_redial = can_redial;
            }
            let kind = icon_kind(guard.as_ref());
            if kind != last_kind {
                if let Some(icon) = icon_for(&icons, kind) {
                    if let Err(e) = tray.set_icon(Some(icon.clone())) {
                        log::warn!("Failed to update tray icon: {e}");
                    }
                }
                last_kind = kind;
            }
            let tooltip = format!("gdut-net — {last_status}\n{}", reading.tooltip());
            if tooltip != last_tooltip && tray.set_tooltip(Some(&tooltip)).is_ok() {
                last_tooltip = tooltip;
            }
        }
    }
    drop(tray);
    Ok(())
}

/// Runs only on the command worker. Connection retries never hold the UI pump.
fn send_cmd_logged(rt: &tokio::runtime::Runtime, cmd: Command) {
    let what = format!("{cmd:?}");
    let result = rt.block_on(async {
        let mut session = Session::connect().await?;
        match cmd {
            Command::SetMode { mode } => session.set_mode_confirmed(mode).await.map(|_| ()),
            Command::Redial => session.send(Command::Redial).await,
        }
    });
    if let Err(e) = result {
        log::warn!("Failed to send {what} command: {e:#}");
        if matches!(cmd, Command::SetMode { .. }) {
            let _ =
                crate::notify::toast("网络模式切换未确认", "请查看当前模式，或打开日志查看原因。");
        }
    }
}

/// 后台线程主体：循环连接 IPC → 收快照更新缓存 → 断开则 toast 后重试。
/// 所有 MenuItem 操作由泵线程完成，本线程不碰 muda。
fn ipc_loop(snapshot: SharedSnapshot) {
    // 托盘线程无全局 runtime，NamedPipeClient::open 要求 Handle::current()
    // 必须在 runtime 上下文内（tokio-1.53 named_pipe.rs:1005）。整条 IPC
    // 回路复用同一个 current_thread runtime，避免每次建 runtime。
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Failed to create tray IPC runtime");

    loop {
        let mut client = match rt.block_on(async {
            let mut client = Session::connect().await?;
            client
                .send_message(ClientMsg::SubscribeNotifications)
                .await?;
            Ok::<_, anyhow::Error>(client)
        }) {
            Ok(c) => c,
            Err(e) => {
                log::debug!("Tray failed to connect to service (retrying): {e:#}");
                std::thread::sleep(CONNECT_RETRY);
                continue;
            }
        };

        loop {
            match rt.block_on(client.next_message()) {
                Ok(crate::ipc::protocol::ServerMsg::State { state }) => {
                    if let Ok(mut guard) = snapshot.lock() {
                        *guard = Some(state);
                    }
                }
                Ok(crate::ipc::protocol::ServerMsg::Notify { id, title, body }) => {
                    let result = crate::notify::toast(&title, &body);
                    if let Err(e) = &result {
                        log::warn!("Failed to show service toast: {e:#}");
                    }
                    if id != 0
                        && rt
                            .block_on(client.send_message(ClientMsg::NotifyAck {
                                id,
                                delivered: result.is_ok(),
                            }))
                            .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    log::debug!("Tray status stream disconnected (service stopped?): {e:#}");
                    break;
                }
            }
        }

        // 服务断开：通知用户、清缓存，回到重试连接循环。
        if let Err(e) = crate::notify::toast("GDUT Net", "后台服务已停止") {
            log::warn!("Failed to toast service stopped: {e}");
        }
        if let Ok(mut guard) = snapshot.lock() {
            *guard = None;
        }
        std::thread::sleep(CONNECT_RETRY);
    }
}

/// 一拍泵结果。
pub(super) enum Pump {
    Continue,
    Woke,
    Quit,
}

/// 跑一拍 win32 消息泵。排空队列后等待超时、新消息或 `wake` 自动复位事件。
fn pump_once(timeout: Duration, wake: &HANDLE) -> Result<Pump> {
    use windows::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG,
        PM_REMOVE, QS_ALLINPUT, WM_QUIT,
    };

    let mut processed = false;
    loop {
        let mut msg = MSG::default();
        if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            break;
        }
        if msg.message == WM_QUIT {
            return Ok(Pump::Quit);
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        processed = true;
    }
    if processed {
        return Ok(Pump::Continue);
    }
    let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE - 1);
    let res = unsafe {
        MsgWaitForMultipleObjects(
            Some(std::slice::from_ref(wake)),
            false,
            timeout_ms,
            QS_ALLINPUT,
        )
    };
    if res == WAIT_FAILED {
        return Err(windows::core::Error::from_thread().into());
    }
    if res == WAIT_TIMEOUT {
        return Ok(Pump::Continue);
    }
    Ok(if res == WAIT_OBJECT_0 {
        Pump::Woke
    } else {
        Pump::Continue
    })
}
