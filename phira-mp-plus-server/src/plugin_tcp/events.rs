//! Async TCP I/O tasks — connect, listen, accept loops, and read tasks.
//!
//! These functions perform the actual network I/O on behalf of the
//! PluginTcpActor, sending internal events back to it for state management.

use crate::plugin_tcp::quota::{
    MAX_RATE_BYTES_PER_SEC, MAX_READ_BUF_PER_CONNECTION, MAX_READ_BUF_PER_PLUGIN,
};
use crate::plugin_tcp::{
    lock, ConnectionMap, HandleReadBytesMap, PluginEventChannel, PluginTcpInternal, ReadBufMap,
};
use crate::server::accept::AcceptBackoff;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info, warn};

pub(crate) async fn tcp_connect(
    addr: &str,
    allow_private: bool,
    handle: u64,
    plugin_id: String,
    conn_map: ConnectionMap,
    read_buf_map: ReadBufMap,
    handle_read_bytes: HandleReadBytesMap,
    internal_tx: mpsc::Sender<PluginTcpInternal>,
    plugin_read_bytes: Arc<Mutex<HashMap<String, usize>>>,
    event_channel: Arc<PluginEventChannel>,
) -> Result<(mpsc::Sender<Vec<u8>>, oneshot::Sender<()>), String> {
    let targets = resolve_connect_targets(addr, allow_private).await?;
    let mut connected = None;
    let mut last_error = String::from("no usable address");
    for target in targets {
        match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            TcpStream::connect(target),
        )
        .await
        {
            Ok(Ok(stream)) => {
                connected = Some(stream);
                break;
            }
            Ok(Err(e)) => last_error = format!("{target}: {e}"),
            Err(_) => last_error = format!("{target}: timed out after 10s"),
        }
    }
    let stream = connected.ok_or_else(|| format!("TCP connect to {addr}: {last_error}"))?;

    let (data_tx, data_rx) = mpsc::channel::<Vec<u8>>(64);
    let (close_tx, close_rx) = oneshot::channel();
    lock(&conn_map).insert(handle, data_tx.clone());
    lock(&read_buf_map).insert(handle, Vec::new());

    let remote = addr.to_string();
    let cm = Arc::clone(&conn_map);
    let rbm = Arc::clone(&read_buf_map);
    let hrb = Arc::clone(&handle_read_bytes);
    let prb = Arc::clone(&plugin_read_bytes);
    tokio::spawn(async move {
        tcp_read_task(
            stream,
            handle,
            data_rx,
            close_rx,
            event_channel,
            remote,
            rbm,
            hrb,
            internal_tx,
            plugin_id,
            prb,
        )
        .await;
        lock(&cm).remove(&handle);
    });

    Ok((data_tx, close_tx))
}

/// Resolve a plugin connect target and, unless `allow_private`, refuse the
/// whole target if *any* DNS answer is loopback/private/link-local/reserved
/// (including the cloud metadata endpoint). Mixed public/private answers are a
/// rebinding signal, not a reason to connect to the "good" subset.
///
/// Pass 1 validates, pass 2 hands back the same addresses, so the checked
/// answer is the address actually connected to (no second lookup a rebinding
/// attacker could win).
async fn resolve_connect_targets(
    addr: &str,
    allow_private: bool,
) -> Result<Vec<std::net::SocketAddr>, String> {
    let resolved = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::lookup_host(addr),
    )
    .await
    .map_err(|_| format!("TCP connect to {addr}: DNS resolution timed out"))?
    .map_err(|e| format!("TCP connect to {addr}: DNS resolution failed: {e}"))?;
    let addresses: Vec<std::net::SocketAddr> = resolved.collect();
    validate_connect_targets(addr, addresses, allow_private)
}

