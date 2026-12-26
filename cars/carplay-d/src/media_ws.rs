//! Zero-copy Annex-B WebCodecs MediaSink & WebSocket broadcaster.
//!
//! `cars-airplay` `ScreenStream` delivers Annex-B (`00 00 00 01`) frames to `MediaSink::on_video_frame`,
//! while `on_video_config` provides the raw `avcC`/`hvcC` configuration box (or Annex-B SPS/PPS).
//! We extract Annex-B SPS/PPS from `avcC`/`hvcC` and ensure every IDR keyframe begins with SPS+PPS
//! so Chromium WebCodecs `VideoDecoder` (configured in Annex-B mode without `description`) decodes
//! cleanly on the very first keyframe and recovers instantly on reconnect or D-gear fallback.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytes::{BufMut, Bytes, BytesMut};
use cars_airplay::{AudioCodecKind, AudioFormat, AudioStreamId, MediaSink, VideoCodec};
use std::collections::HashMap;
use crate::pcm_decoders::{audio_payload, pcm_decoder};

struct Playback {
    decoder: Box<dyn crate::PcmDecoder>,
    seq: Option<u16>,
}
fn track(id: &AudioStreamId)->u8 {
    match id.audio_type.as_str() {
        "media"=>1, "alert"=>2, "speechrecognition"=>3, "telephony"=>4, _=>0,
    }
}
use parking_lot::{Mutex, RwLock};
use tokio::sync::broadcast;

pub const WS_TAG_CODEC_CONFIG: u8 = 0x01;
pub const WS_TAG_VIDEO_FRAME: u8 = 0x02;

#[derive(Clone, Debug)]
pub struct CachedCodec {
    pub codec: VideoCodec,
    pub codec_string: String,
    pub annex_b_param_sets: Vec<u8>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct VideoStatsSnapshot {
    pub stream_active: bool,
    pub codec: String,
    pub frames_total: u64,
    pub keyframes_total: u64,
    pub last_frame_bytes: usize,
    pub has_cached_idr: bool,
}

// The WebApp echoes this stream id after drawImage, not when the packet arrives.
// Tag 3 is out of band: existing codec and frame headers stay byte-for-byte intact.
#[derive(Default, serde::Serialize)]
struct Screen {
    id: u32,
    drawn: bool,
    view_area: Option<[u16; 6]>,
    received: u64,
    pts_intervals: u64,
    pts_us: u64,
    pts_resets: u64,
    late_gaps: u64,
    #[serde(skip)] last_pts: u64,
    #[serde(skip)] last_rx: u64,
    #[serde(skip)] diagnostic: Option<cars_core::Diag>,
}

impl Screen {
    fn sample(&mut self, pts: u64, rx: u64) {
        if self.last_rx != 0 && rx.saturating_sub(self.last_rx) > 100_000_000 {
            self.late_gaps += 1;
        }
        if self.received != 0 {
            if self.last_pts != 0 && pts > self.last_pts {
                self.pts_us += (pts - self.last_pts) / 1_000;
                self.pts_intervals += 1;
            } else {
                self.pts_resets += 1;
            }
        }
        self.received += 1;
        self.last_pts = pts;
        self.last_rx = rx;
    }

