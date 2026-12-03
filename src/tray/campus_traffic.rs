//! 读取广工网信中心首页的公开出口流量计量。

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use windows::core::{w, Error, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts, INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_DISABLE_AUTHENTICATION, WINHTTP_DISABLE_COOKIES, WINHTTP_DISABLE_REDIRECTS,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE,
};

// Same series and five-minute step as https://nic.gdut.edu.cn/js/netChart.js.
const QUERY: &str = r#"max(irate(ifHCOutOctets{job="广工大核心"}[20m]))*8"#;
const STEP: Duration = Duration::from_secs(300);
const HOVER_REFRESH: Duration = Duration::from_secs(5);
const BACKGROUND_REFRESH: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(30);
const MAX_AGE: Duration = Duration::from_secs(900);
const MAX_BODY: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Sample {
    at: u64,
    bps: f64,
}

impl Sample {
    pub fn rate(&self) -> String {
        // The homepage uses binary scaling for its "G/S" axis.
        format!("{:.2} Gibit/s", self.bps / 1024_f64.powi(3))
    }

    pub fn beijing_time(&self) -> String {
        let minutes = (self.at / 60 + 8 * 60) % (24 * 60);
        format!(
            "{:02}:{:02}:{:02}",
            minutes / 60,
            minutes % 60,
            self.at % 60
        )
    }
}

pub(super) type SharedTraffic = Arc<Mutex<Reading>>;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Reading {
    #[default]
    Loading,
    Current(Sample),
    Previous(Sample),
    Unavailable,
}

impl Reading {
    fn after_failure(self) -> Self {
        match self {
            Self::Current(sample) | Self::Previous(sample) => Self::Previous(sample),
            _ => Self::Unavailable,
        }
    }

    fn fresh_at(self, now: u64) -> Self {
        match self {
            Self::Current(sample) | Self::Previous(sample)
                if now
                    .checked_sub(sample.at)
                    .is_none_or(|age| age > MAX_AGE.as_secs()) =>
            {
                Self::Unavailable
            }
            _ => self,
        }
    }

    pub fn tooltip(self) -> String {
        match self {
            Self::Current(sample) | Self::Previous(sample) => {
                let time_label = if matches!(self, Self::Previous(_)) {
                    "上次查询"
                } else {
                    "查询于"
                };
                format!(
                    "全校出口上行 {}\n{time_label} {}（北京时间）",
                    sample.rate(),
                    sample.beijing_time()
                )
            }
            Self::Loading => "全校出口上行 · 读取中…".into(),
            Self::Unavailable => "全校出口上行 · 暂时无法读取".into(),
        }
    }
}

pub(super) fn read(shared: &SharedTraffic) -> Reading {
    let reading = shared.lock().map_or(Reading::Unavailable, |r| *r);
    reading.fresh_at(epoch_seconds().unwrap_or(0))
}

