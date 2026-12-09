//! Pure-Rust RFC 6455 WebSocket relay for Discord Phoenix Gateway (`ws://[::1]:<port>/gateway`
//! <-> `wss://gateway.discord.gg`).
//!
//! Strips `compress=...` on the upstream connection so Discord sends clean uncompressed ETF/JSON
//! frames, inspects/dispatches Gateway message & heartbeat events, optionally suppresses
//! `MESSAGE_DELETE` frames when requested by a plugin, rewrites `resume_gateway_url` in `READY`,
//! and re-compresses downstream frames with `zlib-stream` sync-flush when requested by Phoenix.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use fenice_plugin_api::{IncomingMessage, IncomingMessageAction, LogLevel, PluginEvent};
use flate2::{Compress, Compression, FlushCompress};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use serde_json::Value;

use crate::host;

use super::connect_with_timeout;
use super::etf::{decode_etf, rewrite_etf_resume_gateway_url, snowflake_to_string};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// If a Gateway heartbeat (`op: 1`) receives no ACK (`op: 11`) within this window, the upstream
/// TCP socket is almost certainly half-open (e.g. VPN drop/reconnect) -> force reconnect.
const HEARTBEAT_ACK_TIMEOUT: Duration = Duration::from_secs(15);
/// Discord sends a heartbeat/event at least every ~41.25s; 95s of total upstream silence means
/// a dead half-open socket.
const UPSTREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(95);
/// If wall-clock time jumps ahead of monotonic time by more than this, the Mac woke from sleep.
const SLEEP_JUMP_THRESHOLD: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
struct WsFrame {
    opcode: u8,
    payload: Vec<u8>,
}

const OP_CONTINUATION: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

/// Handles a WebSocket upgrade request from Discord Phoenix and relays it to Discord's Gateway.
pub fn handle_gateway_ws(
    mut client_stream: TcpStream,
    request_path: &str,
    client_headers: &[(String, String)],
    tls_config: Arc<ClientConfig>,
    local_gw_url: String,
    resume_host: Arc<Mutex<Option<String>>>,
) {
    if let Err(err) = handle_gateway_ws_inner(
        &mut client_stream,
        request_path,
        client_headers,
        tls_config,
        &local_gw_url,
        resume_host,
    ) {
        host::runtime().log(
            "fenice-proxy",
            LogLevel::Debug,
            format!("Gateway WS session ended: {err}"),
        );
    }
}

