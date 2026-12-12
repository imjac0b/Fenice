//! In-process Discord REST + Gateway proxy for Fenice plugins.
//!
//! Dynamically redirects Discord Phoenix's `https://discord.com` API origin and
//! `wss://gateway.discord.gg` Gateway URL to a local IPv6 loopback listener (`[::1]:<port>`)
//! before Discord starts, then transparently relays traffic over `rustls` to Discord while
//! giving Fenice plugins clean, ABI-independent hooks into:
//! - Outgoing `POST /api/v9/channels/{id}/messages` (`fix.vg`, `split-large-messages`, `message-latency`)
//! - Incoming Gateway events `MESSAGE_CREATE`, `MESSAGE_UPDATE`, `MESSAGE_DELETE`,
//!   `MESSAGE_DELETE_BULK`, and Heartbeat ACK RTT (`message-logger`, `message-latency`).

mod etf;
mod ws;

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use fenice_plugin_api::{LogLevel, OutgoingMessage, OutgoingMessageAction, PluginEvent};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::Value;

use crate::host;
use crate::native_settings::macho_mem::LiveImage;

static PROXY_STARTED: OnceLock<u16> = OnceLock::new();
static LOCAL_API_PTR: AtomicUsize = AtomicUsize::new(0);
static LOCAL_API_LEN: AtomicUsize = AtomicUsize::new(0);

#[repr(C)]
struct RawStr {
    ptr: *const u8,
    len: usize,
}

/// Replaces Discord Phoenix's `api_origin() -> &'static str` (`"https://discord.com"`)
/// so REST traffic uses `http://127.0.0.1:<port>` (which macOS system proxies bypass).
extern "C" fn fenice_api_origin() -> RawStr {
    RawStr {
        ptr: LOCAL_API_PTR.load(Ordering::Acquire) as *const u8,
        len: LOCAL_API_LEN.load(Ordering::Acquire),
    }
}

/// Binds a local `127.0.0.1:<5-digit-port>` proxy, dynamically redirects Discord Phoenix's API &
/// Gateway endpoints in memory, and starts the background accept loop.
///
/// Must be called synchronously from the dylib constructor before Discord's threads start.
pub fn install_and_start(image: &LiveImage) {
    if PROXY_STARTED.get().is_some() {
        return;
    }

    ensure_no_proxy_loopback();

    let (listener, port) = match bind_five_digit_port() {
        Ok(pair) => pair,
        Err(err) => {
            host::runtime().log(
                "fenice-proxy",
                LogLevel::Warn,
                format!("Failed to bind local proxy listener: {err}"),
            );
            return;
        }
    };

    if let Err(err) = patch_discord_endpoints(image, port) {
        host::runtime().log(
            "fenice-proxy",
            LogLevel::Warn,
            format!("Discord endpoint redirect skipped: {err}"),
        );
        return;
    }

    let _ = PROXY_STARTED.set(port);
    let tls_config = Arc::new(build_tls_config());
    let local_api_origin = format!("http://127.0.0.1:{port}");
    let local_gw_url = format!("ws://127.0.0.1:{port}/gws");
    let resume_host: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    host::runtime().log(
        "fenice-proxy",
        LogLevel::Info,
        format!("In-process Discord proxy active on 127.0.0.1:{port}"),
    );

    let _ = thread::Builder::new()
        .name("fenice-proxy-accept".to_owned())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let tls = Arc::clone(&tls_config);
                let api_origin = local_api_origin.clone();
                let gw_url = local_gw_url.clone();
                let rhost = Arc::clone(&resume_host);
                let _ = thread::Builder::new()
                    .name("fenice-proxy-conn".to_owned())
                    .spawn(move || {
                        handle_client_connection(stream, tls, &api_origin, &gw_url, rhost);
                    });
            }
        });
}

fn ensure_no_proxy_loopback() {
    for key in ["NO_PROXY", "no_proxy"] {
        let mut val = std::env::var(key).unwrap_or_default();
        let mut changed = false;
        for entry in ["127.0.0.1", "localhost", "::1"] {
            if !val.split(',').any(|s| s.trim() == entry) {
                if !val.is_empty() {
                    val.push(',');
                }
                val.push_str(entry);
                changed = true;
            }
        }
        if changed {
            unsafe {
                std::env::set_var(key, &val);
            }
        }
    }
}

