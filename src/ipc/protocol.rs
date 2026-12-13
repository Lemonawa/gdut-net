use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub(crate) const ETHERNET_LINK_DOWN_REASON: &str = "Ethernet link down";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Idle,
    Dialing,
    Connected,
    Backoff,
    AuthFail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeartbeatStatus {
    Off,
    Running,
    Error(String),
}

/// 网络模式（ADR-0005）：exclusive（失联去抖接管/恢复让位）或 standby（WLAN 常连）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NetMode {
    #[default]
    WiredExclusive,
    WiredPlusStandby,
}

/// 无线相位（快照用，无 payload；错误文本走 WirelessSnapshot.last_error）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WPhase {
    #[default]
    Off,
    Joining,
    Authing,
    Online,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WirelessSnapshot {
    #[serde(default)]
    pub phase: WPhase,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub status: SessionStatus,
    /// Physical Ethernet carrier. Older services and unavailable samples omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ethernet_link_up: Option<bool>,
    pub since_unix: Option<u64>,
    pub ip: Option<String>,
    pub last_drop_reason: Option<String>,
    pub redial_attempts: u32,
    pub heartbeat: HeartbeatStatus,
    #[serde(default)]
    pub mode: NetMode,
    #[serde(default)]
    pub wireless: WirelessSnapshot,
    #[serde(default)]
    pub events: VecDeque<String>,
}

impl StateSnapshot {
    pub fn wired_link_down(&self) -> bool {
        // Older services reported a paused dial as Backoff with this drop reason.
        self.ethernet_link_up == Some(false)
            || (self.ethernet_link_up.is_none()
                && self.status == SessionStatus::Backoff
                && self.last_drop_reason.as_deref() == Some(ETHERNET_LINK_DOWN_REASON))
    }

    /// 在线时长 `HH:MM:SS`（自 `since_unix` 起算）；无会话为 `—`。
    pub fn uptime_text(&self) -> String {
        self.since_unix.map_or_else(
            || "—".to_string(),
            |t| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                format_uptime(now.saturating_sub(t))
            },
        )
    }
}

/// 秒数 → `HH:MM:SS`（小时不封顶）。
pub fn format_uptime(secs: u64) -> String {
    format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMsg {
    State {
        state: StateSnapshot,
    },
    Notify {
        #[serde(default)]
        id: u64,
        title: String,
        body: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Command {
    Redial,
    SetMode { mode: NetMode },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    Cmd { c: Command },
    SubscribeNotifications,
    NotifyAck { id: u64, delivered: bool },
}

pub fn encode_frame<T: Serialize>(msg: &T) -> Vec<u8> {
    let mut out = serde_json::to_vec(msg).expect("serialize to JSON cannot fail");
    out.push(b'\n');
    out
}

/// Maximum JSON-line frame size, including its trailing newline.
/// Snapshots contain at most 20 recent events; 64 KiB leaves room for diagnostics.
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("IPC frame exceeds the 64 KiB limit")]
pub struct FrameTooLarge;

#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    rejected: bool,
}

impl FrameDecoder {
    /// Scan only newly received bytes. An oversized frame permanently rejects
    /// this decoder; the transport must close the connection.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<VecDeque<Vec<u8>>, FrameTooLarge> {
        if self.rejected {
            return Err(FrameTooLarge);
        }
        let mut frames = VecDeque::new();
        for part in chunk.split_inclusive(|&byte| byte == b'\n') {
            if part.len() > MAX_FRAME_BYTES - self.buf.len() {
                self.buf.clear();
                self.rejected = true;
                return Err(FrameTooLarge);
            }
            self.buf.extend_from_slice(part);
            if part.last() == Some(&b'\n') {
                frames.push_back(std::mem::take(&mut self.buf));
            }
        }
        Ok(frames)
    }
}

/// 事件环（快照 events 的服务端源）：容量 20，UTC HH:MM:SS 前缀。
#[derive(Debug, Clone)]
pub struct EventLog {
    cap: usize,
    ring: VecDeque<String>,
}

impl Default for EventLog {
    fn default() -> Self {
        Self {
            cap: 20,
            ring: VecDeque::new(),
        }
    }
}

impl EventLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, unix_secs: u64, msg: &str) {
        let d = unix_secs % 86_400;
        let line = format!(
            "[{:02}:{:02}:{:02}] {msg}",
            d / 3600,
            (d % 3600) / 60,
            d % 60
        );
        if self.ring.len() >= self.cap {
            self.ring.pop_front();
        }
        self.ring.push_back(line);
    }

    pub fn ring(&self) -> &VecDeque<String> {
        &self.ring
    }
}
