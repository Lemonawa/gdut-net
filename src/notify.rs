//! 系统Toast 通知（tauri-winrt-notification）。
//!
//! 托盘调用 [`toast`] 并向服务回报结果。服务的 `supervisor` 在成功回执后
//! 对同一原因节流 30 分钟，本模块保持无状态。
//!
//! 仅 Windows 编译，以 `cargo check --target x86_64-pc-windows-msvc` 验证。

#[cfg(windows)]
mod win {
    use anyhow::Result;

    /// 弹一条系统 Toast；app_id 用 "gdut-net"（无需注册 AUMID 即可尝试显示，
    /// 失败上抛由调用方决定是否告警，不中断服务）。
    pub fn toast(title: &str, body: &str) -> Result<()> {
        tauri_winrt_notification::Toast::new("gdut-net")
            .title(title)
            .text1(body)
            .show()?;
        Ok(())
    }
}

#[cfg(windows)]
pub use win::toast;
