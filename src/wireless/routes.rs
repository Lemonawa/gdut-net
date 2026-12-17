//! /32 主机路由 + WLAN 接口 metric Win32 适配层（ADR-0005）。
//!
//! 路由账本由 [`WirelessEgress`] 单一维护；本适配器仅保存接口原 metric 以便成对还原。

use std::net::Ipv4Addr;

use anyhow::{anyhow, ensure, Result};
use windows::Win32::Foundation::{
    ERROR_NOT_FOUND, ERROR_OBJECT_ALREADY_EXISTS, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::NetworkManagement::IpHelper::{
    CreateIpForwardEntry2, DeleteIpForwardEntry2, FreeMibTable, GetIpForwardTable2,
    GetIpInterfaceEntry, InitializeIpForwardEntry, InitializeIpInterfaceEntry, SetIpInterfaceEntry,
    IP_ADDRESS_PREFIX, MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2, MIB_IPINTERFACE_ROW,
};
use windows::Win32::Networking::WinSock::{
    AF_INET, IN_ADDR, IN_ADDR_0, MIB_IPPROTO_NETMGMT, SOCKADDR_IN, SOCKADDR_INET,
};

use crate::wireless::egress::EgressOps;

fn sockaddr_in4(ip: Ipv4Addr) -> SOCKADDR_INET {
    SOCKADDR_INET {
        Ipv4: SOCKADDR_IN {
            sin_family: AF_INET,
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    // 必须网络序（见 wireless::ipv4_to_s_addr）。
                    S_addr: crate::wireless::ipv4_to_s_addr(ip),
                },
            },
            ..Default::default()
        },
    }
}

fn forward_row(dest: Ipv4Addr, gw: Ipv4Addr, ifindex: u32) -> MIB_IPFORWARD_ROW2 {
    let mut row = MIB_IPFORWARD_ROW2::default();
    unsafe { InitializeIpForwardEntry(&mut row) };
    row.InterfaceIndex = ifindex;
    row.DestinationPrefix = IP_ADDRESS_PREFIX {
        Prefix: sockaddr_in4(dest),
        PrefixLength: 32,
    };
    row.NextHop = sockaddr_in4(gw);
    row.Metric = 1;
    row.Protocol = MIB_IPPROTO_NETMGMT;
    row
}

fn add_route(dest: Ipv4Addr, gw: Ipv4Addr, ifindex: u32) -> Result<()> {
    let row = forward_row(dest, gw, ifindex);
    let err = unsafe { CreateIpForwardEntry2(&row) };
    ensure!(
        err == ERROR_SUCCESS || err == ERROR_OBJECT_ALREADY_EXISTS,
        "CreateIpForwardEntry2({dest}) failed: {}",
        err.0
    );
    Ok(())
}

fn del_route(dest: Ipv4Addr, gw: Ipv4Addr, ifindex: u32) -> Result<()> {
    let row = forward_row(dest, gw, ifindex);
    let err = unsafe { DeleteIpForwardEntry2(&row) };
    ensure!(
        err == ERROR_SUCCESS || err == ERROR_NOT_FOUND,
        "DeleteIpForwardEntry2({dest}) failed: {}",
        err.0
    );
    Ok(())
}

fn read_interface_row(ifindex: u32) -> std::result::Result<MIB_IPINTERFACE_ROW, WIN32_ERROR> {
    let mut row = MIB_IPINTERFACE_ROW::default();
    unsafe { InitializeIpInterfaceEntry(&mut row) };
    row.Family = AF_INET;
    row.InterfaceIndex = ifindex;
    let err = unsafe { GetIpInterfaceEntry(&mut row) };
    if err == ERROR_SUCCESS {
        Ok(row)
    } else {
        Err(err)
    }
}

fn write_interface_metric(mut row: MIB_IPINTERFACE_ROW, metric: u32, auto: bool) -> Result<()> {
    // MSDN：IPv4 SetIpInterfaceEntry 前必须将 SitePrefixLength 置 0。
    row.SitePrefixLength = 0;
    row.Metric = metric;
    row.UseAutomaticMetric = u8::from(auto);
    let err = unsafe { SetIpInterfaceEntry(&mut row) };
    ensure!(
        err == ERROR_SUCCESS,
        "SetIpInterfaceEntry({}) failed: {}",
        row.InterfaceIndex,
        err.0
    );
    Ok(())
}

