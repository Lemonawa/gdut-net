//! RAS 封装：拨号条目/凭据/拨号/状态/挂断。
//!
//! 纯逻辑（错误分类）跨平台 TDD；Win32 胶水仅 Windows 上编译，
//! 以 `cargo check --target x86_64-pc-windows-msvc` 验证。

/// 拨号错误分类：Auth 触发长退避（认证失败高频重试无意义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrKind {
    /// 认证被拒（691：用户名/密码错误或账号在线）。
    Auth,
    /// 瞬时故障（链路断、服务器忙、适配器异常等）。
    Transient,
}

/// 拨号返回码分类：691（认证拒绝）→ Auth，其余 → Transient。
pub fn classify(code: u32) -> ErrKind {
    if code == 691 {
        ErrKind::Auth
    } else {
        ErrKind::Transient
    }
}

#[cfg(test)]
mod tests {
    use super::{classify, ErrKind};

    #[test]
    fn classify_691_as_auth_others_transient() {
        assert_eq!(classify(691), ErrKind::Auth);
        assert_eq!(classify(651), ErrKind::Transient);
        assert_eq!(classify(678), ErrKind::Transient);
        assert_eq!(classify(619), ErrKind::Transient);
        assert_eq!(classify(99999), ErrKind::Transient);
    }
}

#[cfg(windows)]
mod win {
    use std::mem::size_of;
    use std::path::Path;
    use std::thread::sleep;
    use std::time::Duration;

