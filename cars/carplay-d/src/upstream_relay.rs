//! Step 2B: LAN Upstream Wireless Receiver Bridge (`TesAir` / `AutoPlay` / `DashPlay` / `PlayPort`).
//!
//! Connects from Tesla's host netns (`wlan0`) to a user-specified LAN receiver WebSocket
//! (bypassing Tesla Chromium's `192.168.x.x` private-IP block and TLS/HTTPS requirement),
//! relaying video frames into our local `WebCodecsMediaSink` (`127.0.0.1:49530` inside `chromium` netns)
//! and forwarding touch/control JSON messages back upstream.

use std::sync::Arc;
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use parking_lot::RwLock;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as TungMsg;

use crate::media_ws::{WS_TAG_VIDEO_FRAME, WebCodecsMediaSink, inspect_annex_b};

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct UpstreamRelayStatus {
    pub active: bool,
    pub connected: bool,
    pub url: String,
    pub last_error: Option<String>,
    pub rx_frames: u64,
}

pub struct UpstreamRelay {
    status: Arc<RwLock<UpstreamRelayStatus>>,
    ctrl_tx: parking_lot::Mutex<Option<mpsc::Sender<String>>>,
    task: parking_lot::Mutex<Option<tokio::task::AbortHandle>>,
}

impl UpstreamRelay {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            status: Arc::new(RwLock::new(UpstreamRelayStatus::default())),
            ctrl_tx: parking_lot::Mutex::new(None),
            task: parking_lot::Mutex::new(None),
        })
    }

    pub fn status(&self) -> UpstreamRelayStatus {
        self.status.read().clone()
    }

    pub fn stop(&self) {
        if let Some(h) = self.task.lock().take() {
            h.abort();
        }
        *self.ctrl_tx.lock() = None;
        let mut st = self.status.write();
        st.active = false;
        st.connected = false;
    }

    pub fn send_control_json(&self, text: String) {
        if let Some(tx) = self.ctrl_tx.lock().as_ref() {
            let _ = tx.try_send(text);
        }
    }

    pub fn start(self: &Arc<Self>, url: String, sink: Arc<WebCodecsMediaSink>) {
        self.stop();
        let trimmed = url.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let (tx, mut rx) = mpsc::channel::<String>(128);
        *self.ctrl_tx.lock() = Some(tx);
        {
            let mut st = self.status.write();
            st.active = true;
            st.connected = false;
            st.url = trimmed.clone();
            st.last_error = None;
            st.rx_frames = 0;
        }

        let status = self.status.clone();
        let handle = tokio::spawn(async move {
            loop {
                match tokio_tungstenite::connect_async(&trimmed).await {
                    Ok((ws_stream, _)) => {
                        {
                            let mut st = status.write();
                            st.connected = true;
                            st.last_error = None;
                        }
                        tracing::info!("[lan-relay] connected upstream {trimmed}");
                        let (mut write, mut read) = ws_stream.split();
                        loop {
                            tokio::select! {
                                Some(ctrl) = rx.recv() => {
                                    if write.send(TungMsg::Text(ctrl.into())).await.is_err() {
                                        break;
                                    }
                                }
                                msg = read.next() => {
                                    match msg {
                                        Some(Ok(TungMsg::Binary(bin))) => {
                                            if let Some(pkt) = normalize_upstream_video(&bin) {
                                                sink.push_relay_packet(pkt);
                                                status.write().rx_frames += 1;
                                            }
                                        }
                                        Some(Ok(TungMsg::Close(_))) | None => break,
                                        Some(Err(e)) => {
                                            status.write().last_error = Some(format!("上游连接中断: {e}"));
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        status.write().connected = false;
                        sink.clear_stream();
                    }
                    Err(e) => {
                        let mut st = status.write();
                        st.connected = false;
                        st.last_error = Some(format!("连接 {trimmed} 失败: {e}"));
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        *self.task.lock() = Some(handle.abort_handle());
    }
}

/// Normalizes either native PlaidBox binary frames (`0x01`/`0x02`) or raw Annex-B frames
/// emitted by third-party DashPlay/PlayPort WebSocket servers.
fn normalize_upstream_video(raw: &[u8]) -> Option<Bytes> {
    if raw.len() < 4 {
        return None;
    }
    // Already in PlaidBox format?
    if raw[0] == 0x01 || (raw[0] == WS_TAG_VIDEO_FRAME && raw.len() > 14 && raw[10] == 0 && raw[11] == 0) {
        return Some(Bytes::copy_from_slice(raw));
    }
    // Raw Annex-B payload
    if (raw[0] == 0 && raw[1] == 0 && raw[2] == 0 && raw[3] == 1)
        || (raw[0] == 0 && raw[1] == 0 && raw[2] == 1)
    {
        let (is_idr, _) = inspect_annex_b(raw, false);
        let mut b = BytesMut::with_capacity(10 + raw.len());
        b.put_u8(WS_TAG_VIDEO_FRAME);
        b.put_u8(if is_idr { 0x01 } else { 0x00 });
        b.put_u64(0);
        b.extend_from_slice(raw);
        return Some(b.freeze());
    }
    None
}