fn bind_five_digit_port() -> io::Result<(TcpListener, u16)> {
    for _ in 0..16 {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        if (10_000..=65_535).contains(&port) {
            return Ok((listener, port));
        }
    }
    for port in 49_200..49_300 {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
            return Ok((listener, port));
        }
    }
    Err(io::Error::other("could not bind a 5-digit 127.0.0.1 port"))
}

/// Dynamically locates and redirects:
/// 1. `api_origin() -> "https://discord.com"` -> hooked to return `"http://127.0.0.1:<5-digit>"`
/// 2. `wss://gateway.discord.gg` (len 24) -> `"ws://127.0.0.1:<5-digit>/gws"` (len 24)
/// 3. `zstd-stream` (len 11, adjacent to `zlib-stream`) -> `"zlib-stream"` (len 11)
fn patch_discord_endpoints(image: &LiveImage, port: u16) -> Result<(), String> {
    let local_api: &'static str = Box::leak(format!("http://127.0.0.1:{port}").into_boxed_str());
    let local_gw = format!("ws://127.0.0.1:{port}/gws");
    debug_assert_eq!(local_gw.len(), 24);

    // 1. Locate `api_origin()` (`adrp x0; add x0; mov w1, #19; ret`) referencing `https://discord.com`.
    let api_prefix = b"staging-template.discord.co";
    let api_anchor = *image
        .find_const_bytes(b"staging-template.discord.cohttps://discord.com")
        .first()
        .ok_or("API origin anchor `staging-template.discord.cohttps://discord.com` not found")?;
    let api_str_addr = api_anchor + api_prefix.len();

    let api_fn_addr = image
        .find_adrp_add_refs(api_str_addr)
        .into_iter()
        .find_map(|add_pc| {
            let mov_w = image.read_u32(add_pc + 4);
            let ret_w = image.read_u32(add_pc + 8);
            let imm = (mov_w >> 5) & 0xFFFF;
            ((mov_w & 0xFFE0_0000) == 0x5280_0000 && imm == 19 && ret_w == 0xD65F_03C0)
                .then_some(add_pc - 4)
        })
        .ok_or("API origin function (`adrp/add x0; mov w1, #19; ret`) not found")?;

    // 2. Locate `wss://gateway.discord.gg` (exact 24 bytes).
    let gw_str_addr = *image
        .find_const_bytes(b"wss://gateway.discord.gg")
        .first()
        .ok_or("Gateway URL `wss://gateway.discord.gg` not found")?;

    // 3. Locate `zlib-streamzstd-stream` so Phoenix negotiates `zlib-stream` instead of `zstd-stream`.
    let zstd_addr = image
        .find_const_bytes(b"zlib-streamzstd-stream")
        .first()
        .map(|&a| a + b"zlib-stream".len());

    LOCAL_API_PTR.store(local_api.as_ptr() as usize, Ordering::Release);
    LOCAL_API_LEN.store(local_api.len(), Ordering::Release);

    let detour = fenice_api_origin as *const () as usize;
    let jump_patch: [u32; 4] = [
        0x5800_0050, // ldr x16, #8
        0xD61F_0200, // br x16
        detour as u32,
        (detour >> 32) as u32,
    ];
    let mut jump_bytes = [0u8; 16];
    for (idx, w) in jump_patch.iter().enumerate() {
        jump_bytes[idx * 4..idx * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }

    let mut str_slot_bytes = [0u8; 16];
    str_slot_bytes[..8].copy_from_slice(&(local_api.as_ptr() as usize).to_ne_bytes());
    str_slot_bytes[8..16].copy_from_slice(&local_api.len().to_ne_bytes());
    let static_slots = image.find_static_str_slots(api_str_addr, 19);

    unsafe {
        image.write_code(api_fn_addr, &jump_bytes)?;
        for &slot_addr in &static_slots {
            image.write_data(slot_addr, &str_slot_bytes)?;
        }
        image.write_code(gw_str_addr, local_gw.as_bytes())?;

        if let Some(addr) = zstd_addr {
            image.write_code(addr, b"zlib-stream")?;
        }
    }

    host::runtime().log(
        "fenice-proxy",
        LogLevel::Info,
        format!(
            "Redirected Discord API ({} static slot(s) + api_origin hook) and Gateway -> 127.0.0.1:{port}",
            static_slots.len()
        ),
    );

    Ok(())
}

fn build_tls_config() -> ClientConfig {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Use HTTP/1.1 ALPN so our lightweight HTTP/1.1 proxy talks directly to Discord.
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    cfg
}

fn handle_client_connection(
    mut client: TcpStream,
    tls_config: Arc<ClientConfig>,
    local_api_origin: &str,
    local_gw_url: &str,
    resume_host: Arc<Mutex<Option<String>>>,
) {
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(Duration::from_secs(60)));

    let mut read_buf = Vec::with_capacity(8192);

    loop {
        let req = match read_http_request(&mut client, &mut read_buf) {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(err) => {
                if !matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::UnexpectedEof
                ) {
                    host::runtime().log(
                        "fenice-proxy",
                        LogLevel::Warn,
                        format!("Client HTTP parse error: {err}"),
                    );
                }
                break;
            }
        };

        let is_ws = req
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("upgrade") && v.eq_ignore_ascii_case("websocket"));

        if is_ws {
            ws::handle_gateway_ws(
                client,
                &req.path,
                &req.headers,
                tls_config,
                local_gw_url.to_owned(),
                resume_host,
            );
            return;
        }

        let client_wants_close = req
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close"));

        if let Err(err) = handle_rest_request(&mut client, &req, &tls_config, local_api_origin) {
            host::runtime().log(
                "fenice-proxy",
                LogLevel::Warn,
                format!("REST proxy error for {} {}: {err}", req.method, req.path),
            );
            let _ = client.write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            let _ = client.flush();
            break;
        }

        // Upstream responses carry `Connection: close`; close the local socket too so reqwest's
        // pool never tries to pipeline another request onto a closing connection.
        let _ = client_wants_close;
        break;
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn handle_rest_request(
    client: &mut TcpStream,
    req: &HttpRequest,
    tls_config: &Arc<ClientConfig>,
    local_api_origin: &str,
) -> io::Result<()> {
    // Check if this is `POST /api/v9/channels/{channel_id}/messages`
    if req.method.eq_ignore_ascii_case("POST")
        && let Some(channel_id) = extract_send_message_channel(&req.path)
    {
        return handle_send_message(client, req, channel_id, tls_config, local_api_origin);
    }

    let raw_resp = forward_to_discord(
        &req.method,
        &req.path,
        &req.headers,
        &req.body,
        tls_config,
        local_api_origin,
    )?;
    if raw_resp.status >= 400 || req.path.contains("/messages") {
        host::runtime().log(
            "fenice-proxy",
            if raw_resp.status >= 400 {
                LogLevel::Warn
            } else {
                LogLevel::Info
            },
            format!(
                "REST {} {} -> HTTP {} ({} bytes)",
                req.method,
                req.path,
                raw_resp.status,
                raw_resp.raw_bytes.len()
            ),
        );
    }
    client.write_all(&raw_resp.raw_bytes)?;
    client.flush()
}

