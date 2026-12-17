use std::net::Ipv4Addr;

const VIRTUAL_KEYWORDS: &[&str] = &[
    "wintun",
    "tun",
    "tap",
    "tailscale",
    "clash",
    "wireguard",
    "hyper-v",
    "vmware",
    "virtualbox",
    "vethernet",
    "loopback",
    "wan miniport",
];

/// 判定适配器名称或描述是否为虚拟网卡（大小写不敏感）。
pub fn is_virtual(name_or_desc: &str) -> bool {
    let lower = name_or_desc.to_lowercase();
    VIRTUAL_KEYWORDS.iter().any(|k| lower.contains(k))
}

/// 一个可用网络出口：适配器名 + IPv4 + 可选网关 + 接口索引。
#[derive(Debug, Clone)]
pub struct AdapterInfo {
    pub name: String,
    pub ipv4: Ipv4Addr,
    pub gateway: Option<Ipv4Addr>,
    pub ifindex: u32,
}

#[cfg(windows)]
mod win {
    use std::mem::size_of;
    use std::net::Ipv4Addr;

    use anyhow::{anyhow, Result};
    use windows::core::PWSTR;
    use windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, IF_TYPE_ETHERNET_CSMACD,
        IF_TYPE_IEEE80211, IF_TYPE_PPP, IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_GATEWAY_ADDRESS_LH,
        IP_ADAPTER_UNICAST_ADDRESS_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKET_ADDRESS};

    use super::AdapterInfo;

    struct RawAdapter {
        name: String,
        desc: String,
        ipv4: Option<Ipv4Addr>,
        gateway: Option<Ipv4Addr>,
        ifindex: u32,
        oper_up: bool,
    }

    fn pwstr_to_string(p: PWSTR) -> String {
        if p.0.is_null() {
            String::new()
        } else {
            unsafe { p.to_string().unwrap_or_default() }
        }
    }

    fn sockaddr_ipv4(sa: &SOCKET_ADDRESS) -> Option<Ipv4Addr> {
        if sa.lpSockaddr.is_null() || sa.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32 {
            return None;
        }
        let sa_in = unsafe { std::ptr::read_unaligned(sa.lpSockaddr.cast::<SOCKADDR_IN>()) };
        (sa_in.sin_family == AF_INET).then(|| sa_in.sin_addr.into())
    }

    fn unicast_ipv4(a: &IP_ADAPTER_ADDRESSES_LH) -> Option<Ipv4Addr> {
        let mut node: *mut IP_ADAPTER_UNICAST_ADDRESS_LH = a.FirstUnicastAddress;
        while !node.is_null() {
            if let Some(ip) = sockaddr_ipv4(unsafe { &(*node).Address }) {
                return Some(ip);
            }
            node = unsafe { (*node).Next };
        }
        None
    }

    fn gateway_ipv4(a: &IP_ADAPTER_ADDRESSES_LH) -> Option<Ipv4Addr> {
        let mut node: *mut IP_ADAPTER_GATEWAY_ADDRESS_LH = a.FirstGatewayAddress;
        while !node.is_null() {
            if let Some(ip) = sockaddr_ipv4(unsafe { &(*node).Address }) {
                return Some(ip);
            }
            node = unsafe { (*node).Next };
        }
        None
    }

    /// GetAdaptersAddresses 两次调用法：使用 8 字节对齐缓冲（u64）。
    fn adapters(selector: impl Fn(&IP_ADAPTER_ADDRESSES_LH) -> bool) -> Result<Vec<RawAdapter>> {
        let mut size: u32 = 15 * 1024;
        let mut buf: Vec<u64> = vec![0; (size as usize).div_ceil(size_of::<u64>())];
        let mut ret = unsafe {
            GetAdaptersAddresses(
                AF_INET.0 as u32,
                GAA_FLAG_INCLUDE_GATEWAYS,
                None,
                Some(buf.as_mut_ptr().cast()),
                &mut size,
            )
        };
        if ret == ERROR_BUFFER_OVERFLOW.0 {
            buf = vec![0; (size as usize).div_ceil(size_of::<u64>())];
            ret = unsafe {
                GetAdaptersAddresses(
                    AF_INET.0 as u32,
                    GAA_FLAG_INCLUDE_GATEWAYS,
                    None,
                    Some(buf.as_mut_ptr().cast()),
                    &mut size,
                )
            };
        }
        if ret != 0 {
            return Err(anyhow!("GetAdaptersAddresses failed: error {ret}"));
        }
        if size == 0 {
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        let mut node = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while !node.is_null() {
            let a = unsafe { &*node };
            if selector(a) {
                out.push(RawAdapter {
                    name: pwstr_to_string(a.FriendlyName),
                    desc: pwstr_to_string(a.Description),
                    ipv4: unicast_ipv4(a),
                    gateway: gateway_ipv4(a),
                    ifindex: unsafe { a.Anonymous1.Anonymous.IfIndex },
                    oper_up: a.OperStatus == IfOperStatusUp,
                });
            }
            node = a.Next;
        }
        Ok(out)
    }

    fn best_non_virtual(if_type: u32) -> Result<Option<AdapterInfo>> {
        let mut candidates: Vec<AdapterInfo> =
            adapters(|a| a.IfType == if_type && a.OperStatus == IfOperStatusUp)?
                .into_iter()
                .filter(|a| !super::is_virtual(&a.name) && !super::is_virtual(&a.desc))
                .filter_map(|a| {
                    a.ipv4.map(|ipv4| AdapterInfo {
                        name: a.name,
                        ipv4,
                        gateway: a.gateway,
                        ifindex: a.ifindex,
                    })
                })
                .collect();
        // 稳定排序：有网关者排前。
        candidates.sort_by_key(|a| a.gateway.is_none());
        Ok(candidates.into_iter().next())
    }

    /// 找拨号应绑定的物理以太网适配器（Up + 非虚拟 + 有 IPv4，有网关优先）。
    pub fn physical_adapter() -> Result<AdapterInfo> {
        best_non_virtual(IF_TYPE_ETHERNET_CSMACD)?
            .ok_or_else(|| anyhow!("No usable physical Ethernet adapter found"))
    }

    /// 取 PPPoE 会话适配器完整信息（探测绑定用）。
    pub fn ppp_adapter() -> Option<AdapterInfo> {
        adapters(|a| a.IfType == IF_TYPE_PPP)
            .ok()?
            .into_iter()
            .find_map(|a| {
                a.ipv4.map(|ipv4| AdapterInfo {
                    name: a.name,
                    ipv4,
                    gateway: a.gateway,
                    ifindex: a.ifindex,
                })
            })
    }

    /// 取 PPPoE 会话适配器的 IPv4（拨号成功后）。
    pub fn ppp_adapter_ip() -> Option<Ipv4Addr> {
        ppp_adapter().map(|a| a.ipv4)
    }

    /// 取 WLAN 适配器（Up + 非虚拟 + 有 IPv4，有网关优先）。
    pub fn wlan_adapter() -> Option<AdapterInfo> {
        best_non_virtual(IF_TYPE_IEEE80211).ok().flatten()
    }

    /// 以太网链路态：`None` = 无非虚拟以太网卡；`Some(true)` = 至少一张 link up；`Some(false)` = 全部 link down。
    pub fn ethernet_link_up() -> Option<bool> {
        let list = adapters(|a| a.IfType == IF_TYPE_ETHERNET_CSMACD).ok()?;
        let mut found = false;
        let mut up = false;
        for a in list {
            if super::is_virtual(&a.name) || super::is_virtual(&a.desc) {
                continue;
            }
            found = true;
            if a.oper_up {
                up = true;
            }
        }
        found.then_some(up)
    }
}

#[cfg(windows)]
pub use win::{ethernet_link_up, physical_adapter, ppp_adapter, ppp_adapter_ip, wlan_adapter};

#[cfg(test)]
mod tests {
    use super::is_virtual;

    #[test]
    fn flags_known_virtual_adapters() {
        for name in [
            "wintun",
            "Tailscale",
            "Clash TUN",
            "TAP-Windows Adapter",
            "Hyper-V Virtual Ethernet",
            "VMware Virtual Ethernet",
            "VirtualBox Host-Only",
        ] {
            assert!(is_virtual(name), "{name} should be flagged as virtual");
        }
    }

    #[test]
    fn physical_names_pass() {
        for name in [
            "Realtek Gaming GbE",
            "Intel(R) Ethernet Connection",
            "Ethernet",
        ] {
            assert!(!is_virtual(name), "{name} should not be flagged as virtual");
        }
    }
}
