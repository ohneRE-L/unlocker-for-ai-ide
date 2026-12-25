use std::{
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::{Instant, timeout},
};

use crate::config::{Config, Route, connect_target, hostname, split_http_proxy, split_proxy_auth};

const HEADER_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_HEADER: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 512;
const FAILURE_COOLDOWN: Duration = Duration::from_secs(30);

pub type Reporter = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Default)]
pub struct RelayStats {
    pub active: AtomicUsize,
    pub total: AtomicU64,
    pub bytes: AtomicU64,
    last_failover: Mutex<Option<Failover>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failover {
    pub route_number: usize,
    pub host: String,
}

impl RelayStats {
    pub fn last_failover(&self) -> Option<Failover> {
        self.last_failover
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn record_failover(&self, host: String, route_number: usize) {
        *self.last_failover.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(Failover { route_number, host });
    }
}

struct ActiveGuard(Arc<RelayStats>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

struct RouteHealth {
    cooldown_until: Mutex<Vec<Option<Instant>>>,
}

impl RouteHealth {
    fn new(route_count: usize) -> Self {
        Self {
            cooldown_until: Mutex::new(vec![None; route_count]),
        }
    }

    fn candidate_indices(&self, now: Instant) -> Vec<usize> {
        let guard = self.cooldown_until.lock().unwrap_or_else(|e| e.into_inner());
        let active: Vec<usize> = guard
            .iter()
            .enumerate()
            .filter_map(|(idx, until)| match until {
                Some(until) if *until > now => None,
                _ => Some(idx),
            })
            .collect();
        if active.is_empty() {
            (0..guard.len()).collect()
        } else {
            active
        }
    }

    fn mark_ok(&self, index: usize) {
        let mut guard = self.cooldown_until.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.get_mut(index) {
            *slot = None;
        }
    }

    fn mark_failed(&self, index: usize, now: Instant) {
        let mut guard = self.cooldown_until.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.get_mut(index) {
            *slot = Some(now + FAILURE_COOLDOWN);
        }
    }
}

pub async fn serve(
    listener: TcpListener,
    config: Arc<Config>,
    system_mode: bool,
    report: Reporter,
) -> io::Result<()> {
    serve_with_stats(listener, config, system_mode, Arc::new(RelayStats::default()), report).await
}

pub async fn serve_with_stats(
    listener: TcpListener,
    config: Arc<Config>,
    system_mode: bool,
    stats: Arc<RelayStats>,
    report: Reporter,
) -> io::Result<()> {
    let local_address = listener.local_addr()?;
    let pac = Arc::new(pac_script(local_address, &config));
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let health = Arc::new(RouteHealth::new(config.routes.len()));
    loop {
        let (client, _) = listener.accept().await?;
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let config = Arc::clone(&config);
        let pac = Arc::clone(&pac);
        let health = Arc::clone(&health);
        let stats = Arc::clone(&stats);
        let report = Arc::clone(&report);
        tokio::spawn(async move {
            let _slot = slot;
            let _ = handle(client, &pac, &config, &health, &stats, system_mode, &report).await;
        });
    }
}

pub fn pac_script(address: SocketAddr, config: &Config) -> String {
    let hosts = serde_json::to_string(&config.hosts).expect("DNS names serialize as JSON strings");
    format!(
        r#"function FindProxyForURL(url, host) {{
  var scheme = url.slice(0, url.indexOf(":")).toLowerCase();
  if (scheme !== "https" && scheme !== "wss") return "DIRECT";
  var hosts = {hosts};
  host = host.toLowerCase().replace(/\.$/, "");
  for (var i = 0; i < hosts.length; i++) {{
    var p = hosts[i];
    if (p.slice(0, 2) === "*.") {{
      var suffix = p.slice(1);
      if (host.length > suffix.length && host.slice(host.length - suffix.length) === suffix) {{
        return "PROXY {address}";
      }}
    }} else if (p === host) {{
      return "PROXY {address}";
    }}
  }}
  return "DIRECT";
}}"#
    )
}

async fn handle(
    client: TcpStream,
    pac: &str,
    config: &Config,
    health: &RouteHealth,
    stats: &Arc<RelayStats>,
    system_mode: bool,
    report: &Reporter,
) -> io::Result<()> {
    let mut client = BufReader::new(client);
    let header = timeout(HEADER_TIMEOUT, read_headers(&mut client)).await??;
    let mut fields = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut fields);
    if !matches!(request.parse(&header), Ok(httparse::Status::Complete(_))) {
        return reply(
            &mut client,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "",
        )
        .await;
    }
    match (request.method, request.path) {
        (Some("GET"), Some("/proxy.pac")) => {
            reply(
                &mut client,
                "200 OK",
                "application/x-ns-proxy-autoconfig",
                pac,
            )
            .await
        }
        (Some("CONNECT"), Some(target)) => {
            let mut failover = None;
            let upstream = if let Some(host) = connect_target(target, &config.hosts) {
                pick_route(&host, config, health, report)
                    .await
                    .map(|(stream, index)| {
                        if index > 0 {
                            failover = Some((host, index + 1));
                        }
                        stream
                    })
            } else {
                let Some((host, port)) = target.rsplit_once(':') else {
                    return reply(
                        &mut client,
                        "403 Forbidden",
                        "text/plain; charset=utf-8",
                        "",
                    )
                    .await;
                };
                let Some(host) = direct_host(host).filter(|_| port == "443") else {
                    return reply(
                        &mut client,
                        "403 Forbidden",
                        "text/plain; charset=utf-8",
                        "",
                    )
                    .await;
                };
                let _ = system_mode;
                timeout(config.route_timeout(), connect(&host, &Route::Direct))
                    .await
                    .ok()
                    .and_then(Result::ok)
            };
            let Some(mut upstream) = upstream else {
                return reply(
                    &mut client,
                    "502 Bad Gateway",
                    "text/plain; charset=utf-8",
                    "",
                )
                .await;
            };
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            if let Some((host, route_number)) = failover {
                stats.record_failover(host, route_number);
            }
            stats.active.fetch_add(1, Ordering::Relaxed);
            stats.total.fetch_add(1, Ordering::Relaxed);
            let _guard = ActiveGuard(Arc::clone(stats));
            let (tx, rx) = copy_bidirectional(&mut client, &mut upstream).await?;
            stats.bytes.fetch_add(tx + rx, Ordering::Relaxed);
            Ok(())
        }
        _ => {
            reply(
                &mut client,
                "405 Method Not Allowed",
                "text/plain; charset=utf-8",
                "",
            )
            .await
        }
    }
}

