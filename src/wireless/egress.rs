//! 纯逻辑 Wireless Egress：管理 /32 路由账本、metric 压制和等待窗口。
//!
//! 该模块只做决策与记账；Windows `routes.rs` 是它的 adapter。Supervisor 请求
//! `acquire/wait_ready/release`，不直接拼装 `EnsureRoutes + Settle` 等机械序列。

use std::net::Ipv4Addr;
use std::time::Duration;

/// /32 写入后的数据面生效等待（真机实测 2–8s 竞态窗口）。
pub const ROUTE_SETTLE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WlanEndpoint {
    pub gateway: Ipv4Addr,
    pub ifindex: u32,
}

/// Wireless Egress 的可测试 adapter seam。
pub trait EgressOps {
    fn add_route(&mut self, dest: Ipv4Addr, gateway: Ipv4Addr, ifindex: u32) -> anyhow::Result<()>;
    fn delete_route(
        &mut self,
        dest: Ipv4Addr,
        gateway: Ipv4Addr,
        ifindex: u32,
    ) -> anyhow::Result<()>;
    fn suppress_metric(&mut self, ifindex: u32, target: u32);
    fn restore_metric(&mut self, ifindex: u32) -> anyhow::Result<()>;
}

#[derive(Default)]
pub struct WirelessEgress<T: EgressOps> {
    ops: T,
    dests: Vec<Ipv4Addr>,
    added: Vec<(Ipv4Addr, Ipv4Addr, u32)>,
    route_endpoint: Option<WlanEndpoint>,
    metric_ifindex: Option<u32>,
    restore_pending: bool,
}

impl<T: EgressOps> WirelessEgress<T> {
    pub fn new(ops: T) -> Self {
        Self {
            ops,
            dests: Vec::new(),
            added: Vec::new(),
            route_endpoint: None,
            metric_ifindex: None,
            restore_pending: false,
        }
    }

    /// 声明本服务拥有的 /32 目标（启动后只会随配置变更，运行期保持不变）。
    pub fn own_destinations(&mut self, dests: &[Ipv4Addr]) {
        self.dests = dests.to_vec();
        let _ = self.prune_unwanted();
    }