pub(super) fn start(shared: &SharedTraffic) -> Result<Sender<bool>> {
    let (tx, changes) = mpsc::channel();
    let shared = Arc::clone(shared);
    std::thread::Builder::new()
        .name("gdut-net-campus-traffic".into())
        .spawn(move || {
            let mut hovered = false;
            let mut reading = Reading::Loading;
            loop {
                reading = match fetch() {
                    Ok(sample) => Reading::Current(sample),
                    Err(error) => {
                        log::debug!("Campus traffic query failed: {error:#}");
                        reading.after_failure()
                    }
                };
                let Ok(mut shared_reading) = shared.lock() else {
                    return;
                };
                *shared_reading = reading;
                drop(shared_reading);

                let finished_at = Instant::now();
                loop {
                    let wait =
                        refresh_interval(reading, hovered).saturating_sub(finished_at.elapsed());
                    match changes.recv_timeout(wait) {
                        Ok(value) => hovered = value,
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            }
        })?;
    Ok(tx)
}

fn refresh_interval(reading: Reading, hovered: bool) -> Duration {
    match (reading, hovered) {
        (Reading::Current(_), true) => HOVER_REFRESH,
        (Reading::Current(_), false) => BACKGROUND_REFRESH,
        _ => RETRY,
    }
}

fn epoch_seconds() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn fetch() -> Result<Sample> {
    let end = epoch_seconds()?;
    let start = end.saturating_sub(MAX_AGE.as_secs());
    let body = serde_json::json!({
        "query": QUERY, "start": start, "end": end, "step": STEP.as_secs(),
    })
    .to_string();
    parse_sample(&post(body.as_bytes())?, start, end)
}

#[derive(Deserialize)]
struct Reply {
    status: String,
    data: Matrix,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Matrix {
    result_type: String,
    result: Vec<Series>,
}

#[derive(Deserialize)]
struct Series {
    values: Vec<(u64, String)>,
}

fn parse_sample(body: &[u8], start: u64, end: u64) -> Result<Sample> {
    let reply: Reply = serde_json::from_slice(body)?;
    ensure!(
        reply.status == "success" && reply.data.result_type == "matrix",
        "Invalid campus traffic response"
    );
    // The chart's max aggregation has exactly one series and reports outbound traffic.
    let [series] = reply.data.result.as_slice() else {
        anyhow::bail!("Expected one campus traffic series");
    };
    series
        .values
        .iter()
        .filter(|(at, _)| (start..=end).contains(at))
        .filter_map(|(at, value)| {
            let bps: f64 = value.parse().ok()?;
            (bps.is_finite() && bps >= 0.0).then_some(Sample { at: *at, bps })
        })
        .max_by_key(|sample| sample.at)
        .context("No recent campus traffic sample")
}

struct InternetHandle(*mut c_void);

impl InternetHandle {
    fn new(raw: *mut c_void) -> Result<Self> {
        if raw.is_null() {
            return Err(Error::from_thread().into());
        }
        Ok(Self(raw))
    }
}

impl Drop for InternetHandle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn post(body: &[u8]) -> Result<Vec<u8>> {
    // This is user-session public telemetry, independent of the service's bound probes.
    let session = InternetHandle::new(unsafe {
        WinHttpOpen(
            w!("GDUT Net"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    })?;
    unsafe { WinHttpSetTimeouts(session.0, 5000, 5000, 5000, 5000) }?;
    let server = InternetHandle::new(unsafe {
        WinHttpConnect(
            session.0,
            w!("qanswer.gdut.edu.cn"),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        )
    })?;
    let request = InternetHandle::new(unsafe {
        WinHttpOpenRequest(
            server.0,
            w!("POST"),
            w!("/proxy/prom/query_range"),
            PCWSTR::null(),
            PCWSTR::null(),
            null(),
            WINHTTP_FLAG_SECURE,
        )
    })?;
    let disabled =
        WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION | WINHTTP_DISABLE_REDIRECTS;
    let headers: Vec<u16> = "Content-Type: application/json\r\n"
        .encode_utf16()
        .collect();
    let length = u32::try_from(body.len())?;
    let mut status = 0_u32;
    let mut status_len = size_of::<u32>() as u32;
    unsafe {
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disabled.to_ne_bytes()),
        )?;
        WinHttpSendRequest(
            request.0,
            Some(&headers),
            Some(body.as_ptr().cast()),
            length,
            length,
            0,
        )?;
        WinHttpReceiveResponse(request.0, null_mut())?;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast()),
            &mut status_len,
            null_mut(),
        )?;
    }
    ensure!(
        status == 200,
        "Campus traffic endpoint returned HTTP {status}"
    );

    let mut response = Vec::new();
    let mut chunk = [0_u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut read = 0;
        unsafe {
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut read,
            )
        }?;
        if read == 0 {
            return Ok(response);
        }
        ensure!(
            response.len() + read as usize <= MAX_BODY,
            "Campus traffic response too large"
        );
        ensure!(
            Instant::now() < deadline,
            "Campus traffic response timed out"
        );
        response.extend_from_slice(&chunk[..read as usize]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn matrix(series: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "status": "success", "data": {"resultType": "matrix", "result": series}
        }))
        .unwrap()
    }

    #[test]
    fn uses_latest_valid_public_sample_with_homepage_scaling() {
        let body = matrix(json!([{"metric": {}, "values": [
            [1796230864_u64, "56243080573.8"],
            [1796230564_u64, "55432963596.46667"],
            [1796231164_u64, "NaN"]
        ]}]));
        let sample = parse_sample(&body, 1796230264, 1796231164).unwrap();
        assert_eq!(sample.at, 1796230864);
        assert_eq!(sample.rate(), "52.38 Gibit/s");
        assert_eq!(sample.beijing_time(), "01:01:04");
    }

    #[test]
    fn rejects_missing_old_future_and_ambiguous_samples() {
        for series in [
            json!([]),
            json!([{"values": [[100, "8"], [301, "16"], [200, "-1"], [300, "+Inf"]]}]),
            json!([{"values": [[200, "16"]]}, {"values": [[200, "32"]]}]),
        ] {
            assert!(parse_sample(&matrix(series), 200, 300).is_err());
        }
        let zero = matrix(json!([{"values": [[300, "0"]]}]));
        assert_eq!(parse_sample(&zero, 200, 300).unwrap().bps, 0.0);
    }

    #[test]
    fn failed_refresh_keeps_recent_sample_and_expires_old_sample() {
        let sample = Sample { at: 1000, bps: 8.0 };
        let reading = Reading::Current(sample).after_failure();
        assert_eq!(reading.fresh_at(1000), Reading::Previous(sample));
        assert_eq!(reading.fresh_at(1901), Reading::Unavailable);
        assert_eq!(refresh_interval(reading, true), RETRY);
    }

    #[test]
    fn background_refresh_stays_active_and_hover_shortens_interval() {
        let reading = Reading::Current(Sample { at: 1000, bps: 8.0 });
        assert_eq!(refresh_interval(reading, false), BACKGROUND_REFRESH);
        assert_eq!(refresh_interval(reading, true), HOVER_REFRESH);
    }
}