fn handle_gateway_ws_inner(
    client_stream: &mut TcpStream,
    request_path: &str,
    client_headers: &[(String, String)],
    tls_config: Arc<ClientConfig>,
    local_gw_url: &str,
    resume_host: Arc<Mutex<Option<String>>>,
) -> io::Result<()> {
    let ws_key = client_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-key"))
        .map(|(_, v)| v.trim())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing Sec-WebSocket-Key"))?;

    let query = request_path.split_once('?').map(|(_, q)| q).unwrap_or("");
    let client_wants_zlib = query.contains("compress=zlib-stream");
    let upstream_query = strip_compress_param(query);
    let upstream_path = if upstream_query.is_empty() {
        "/?v=9&encoding=etf".to_owned()
    } else {
        format!("/?{upstream_query}")
    };

    let saved_resume_host = resume_host.lock().ok().and_then(|g| g.clone());
    let default_host = "gateway.discord.gg".to_owned();

    let user_agent = client_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("Discord-Phoenix/1.0");

    // 1. Connect + WS-handshake to upstream Discord Gateway.
    // If a cached `resume_gateway_url` host fails (common after VPN switch or sleep),
    // immediately clear it and fall back to `gateway.discord.gg` in the same attempt.
    let (mut upstream, upstream_host) = match saved_resume_host {
        Some(ref host) if host != &default_host => {
            match connect_upstream_gateway(
                host,
                &upstream_path,
                user_agent,
                Arc::clone(&tls_config),
            ) {
                Ok(stream) => (stream, host.clone()),
                Err(err) => {
                    host::runtime().log(
                        "fenice-proxy",
                        LogLevel::Debug,
                        format!(
                            "Resume gateway `{host}` unreachable ({err}); falling back to {default_host}"
                        ),
                    );
                    if let Ok(mut g) = resume_host.lock() {
                        *g = None;
                    }
                    let stream = connect_upstream_gateway(
                        &default_host,
                        &upstream_path,
                        user_agent,
                        Arc::clone(&tls_config),
                    )?;
                    (stream, default_host)
                }
            }
        }
        _ => {
            let stream = connect_upstream_gateway(
                &default_host,
                &upstream_path,
                user_agent,
                Arc::clone(&tls_config),
            )?;
            (stream, default_host)
        }
    };

    // 2. Complete RFC 6455 server handshake back to Discord Phoenix.
    let accept = compute_ws_accept(ws_key);
    let server_resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    client_stream.write_all(server_resp.as_bytes())?;
    client_stream.flush()?;

    let _ = client_stream.set_nodelay(true);
    let _ = client_stream.set_write_timeout(Some(Duration::from_secs(10)));
    let _ = upstream.sock.set_write_timeout(Some(Duration::from_secs(10)));

    host::runtime().log(
        "fenice-proxy",
        LogLevel::Info,
        format!(
            "Gateway WS connected ({upstream_host}{upstream_path}, client_zlib={client_wants_zlib})"
        ),
    );

    let _ = upstream.sock.set_read_timeout(Some(Duration::from_millis(25)));
    let _ = client_stream.set_read_timeout(Some(Duration::from_millis(25)));

    let mut zlib = if client_wants_zlib {
        Some(Compress::new(Compression::fast(), true))
    } else {
        None
    };
    let mut last_heartbeat: Option<Instant> = None;
    let mut last_upstream_activity = Instant::now();
    let mut last_wall = SystemTime::now();
    let mut last_mono = Instant::now();

    let mut client_reader = FrameReader::new();
    let mut upstream_reader = FrameReader::new();

    loop {
        let mut did_work = false;

        // Detect macOS sleep/wake (wall clock jumps ahead of monotonic clock) or dead half-open
        // upstream socket (common after VPN disconnect/reconnect).
        let now_mono = Instant::now();
        if now_mono.duration_since(last_mono) >= Duration::from_millis(250) {
            let now_wall = SystemTime::now();
            if let Ok(wall_elapsed) = now_wall.duration_since(last_wall) {
                let mono_elapsed = now_mono.duration_since(last_mono);
                if wall_elapsed.saturating_sub(mono_elapsed) > SLEEP_JUMP_THRESHOLD {
                    host::runtime().log(
                        "fenice-proxy",
                        LogLevel::Info,
                        "System wake detected; recycling Gateway WS so Discord reconnects cleanly",
                    );
                    if let Ok(mut g) = resume_host.lock() {
                        *g = None;
                    }
                    let _ = write_ws_frame(client_stream, OP_CLOSE, &1001u16.to_be_bytes(), false);
                    break;
                }
            }
            last_wall = now_wall;
            last_mono = now_mono;

            if let Some(hb_sent) = last_heartbeat
                && hb_sent.elapsed() > HEARTBEAT_ACK_TIMEOUT
            {
                host::runtime().log(
                    "fenice-proxy",
                    LogLevel::Warn,
                    "Gateway heartbeat ACK timed out (network/VPN change); recycling WS",
                );
                if let Ok(mut g) = resume_host.lock() {
                    *g = None;
                }
                let _ = write_ws_frame(client_stream, OP_CLOSE, &1001u16.to_be_bytes(), false);
                break;
            }
            if last_upstream_activity.elapsed() > UPSTREAM_IDLE_TIMEOUT {
                host::runtime().log(
                    "fenice-proxy",
                    LogLevel::Warn,
                    "Gateway upstream idle timeout (half-open socket); recycling WS",
                );
                if let Ok(mut g) = resume_host.lock() {
                    *g = None;
                }
                let _ = write_ws_frame(client_stream, OP_CLOSE, &1001u16.to_be_bytes(), false);
                break;
            }
        }

        // Read from client (Phoenix) -> forward to upstream (Discord).
        match client_reader.try_read_message(client_stream, true) {
            Ok(Some(msg)) => {
                did_work = true;
                match msg.opcode {
                    OP_CLOSE => {
                        let _ = write_ws_frame(&mut upstream, OP_CLOSE, &msg.payload, true);
                        let _ = write_ws_frame(client_stream, OP_CLOSE, &msg.payload, false);
                        break;
                    }
                    OP_PING => {
                        let _ = write_ws_frame(&mut upstream, OP_PING, &msg.payload, true);
                    }
                    OP_PONG => {
                        let _ = write_ws_frame(&mut upstream, OP_PONG, &msg.payload, true);
                    }
                    OP_TEXT | OP_BINARY => {
                        if is_heartbeat_payload(msg.opcode, &msg.payload) {
                            last_heartbeat = Some(Instant::now());
                        }
                        if let Err(err) =
                            write_ws_frame(&mut upstream, msg.opcode, &msg.payload, true)
                        {
                            let _ = write_ws_frame(
                                client_stream,
                                OP_CLOSE,
                                &1001u16.to_be_bytes(),
                                false,
                            );
                            return Err(err);
                        }
                    }
                    _ => {}
                }
            }
            Ok(None) => {}
            Err(e) if is_timeout(&e) => {}
            Err(e) => return Err(e),
        }

        // Read from upstream (Discord) -> inspect/filter -> forward to client (Phoenix).
        match upstream_reader.try_read_message(&mut upstream, false) {
            Ok(Some(msg)) => {
                did_work = true;
                last_upstream_activity = Instant::now();
                match msg.opcode {
                    OP_CLOSE => {
                        let _ = write_ws_frame(client_stream, OP_CLOSE, &msg.payload, false);
                        break;
                    }
                    OP_PING => {
                        let _ = write_ws_frame(&mut upstream, OP_PONG, &msg.payload, true);
                    }
                    OP_PONG => {
                        let _ = write_ws_frame(client_stream, OP_PONG, &msg.payload, false);
                    }
                    OP_TEXT | OP_BINARY => {
                        let (should_forward, out_payload) = process_upstream_gateway_frame(
                            msg.opcode,
                            msg.payload,
                            local_gw_url,
                            &resume_host,
                            &mut last_heartbeat,
                        );
                        if should_forward {
                            if let Some(comp) = zlib.as_mut() {
                                let compressed = zlib_sync_compress(comp, &out_payload)?;
                                write_ws_frame(client_stream, OP_BINARY, &compressed, false)?;
                            } else {
                                write_ws_frame(client_stream, msg.opcode, &out_payload, false)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(None) => {}
            Err(e) if is_timeout(&e) => {}
            Err(e) => {
                let _ = write_ws_frame(client_stream, OP_CLOSE, &1001u16.to_be_bytes(), false);
                return Err(e);
            }
        }

        if !did_work {
            thread::sleep(Duration::from_millis(2));
        }
    }

    Ok(())
}

fn connect_upstream_gateway(
    host: &str,
    upstream_path: &str,
    user_agent: &str,
    tls_config: Arc<ClientConfig>,
) -> io::Result<StreamOwned<ClientConnection, TcpStream>> {
    let tcp = connect_with_timeout(host, 443, Duration::from_secs(8))?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));

    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid gateway host"))?;
    let conn = ClientConnection::new(tls_config, server_name)
        .map_err(|e| io::Error::other(format!("rustls client init: {e}")))?;
    let mut upstream = StreamOwned::new(conn, tcp);

    let upstream_key = generate_ws_key();
    let req = format!(
        "GET {upstream_path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {upstream_key}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         User-Agent: {user_agent}\r\n\r\n"
    );
    upstream.write_all(req.as_bytes())?;
    upstream.flush()?;

    let resp_head = read_http_header_block(&mut upstream)?;
    if !resp_head.starts_with("HTTP/1.1 101") && !resp_head.starts_with("HTTP/1.0 101") {
        return Err(io::Error::other(format!(
            "upstream gateway rejected upgrade: {}",
            resp_head.lines().next().unwrap_or("")
        )));
    }
    Ok(upstream)
}

fn process_upstream_gateway_frame(
    opcode: u8,
    payload: Vec<u8>,
    local_gw_url: &str,
    resume_host: &Arc<Mutex<Option<String>>>,
    last_heartbeat: &mut Option<Instant>,
) -> (bool, Vec<u8>) {
    let decoded = if opcode == OP_BINARY {
        decode_etf(&payload)
    } else {
        serde_json::from_slice::<Value>(&payload).ok()
    };

    let Some(val) = decoded else {
        return (true, payload);
    };

    let op = val.get("op").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
    if op == 11 {
        if let Some(sent_at) = last_heartbeat.take() {
            let rtt_ms = sent_at.elapsed().as_millis() as u64;
            host::runtime().broadcast_event(&PluginEvent::GatewayLatency { rtt_ms });
        }
        return (true, payload);
    }

    if op != 0 {
        return (true, payload);
    }

    let event_type = val.get("t").and_then(|v| v.as_str()).unwrap_or("");
    let d = val.get("d");

    match event_type {
        "READY" => {
            if opcode == OP_BINARY {
                if let Some((rewritten, orig)) =
                    rewrite_etf_resume_gateway_url(&payload, local_gw_url)
                {
                    if let Some(host_only) = extract_ws_host(&orig)
                        && let Ok(mut g) = resume_host.lock()
                    {
                        *g = Some(host_only);
                    }
                    return (true, rewritten);
                }
            } else if let Some(orig) = d
                .and_then(|d| d.get("resume_gateway_url"))
                .and_then(|v| v.as_str())
            {
                if let Some(host_only) = extract_ws_host(orig)
                    && let Ok(mut g) = resume_host.lock()
                {
                    *g = Some(host_only);
                }
                let mut mutated = val;
                if let Some(obj) = mutated.get_mut("d").and_then(|v| v.as_object_mut()) {
                    obj.insert(
                        "resume_gateway_url".to_owned(),
                        Value::String(local_gw_url.to_owned()),
                    );
                }
                if let Ok(bytes) = serde_json::to_vec(&mutated) {
                    return (true, bytes);
                }
            }
        }
        "MESSAGE_CREATE" => {
            if let Some(d) = d {
                let id = d.get("id").and_then(snowflake_to_string).unwrap_or_default();
                let channel_id = d
                    .get("channel_id")
                    .and_then(snowflake_to_string)
                    .unwrap_or_default();
                let guild_id = d.get("guild_id").and_then(snowflake_to_string);
                let author = d.get("author");
                let author_id = author
                    .and_then(|a| a.get("id"))
                    .and_then(snowflake_to_string)
                    .unwrap_or_default();
                let author_name = author
                    .and_then(|a| {
                        a.get("global_name")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .or_else(|| a.get("username").and_then(|v| v.as_str()))
                    })
                    .unwrap_or("Unknown")
                    .to_owned();
                let content = d
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let nonce = d.get("nonce").and_then(snowflake_to_string);
                let timestamp = d
                    .get("timestamp")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();

                let incoming_action = host::runtime().run_on_incoming_message(
                    &IncomingMessage::Create {
                        id: id.clone(),
                        channel_id: channel_id.clone(),
                        author_id: author_id.clone(),
                        author_name: author_name.clone(),
                        content: content.clone(),
                        nonce: nonce.clone(),
                    },
                );

                host::runtime().broadcast_event(&PluginEvent::MessageCreated {
                    id,
                    channel_id,
                    guild_id,
                    author_id,
                    author_name,
                    content,
                    nonce,
                    timestamp,
                });

                if opcode == OP_TEXT
                    && let IncomingMessageAction::ReplaceContent(new_content) = incoming_action
                {
                    let mut mutated = val;
                    if let Some(obj) = mutated.get_mut("d").and_then(|v| v.as_object_mut()) {
                        obj.insert("content".to_owned(), Value::String(new_content));
                    }
                    if let Ok(bytes) = serde_json::to_vec(&mutated) {
                        return (true, bytes);
                    }
                }
            }
        }
        "MESSAGE_UPDATE" => {
            if let Some(d) = d {
                let id = d.get("id").and_then(snowflake_to_string).unwrap_or_default();
                let channel_id = d
                    .get("channel_id")
                    .and_then(snowflake_to_string)
                    .unwrap_or_default();
                let content = d
                    .get("content")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let edited_timestamp = d
                    .get("edited_timestamp")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);

                let incoming_action = if let Some(ref text) = content {
                    host::runtime().run_on_incoming_message(&IncomingMessage::Update {
                        id: id.clone(),
                        channel_id: channel_id.clone(),
                        content: text.clone(),
                    })
                } else {
                    IncomingMessageAction::Continue
                };

                host::runtime().broadcast_event(&PluginEvent::MessageUpdated {
                    id,
                    channel_id,
                    content,
                    edited_timestamp,
                });

                if opcode == OP_TEXT
                    && let IncomingMessageAction::ReplaceContent(new_content) = incoming_action
                {
                    let mut mutated = val;
                    if let Some(obj) = mutated.get_mut("d").and_then(|v| v.as_object_mut()) {
                        obj.insert("content".to_owned(), Value::String(new_content));
                    }
                    if let Ok(bytes) = serde_json::to_vec(&mutated) {
                        return (true, bytes);
                    }
                }
            }
        }
        "MESSAGE_DELETE" => {
            if let Some(d) = d {
                let id = d.get("id").and_then(snowflake_to_string).unwrap_or_default();
                let channel_id = d
                    .get("channel_id")
                    .and_then(snowflake_to_string)
                    .unwrap_or_default();
                let incoming_action =
                    host::runtime().run_on_incoming_message(&IncomingMessage::Delete {
                        id: id.clone(),
                        channel_id: channel_id.clone(),
                    });
                let suppressed = !matches!(incoming_action, IncomingMessageAction::Continue)
                    || host::runtime().should_suppress_message_delete(&channel_id, &id);
                host::runtime().broadcast_event(&PluginEvent::MessageDeleted {
                    id: id.clone(),
                    channel_id: channel_id.clone(),
                    suppressed,
                });

                if opcode == OP_TEXT
                    && let IncomingMessageAction::ReplaceContent(new_content) = incoming_action
                {
                    // Convert `MESSAGE_DELETE` into a client-side `MESSAGE_UPDATE` preserving `s`
                    // so Discord renders the deleted banner/strikethrough in place with no seq gap.
                    let mut update_d = serde_json::Map::new();
                    update_d.insert("id".to_owned(), Value::String(id));
                    update_d.insert("channel_id".to_owned(), Value::String(channel_id));
                    if let Some(guild_id) = d.get("guild_id").cloned() {
                        update_d.insert("guild_id".to_owned(), guild_id);
                    }
                    update_d.insert("content".to_owned(), Value::String(new_content));

                    let mut mutated = serde_json::Map::new();
                    mutated.insert("op".to_owned(), Value::Number(0.into()));
                    mutated.insert("t".to_owned(), Value::String("MESSAGE_UPDATE".to_owned()));
                    if let Some(s) = val.get("s").cloned() {
                        mutated.insert("s".to_owned(), s);
                    }
                    mutated.insert("d".to_owned(), Value::Object(update_d));
                    if let Ok(bytes) = serde_json::to_vec(&Value::Object(mutated)) {
                        return (true, bytes);
                    }
                }
                if suppressed {
                    return (false, Vec::new());
                }
            }
        }
        "MESSAGE_DELETE_BULK" => {
            if let Some(d) = d {
                let channel_id = d
                    .get("channel_id")
                    .and_then(snowflake_to_string)
                    .unwrap_or_default();
                let ids: Vec<String> = d
                    .get("ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(snowflake_to_string).collect())
                    .unwrap_or_default();
                let mut all_suppressed = !ids.is_empty();
                for id in ids {
                    let suppressed =
                        host::runtime().should_suppress_message_delete(&channel_id, &id);
                    if !suppressed {
                        all_suppressed = false;
                    }
                    host::runtime().broadcast_event(&PluginEvent::MessageDeleted {
                        id,
                        channel_id: channel_id.clone(),
                        suppressed,
                    });
                }
                if all_suppressed {
                    return (false, Vec::new());
                }
            }
        }
        _ => {}
    }

    (true, payload)
}

fn is_heartbeat_payload(opcode: u8, payload: &[u8]) -> bool {
    let val = if opcode == OP_BINARY {
        decode_etf(payload)
    } else {
        serde_json::from_slice::<Value>(payload).ok()
    };
    val.and_then(|v| v.get("op").and_then(|o| o.as_u64())) == Some(1)
}

fn zlib_sync_compress(comp: &mut Compress, input: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() + 64);
    let mut chunk = [0u8; 8192];
    let mut consumed = 0usize;

    while consumed < input.len() {
        let before_in = comp.total_in();
        let before_out = comp.total_out();
        let status = comp
            .compress(&input[consumed..], &mut chunk, FlushCompress::None)
            .map_err(|e| io::Error::other(format!("zlib compress: {e}")))?;
        consumed += (comp.total_in() - before_in) as usize;
        let written = (comp.total_out() - before_out) as usize;
        if written > 0 {
            out.extend_from_slice(&chunk[..written]);
        }
        if matches!(status, flate2::Status::StreamEnd) {
            break;
        }
    }

    loop {
        let before_out = comp.total_out();
        let _ = comp
            .compress(&[], &mut chunk, FlushCompress::Sync)
            .map_err(|e| io::Error::other(format!("zlib sync flush: {e}")))?;
        let written = (comp.total_out() - before_out) as usize;
        if written > 0 {
            out.extend_from_slice(&chunk[..written]);
        }
        if written < chunk.len() {
            break;
        }
    }

    Ok(out)
}

fn strip_compress_param(query: &str) -> String {
    query
        .split('&')
        .filter(|part| !part.is_empty() && !part.starts_with("compress="))
        .collect::<Vec<_>>()
        .join("&")
}

fn extract_ws_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("wss://")
        .or_else(|| url.strip_prefix("ws://"))?;
    let host = rest.split('/').next()?.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_owned())
    }
}