    fn prune_unwanted(&mut self) -> anyhow::Result<()> {
        let mut failure = None;
        self.added.retain(|&(dest, gateway, ifindex)| {
            let wanted = self.dests.contains(&dest)
                && self.route_endpoint == Some(WlanEndpoint { gateway, ifindex });
            if wanted {
                return true;
            }
            match self.ops.delete_route(dest, gateway, ifindex) {
                Ok(()) => false,
                Err(e) => {
                    failure = Some(e);
                    true
                }
            }
        });
        match failure {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// 获取出口；失败保留未清理的账本，下一次认证可重试。
    pub fn acquire(&mut self, endpoint: WlanEndpoint) -> anyhow::Result<Duration> {
        self.route_endpoint = Some(endpoint);
        let mut failure = self.prune_unwanted().err();
        for dest in &self.dests {
            let want = (*dest, endpoint.gateway, endpoint.ifindex);
            if !self.added.contains(&want) {
                match self
                    .ops
                    .add_route(*dest, endpoint.gateway, endpoint.ifindex)
                {
                    Ok(()) => self.added.push(want),
                    Err(e) => failure = Some(e),
                }
            }
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(ROUTE_SETTLE),
        }
    }

    pub fn suppress_metric(&mut self, ifindex: u32, target: u32) {
        if target == 0 {
            return;
        }
        // The adapter can hold only one original metric. Keep the old index
        // until it is restored, even if the next sample names another WLAN.
        if self.metric_ifindex.is_some_and(|old| old != ifindex) {
            if let Err(e) = self.release_metric() {
                log::warn!("Cannot switch WLAN metric until the previous one is restored: {e:#}");
                return;
            }
        }
        self.restore_pending = false;
        self.ops.suppress_metric(ifindex, target);
        self.metric_ifindex = Some(ifindex);
    }

    pub fn release_metric(&mut self) -> anyhow::Result<()> {
        let Some(ifindex) = self.metric_ifindex else {
            return Ok(());
        };
        self.restore_pending = true;
        self.ops.restore_metric(ifindex)?;
        self.metric_ifindex = None;
        self.restore_pending = false;
        Ok(())
    }

    pub fn has_pending_cleanup(&self) -> bool {
        self.restore_pending
            || self.added.iter().any(|&(dest, gateway, ifindex)| {
                !self.dests.contains(&dest)
                    || self.route_endpoint != Some(WlanEndpoint { gateway, ifindex })
            })
    }

    pub fn retry_cleanup(&mut self) -> anyhow::Result<()> {
        let routes = self.prune_unwanted();
        if self.restore_pending {
            return routes.and(self.release_metric());
        }
        routes
    }

    /// 全量释放：/32 + metric。释放后模块可复用。
    pub fn release(&mut self) -> anyhow::Result<()> {
        self.route_endpoint = None;
        let routes = self.prune_unwanted();
        let metric = self.release_metric();
        routes.and(metric)
    }
}

/// 兜底：离开作用域时清理仍持有的路由与 metric；显式 release 后为空操作。
impl<T: EgressOps> Drop for WirelessEgress<T> {
    fn drop(&mut self) {
        if let Err(e) = self.release() {
            log::warn!("Wireless Egress cleanup failed on drop: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct MetricChange {
        ifindex: u32,
        metric: u32,
    }

    #[derive(Default)]
    struct Ledger {
        routes: Vec<(Ipv4Addr, Ipv4Addr, u32)>,
        metrics: Vec<MetricChange>,
        released: Vec<u32>,
        fail_add: bool,
        fail_delete: bool,
        fail_restore: bool,
    }

    struct ScriptedOps {
        ledger: Rc<RefCell<Ledger>>,
    }

    impl EgressOps for ScriptedOps {
        fn add_route(
            &mut self,
            dest: Ipv4Addr,
            gateway: Ipv4Addr,
            ifindex: u32,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(!self.ledger.borrow().fail_add, "injected add failure");
            self.ledger
                .borrow_mut()
                .routes
                .push((dest, gateway, ifindex));
            Ok(())
        }
        fn delete_route(
            &mut self,
            dest: Ipv4Addr,
            gateway: Ipv4Addr,
            ifindex: u32,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(!self.ledger.borrow().fail_delete, "injected delete failure");
            self.ledger
                .borrow_mut()
                .routes
                .retain(|row| *row != (dest, gateway, ifindex));
            Ok(())
        }
        fn suppress_metric(&mut self, ifindex: u32, metric: u32) {
            self.ledger
                .borrow_mut()
                .metrics
                .push(MetricChange { ifindex, metric });
        }
        fn restore_metric(&mut self, ifindex: u32) -> anyhow::Result<()> {
            anyhow::ensure!(
                !self.ledger.borrow().fail_restore,
                "injected metric restore failure"
            );
            self.ledger.borrow_mut().released.push(ifindex);
            Ok(())
        }
    }

    fn ip(n: u8) -> Ipv4Addr {
        Ipv4Addr::new(10, 0, 3, n)
    }

    fn endpoint(ifindex: u32) -> WlanEndpoint {
        WlanEndpoint {
            gateway: ip(1),
            ifindex,
        }
    }

    fn egress() -> (WirelessEgress<ScriptedOps>, Rc<RefCell<Ledger>>) {
        let ledger = Rc::new(RefCell::new(Ledger::default()));
        let mut egress = WirelessEgress::new(ScriptedOps {
            ledger: ledger.clone(),
        });
        egress.own_destinations(&[ip(2), ip(3)]);
        (egress, ledger)
    }

    #[test]
    fn acquire_adds_owned_destinations_and_returns_ready_wait() {
        let (mut egress, ledger) = egress();
        assert_eq!(egress.acquire(endpoint(15)).unwrap(), ROUTE_SETTLE);
        assert_eq!(
            ledger.borrow().routes,
            vec![(ip(2), ip(1), 15), (ip(3), ip(1), 15)]
        );
    }

    #[test]
    fn reacquire_migrates_only_changed_tuples() {
        let (mut egress, ledger) = egress();
        egress.acquire(endpoint(15)).unwrap();
        egress.acquire(endpoint(16)).unwrap();
        assert_eq!(
            ledger.borrow().routes,
            vec![(ip(2), ip(1), 16), (ip(3), ip(1), 16)]
        );
    }

    #[test]
    fn release_deletes_routes_and_restores_metric_once() {
        let (mut egress, ledger) = egress();
        egress.acquire(endpoint(15)).unwrap();
        egress.suppress_metric(15, 100);
        egress.release().unwrap();
        egress.release().unwrap();
        assert!(ledger.borrow().routes.is_empty());
        assert_eq!(ledger.borrow().released, vec![15]);
    }

    #[test]
    fn drop_releases_routes_after_scope_exit() {
        let (mut egress, ledger) = egress();
        egress.acquire(endpoint(15)).unwrap();
        {
            let _owned = egress;
        }
        assert!(ledger.borrow().routes.is_empty());
    }

    #[test]
    fn zero_metric_remains_unmanaged() {
        let (mut egress, ledger) = egress();
        egress.suppress_metric(15, 0);
        assert!(ledger.borrow().metrics.is_empty());
        egress.release().unwrap();
        assert!(ledger.borrow().released.is_empty());
    }
    #[test]
    fn failed_add_is_retried_at_the_same_endpoint() {
        let (mut egress, ledger) = egress();
        ledger.borrow_mut().fail_add = true;
        assert!(egress.acquire(endpoint(15)).is_err());
        assert!(ledger.borrow().routes.is_empty());
        ledger.borrow_mut().fail_add = false;
        egress.acquire(endpoint(15)).unwrap();
        assert_eq!(ledger.borrow().routes.len(), 2);
    }

    #[test]
    fn failed_release_keeps_routes_for_retry() {
        let (mut egress, ledger) = egress();
        egress.acquire(endpoint(15)).unwrap();
        ledger.borrow_mut().fail_delete = true;
        assert!(egress.release().is_err());
        assert_eq!(ledger.borrow().routes.len(), 2);
        ledger.borrow_mut().fail_delete = false;
        egress.release().unwrap();
        assert!(ledger.borrow().routes.is_empty());
    }

    #[test]
    fn failed_migration_delete_is_retried_even_when_new_route_exists() {
        let (mut egress, ledger) = egress();
        egress.acquire(endpoint(15)).unwrap();
        ledger.borrow_mut().fail_delete = true;
        assert!(egress.acquire(endpoint(16)).is_err());
        assert_eq!(ledger.borrow().routes.len(), 4);
        ledger.borrow_mut().fail_delete = false;
        egress.acquire(endpoint(16)).unwrap();
        assert_eq!(
            ledger.borrow().routes,
            vec![(ip(2), ip(1), 16), (ip(3), ip(1), 16)]
        );
    }

    #[test]
    fn drop_retries_a_failed_explicit_release() {
        let (mut egress, ledger) = egress();
        egress.acquire(endpoint(15)).unwrap();
        ledger.borrow_mut().fail_delete = true;
        assert!(egress.release().is_err());
        ledger.borrow_mut().fail_delete = false;
        drop(egress);
        assert!(ledger.borrow().routes.is_empty());
    }

    #[test]
    fn idle_cleanup_retries_routes_and_metric_independently() {
        let (mut egress, ledger) = egress();
        egress.acquire(endpoint(15)).unwrap();
        egress.suppress_metric(15, 100);
        assert!(!egress.has_pending_cleanup());
        ledger.borrow_mut().fail_delete = true;
        ledger.borrow_mut().fail_restore = true;
        assert!(egress.release().is_err());
        assert!(egress.has_pending_cleanup());
        ledger.borrow_mut().fail_restore = false;
        assert!(egress.retry_cleanup().is_err());
        assert_eq!(ledger.borrow().released, vec![15]);
        ledger.borrow_mut().fail_delete = false;
        egress.retry_cleanup().unwrap();
        assert!(ledger.borrow().routes.is_empty());
        assert!(!egress.has_pending_cleanup());
    }

    #[test]
    fn failed_metric_migration_cannot_overwrite_the_previous_original() {
        let (mut egress, ledger) = egress();
        egress.suppress_metric(15, 100);
        ledger.borrow_mut().fail_restore = true;
        egress.suppress_metric(16, 100);
        assert!(egress.has_pending_cleanup());
        assert_eq!(ledger.borrow().metrics.len(), 1);
        ledger.borrow_mut().fail_restore = false;
        egress.suppress_metric(16, 100);
        assert_eq!(ledger.borrow().metrics[1].ifindex, 16);
        assert!(!egress.has_pending_cleanup());
        egress.release().unwrap();
        assert_eq!(ledger.borrow().released, vec![15, 16]);
    }

    #[test]
    fn reacquired_routes_and_metric_are_not_cleaned_up() {
        let (mut egress, ledger) = egress();
        egress.acquire(endpoint(15)).unwrap();
        egress.suppress_metric(15, 100);
        ledger.borrow_mut().fail_delete = true;
        ledger.borrow_mut().fail_restore = true;
        assert!(egress.release().is_err());
        egress.acquire(endpoint(15)).unwrap();
        egress.suppress_metric(15, 100);
        assert!(!egress.has_pending_cleanup());
        ledger.borrow_mut().fail_delete = false;
        ledger.borrow_mut().fail_restore = false;
        egress.retry_cleanup().unwrap();
        assert_eq!(ledger.borrow().routes.len(), 2);
        assert!(ledger.borrow().released.is_empty());
    }
}
