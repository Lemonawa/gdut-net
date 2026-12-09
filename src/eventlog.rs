//! Windows 事件日志：source 注册表 + RegisterEventSourceW/ReportEventW 胶水。
//!
//! 仅 Windows 编译，以 `cargo check --target x86_64-pc-windows-msvc` 验证。

#[cfg(windows)]
mod win {
    use anyhow::{Context, Result};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::EventLog::{
        DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_ERROR_TYPE,
        EVENTLOG_WARNING_TYPE, REPORT_EVENT_TYPE,
    };
    use windows::Win32::System::Registry::{RegDeleteTreeW, HKEY_LOCAL_MACHINE};

    use super::EVENT_SOURCE_NAME;
    use crate::win32::{reg, wide};

    const SOURCE_SUBKEY: &str = r"SYSTEM\CurrentControlSet\Services\EventLog\Application\gdut-net";

    /// 注册事件源（install 时调用一次）：EventMessageFile 指向 netmsg.dll
    /// （其消息 3299 按 "%1" 原样输出），TypesSupported = 7（Error|Warning|Info）。
    pub fn register_source() -> Result<()> {
        reg::set_expand_string(
            HKEY_LOCAL_MACHINE,
            SOURCE_SUBKEY,
            "EventMessageFile",
            r"%SystemRoot%\System32\netmsg.dll",
        )?;
        reg::set_dword(HKEY_LOCAL_MACHINE, SOURCE_SUBKEY, "TypesSupported", 7)?;
        Ok(())
    }

    /// 删除事件源注册表键（uninstall 时调用）；键不存在视为已删除。
    pub fn unregister_source() -> Result<()> {
        let subkey = wide(SOURCE_SUBKEY);
        let ret = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(subkey.as_ptr())) };
        if ret != ERROR_SUCCESS && ret != ERROR_FILE_NOT_FOUND {
            anyhow::bail!("RegDeleteTreeW failed: error {}", ret.0);
        }
        Ok(())
    }

    /// 事件级别：服务日志镜像 warn/error。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum EventLevel {
        Warning,
        Error,
    }

    impl EventLevel {
        fn raw(self) -> REPORT_EVENT_TYPE {
            match self {
                EventLevel::Warning => EVENTLOG_WARNING_TYPE,
                EventLevel::Error => EVENTLOG_ERROR_TYPE,
            }
        }
    }

    /// 已注册的事件源句柄；Drop 时 DeregisterEventSource。
    pub struct EventLog {
        handle: windows::Win32::Foundation::HANDLE,
    }

    impl EventLog {
        pub fn open() -> Result<Self> {
            let source = wide(EVENT_SOURCE_NAME);
            let handle = unsafe { RegisterEventSourceW(PCWSTR::null(), PCWSTR(source.as_ptr())) }
                .context("RegisterEventSourceW failed")?;
            Ok(EventLog { handle })
        }

        /// 报告一条事件：消息作为单个替换串走 netmsg.dll 3299 模板。
        pub fn report(&self, level: EventLevel, msg: &str) -> Result<()> {
            let wide_msg = wide(msg);
            let strings = [PCWSTR::from_raw(wide_msg.as_ptr())];
            unsafe {
                ReportEventW(
                    self.handle,
                    level.raw(),
                    0,
                    3299,
                    None,
                    0,
                    Some(&strings),
                    None,
                )
            }
            .context("ReportEventW failed")
        }
    }

    impl Drop for EventLog {
        fn drop(&mut self) {
            let _ = unsafe { DeregisterEventSource(self.handle) };
        }
    }
}

#[cfg(windows)]
pub use win::{register_source, unregister_source, EventLevel, EventLog};

pub const EVENT_SOURCE_NAME: &str = "gdut-net";