    fn marker(&self) -> Bytes {
        let mut msg = BytesMut::with_capacity(5);
        msg.put_u8(3);
        msg.put_u32(self.id);
        msg.freeze()
    }
}

pub struct WebCodecsMediaSink {
    pub cabin: Arc<crate::cabin::Cabin>,
    screen: Mutex<Screen>,
    audio: Mutex<HashMap<AudioStreamId,Playback>>,
    pcm_frames: AtomicU64,
    audio_errors: AtomicU64,
    ducked: AtomicBool,
    codec_state: RwLock<CachedCodec>,
    cached_idr: Mutex<Option<Bytes>>,
    recovery_cb: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    stream_active: AtomicBool,
    frames_total: AtomicU64,
    keyframes_total: AtomicU64,
    last_frame_bytes: AtomicU64,
    tx: broadcast::Sender<Bytes>,
}

impl WebCodecsMediaSink {
    pub fn audio_stats(&self) -> serde_json::Value {
        serde_json::json!({"streams": self.audio.lock().len(), "pcm_blocks":self.pcm_frames.load(Ordering::Relaxed),
            "errors":self.audio_errors.load(Ordering::Relaxed)})
    }
    pub fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(96);
        Arc::new(Self {
            cabin: crate::cabin::Cabin::new(),
            screen: Mutex::new(Screen::default()),
            audio: Mutex::new(HashMap::new()),
            pcm_frames: AtomicU64::new(0),
            audio_errors: AtomicU64::new(0),
            ducked: AtomicBool::new(false),
            codec_state: RwLock::new(CachedCodec {
                codec: VideoCodec::H264,
                codec_string: "avc1.64002a".to_owned(),
                annex_b_param_sets: Vec::new(),
            }),
            cached_idr: Mutex::new(None),
            recovery_cb: Mutex::new(None),
            stream_active: AtomicBool::new(false),
            frames_total: AtomicU64::new(0),
            keyframes_total: AtomicU64::new(0),
            last_frame_bytes: AtomicU64::new(0),
            tx,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Bytes> {
        self.tx.subscribe()
    }

    pub fn screen_marker(&self) -> Bytes {
        self.screen.lock().marker()
    }

    pub fn area_packet(&self) -> Bytes {
        let s = self.screen.lock();
        let mut msg = BytesMut::with_capacity(17);
        msg.put_u8(6);
        msg.put_u32(s.id);
        for value in s.view_area.unwrap_or_default() { msg.put_u16(value); }
        msg.freeze()
    }

    pub fn screen_stats(&self) -> serde_json::Value {
        serde_json::json!(&*self.screen.lock())
    }

    pub fn has_drawn(&self,id:u32)->bool {
        let s=self.screen.lock();
        id!=0 && s.id==id && s.drawn && self.stream_active.load(Ordering::Acquire)
    }

    pub fn frame_drawn(&self, id: u32) {
        let cb = {
            let mut screen = self.screen.lock();
            if id != screen.id || screen.received == 0 || screen.drawn
                || !self.stream_active.load(Ordering::Acquire) { return; }
            let Some(cb) = screen.diagnostic.take() else { return; };
            screen.drawn = true;
            cb
        };
        cb("first frame rendered");
    }

    pub fn codec_packet(&self) -> Bytes {
        let cs = self.codec_state.read();
        build_codec_packet(cs.codec, &cs.codec_string)
    }

    pub fn cached_idr_packet(&self) -> Option<Bytes> {
        self.cached_idr.lock().clone()
    }

    pub fn request_keyframe(&self) {
        if let Some(cb) = self.recovery_cb.lock().clone() {
            cb();
        }
    }

    /// Push a raw frame packet directly (used by LAN upstream relay bridge).
    pub fn push_relay_packet(&self, packet: Bytes) {
        if packet.first() == Some(&WS_TAG_VIDEO_FRAME) {
            self.stream_active.store(true, Ordering::Release);
            self.frames_total.fetch_add(1, Ordering::Relaxed);
            self.last_frame_bytes.store(packet.len() as u64, Ordering::Relaxed);
            let is_idr = packet.get(1).copied().unwrap_or(0) & 0x01 != 0;
            if is_idr {
                self.keyframes_total.fetch_add(1, Ordering::Relaxed);
                *self.cached_idr.lock() = Some(packet.clone());
            }
        }
        let _ = self.tx.send(packet);
    }

    pub fn clear_stream(&self) {
        self.stream_active.store(false, Ordering::Release);
        *self.cached_idr.lock() = None;
    }

    pub fn stats(&self) -> VideoStatsSnapshot {
        let cs = self.codec_state.read();
        VideoStatsSnapshot {
            stream_active: self.stream_active.load(Ordering::Acquire),
            codec: cs.codec_string.clone(),
            frames_total: self.frames_total.load(Ordering::Relaxed),
            keyframes_total: self.keyframes_total.load(Ordering::Relaxed),
            last_frame_bytes: self.last_frame_bytes.load(Ordering::Relaxed) as usize,
            has_cached_idr: self.cached_idr.lock().is_some(),
        }
    }
}

impl MediaSink for WebCodecsMediaSink {
    fn on_microphone_started(&self,id:&AudioStreamId,config:&cars_airplay::MicrophoneConfig,uplink:&cars_airplay::MicrophoneUplink) {
        self.cabin.open_mic(id,config,uplink);
    }
    fn on_microphone_stopped(&self,id:&AudioStreamId){ self.cabin.close_mic(id); }
    fn on_audio_started(&self,id:&AudioStreamId,f:&AudioFormat,_:u32) {
        if !(100..=102).contains(&id.stream_type) || !(1..=2).contains(&f.channels) || !(8000..=48000).contains(&f.sample_rate) {return;}
        match pcm_decoder(f) {
            Ok(decoder) => {
                self.audio.lock().insert(id.clone(),Playback{decoder,seq:None});
                tracing::info!("CarPlay audio type={} codec={:?} rate={} channels={}",id.stream_type,f.codec,f.sample_rate,f.channels);
            }
            Err(e) => {self.audio_errors.fetch_add(1,Ordering::Relaxed);tracing::warn!("Audio decoder: {e}");}
        }
    }
    fn on_audio_rtp(&self,id:&AudioStreamId,f:&AudioFormat,rtp:&[u8],_:u32) {
        let body=audio_payload(rtp,f.codec);
        if body.is_empty(){return;}
        let seq=u16::from_be_bytes([rtp[2],rtp[3]]);
        let mut tracks=self.audio.lock();
        let Some(t)=tracks.get_mut(id) else {return};
        if t.seq==Some(seq){return;}
        t.seq=Some(seq);
        let au;
        let payload=if f.codec==AudioCodecKind::AacLc && body.starts_with(&[0,16]) {
            au=crate::codec_support::aac_access_unit(body);
            if au.is_empty(){body}else{&au}
        }else{body};
        let samples=match t.decoder.decode(payload) {
            Ok(v) if !v.is_empty()=>v,
            Ok(_)=>return,
            Err(_)=>{self.audio_errors.fetch_add(1,Ordering::Relaxed);return;}
        };
        drop(tracks);
        self.pcm_frames.fetch_add(1,Ordering::Relaxed);
        let media=track(id)==1||id.stream_type==102;
        if self.cabin.output(id,media,&samples,f,self.ducked.load(Ordering::Relaxed)) {return;}
        let mut msg=BytesMut::with_capacity(8+samples.len()*2);
        msg.put_u8(4);msg.put_u8(id.stream_type as u8);
        msg.put_u8(track(id) | (u8::from(self.ducked.load(Ordering::Relaxed))<<7));
        msg.put_u8(f.channels as u8);msg.put_u32(f.sample_rate);
        for v in samples {msg.put_i16_le(v);}
        let _=self.tx.send(msg.freeze());
    }
    fn on_audio_stopped(&self,id:&AudioStreamId) {
        self.cabin.stop_output(id);
        if self.audio.lock().remove(id).is_some() {
            let _=self.tx.send(Bytes::from(vec![5,id.stream_type as u8,track(id)]));
        }
    }
    fn on_audio_duck(&self,ducked:bool,_:&cars_plist::Dict) {
        self.ducked.store(ducked,Ordering::Relaxed);
    }

    fn on_video_codec(&self, stream_type: i32, codec: VideoCodec) {
        if stream_type != 110 {
            return;
        }
        let mut cs = self.codec_state.write();
        cs.codec = codec;
        cs.codec_string = match codec {
            VideoCodec::H264 => "avc1.64002a".to_owned(),
            VideoCodec::H265 => "hvc1.1.6.L120.B0".to_owned(),
        };
        let pkt = build_codec_packet(cs.codec, &cs.codec_string);
        drop(cs);
        let _ = self.tx.send(pkt);
    }

    fn on_video_view_area(&self, stream_type: i32, area: Option<[u16; 6]>) {
        if stream_type != 110 { return; }
        let mut s = self.screen.lock();
        if s.view_area == area { return; }
        s.view_area = area;
        *self.cached_idr.lock() = None;
        tracing::info!("CarPlay viewArea stream={} geometry={area:?}", s.id);
        drop(s);
        let _ = self.tx.send(self.area_packet());
    }

    fn on_video_config(&self, stream_type: i32, codec_data: &[u8]) {
        if stream_type != 110 || codec_data.is_empty() {
            return;
        }
        let mut cs = self.codec_state.write();
        match cs.codec {
            VideoCodec::H264 => {
                if let Some((codec_str, param_sets)) = parse_avcc_to_annex_b(codec_data) {
                    cs.codec_string = codec_str;
                    cs.annex_b_param_sets = param_sets;
                } else if starts_with_annex_b(codec_data) {
                    cs.annex_b_param_sets = codec_data.to_vec();
                }
            }
            VideoCodec::H265 => {
                if let Some((codec_str, param_sets)) = parse_hvcc_to_annex_b(codec_data) {
                    cs.codec_string = codec_str;
                    cs.annex_b_param_sets = param_sets;
                } else if starts_with_annex_b(codec_data) {
                    cs.annex_b_param_sets = codec_data.to_vec();
                }
            }
        }
        let pkt = build_codec_packet(cs.codec, &cs.codec_string);
        drop(cs);
        let _ = self.tx.send(pkt);
    }

    fn on_video_frame(&self, stream_type: i32, annex_b: Vec<u8>, sender_nanos: u64, arrival_nanos: u64) {
        if stream_type != 110 || annex_b.is_empty() {
            return;
        }
        let (codec, param_sets) = {
            let cs = self.codec_state.read();
            (cs.codec, cs.annex_b_param_sets.clone())
        };
        let is_hevc = codec == VideoCodec::H265;
        let (is_idr, has_sps) = inspect_annex_b(&annex_b, is_hevc);

        self.screen.lock().sample(sender_nanos, arrival_nanos);
        let pts_us = sender_nanos / 1_000;
        let flags: u8 = (if is_idr { 0x01 } else { 0 }) | (if is_hevc { 0x02 } else { 0 });

        let extra = if is_idr && !has_sps && !param_sets.is_empty() {
            param_sets.len()
        } else {
            0
        };
        let mut buf = BytesMut::with_capacity(10 + extra + annex_b.len());
        buf.put_u8(WS_TAG_VIDEO_FRAME);
        buf.put_u8(flags);
        buf.put_u64(pts_us);
        if extra > 0 {
            buf.extend_from_slice(&param_sets);
        }
        buf.extend_from_slice(&annex_b);
        let packet = buf.freeze();

        self.stream_active.store(true, Ordering::Release);
        self.frames_total.fetch_add(1, Ordering::Relaxed);
        self.last_frame_bytes.store(packet.len() as u64, Ordering::Relaxed);
        if is_idr {
            self.keyframes_total.fetch_add(1, Ordering::Relaxed);
            *self.cached_idr.lock() = Some(packet.clone());
        }
        let _ = self.tx.send(packet);
    }

    fn set_video_diagnostic_handler(&self, stream_type: i32, diagnostic: Option<cars_core::Diag>) {
        if stream_type != 110 { return; }
        let mut screen = self.screen.lock();
        if diagnostic.is_none() {
            screen.diagnostic = None;
            return;
        }
        *self.cached_idr.lock() = None;
        *screen = Screen { id: screen.id.wrapping_add(1).max(1), diagnostic, ..Screen::default() };
        let _ = self.tx.send(screen.marker());
    }

    fn set_video_recovery_handler(&self, stream_type: i32, handler: Option<Arc<dyn Fn() + Send + Sync>>) {
        if stream_type != 110 {
            return;
        }
        *self.recovery_cb.lock() = handler;
    }

    fn on_screen_stream_active(&self, stream_type: i32, active: bool) {
        if stream_type != 110 {
            return;
        }
        self.stream_active.store(active, Ordering::Release);
        if !active {
            self.screen.lock().diagnostic = None;
            *self.cached_idr.lock() = None;
        }
    }
}

fn build_codec_packet(codec: VideoCodec, codec_str: &str) -> Bytes {
    let raw = codec_str.as_bytes();
    let mut b = BytesMut::with_capacity(3 + raw.len());
    b.put_u8(WS_TAG_CODEC_CONFIG);
    b.put_u8(if codec == VideoCodec::H265 { 1 } else { 0 });
    b.put_u8(raw.len().min(255) as u8);
    b.extend_from_slice(&raw[..raw.len().min(255)]);
    b.freeze()
}

fn starts_with_annex_b(data: &[u8]) -> bool {
    (data.len() >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1)
        || (data.len() >= 3 && data[0] == 0 && data[1] == 0 && data[2] == 1)
}

/// Parses an ISO BMFF `avcC` decoder configuration record into `(codec_string, annex_b_sps_pps)`.
pub fn parse_avcc_to_annex_b(data: &[u8]) -> Option<(String, Vec<u8>)> {
    if data.len() < 7 || data[0] != 1 {
        return None;
    }
    let codec_str = format!("avc1.{:02x}{:02x}{:02x}", data[1], data[2], data[3]);
    let mut out = Vec::new();
    let num_sps = (data[5] & 0x1f) as usize;
    let mut pos = 6;
    for _ in 0..num_sps {
        if pos + 2 > data.len() {
            return None;
        }
        let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if pos + len > data.len() {
            return None;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len;
    }
    if pos < data.len() {
        let num_pps = data[pos] as usize;
        pos += 1;
        for _ in 0..num_pps {
            if pos + 2 > data.len() {
                break;
            }
            let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if pos + len > data.len() {
                break;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&data[pos..pos + len]);
            pos += len;
        }
    }
    Some((codec_str, out))
}

/// Parses an ISO BMFF `hvcC` configuration record into `(codec_string, annex_b_vps_sps_pps)`.
pub fn parse_hvcc_to_annex_b(data: &[u8]) -> Option<(String, Vec<u8>)> {
    if data.len() < 23 || data[0] != 1 {
        return None;
    }
    let profile_idc = data[1] & 0x1f;
    let level_idc = data[12];
    let codec_str = format!("hvc1.{profile_idc}.6.L{level_idc}.B0");
    let num_arrays = data[22] as usize;
    let mut pos = 23;
    let mut out = Vec::new();
    for _ in 0..num_arrays {
        if pos + 3 > data.len() {
            break;
        }
        let _nalu_type = data[pos] & 0x3f;
        let num_nalus = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
        pos += 3;
        for _ in 0..num_nalus {
            if pos + 2 > data.len() {
                break;
            }
            let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if pos + len > data.len() {
                break;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&data[pos..pos + len]);
            pos += len;
        }
    }
    Some((codec_str, out))
}

/// Inspects an Annex-B buffer for IDR slice and SPS presence.
pub fn inspect_annex_b(data: &[u8], is_hevc: bool) -> (bool, bool) {
    let mut is_idr = false;
    let mut has_sps = false;
    let mut i = 0;
    while i + 3 < data.len() {
        let header_pos = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            Some(i + 3)
        } else if i + 4 < data.len() && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            Some(i + 4)
        } else {
            None
        };
        if let Some(hp) = header_pos {
            if hp < data.len() {
                let b = data[hp];
                if is_hevc {
                    let ntype = (b >> 1) & 0x3f;
                    if (16..=21).contains(&ntype) {
                        is_idr = true;
                    } else if ntype == 33 {
                        has_sps = true;
                    }
                } else {
                    let ntype = b & 0x1f;
                    if ntype == 5 {
                        is_idr = true;
                    } else if ntype == 7 {
                        has_sps = true;
                    }
                }
            }
            i = hp;
        } else {
            i += 1;
        }
    }
    (is_idr, has_sps)
}

#[cfg(test)]
mod view_tests {
    use super::*;
    use cars_airplay::screen_stream::ScreenCodec;