fn compute_ws_accept(key: &str) -> String {
    let mut sha1 = sha1_smol::Sha1::new();
    sha1.update(key.as_bytes());
    sha1.update(WS_GUID.as_bytes());
    BASE64.encode(sha1.digest().bytes())
}

fn generate_ws_key() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    BASE64.encode(nanos.to_le_bytes())
}

fn read_http_header_block<R: Read>(reader: &mut R) -> io::Result<String> {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while buf.len() < 16_384 {
        let n = reader.read(&mut byte)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF during WS handshake",
            ));
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            return Ok(String::from_utf8_lossy(&buf).into_owned());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "WS handshake headers too large",
    ))
}

fn is_timeout(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Incremental RFC 6455 WebSocket frame reader that reassembles fragmented messages cleanly
/// even when the underlying socket times out mid-frame.
struct FrameReader {
    buf: Vec<u8>,
    frag_opcode: Option<u8>,
    frag_payload: Vec<u8>,
}

impl FrameReader {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(8192),
            frag_opcode: None,
            frag_payload: Vec::new(),
        }
    }

    fn try_read_message<R: Read>(
        &mut self,
        reader: &mut R,
        expect_masked: bool,
    ) -> io::Result<Option<WsFrame>> {
        let mut tmp = [0u8; 16_384];
        match reader.read(&mut tmp) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "websocket peer closed",
                ));
            }
            Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
            Err(e) if is_timeout(&e) => {}
            Err(e) => return Err(e),
        }

        loop {
            let Some((fin, opcode, payload)) = self.pop_frame(expect_masked)? else {
                return Ok(None);
            };
            // Control frames (ping/pong/close) may be interleaved in fragmented messages.
            if opcode >= 0x8 {
                return Ok(Some(WsFrame { opcode, payload }));
            }
            if opcode == OP_CONTINUATION {
                self.frag_payload.extend_from_slice(&payload);
                if fin {
                    let op = self.frag_opcode.take().unwrap_or(OP_BINARY);
                    let full = std::mem::take(&mut self.frag_payload);
                    return Ok(Some(WsFrame {
                        opcode: op,
                        payload: full,
                    }));
                }
            } else if fin {
                return Ok(Some(WsFrame { opcode, payload }));
            } else {
                self.frag_opcode = Some(opcode);
                self.frag_payload = payload;
            }
        }
    }

    fn pop_frame(&mut self, expect_masked: bool) -> io::Result<Option<(bool, u8, Vec<u8>)>> {
        if self.buf.len() < 2 {
            return Ok(None);
        }
        let b0 = self.buf[0];
        let b1 = self.buf[1];
        let fin = (b0 & 0x80) != 0;
        let opcode = b0 & 0x0F;
        let masked = (b1 & 0x80) != 0;
        if expect_masked && !masked {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unmasked client WS frame",
            ));
        }

        let mut offset = 2usize;
        let payload_len: usize = match b1 & 0x7F {
            126 => {
                if self.buf.len() < offset + 2 {
                    return Ok(None);
                }
                let n = u16::from_be_bytes([self.buf[offset], self.buf[offset + 1]]) as usize;
                offset += 2;
                n
            }
            127 => {
                if self.buf.len() < offset + 8 {
                    return Ok(None);
                }
                let n = u64::from_be_bytes(self.buf[offset..offset + 8].try_into().unwrap())
                    as usize;
                offset += 8;
                n
            }
            n => n as usize,
        };

        let mask_key = if masked {
            if self.buf.len() < offset + 4 {
                return Ok(None);
            }
            let k = [
                self.buf[offset],
                self.buf[offset + 1],
                self.buf[offset + 2],
                self.buf[offset + 3],
            ];
            offset += 4;
            Some(k)
        } else {
            None
        };

        if self.buf.len() < offset + payload_len {
            return Ok(None);
        }

        let mut payload = self.buf[offset..offset + payload_len].to_vec();
        self.buf.drain(..offset + payload_len);

        if let Some(mask) = mask_key {
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[i & 3];
            }
        }

        Ok(Some((fin, opcode, payload)))
    }
}

fn write_ws_frame<W: Write>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
    mask: bool,
) -> io::Result<()> {
    let mut header = Vec::with_capacity(14);
    header.push(0x80 | (opcode & 0x0F));
    let mask_bit = if mask { 0x80 } else { 0x00 };
    if payload.len() < 126 {
        header.push(mask_bit | (payload.len() as u8));
    } else if payload.len() <= u16::MAX as usize {
        header.push(mask_bit | 126);
        header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        header.push(mask_bit | 127);
        header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }

    if mask {
        let key = [0x37u8, 0xFA, 0x21, 0x3D];
        header.extend_from_slice(&key);
        writer.write_all(&header)?;
        let mut masked = payload.to_vec();
        for (i, b) in masked.iter_mut().enumerate() {
            *b ^= key[i & 3];
        }
        writer.write_all(&masked)?;
    } else {
        writer.write_all(&header)?;
        writer.write_all(payload)?;
    }
    writer.flush()
}