/// Pure policy step, separated so mixed-answer behaviour is testable without
/// network access.
fn validate_connect_targets(
    addr: &str,
    addresses: Vec<std::net::SocketAddr>,
    allow_private: bool,
) -> Result<Vec<std::net::SocketAddr>, String> {
    if addresses.is_empty() {
        return Err(format!("TCP connect to {addr}: no addresses"));
    }
    if allow_private {
        return Ok(addresses);
    }
    if let Some(denied) = addresses
        .iter()
        .find(|address| crate::wasm_host_helpers::is_disallowed_plugin_ip(address.ip()))
    {
        return Err(format!(
            "TCP connect to {addr}: target resolves to a private or reserved address ({})",
            denied.ip()
        ));
    }
    Ok(addresses)
}

pub(crate) async fn tcp_listen(
    addr: &str,
    listener_handle: u64,
    internal_tx: mpsc::Sender<PluginTcpInternal>,
    read_buf_map: ReadBufMap,
    handle_read_bytes: HandleReadBytesMap,
    plugin_read_bytes: Arc<Mutex<HashMap<String, usize>>>,
    event_channel: Arc<PluginEventChannel>,
) -> Result<oneshot::Sender<()>, String> {
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("TCP bind {addr}: {e}"))?;

    let (close_tx, close_rx) = oneshot::channel();
    let accept_loop = tcp_accept_loop(
        listener,
        listener_handle,
        internal_tx,
        close_rx,
        read_buf_map,
        handle_read_bytes,
        plugin_read_bytes,
        event_channel,
    );
    crate::supervisor_actor::spawn_with_order(
        format!("plugin-tcp-accept-{listener_handle}"),
        crate::supervisor_actor::ShutdownOrder::Listeners,
        accept_loop,
    );
    Ok(close_tx)
}

async fn tcp_accept_loop(
    listener: TcpListener,
    listener_handle: u64,
    internal_tx: mpsc::Sender<PluginTcpInternal>,
    mut close_rx: oneshot::Receiver<()>,
    read_buf_map: ReadBufMap,
    handle_read_bytes: HandleReadBytesMap,
    plugin_read_bytes: Arc<Mutex<HashMap<String, usize>>>,
    event_channel: Arc<PluginEventChannel>,
) {
    let mut next_conn: u64 = 1;
    let mut accept_backoff = AcceptBackoff::new();
    loop {
        tokio::select! {
            accept = listener.accept() => {
                match accept {
                    Ok((stream, addr)) => {
                        accept_backoff.record_success();
                        let peer = addr.to_string();
                        let conn_handle = (listener_handle << 32) | next_conn;
                        next_conn += 1;
                        let rbm = Arc::clone(&read_buf_map);
                        let itx = internal_tx.clone();
                        let prb = Arc::clone(&plugin_read_bytes);
                        let peer_for_msg = peer.clone();
                        let hrb = Arc::clone(&handle_read_bytes);
                        let ch = Arc::clone(&event_channel);
                        tokio::spawn(async move {
                            let (data_tx, data_rx) = mpsc::channel::<Vec<u8>>(64);
                            let (close_tx, close_rx) = oneshot::channel::<()>();
                            let (plugin_id_tx, plugin_id_rx) = oneshot::channel::<String>();
                            let _ = itx.send(PluginTcpInternal::Accepted {
                                listener_handle,
                                conn_handle,
                                remote_addr: peer_for_msg,
                                data_tx,
                                close_tx,
                                plugin_id_tx,
                            }).await;
                            let plugin_id = plugin_id_rx.await.unwrap_or_default();
                            if plugin_id.is_empty() {
                                // Quota exceeded or other rejection — drop the connection immediately
                                return;
                            }
                            tcp_read_task(stream, conn_handle, data_rx, close_rx, ch, peer, rbm, hrb, itx, plugin_id, prb).await;
                        });
                    }
                    Err(e) => {
                        if let Some(pause) = accept_backoff.record_failure(&e) {
                            if pause.log {
                                warn!(
                                    error = %e,
                                    retry_delay_ms = pause.delay.as_millis(),
                                    "plugin tcp accept failed: resources exhausted; backing off"
                                );
                            }
                            tokio::select! {
                                _ = tokio::time::sleep(pause.delay) => {}
                                _ = &mut close_rx => {
                                    info!(%listener_handle, "tcp listener shutting down");
                                    break;
                                }
                            }
                        } else {
                            error!(error = %e, "accept failed");
                        }
                    }
                }
            }
            _ = &mut close_rx => {
                info!(%listener_handle, "tcp listener shutting down");
                break;
            }
        }
    }
}