fn handle_send_message(
    client: &mut TcpStream,
    req: &HttpRequest,
    channel_id: &str,
    tls_config: &Arc<ClientConfig>,
    local_api_origin: &str,
) -> io::Result<()> {
    let content_type = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");

    let is_json = content_type.to_ascii_lowercase().contains("application/json");
    let mut parsed_json: Option<Value> = if is_json {
        serde_json::from_slice(&req.body).ok()
    } else {
        None
    };

    let orig_content = parsed_json
        .as_ref()
        .and_then(|v| v.get("content"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let orig_nonce = parsed_json
        .as_ref()
        .and_then(|v| v.get("nonce"))
        .and_then(etf::snowflake_to_string);

    if let (Some(json_val), Some(content)) = (parsed_json.as_mut(), orig_content) {
        let outgoing = OutgoingMessage {
            channel_id: channel_id.to_owned(),
            content: content.clone(),
            nonce: orig_nonce.clone(),
        };
        match host::runtime().run_before_send_message(&outgoing) {
            OutgoingMessageAction::Continue => {}
            OutgoingMessageAction::Cancel => {
                let body = r#"{"code":0,"message":"Message blocked by Fenice plugin"}"#;
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                client.write_all(resp.as_bytes())?;
                return client.flush();
            }
            OutgoingMessageAction::Replace(new_content) => {
                if let Some(obj) = json_val.as_object_mut() {
                    obj.insert("content".to_owned(), Value::String(new_content.clone()));
                }
                let new_body = serde_json::to_vec(json_val).unwrap_or_else(|_| req.body.clone());
                let started = Instant::now();
                let resp = forward_to_discord(
                    &req.method,
                    &req.path,
                    &req.headers,
                    &new_body,
                    tls_config,
                    local_api_origin,
                )?;
                let latency_ms = started.elapsed().as_millis() as u64;
                host::runtime().broadcast_event(&PluginEvent::MessageSent {
                    channel_id: channel_id.to_owned(),
                    content: new_content,
                    nonce: orig_nonce,
                    http_latency_ms: latency_ms,
                    status: resp.status,
                });
                client.write_all(&resp.raw_bytes)?;
                return client.flush();
            }
            OutgoingMessageAction::Split(chunks) if !chunks.is_empty() => {
                let total = chunks.len();
                let base_nonce = orig_nonce
                    .as_deref()
                    .and_then(|n| n.parse::<u64>().ok())
                    .unwrap_or_else(generate_numeric_nonce);

                let mut last_resp: Option<UpstreamResponse> = None;
                for (idx, chunk) in chunks.into_iter().enumerate() {
                    let mut chunk_json = json_val.clone();
                    if let Some(obj) = chunk_json.as_object_mut() {
                        obj.insert("content".to_owned(), Value::String(chunk.clone()));
                        let chunk_nonce = if idx == 0 {
                            orig_nonce.clone().unwrap_or_else(|| base_nonce.to_string())
                        } else {
                            // Remove reply reference on continuation chunks so only chunk 1 replies.
                            obj.remove("message_reference");
                            base_nonce.wrapping_add(idx as u64).to_string()
                        };
                        obj.insert("nonce".to_owned(), Value::String(chunk_nonce.clone()));
                        let body = serde_json::to_vec(&chunk_json).unwrap_or_default();
                        let started = Instant::now();
                        let resp = forward_to_discord(
                            &req.method,
                            &req.path,
                            &req.headers,
                            &body,
                            tls_config,
                            local_api_origin,
                        )?;
                        let latency_ms = started.elapsed().as_millis() as u64;
                        host::runtime().broadcast_event(&PluginEvent::MessageSent {
                            channel_id: channel_id.to_owned(),
                            content: chunk,
                            nonce: Some(chunk_nonce),
                            http_latency_ms: latency_ms,
                            status: resp.status,
                        });
                        last_resp = Some(resp);
                    }
                    if idx + 1 < total {
                        thread::sleep(Duration::from_millis(250));
                    }
                }
                if let Some(resp) = last_resp {
                    client.write_all(&resp.raw_bytes)?;
                    return client.flush();
                }
            }
            OutgoingMessageAction::Split(_) => {}
        }

        // Unmodified JSON message send: still measure latency and broadcast `MessageSent`.
        let started = Instant::now();
        let resp = forward_to_discord(
            &req.method,
            &req.path,
            &req.headers,
            &req.body,
            tls_config,
            local_api_origin,
        )?;
        let latency_ms = started.elapsed().as_millis() as u64;
        host::runtime().broadcast_event(&PluginEvent::MessageSent {
            channel_id: channel_id.to_owned(),
            content,
            nonce: orig_nonce,
            http_latency_ms: latency_ms,
            status: resp.status,
        });
        client.write_all(&resp.raw_bytes)?;
        return client.flush();
    }

    // Fallback for multipart/attachment uploads or non-JSON payloads: pass through untouched.
    let started = Instant::now();
    let resp = forward_to_discord(
        &req.method,
        &req.path,
        &req.headers,
        &req.body,
        tls_config,
        local_api_origin,
    )?;
    let latency_ms = started.elapsed().as_millis() as u64;
    host::runtime().broadcast_event(&PluginEvent::MessageSent {
        channel_id: channel_id.to_owned(),
        content: String::new(),
        nonce: None,
        http_latency_ms: latency_ms,
        status: resp.status,
    });
    client.write_all(&resp.raw_bytes)?;
    client.flush()
}

struct UpstreamResponse {
    status: u16,
    raw_bytes: Vec<u8>,
}

/// Connects to `host:port` by resolving DNS fresh and trying each returned address with a
/// bounded per-address timeout (preferring IPv4 first, then IPv6) so VPN route switches or
/// broken IPv6 interfaces never hang for 75 seconds.
pub(super) fn connect_with_timeout(
    host: &str,
    port: u16,
    total_budget: Duration,
) -> io::Result<TcpStream> {
    let mut addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("no DNS addresses for {host}:{port}"),
        ));
    }
    // Try IPv4 addresses before IPv6 (many VPNs drop/blackhole IPv6 during reconnect).
    addrs.sort_by_key(|a| if a.is_ipv4() { 0u8 } else { 1u8 });

    let deadline = Instant::now() + total_budget;
    let mut last_err = io::Error::new(io::ErrorKind::TimedOut, "connect timed out");

    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let per_attempt = remaining.min(Duration::from_secs(4));
        match TcpStream::connect_timeout(&addr, per_attempt) {
            Ok(stream) => {
                enable_tcp_keepalive(&stream);
                return Ok(stream);
            }
            Err(err) => last_err = err,
        }
    }

    Err(last_err)
}