    fn config(w: f32) -> [u8; 128] {
        let mut h = [0; 128];
        h[4] = 1;
        for (i,v) in [(16,1770f32), (20,1040.), (40,w), (44,1040.)] {
            h[i..i+4].copy_from_slice(&v.to_le_bytes());
        }
        h
    }

    #[test]
    fn config_rect_rejects_bad_or_non_display_headers() {
        let mut h = config(1180.);
        assert_eq!(ScreenCodec::view_area(&h), Some([1770,1040,0,0,1180,1040]));
        for width in [0.,-1.,f32::NAN,f32::INFINITY,70000.] {
            assert_eq!(ScreenCodec::view_area(&config(width)), None);
        }
        assert_eq!(ScreenCodec::view_area(&h[..47]), None);
        h[4] = 0;
        assert_eq!(ScreenCodec::view_area(&h), None);
        h[4] = 1;
        h[32..36].copy_from_slice(&5f32.to_le_bytes());
        assert_eq!(ScreenCodec::view_area(&h), None);
    }

    #[test]
    fn view_changes_are_current_stream_only_and_replayed_on_reconnect() {
        let s = WebCodecsMediaSink::new();
        let mut rx = s.subscribe();
        s.set_video_diagnostic_handler(110, Some(Arc::new(|_| {})));
        let _ = rx.try_recv().unwrap();
        let narrow = ScreenCodec::view_area(&config(1180.));
        s.on_video_view_area(112,narrow);
        assert!(rx.try_recv().is_err());
        s.on_video_view_area(110,narrow);
        let pkt = rx.try_recv().unwrap();
        assert_eq!(&pkt[..], &[6,0,0,0,1,6,234,4,16,0,0,0,0,4,156,4,16]);
        assert_eq!(pkt, s.area_packet());
        assert_eq!(s.screen_stats()["view_area"][4],1180);
        s.on_video_view_area(110,narrow);
        assert!(rx.try_recv().is_err());
        s.on_video_frame(110,vec![0,0,0,1,0x65,1,2,3],0,1);
        assert!(s.cached_idr_packet().is_some());
        s.on_video_view_area(110,ScreenCodec::view_area(&config(1770.)));
        assert!(s.cached_idr_packet().is_none());
        assert_eq!(s.screen_stats()["view_area"][4],1770);
        s.set_video_diagnostic_handler(110,Some(Arc::new(|_| {})));
        assert!(s.screen_stats()["view_area"].is_null());
        assert_eq!(s.area_packet()[4],2);
    }
}