async fn pick_route(
    host: &str,
    config: &Config,
    health: &RouteHealth,
    report: &Reporter,
) -> Option<(BufReader<TcpStream>, usize)> {
    let candidates = health.candidate_indices(Instant::now());
    for index in candidates {
        let route = &config.routes[index];
        let started = Instant::now();
        let result = timeout(config.route_timeout(), connect(host, route)).await;
        let elapsed = started.elapsed().as_millis();
        let label = route.safe_label();
        match result {
            Ok(Ok(stream)) => {
                health.mark_ok(index);
                report(format!(
                    "{host}:443  маршрут {} ({label})  открыт, {elapsed} мс",
                    index + 1
                ));
                return Some((stream, index));
            }
            Ok(Err(error)) => {
                health.mark_failed(index, Instant::now());
                report(format!(
                    "{host}:443  маршрут {} ({label})  {error}",
                    index + 1
                ));
            }
            Err(_) => {
                health.mark_failed(index, Instant::now());
                report(format!(
                    "{host}:443  маршрут {} ({label})  тайм-аут",
                    index + 1
                ));
            }
        }
    }
    None
}

fn direct_host(host: &str) -> Option<String> {
    hostname(host).or_else(|| {
        let inner = host.strip_prefix('[')?.strip_suffix(']')?;
        inner.parse::<std::net::Ipv6Addr>().ok()?;
        Some(inner.to_owned())
    })
}

