//! A successful WinRT submission in any tray session confirms a notification.
//! Each pipe can acknowledge only IDs sent on that connection.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{broadcast, mpsc};

use super::protocol::ServerMsg;

#[derive(Clone)]
pub(crate) struct Notice {
    id: u64,
    title: String,
    body: String,
    receipt: mpsc::Sender<()>,
}

pub(crate) async fn deliver(
    tx: broadcast::Sender<Notice>,
    title: String,
    body: String,
    timeout: Duration,
) -> bool {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let (receipt, mut rx) = mpsc::channel(1);
    let notice = Notice {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        title,
        body,
        receipt,
    };
    if tx.send(notice).is_err() {
        return false;
    }
    matches!(tokio::time::timeout(timeout, rx.recv()).await, Ok(Some(())))
}

#[derive(Default)]
pub(crate) struct Pending(HashMap<u64, mpsc::Sender<()>>);

impl Pending {
    pub fn message(&mut self, notice: Notice) -> Option<ServerMsg> {
        self.0.retain(|_, receipt| !receipt.is_closed());
        if notice.receipt.is_closed() {
            return None;
        }
        self.0.insert(notice.id, notice.receipt);
        Some(ServerMsg::Notify {
            id: notice.id,
            title: notice.title,
            body: notice.body,
        })
    }

    pub fn acknowledge(&mut self, id: u64, delivered: bool) {
        if let Some(receipt) = self.0.remove(&id) {
            if delivered {
                let _ = receipt.try_send(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_tray_failed_toast_and_missing_ack_do_not_count_as_delivery() {
        let (tx, _) = broadcast::channel(4);
        let send = || {
            deliver(
                tx.clone(),
                String::new(),
                String::new(),
                Duration::from_millis(100),
            )
        };
        assert!(!send().await);
        let mut rx = tx.subscribe();
        let mut pending = Pending::default();
        for reply in [true, false] {
            let task = tokio::spawn(send());
            let Some(ServerMsg::Notify { id, .. }) = pending.message(rx.recv().await.unwrap())
            else {
                panic!()
            };
            pending.acknowledge(id + 1, true);
            if reply {
                pending.acknowledge(id, false);
            }
            assert!(!task.await.unwrap());
            pending.acknowledge(id, true);
        }
    }

    #[tokio::test]
    async fn one_successful_tray_is_enough() {
        let (tx, mut first) = broadcast::channel(4);
        let mut second = tx.subscribe();
        let task = tokio::spawn(deliver(
            tx,
            "title".into(),
            "body".into(),
            Duration::from_secs(1),
        ));
        for (rx, delivered) in [(&mut first, false), (&mut second, true)] {
            let mut pending = Pending::default();
            let Some(ServerMsg::Notify { id, .. }) = pending.message(rx.recv().await.unwrap())
            else {
                panic!()
            };
            pending.acknowledge(id, delivered);
        }
        assert!(task.await.unwrap());
    }
}
