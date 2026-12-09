//! HTTP/1.0 GET 原语的唯一实现：源地址绑定是 interface 参数。
//!
//! cfg-free：URL / 状态行 / 认证跳转的纯解析（Linux TDD）；
//! `get_async`：源地址绑定、整体截止时间与字节上限；异步取消关闭 socket。
//! 语义：HTTP/1.0、不跟随重定向、Connection: close。

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

/// 解析目标：`http://host[:port][/path]`。
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    /// 主机（不含端口）。
    pub host: String,
    /// 端口（无端口 = 80）。
    pub port: u16,
    /// 请求路径（无路径 = "/"）。
    pub path: String,
    /// Host 头原样：`host[:port]`（URL 写了端口才带端口）。
    pub host_header: String,
}

/// 仅接受 `http://`；主机可为 IPv4 或域名（IPv4 字面量的强校验在 probe 侧）。
pub fn parse_url(url: &str) -> Option<Target> {
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if hostport.is_empty() {
        return None;
    }
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (hostport, 80),
    };
    if host.is_empty() {
        return None;
    }
    Some(Target {
        host: host.to_string(),
        port,
        path: path.to_string(),
        host_header: hostport.to_string(),
    })
}

/// 宽容状态行解析：`HTTP/1.0 302 Found`、`HTTP/1.1 200 OK`、`HTTP/2 200` 均可。
pub fn parse_status_code(status_line: &str) -> Option<u16> {
    let mut parts = status_line.split_ascii_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse().ok()
}

/// 判定 Location（已小写）是否为认证页跳转（wlanacip|nexturl|portal）。
pub fn is_auth_redirect(location_lower: &str) -> bool {
    ["wlanacip", "nexturl", "portal"]
        .iter()
        .any(|k| location_lower.contains(k))
}

/// 读取模式：portal 读完整响应体；probe 收到完整响应头（`\r\n\r\n`）即结束。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    FullBody,
    HeadersOnly,
}

pub struct Request<'a> {
    pub url: &'a str,
    pub bind_ip: Ipv4Addr,
    pub user_agent: &'a str,
    pub timeout: Duration,
    pub max_bytes: usize,
    pub read_mode: ReadMode,
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub location_lower: String,
    pub body: String,
}

fn target_address(url: &str) -> Result<(Target, SocketAddr)> {
    let target = parse_url(url).ok_or_else(|| anyhow!("Unsupported URL (http only)"))?;
    let addr = format!("{}:{}", target.host, target.port)
        .parse()
        .with_context(|| format!("Bad host in URL: {}", target.host))?;
    Ok((target, addr))
}

fn request_bytes(target: &Target, user_agent: &str) -> Vec<u8> {
    format!(
        "GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: {}\r\nConnection: close\r\n\r\n",
        target.path, target.host_header, user_agent
    )
    .into_bytes()
}

fn parse_response(buf: &[u8]) -> Result<Response> {
    let text = String::from_utf8_lossy(buf);
    let (headers, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("Incomplete HTTP response headers"))?;
    let status = parse_status_code(headers.split("\r\n").next().unwrap_or_default())
        .ok_or_else(|| anyhow!("Malformed HTTP status line"))?;
    let location_lower = headers
        .split("\r\n")
        .skip(1)
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case("location")
                .then(|| value.trim().to_ascii_lowercase())
        })
        .unwrap_or_default();
    Ok(Response {
        status,
        location_lower,
        body: body.to_string(),
    })
}

/// 异步源绑定 HTTP/1.0 GET：drop future 立即关闭底层 socket。
pub async fn get_async(req: &Request<'_>) -> Result<Response> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let deadline = tokio::time::Instant::now() + req.timeout;
    let io = async {
        let (target, addr) = target_address(req.url)?;
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.bind(SocketAddr::from((req.bind_ip, 0)))?;
        let mut stream = socket.connect(addr).await?;
        stream
            .write_all(&request_bytes(&target, req.user_agent))
            .await?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while buf.len() < req.max_bytes {
            let limit = (req.max_bytes - buf.len()).min(chunk.len());
            let n = stream
                .read(&mut chunk[..limit])
                .await
                .context("read response failed")?;
            if n == 0 {
                break;
            }
            let scan_from = buf.len().saturating_sub(3);
            buf.extend_from_slice(&chunk[..n]);
            if req.read_mode == ReadMode::HeadersOnly
                && buf[scan_from..].windows(4).any(|b| b == b"\r\n\r\n")
            {
                break;
            }
        }
        parse_response(&buf)
    };
    tokio::time::timeout_at(deadline, io)
        .await
        .map_err(|_| anyhow!("HTTP request deadline exceeded"))?
}