/// Windows 路由/metric 适配层；仅保存被压制接口的原 metric 值。
#[derive(Default)]
pub struct RouteGuard {
    saved_metric: Option<(u32, u32, bool)>, // (ifindex, 原 metric, 原 UseAutomaticMetric)
    applied_ifindex: Option<u32>,
}

impl RouteGuard {
    pub fn new() -> Self {
        Self::default()
    }

    fn suppress(&mut self, ifindex: u32, target: u32) {
        if target == 0 || self.applied_ifindex == Some(ifindex) {
            return;
        }
        // WirelessEgress owns the switch and retries a failed restore before reapplying.
        if self.saved_metric.is_some_and(|(old, _, _)| old != ifindex) {
            log::warn!("Refusing to overwrite an unrestored WLAN metric");
            return;
        }
        let row = match read_interface_row(ifindex) {
            Ok(row) => row,
            Err(err) => {
                log::warn!(
                    "RouteGuard: read metric of if{ifindex} failed ({}), skip suppression",
                    err.0
                );
                return;
            }
        };
        let orig = (ifindex, row.Metric, row.UseAutomaticMetric != 0);
        if let Err(e) = write_interface_metric(row, target, false) {
            log::warn!("RouteGuard suppress metric if{ifindex} -> {target} failed: {e:#}");
            return;
        }
        self.saved_metric.get_or_insert(orig);
        self.applied_ifindex = Some(ifindex);
    }

    fn restore(&mut self) -> Result<()> {
        let Some((ifindex, metric, auto)) = self.saved_metric else {
            self.applied_ifindex = None;
            return Ok(());
        };
        self.applied_ifindex = None;
        let row = match read_interface_row(ifindex) {
            Ok(row) => row,
            Err(ERROR_NOT_FOUND) => {
                self.saved_metric = None;
                log::info!("RouteGuard skipped metric restore for absent if{ifindex}");
                return Ok(());
            }
            Err(err) => {
                return Err(anyhow!("GetIpInterfaceEntry({ifindex}) failed: {}", err.0));
            }
        };
        write_interface_metric(row, metric, auto)?;
        self.saved_metric = None;
        log::info!("RouteGuard restored metric if{ifindex} -> {metric} (auto={auto})");
        Ok(())
    }
}

impl EgressOps for RouteGuard {
    fn add_route(&mut self, dest: Ipv4Addr, gateway: Ipv4Addr, ifindex: u32) -> Result<()> {
        add_route(dest, gateway, ifindex)
    }

    fn delete_route(&mut self, dest: Ipv4Addr, gateway: Ipv4Addr, ifindex: u32) -> Result<()> {
        del_route(dest, gateway, ifindex)
    }

    fn suppress_metric(&mut self, ifindex: u32, target: u32) {
        self.suppress(ifindex, target);
    }

    fn restore_metric(&mut self, _ifindex: u32) -> Result<()> {
        self.restore()
    }
}

/// 启动清残留：删指向 dests 的 /32（仅 NETMGMT 协议，避免误删用户静态路由）。
pub fn cleanup_stale(dests: &[Ipv4Addr]) {
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    if unsafe { GetIpForwardTable2(AF_INET, &mut table) } != ERROR_SUCCESS {
        return;
    }
    let n = unsafe { (*table).NumEntries } as usize;
    let rows = unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).Table).cast::<MIB_IPFORWARD_ROW2>(),
            n,
        )
    };
    for row in rows {
        if row.Protocol != MIB_IPPROTO_NETMGMT || row.DestinationPrefix.PrefixLength != 32 {
            continue;
        }
        let hop_ip =
            crate::wireless::s_addr_to_ipv4(unsafe { row.NextHop.Ipv4.sin_addr.S_un.S_addr });
        let dest_ip = crate::wireless::s_addr_to_ipv4(unsafe {
            row.DestinationPrefix.Prefix.Ipv4.sin_addr.S_un.S_addr
        });
        if dests.contains(&dest_ip) {
            if let Err(e) = del_route(dest_ip, hop_ip, row.InterfaceIndex) {
                log::warn!("cleanup_stale del {dest_ip} failed: {e:#}");
            } else {
                log::info!("Removed stale /32 route to {dest_ip} via {hop_ip}");
            }
        }
    }
    unsafe { FreeMibTable(table.cast()) };
}