    use anyhow::{anyhow, Result};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE};
    use windows::Win32::NetworkManagement::Rras::{
        self, ET_Optional, RASCM_Password, RASCM_UserName, RASCS_Disconnected,
        RASEO_RemoteDefaultGateway, RASET_Broadband, RASFP_Ppp, RASNP_Ip, RASNP_Ipv6, RasDialW,
        RasEnumConnectionsW, RasGetConnectStatusW, RasGetEntryPropertiesW, RasGetErrorStringW,
        RasHangUpW, RasSetCredentialsW, RasSetEntryPropertiesW, HRASCONN, RASCONNSTATUSW, RASCONNW,
        RASCREDENTIALSW, RASDIALPARAMSW, RASENTRYW,
    };

    use super::{classify, ErrKind};
    use crate::win32::wide as wide_nul;

    /// 会话状态：Connected 涵盖真连接与中间态（守护层靠探针复核真伪）。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ConnState {
        Connected,
        Disconnected,
    }

    /// str → 定长 UTF-16 缓冲（null 结尾，超长截断）。len 为缓冲总长，含 null 位。
    /// 调用点约定：len ≥ 1（必须给 null 留位），防御性断言拦截笔误。
    fn wide(s: &str, len: usize) -> Vec<u16> {
        assert!(
            len >= 1,
            "wide: len must be >= 1 (null terminator requires 1)"
        );
        let mut buf = Vec::with_capacity(len);
        buf.extend(s.encode_utf16().take(len - 1));
        buf.resize(len, 0);
        buf
    }

    /// 非空以 NUL 结尾的 UTF-16 缓冲转 PCWSTR。
    fn as_pw(p: &[u16]) -> PCWSTR {
        PCWSTR(p.as_ptr())
    }

    fn ras_err(step: &str, code: u32) -> anyhow::Error {
        anyhow!("{step} failed: error {code} ({})", error_string(code))
    }

    /// RasGetErrorStringW 取 RAS 错误描述；取不到时回退错误码本身。
    pub fn error_string(code: u32) -> String {
        let mut buf = [0u16; 1024];
        let ret = unsafe { RasGetErrorStringW(code, &mut buf) };
        if ret != 0 {
            return format!("RAS error {code}");
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    /// 幂等创建/更新宽带拨号条目：PPPoE + WAN Miniport (PPPoE)。
    ///
    /// IPv4 和 IPv6 分别用于 IPCP 和 IPV6CP。Windows 可能因旧式 IPX/NetBEUI 标志返回 816。
    /// PPPoE 会话是公网 IPv4 出口，须由 RAS 安装默认路由。
    /// MPPE 数据加密按链路能力协商，避免本机不支持时拒绝拨号（741）。
    pub fn ensure_entry(pbk: &str, name: &str) -> Result<()> {
        let entry = RASENTRYW {
            dwSize: size_of::<RASENTRYW>() as u32,
            dwfOptions: RASEO_RemoteDefaultGateway,
            dwType: RASET_Broadband,
            dwFramingProtocol: RASFP_Ppp,
            dwfNetProtocols: RASNP_Ip | RASNP_Ipv6,
            dwEncryptionType: ET_Optional,
            szDeviceType: wide("PPPoE", 17)
                .try_into()
                .expect("szDeviceType must be 17"),
            szDeviceName: wide("WAN Miniport (PPPoE)", 129)
                .try_into()
                .expect("szDeviceName must be 129"),
            ..RASENTRYW::default()
        };

        let pbk_buf = wide_nul(pbk);
        let name_buf = wide_nul(name);
        let pbk_ptr = as_pw(&pbk_buf);
        let name_ptr = as_pw(&name_buf);
        let ret =
            unsafe { RasSetEntryPropertiesW(pbk_ptr, name_ptr, &entry, entry.dwSize, None, 0) };
        if ret == 0 {
            return Ok(());
        }
        // An update can keep a usable entry. A failed first install has none.
        if ret == Rras::ERROR_FEATURE_DEPRECATED && Path::new(pbk).is_file() {
            let mut existing = RASENTRYW {
                dwSize: entry.dwSize,
                ..RASENTRYW::default()
            };
            let mut size = existing.dwSize;
            let read = unsafe {
                RasGetEntryPropertiesW(
                    pbk_ptr,
                    name_ptr,
                    Some(&mut existing),
                    &mut size,
                    None,
                    None,
                )
            };
            if read == 0
                && existing.dwType == entry.dwType
                && existing.dwEncryptionType == entry.dwEncryptionType
                && (existing.dwfOptions & entry.dwfOptions) == entry.dwfOptions
                && (existing.dwfNetProtocols & entry.dwfNetProtocols) == entry.dwfNetProtocols
            {
                log::warn!(
                    "RasSetEntryPropertiesW returned 816; keeping existing IPv4/IPv6 PPPoE entry"
                );
                return Ok(());
            }
        }
        Err(ras_err("RasSetEntryPropertiesW", ret))
    }

    /// 写入条目凭据（用户名 + 密码，存入凭据管理器）。
    pub fn set_credentials(pbk: &str, name: &str, user: &str, pass: &str) -> Result<()> {
        let cred = RASCREDENTIALSW {
            dwSize: size_of::<RASCREDENTIALSW>() as u32,
            dwMask: RASCM_UserName | RASCM_Password,
            szUserName: wide(user, 257).try_into().expect("szUserName must be 257"),
            szPassword: wide(pass, 257).try_into().expect("szPassword must be 257"),
            ..RASCREDENTIALSW::default()
        };

        let pbk = wide_nul(pbk);
        let name_buf = wide_nul(name);
        let ret = unsafe { RasSetCredentialsW(as_pw(&pbk), as_pw(&name_buf), &cred, false) };
        if ret != 0 {
            return Err(ras_err("RasSetCredentialsW", ret));
        }
        Ok(())
    }

    /// 清除条目凭据（回滚全新安装写入的凭据；条目不存在视为成功）。
    pub fn clear_credentials(pbk: &str, name: &str) -> Result<()> {
        let cred = RASCREDENTIALSW {
            dwSize: size_of::<RASCREDENTIALSW>() as u32,
            dwMask: RASCM_UserName | RASCM_Password,
            ..RASCREDENTIALSW::default()
        };

        let pbk = wide_nul(pbk);
        let name_buf = wide_nul(name);
        let ret = unsafe { RasSetCredentialsW(as_pw(&pbk), as_pw(&name_buf), &cred, true) };
        if ret == 0
            || ret == Rras::ERROR_CANNOT_FIND_PHONEBOOK_ENTRY
            || ret == ERROR_FILE_NOT_FOUND.0
        {
            return Ok(());
        }
        Err(ras_err("RasSetCredentialsW(clear)", ret))
    }

    /// 同步拨号（回调 None）：成功返回会话句柄；691 归类 Auth。
    /// 756（已经拨了这个连接）/813（前一个宽带连接未断开）先挂旧会话重试一次——
    /// RAS 对同端口的第二条宽带连接报这两码，服务自愈场景（残留会话）常见。
    pub fn dial(pbk: &str, name: &str, user: &str, pass: &str) -> Result<RasSession, RasError> {
        match dial_once(pbk, name, user, pass) {
            Err(RasError::Other {
                code: code @ (756 | 813),
                ..
            }) => {
                log::warn!("Dial {code} (stale session present), hanging up all PPPoE sessions and retrying");
                let hung = hangup_all_ppp(pbk, name);
                if hung == 0 {
                    log::warn!(
                        "Dial {code} but no enumerated session found, still retrying after 1s"
                    );
                }
                sleep(Duration::from_millis(1500));
                dial_once(pbk, name, user, pass)
            }
            other => other,
        }
    }

    /// 重启 RasMan 服务以清除卡死的 PPPoE 端口状态（756/813 连续不退）。
    ///
    /// 真机事故（2026-09-10）：无载波时反复拨号把端口留在 dialing 态，
    /// 之后所有 RasDialW 都返回 756，重启系统才恢复。本函数是最后手段；
    /// 调用方保证仅在连续 756/813 且无会话可挂断时触发。
    pub fn restart_rasman() -> Result<()> {
        use std::ffi::OsString;

        use windows_service::service::{ServiceAccess, ServiceState};
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .map_err(|e| anyhow!("ServiceManager connect failed: {e}"))?;
        let svc = manager
            .open_service(
                "RasMan",
                ServiceAccess::STOP | ServiceAccess::START | ServiceAccess::QUERY_STATUS,
            )
            .map_err(|e| anyhow!("OpenService RasMan failed: {e}"))?;

        if let Ok(st) = svc.query_status() {
            if st.current_state != ServiceState::Stopped {
                let _ = svc.stop();
                for _ in 0..20 {
                    sleep(Duration::from_millis(500));
                    if matches!(svc.query_status(), Ok(s) if s.current_state == ServiceState::Stopped)
                    {
                        break;
                    }
                }
            }
        }

        let args: Vec<OsString> = Vec::new();
        svc.start(&args)
            .map_err(|e| anyhow!("StartService RasMan failed: {e}"))?;
        for _ in 0..20 {
            sleep(Duration::from_millis(500));
            if matches!(svc.query_status(), Ok(s) if s.current_state == ServiceState::Running) {
                return Ok(());
            }
        }
        anyhow::bail!("RasMan did not reach Running in 10s")
    }

    /// 挂断所有已枚举的 PPPoE 会话（756/813 抢占场景），返回挂断数。
    fn hangup_all_ppp(pbk: &str, name: &str) -> usize {
        let mut count = 0;
        // 先尝试精确匹配的 gdut 条目，再兜底任意 PPPoE，循环挂断直到枚举为空
        // （避免单次 hangup 后仍有残留导致二次 756）
        for _ in 0..4 {
            let Some(h) = find_entry_connection(pbk, name) else {
                break;
            };
            unsafe {
                let _ = RasHangUpW(h);
            }
            count += 1;
            sleep(Duration::from_millis(400));
        }
        if count > 0 {
            log::info!("Hung up {count} stale PPPoE session(s) for 756/813 recovery");
        }
        count
    }

    fn dial_once(pbk: &str, name: &str, user: &str, pass: &str) -> Result<RasSession, RasError> {
        let params = RASDIALPARAMSW {
            dwSize: size_of::<RASDIALPARAMSW>() as u32,
            szEntryName: wide(name, 257).try_into().expect("szEntryName must be 257"),
            szUserName: wide(user, 257).try_into().expect("szUserName must be 257"),
            szPassword: wide(pass, 257).try_into().expect("szPassword must be 257"),
            ..RASDIALPARAMSW::default()
        };

        let mut handle = HRASCONN::default();
        let pbk = wide_nul(pbk);
        let ret = unsafe { RasDialW(None, as_pw(&pbk), &params, 0, None, &mut handle) };
        if ret != 0 {
            // RAS can return a live handle even on failure. Release it before retrying.
            if !handle.is_invalid() {
                if let Err(error) = (RasSession { handle }).hangup() {
                    log::warn!("Failed to release RAS handle after dial error {ret}: {error:#}");
                }
            }
            return Err(match classify(ret) {
                ErrKind::Auth => RasError::Auth,
                ErrKind::Transient => RasError::Other {
                    code: ret,
                    msg: error_string(ret),
                },
            });
        }
        // 保留 RAS 下发的 DNS。物理口有 DNS 不代表 Windows 会在 PPP 出口
        // 使用它：2026-11-10 实测清空 PPP DNS 后，TUN 一关系统解析全部失败，
        // 即使逐台直查校园 DNS 都正常。不能为恢复 AAAA 牺牲基本域名解析。
        Ok(RasSession { handle })
    }

    /// 枚举 RAS 连接，取属于指定 phonebook 条目的活跃句柄（自愈残留会话用）。
    /// 若精确匹配失败（大小写/路径规范化差异），退化为同设备 PPPoE 连接兜底。
    fn find_entry_connection(pbk: &str, name: &str) -> Option<HRASCONN> {
        const ERROR_SUCCESS_RAW: u32 = 0;
        const ERROR_BUFFER_TOO_SMALL_RAW: u32 = 603;
        // RasEnumConnectionsW 要求每个元素的 dwSize = sizeof(RASCONNW)，default() 为 0 会报 632。
        let mk = || RASCONNW {
            dwSize: size_of::<RASCONNW>() as u32,
            ..RASCONNW::default()
        };
        let mut buf: Vec<RASCONNW> = vec![mk(); 4];
        let mut size = (size_of::<RASCONNW>() * buf.len()) as u32;
        let mut count = 0u32;
        let mut ret = unsafe { RasEnumConnectionsW(Some(buf.as_mut_ptr()), &mut size, &mut count) };
        if ret == ERROR_BUFFER_TOO_SMALL_RAW {
            buf = vec![mk(); (size as usize) / size_of::<RASCONNW>() + 1];
            size = (size_of::<RASCONNW>() * buf.len()) as u32;
            ret = unsafe { RasEnumConnectionsW(Some(buf.as_mut_ptr()), &mut size, &mut count) };
        }
        if ret != ERROR_SUCCESS_RAW {
            log::warn!("RasEnumConnectionsW failed: {ret}");
            return None;
        }
        let name_w: Vec<u16> = name.encode_utf16().collect();
        let pbk_w: Vec<u16> = pbk.encode_utf16().collect();
        // 1. 精确匹配（同 pbk + 同条目名，大小写不敏感）
        for c in &buf[..count as usize] {
            if entry_name_slice(&c.szEntryName) == name_w.as_slice()
                && pbk_eq_ci(&c.szPhonebook, pbk_w.as_slice())
            {
                return Some(c.hrasconn);
            }
        }
        // 2. 兜底：同名条目（跨 pbk，Dr.COM 手动拨号场景）
        for c in &buf[..count as usize] {
            if entry_name_slice(&c.szEntryName) == name_w.as_slice() {
                return Some(c.hrasconn);
            }
        }
        // 3. 兜底：任意活跃的宽带 PPPoE 连接（不误挂无关的 Windows RAS VPN）
        for c in &buf[..count as usize] {
            let dev = entry_name_slice(&c.szDeviceName);
            let dev_s = String::from_utf16_lossy(dev);
            if dev_s.contains("PPPoE") || dev_s.contains("PPOE") {
                return Some(c.hrasconn);
            }
        }
        None
    }

    fn entry_name_slice(buf: &[u16]) -> &[u16] {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        &buf[..end]
    }

    fn pbk_eq_ci(a: &[u16], b: &[u16]) -> bool {
        let ae = a.iter().position(|&c| c == 0).unwrap_or(a.len());
        let be = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        if ae != be {
            return false;
        }
        a[..ae].iter().zip(&b[..be]).all(|(x, y)| {
            let xc = char::from_u32(*x as u32).unwrap_or('\0');
            let yc = char::from_u32(*y as u32).unwrap_or('\0');
            xc.eq_ignore_ascii_case(&yc)
        })
    }

    /// RasDial 失败：Auth 走守护层 AuthFail 长退避，Other 带码走指数退避。
    #[derive(Debug, thiserror::Error)]
    pub enum RasError {
        #[error("Authentication failed (691): invalid student ID or password")]
        Auth,
        #[error("RAS error {code}: {msg}")]
        Other { code: u32, msg: String },
    }

    /// 一次活跃的 PPPoE 会话。Drop 不自动挂断（由守护层显式 hangup）。
    pub struct RasSession {
        handle: HRASCONN,
    }

    impl RasSession {
        /// RAS 层连接状态；中间态一律按 Connected 上报，真伪由探针复核。
        pub fn status(&self) -> Result<ConnState> {
            let mut st = RASCONNSTATUSW {
                dwSize: size_of::<RASCONNSTATUSW>() as u32,
                ..RASCONNSTATUSW::default()
            };
            let ret = unsafe { RasGetConnectStatusW(self.handle, &mut st) };
            if ret == Rras::ERROR_NO_CONNECTION {
                return Ok(ConnState::Disconnected);
            }
            if ret != 0 {
                return Err(ras_err("RasGetConnectStatusW", ret));
            }
            // 先判 Disconnected（服务器踢线时 dwError 可能同时非 0，断开优先）
            if st.rasconnstate == RASCS_Disconnected {
                return Ok(ConnState::Disconnected);
            }
            if st.dwError != 0 {
                return Err(ras_err("RasGetConnectStatusW", st.dwError));
            }
            // 中间态一律按 Connected 上报，真伪由探针复核
            Ok(ConnState::Connected)
        }

        /// 挂断并等待 300ms 让系统释放句柄（重拨前必须）。
        pub fn hangup(&self) -> Result<()> {
            let ret = unsafe { RasHangUpW(self.handle) };
            if ![0, Rras::ERROR_NO_CONNECTION, ERROR_INVALID_HANDLE.0].contains(&ret) {
                return Err(ras_err("RasHangUpW", ret));
            }
            sleep(Duration::from_millis(300));
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use win::{
    clear_credentials, dial, ensure_entry, error_string, restart_rasman, set_credentials,
    ConnState, RasError, RasSession,
};