#[cfg(unix)]
fn enable_tcp_keepalive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let one: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_KEEPALIVE,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

#[cfg(not(unix))]
fn enable_tcp_keepalive(_stream: &TcpStream) {}

fn forward_to_discord(
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
    tls_config: &Arc<ClientConfig>,
    local_api_origin: &str,
) -> io::Result<UpstreamResponse> {
    let tcp = connect_with_timeout("discord.com", 443, Duration::from_secs(8))?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(20)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(15)));

    let server_name = ServerName::try_from("discord.com".to_owned())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid host"))?;
    let conn = ClientConnection::new(Arc::clone(tls_config), server_name)
        .map_err(|e| io::Error::other(format!("rustls: {e}")))?;
    let mut tls = StreamOwned::new(conn, tcp);

    let mut req_bytes = Vec::with_capacity(512 + body.len());
    req_bytes.extend_from_slice(format!("{method} {path} HTTP/1.1\r\n").as_bytes());
    req_bytes.extend_from_slice(b"Host: discord.com\r\n");
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("connection")
            || k.eq_ignore_ascii_case("content-length")
            || k.eq_ignore_ascii_case("transfer-encoding")
        {
            continue;
        }
        let rewritten_v = if (k.eq_ignore_ascii_case("origin") || k.eq_ignore_ascii_case("referer"))
            && v.starts_with(local_api_origin)
        {
            v.replacen(local_api_origin, "https://discord.com", 1)
        } else {
            v.clone()
        };
        req_bytes.extend_from_slice(format!("{k}: {rewritten_v}\r\n").as_bytes());
    }
    if !body.is_empty()
        || method.eq_ignore_ascii_case("POST")
        || method.eq_ignore_ascii_case("PUT")
        || method.eq_ignore_ascii_case("PATCH")
    {
        req_bytes.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    req_bytes.extend_from_slice(b"Connection: close\r\n\r\n");
    req_bytes.extend_from_slice(body);

    tls.write_all(&req_bytes)?;
    tls.flush()?;

    // Read HTTP/1.1 response cleanly, stopping as soon as Content-Length or chunked framing
    // completes rather than blocking until the peer closes the TCP socket.
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 16_384];
    let mut header_end: Option<usize> = None;
    let mut expected_total: Option<usize> = None;
    let mut is_chunked = false;
    let mut status = 0u16;

    loop {
        match tls.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(hend) = find_header_end(&raw)
                {
                    header_end = Some(hend);
                    let (st, cl, chunked) = parse_response_framing(&raw[..hend]);
                    status = st;
                    is_chunked = chunked;
                    if method.eq_ignore_ascii_case("HEAD")
                        || matches!(status, 100..=199 | 204 | 304)
                    {
                        expected_total = Some(hend);
                    } else if let Some(len) = cl {
                        expected_total = Some(hend + len);
                    }
                }
                if let Some(total) = expected_total
                    && raw.len() >= total
                {
                    break;
                }
                if is_chunked
                    && let Some(hend) = header_end
                    && chunked_body_complete(&raw[hend..])
                {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
    }

    if raw.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "empty response from discord.com",
        ));
    }
    if status == 0 {
        status = parse_response_framing(&raw).0;
    }

    Ok(UpstreamResponse {
        status,
        raw_bytes: raw,
    })
}