async fn connect(host: &str, route: &Route) -> io::Result<BufReader<TcpStream>> {
    match route {
        Route::Direct => {
            let stream = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
                TcpStream::connect(SocketAddr::new(ip, 443)).await?
            } else {
                TcpStream::connect((host, 443)).await?
            };
            Ok(BufReader::new(stream))
        }
        Route::HttpProxy { address } => {
            let (endpoint, auth) = split_http_proxy(address)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "некорректный адрес HTTP-прокси"))?;
            let mut upstream = BufReader::new(TcpStream::connect(endpoint).await?);
            let mut request = format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n");
            if let Some((user, pass)) = auth {
                let encoded = base64_encode(format!("{user}:{pass}").as_bytes());
                request.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
            }
            request.push_str("\r\n");
            upstream.write_all(request.as_bytes()).await?;
            let header = read_headers(&mut upstream).await?;
            let mut fields = [httparse::EMPTY_HEADER; 64];
            let mut response = httparse::Response::new(&mut fields);
            if !matches!(response.parse(&header), Ok(httparse::Status::Complete(_))) {
                return Err(io::Error::other("некорректный ответ HTTP-прокси"));
            }
            if !matches!(response.code, Some(200..=299)) {
                return Err(io::Error::other(format!(
                    "HTTP-прокси отклонил CONNECT, код {}",
                    response.code.unwrap_or(0)
                )));
            }
            Ok(upstream)
        }
        Route::Socks5 { address } => {
            let (endpoint, auth) = split_proxy_auth(address).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "некорректный адрес SOCKS5-прокси")
            })?;
            let host_bytes = host.as_bytes();
            let host_len = u8::try_from(host_bytes.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "слишком длинное имя хоста")
            })?;
            let mut upstream = BufReader::new(TcpStream::connect(endpoint).await?);
            if let Some((user, pass)) = auth {
                // RFC 1928 greeting offering method 0x02 (username/password)
                upstream.write_all(&[0x05, 0x01, 0x02]).await?;
                let mut method_reply = [0u8; 2];
                upstream.read_exact(&mut method_reply).await?;
                if method_reply != [0x05, 0x02] {
                    return Err(io::Error::other(
                        "SOCKS5-прокси не принял авторизацию по логину и паролю",
                    ));
                }
                let u_bytes = user.as_bytes();
                let p_bytes = pass.as_bytes();
                let u_len = u8::try_from(u_bytes.len()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "логин SOCKS5 длиннее 255 байт")
                })?;
                let p_len = u8::try_from(p_bytes.len()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "пароль SOCKS5 длиннее 255 байт")
                })?;
                // RFC 1929 subnegotiation: VER=1, ULEN, UNAME, PLEN, PASSWD
                let mut auth_req = Vec::with_capacity(3 + u_bytes.len() + p_bytes.len());
                auth_req.push(0x01);
                auth_req.push(u_len);
                auth_req.extend_from_slice(u_bytes);
                auth_req.push(p_len);
                auth_req.extend_from_slice(p_bytes);
                upstream.write_all(&auth_req).await?;
                let mut auth_reply = [0u8; 2];
                upstream.read_exact(&mut auth_reply).await?;
                if auth_reply[1] != 0x00 {
                    return Err(io::Error::other("SOCKS5-прокси отклонил логин или пароль"));
                }
            } else {
                // RFC 1928 greeting: VER=5, NMETHODS=1, METHOD=0 (no auth)
                upstream.write_all(&[0x05, 0x01, 0x00]).await?;
                let mut method_reply = [0u8; 2];
                upstream.read_exact(&mut method_reply).await?;
                if method_reply != [0x05, 0x00] {
                    return Err(io::Error::other(
                        "SOCKS5-прокси не поддерживает подключение без авторизации",
                    ));
                }
            }
            // CONNECT request: VER=5, CMD=1, RSV=0, ATYP=3 (domain), LEN, DOMAIN, PORT=443
            let mut req = Vec::with_capacity(7 + host_bytes.len());
            req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_len]);
            req.extend_from_slice(host_bytes);
            req.extend_from_slice(&443u16.to_be_bytes());
            upstream.write_all(&req).await?;

            let mut reply_head = [0u8; 4];
            upstream.read_exact(&mut reply_head).await?;
            if reply_head[0] != 0x05 || reply_head[1] != 0x00 {
                return Err(io::Error::other(format!(
                    "SOCKS5-прокси отклонил CONNECT, код {}",
                    reply_head[1]
                )));
            }
            match reply_head[3] {
                0x01 => {
                    let mut skip = [0u8; 6];
                    upstream.read_exact(&mut skip).await?;
                }
                0x03 => {
                    let len = upstream.read_u8().await? as usize;
                    let mut skip = vec![0u8; len + 2];
                    upstream.read_exact(&mut skip).await?;
                }
                0x04 => {
                    let mut skip = [0u8; 18];
                    upstream.read_exact(&mut skip).await?;
                }
                _ => return Err(io::Error::other("некорректный тип адреса в ответе SOCKS5")),
            }
            Ok(upstream)
        }
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[b2 & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

async fn reply(
    client: &mut BufReader<TcpStream>,
    status: &str,
    content_type: &str,
    content: &str,
) -> io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{content}",
        content.len()
    );
    client.write_all(response.as_bytes()).await
}