async fn tcp_read_task(
    stream: TcpStream,
    handle: u64,
    mut data_rx: mpsc::Receiver<Vec<u8>>,
    mut close_rx: oneshot::Receiver<()>,
    event_channel: Arc<PluginEventChannel>,
    remote_addr: String,
    read_buf_map: ReadBufMap,
    handle_read_bytes: HandleReadBytesMap,
    internal_tx: mpsc::Sender<PluginTcpInternal>,
    plugin_id: String,
    plugin_read_bytes: Arc<Mutex<HashMap<String, usize>>>,
) {
    use tokio::io::AsyncWriteExt;

    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut buf = vec![0u8; 8192];

    // Per-connection read rate limit (token bucket).  A fast remote cannot
    // flood the plugin beyond this sustained rate; bursts up to the full
    // bucket are allowed (per-connection rate).
    let rate_bytes_per_sec = MAX_RATE_BYTES_PER_SEC as f64;
    let mut tokens = rate_bytes_per_sec;
    let mut last_refill = std::time::Instant::now();

    loop {
        tokio::select! {
            data = data_rx.recv() => {
                match data {
                    Some(bytes) => {
                        if let Err(e) = writer.write_all(&bytes).await {
                            let _outcome = event_channel.push("tcp:error".into(), serde_json::json!({
                                "handle": handle, "plugin_id": &plugin_id,
                                "error": format!("write: {e}"),
                            }));
                            // Complete the lifecycle (error → disconnect) so the
                            // actor reclaims state and the per-connection
                            // mailbox is removed. Even when the
                            // error event itself overflowed, the disconnect
                            // attempt still drives cleanup.
                            if (internal_tx.send(PluginTcpInternal::Disconnected {
                                handle,
                                plugin_id: plugin_id.clone(),
                                remote_addr: remote_addr.clone(),
                            }).await).is_err() {
                                // Actor gone; nothing more to do.
                            }
                            break;
                        }
                    }
                    None => break,
                }
            }
            result = reader.read(&mut buf) => {
                match result {
                    Ok(0) => {
                        // Tell the actor to handle disconnect — actor is the
                        // sole publisher of plugin events and owns cleanup.
                        if (internal_tx.send(PluginTcpInternal::Disconnected {
                            handle,
                            plugin_id: plugin_id.clone(),
                            remote_addr: remote_addr.clone(),
                        }).await).is_err() {
                            // Actor gone; nothing more to do.
                        }
                        break;
                    }
                    Ok(n) => {
                        // Per-connection rate limit: consume tokens and sleep to
                        // refill if the sustained rate is exceeded.  This
                        // throttles a fast remote without dropping data.
                        let now = std::time::Instant::now();
                        let elapsed = now.duration_since(last_refill).as_secs_f64();
                        tokens = (tokens + elapsed * rate_bytes_per_sec)
                            .min(rate_bytes_per_sec);
                        last_refill = now;
                        if tokens < n as f64 {
                            let deficit = (n as f64 - tokens) / rate_bytes_per_sec;
                            if deficit > 0.0 {
                                tokio::time::sleep(std::time::Duration::from_secs_f64(deficit))
                                    .await;
                            }
                            tokens = 0.0;
                        } else {
                            tokens -= n as f64;
                        }

                        // Buffer for pull-based recv(), with read buffer limits.
                        // Event delivery goes through a per-plugin bounded queue
                        // (channel), so backpressure is never applied here.
                        let mut rbm = lock(&read_buf_map);
                        let entry = rbm.entry(handle).or_default();

                        // Per-connection limit: drop oldest data if at limit
                        if entry.len() + n > MAX_READ_BUF_PER_CONNECTION {
                            let excess = entry.len() + n - MAX_READ_BUF_PER_CONNECTION;
                            let drain_end = entry.len().min(excess);
                            entry.drain(..drain_end);
                            // Track dropped bytes per-handle and per-plugin
                            if !plugin_id.is_empty() && drain_end > 0 {
                                let mut hrb = lock(&handle_read_bytes);
                                if let Some(v) = hrb.get_mut(&handle) {
                                    *v = v.saturating_sub(drain_end);
                                    if *v == 0 { hrb.remove(&handle); }
                                }
                                drop(hrb);
                                let mut prb = lock(&plugin_read_bytes);
                                if let Some(total) = prb.get_mut(&plugin_id) {
                                    *total = total.saturating_sub(drain_end);
                                    if *total == 0 { prb.remove(&plugin_id); }
                                }
                            }
                        }

                        // Per-plugin limit: cap how much we add
                        let room = MAX_READ_BUF_PER_CONNECTION.saturating_sub(entry.len());
                        let to_buffer = n.min(room);
                        let actually_buffered = if !plugin_id.is_empty() && to_buffer > 0 {
                            let plugin_total = {
                                let prb = lock(&plugin_read_bytes);
                                prb.get(&plugin_id).copied().unwrap_or(0)
                            };
                            let plugin_room = MAX_READ_BUF_PER_PLUGIN.saturating_sub(plugin_total);
                            to_buffer.min(plugin_room)
                        } else {
                            to_buffer
                        };

                        if actually_buffered > 0 {
                            entry.extend_from_slice(&buf[..actually_buffered]);
                            if !plugin_id.is_empty() {
                                let mut hrb = lock(&handle_read_bytes);
                                *hrb.entry(handle).or_insert(0) += actually_buffered;
                                drop(hrb);
                                let mut prb = lock(&plugin_read_bytes);
                                *prb.entry(plugin_id.clone()).or_insert(0) += actually_buffered;
                            }
                        }
                        drop(rbm);

                        event_channel.push("tcp:receive".into(), serde_json::json!({
                            "handle": handle, "plugin_id": &plugin_id,
                            "bytes_hex": crate::plugin_tcp::encode_hex(&buf[..n]),
                            "raw_len": n,
                        }));
                    }
                    Err(_e) => {
                        if (internal_tx.send(PluginTcpInternal::Disconnected {
                            handle,
                            plugin_id: plugin_id.clone(),
                            remote_addr: remote_addr.clone(),
                        }).await).is_err() {
                            // Actor gone; nothing more to do.
                        }
                        break;
                    }
                }
            }
            _ = &mut close_rx => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_connect_targets;

    #[tokio::test]
    async fn rejects_private_loopback_and_metadata_targets() {
        for addr in [
            "127.0.0.1:9",
            "10.1.2.3:9",
            "172.16.0.1:9",
            "192.168.1.1:9",
            "169.254.169.254:80",
            "0.0.0.0:9",
            "[::1]:9",
        ] {
            let error = resolve_connect_targets(addr, false)
                .await
                .expect_err("private target must be refused");
            assert!(
                error.contains("private or reserved"),
                "{addr} produced {error}"
            );
        }
    }

    #[test]
    fn mixed_public_and_private_answers_fail_closed() {
        let mixed = vec![
            "93.184.216.34:443".parse().unwrap(),
            "10.0.0.7:443".parse().unwrap(),
        ];
        let error = super::validate_connect_targets("mixed.example:443", mixed, false)
            .expect_err("a mixed answer must be refused entirely");
        assert!(error.contains("private or reserved"), "{error}");
    }

    #[test]
    fn public_answers_are_returned_unchanged() {
        let public = vec!["93.184.216.34:443".parse().unwrap()];
        let accepted = super::validate_connect_targets("example.com:443", public.clone(), false)
            .expect("public answers are allowed");
        assert_eq!(accepted, public);
    }

    #[tokio::test]
    async fn private_targets_are_allowed_only_when_opted_in() {
        let addresses = resolve_connect_targets("127.0.0.1:9", true)
            .await
            .expect("opt-in allows loopback");
        assert!(!addresses.is_empty());
        assert!(addresses.iter().all(|address| address.ip().is_loopback()));
    }
}