fn parse_response_framing(head: &[u8]) -> (u16, Option<usize>, bool) {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut headers);
    let _ = resp.parse(head);
    let status = resp.code.unwrap_or(0);
    let mut content_length = None;
    let mut is_chunked = false;
    for h in resp.headers.iter() {
        if h.name.eq_ignore_ascii_case("content-length") {
            content_length = std::str::from_utf8(h.value)
                .ok()
                .and_then(|s| s.trim().parse::<usize>().ok());
        } else if h.name.eq_ignore_ascii_case("transfer-encoding")
            && std::str::from_utf8(h.value)
                .ok()
                .is_some_and(|s| s.to_ascii_lowercase().contains("chunked"))
        {
            is_chunked = true;
        }
    }
    (status, content_length, is_chunked)
}

fn chunked_body_complete(body: &[u8]) -> bool {
    let mut pos = 0usize;
    loop {
        let Some(rel) = body[pos..].windows(2).position(|w| w == b"\r\n") else {
            return false;
        };
        let line = &body[pos..pos + rel];
        let size_str = std::str::from_utf8(line)
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let Ok(len) = usize::from_str_radix(size_str, 16) else {
            return false;
        };
        pos += rel + 2;
        if len == 0 {
            return body[pos..].starts_with(b"\r\n")
                || body[pos..].windows(4).any(|w| w == b"\r\n\r\n");
        }
        if pos + len + 2 > body.len() {
            return false;
        }
        pos += len + 2;
    }
}