async fn read_headers(stream: &mut BufReader<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    let mut headers = Vec::new();
    loop {
        let available = stream.fill_buf().await?;
        if available.is_empty() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        let mut used = 0;
        for &byte in available {
            if headers.len() == MAX_HEADER {
                return Err(io::Error::other("слишком большой HTTP-заголовок"));
            }
            headers.push(byte);
            used += 1;
            if headers.ends_with(b"\r\n\r\n") {
                stream.consume(used);
                return Ok(headers);
            }
        }
        stream.consume(used);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn base64_matches_rfc_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"alice:secret"), "YWxpY2U6c2VjcmV0");
    }

    #[tokio::test]
    async fn http_proxy_sends_basic_auth_header() {
        let proxy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let proxy_task = tokio::spawn(async move {
            let (mut socket, _) = proxy.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let n = socket.read(&mut buf).await.unwrap();
            let req = std::str::from_utf8(&buf[..n]).unwrap();
            assert!(req.contains("Proxy-Authorization: Basic YWxpY2U6c2VjcmV0\r\n"));
            socket
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let mut ping = [0u8; 4];
            socket.read_exact(&mut ping).await.unwrap();
            assert_eq!(&ping, b"ping");
            socket.write_all(b"pong").await.unwrap();
        });

        let mut stream = connect(
            "antigravity.google",
            &Route::HttpProxy {
                address: format!("alice:secret@{proxy_addr}"),
            },
        )
        .await
        .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut pong = [0u8; 4];
        stream.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"pong");
        proxy_task.await.unwrap();
    }

    #[test]
    fn route_health_skips_cooled_down_route_and_falls_back_when_all_down() {
        let health = RouteHealth::new(2);
        let now = Instant::now();
        assert_eq!(health.candidate_indices(now), vec![0, 1]);
        health.mark_failed(0, now);
        assert_eq!(health.candidate_indices(now + Duration::from_secs(5)), vec![1]);
        health.mark_failed(1, now);
        // All routes in cooldown -> retry all instead of locking out.
        assert_eq!(health.candidate_indices(now + Duration::from_secs(5)), vec![0, 1]);
        assert_eq!(
            health.candidate_indices(now + FAILURE_COOLDOWN + Duration::from_secs(1)),
            vec![0, 1]
        );
    }

    #[tokio::test]
    async fn socks5_route_connects_and_relays_bytes() {
        let socks = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let socks_addr = socks.local_addr().unwrap();
        let socks_task = tokio::spawn(async move {
            let (mut socket, _) = socks.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [0x05, 0x01, 0x00]);
            socket.write_all(&[0x05, 0x00]).await.unwrap();

            let mut head = [0u8; 5];
            socket.read_exact(&mut head).await.unwrap();
            assert_eq!(&head[..4], &[0x05, 0x01, 0x00, 0x03]);
            let len = head[4] as usize;
            let mut rest = vec![0u8; len + 2];
            socket.read_exact(&mut rest).await.unwrap();
            assert_eq!(&rest[..len], b"antigravity.google");
            assert_eq!(&rest[len..], &443u16.to_be_bytes());
            socket
                .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x00, 0x00])
                .await
                .unwrap();
            let mut ping = [0u8; 4];
            socket.read_exact(&mut ping).await.unwrap();
            assert_eq!(&ping, b"ping");
            socket.write_all(b"pong").await.unwrap();
        });

        let mut stream = connect(
            "antigravity.google",
            &Route::Socks5 {
                address: socks_addr.to_string(),
            },
        )
        .await
        .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut pong = [0u8; 4];
        stream.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"pong");
        socks_task.await.unwrap();
    }

    #[tokio::test]
    async fn socks5_route_performs_rfc1929_userpass_auth() {
        let socks = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let socks_addr = socks.local_addr().unwrap();
        let socks_task = tokio::spawn(async move {
            let (mut socket, _) = socks.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [0x05, 0x01, 0x02]);
            socket.write_all(&[0x05, 0x02]).await.unwrap();

            let mut ver_ulen = [0u8; 2];
            socket.read_exact(&mut ver_ulen).await.unwrap();
            assert_eq!(ver_ulen, [0x01, 3]);
            let mut user = [0u8; 3];
            socket.read_exact(&mut user).await.unwrap();
            assert_eq!(&user, b"bob");
            let plen = socket.read_u8().await.unwrap();
            assert_eq!(plen, 6);
            let mut pass = [0u8; 6];
            socket.read_exact(&mut pass).await.unwrap();
            assert_eq!(&pass, b"s3cr3t");
            socket.write_all(&[0x01, 0x00]).await.unwrap();

            let mut head = [0u8; 5];
            socket.read_exact(&mut head).await.unwrap();
            assert_eq!(&head[..4], &[0x05, 0x01, 0x00, 0x03]);
            let mut rest = vec![0u8; head[4] as usize + 2];
            socket.read_exact(&mut rest).await.unwrap();
            socket
                .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x00, 0x00])
                .await
                .unwrap();
            let mut ping = [0u8; 4];
            socket.read_exact(&mut ping).await.unwrap();
            assert_eq!(&ping, b"ping");
            socket.write_all(b"pong").await.unwrap();
        });

        let mut stream = connect(
            "antigravity.google",
            &Route::Socks5 {
                address: format!("bob:s3cr3t@{socks_addr}"),
            },
        )
        .await
        .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut pong = [0u8; 4];
        stream.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"pong");
        socks_task.await.unwrap();
    }

    #[test]
    fn direct_host_accepts_hostnames_and_bracketed_ipv6() {
        assert_eq!(direct_host("Example.COM").as_deref(), Some("example.com"));
        assert_eq!(
            direct_host("[2001:4860:4860::8888]").as_deref(),
            Some("2001:4860:4860::8888")
        );
        assert!(direct_host("[not-ipv6]").is_none());
        assert!(direct_host("bad host").is_none());
    }

    #[tokio::test]
    async fn rejects_non_443_port_with_plain_text_403() {
        let config = Arc::new(Config {
            hosts: BTreeSet::from(["antigravity.google".to_owned()]),
            check_host: "antigravity.google".to_owned(),
            timeout_seconds: 2,
            system_proxy: false,
            client: "app".to_owned(),
            routes: vec![Route::Direct],
        });
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(listener, config, false, Arc::new(|_| {})));

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"CONNECT example.com:80 HTTP/1.1\r\nHost: example.com:80\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 403 Forbidden"));
        assert!(response.contains("Content-Type: text/plain; charset=utf-8"));
        server.abort();
    }

    #[test]
    fn pac_script_includes_wildcard_matching() {
        let config = Config {
            hosts: BTreeSet::from(["*.googleapis.com".to_owned(), "antigravity.google".to_owned()]),
            check_host: "antigravity.google".to_owned(),
            timeout_seconds: 5,
            system_proxy: false,
            client: "app".to_owned(),
            routes: vec![Route::Direct],
        };
        let script = pac_script("127.0.0.1:8080".parse().unwrap(), &config);
        assert!(script.contains("*.googleapis.com"));
        assert!(script.contains("p.slice(0, 2) === \"*.\""));
    }

    #[tokio::test]
    async fn fails_over_to_backup_proxy_when_primary_rejects() {
        let primary = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let primary_addr = primary.local_addr().unwrap();
        let primary_task = tokio::spawn(async move {
            let (mut socket, _) = primary.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });

        let backup = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let backup_addr = backup.local_addr().unwrap();
        let backup_task = tokio::spawn(async move {
            let (mut socket, _) = backup.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let mut payload = [0u8; 4];
            socket.read_exact(&mut payload).await.unwrap();
            assert_eq!(&payload, b"ping");
            socket.write_all(b"pong").await.unwrap();
        });

        let config = Arc::new(Config {
            hosts: BTreeSet::from(["antigravity.google".to_owned()]),
            check_host: "antigravity.google".to_owned(),
            timeout_seconds: 2,
            system_proxy: false,
            client: "app".to_owned(),
            routes: vec![
                Route::HttpProxy {
                    address: primary_addr.to_string(),
                },
                Route::HttpProxy {
                    address: backup_addr.to_string(),
                },
            ],
        });
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stats = Arc::new(RelayStats::default());
        let server = tokio::spawn(serve_with_stats(
            listener,
            config,
            false,
            Arc::clone(&stats),
            Arc::new(|_| {}),
        ));
        assert_eq!(stats.last_failover(), None);

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"CONNECT antigravity.google:443 HTTP/1.1\r\nHost: antigravity.google:443\r\n\r\n",
            )
            .await
            .unwrap();
        let mut head = [0u8; 39];
        client.read_exact(&mut head).await.unwrap();
        assert_eq!(&head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
        client.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"pong");

        primary_task.await.unwrap();
        backup_task.await.unwrap();
        assert_eq!(
            stats.last_failover(),
            Some(Failover {
                route_number: 2,
                host: "antigravity.google".to_owned(),
            })
        );
        server.abort();
    }
}