fn read_http_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> io::Result<Option<HttpRequest>> {
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = find_header_end(buf) {
            break pos;
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 256 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP request headers too large",
            ));
        }
    };

    let mut hdrs = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut hdrs);
    let status = req
        .parse(&buf[..header_end])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("httparse: {e}")))?;
    if status.is_partial() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete HTTP request headers",
        ));
    }

    let method = req.method.unwrap_or("GET").to_owned();
    let path = req.path.unwrap_or("/").to_owned();
    let mut headers = Vec::with_capacity(req.headers.len());
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for h in req.headers.iter() {
        let name = h.name.to_owned();
        let val = String::from_utf8_lossy(h.value).into_owned();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = val.trim().parse::<usize>().ok();
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            is_chunked = true;
        }
        headers.push((name, val));
    }

    buf.drain(..header_end);

    let body = if is_chunked {
        read_chunked_body(stream, buf)?
    } else if let Some(len) = content_length {
        while buf.len() < len {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF reading HTTP request body",
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        buf.drain(..len).collect()
    } else {
        Vec::new()
    };

    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

fn read_chunked_body(stream: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let line_end = loop {
            if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF in chunked size line",
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let size_str = std::str::from_utf8(&buf[..line_end])
            .unwrap_or("0")
            .split(';')
            .next()
            .unwrap_or("0")
            .trim();
        let chunk_len = usize::from_str_radix(size_str, 16).unwrap_or(0);
        buf.drain(..line_end + 2);

        if chunk_len == 0 {
            // Drain trailing `\r\n`.
            while buf.len() < 2 {
                let n = stream.read(&mut tmp)?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            if buf.starts_with(b"\r\n") {
                buf.drain(..2);
            }
            break;
        }

        while buf.len() < chunk_len + 2 {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF in chunked body",
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&buf[..chunk_len]);
        buf.drain(..chunk_len + 2);
    }
    Ok(out)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn extract_send_message_channel(path: &str) -> Option<&str> {
    let clean = path.split('?').next().unwrap_or(path);
    let rest = clean
        .strip_prefix("/api/v9/channels/")
        .or_else(|| clean.strip_prefix("/api/v10/channels/"))?;
    let channel_id = rest.strip_suffix("/messages")?;
    if !channel_id.is_empty() && channel_id.bytes().all(|b| b.is_ascii_digit()) {
        Some(channel_id)
    } else {
        None
    }
}

fn generate_numeric_nonce() -> u64 {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000);
    // Discord snowflake epoch (2015-01-01T00:00:00Z).
    ms.saturating_sub(1_420_070_400_000) << 22
}
