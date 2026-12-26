// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use cars_airplay::VideoCodec;
use cars_media::{ScreenKind, VideoDecoder, VideoFrame, VideoOutput};
use cars_session::data::bus::PhoneDataBus;

use super::{SystemFonts, WindowConfig, run_window};

const FIXTURE_FRAMES: usize = 3;
const FRAME_INTERVAL: Duration = Duration::from_millis(250);
const PLACEHOLDER_TIME: Duration = Duration::from_secs(1);

pub fn default_fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/h264")
}

/// Shows the H.264 fixture in `h264_dir` in a loop, after a moment of placeholder, and logs every input
/// event, so the window can be checked without a phone; with `hud`, the HUD shows that bus. Runs the event loop: call
/// on the main thread.
pub fn run_demo(
    config: WindowConfig,
    fonts: &SystemFonts,
    decoder: &mut dyn VideoDecoder,
    h264_dir: &Path,
    hud: Option<Arc<PhoneDataBus>>,
) -> anyhow::Result<()> {
    let frames = decode_fixture(decoder, h264_dir)?;
    let (events_tx, events_rx) = crossbeam_channel::unbounded();
    let (output, run) = run_window(config, None, fonts, events_tx)?;
    if let Some(bus) = hud {
        output.show_hud(bus);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = thread::Builder::new().name("demo-frames".to_owned()).spawn({
        let stop = stop.clone();
        move || {
            thread::sleep(PLACEHOLDER_TIME);
            output.active(ScreenKind::Main, true);
            for frame in frames.iter().cycle() {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                output.present(ScreenKind::Main, frame.clone());
                thread::sleep(FRAME_INTERVAL);
            }
        }
    })?;
    let logger = thread::Builder::new().name("demo-input".to_owned()).spawn(move || {
        for event in events_rx {
            tracing::info!("input {event:?}");
        }
    })?;
    let result = run();
    stop.store(true, Ordering::Release);
    let _ = feeder.join();
    let _ = logger.join();
    result
}

pub fn decode_fixture(decoder: &mut dyn VideoDecoder, h264_dir: &Path) -> anyhow::Result<Vec<VideoFrame>> {
    let avcc_path = h264_dir.join("avcC.bin");
    let avcc = std::fs::read(&avcc_path).with_context(|| format!("cannot read {}", avcc_path.display()))?;
    decoder.configure(VideoCodec::H264, &annex_b_parameter_sets(&avcc)?)?;
    let mut frames = Vec::new();
    for index in 0..FIXTURE_FRAMES {
        let path = h264_dir.join(format!("frame{index}.h264"));
        let data = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
        frames.extend(decoder.decode(&data)?);
    }
    ensure!(
        !frames.is_empty(),
        "the decoder returned no frames for {}",
        h264_dir.display()
    );
    Ok(frames)
}

/// The SPS and PPS of an AVCDecoderConfigurationRecord, each behind a 4-byte start code.
pub fn annex_b_parameter_sets(avcc: &[u8]) -> anyhow::Result<Vec<u8>> {
    let Some(mut rest) = avcc.get(5..) else {
        bail!("avcC record of {} bytes is too short", avcc.len());
    };
    let mut out = Vec::new();
    let sps_count = take_byte(&mut rest, "SPS count")? & 0x1f;
    copy_units(&mut rest, sps_count, "SPS", &mut out)?;
    let pps_count = take_byte(&mut rest, "PPS count")?;
    copy_units(&mut rest, pps_count, "PPS", &mut out)?;
    Ok(out)
}

fn take_byte(rest: &mut &[u8], what: &str) -> anyhow::Result<u8> {
    let Some((&byte, tail)) = rest.split_first() else {
        bail!("avcC record ends before its {what}");
    };
    *rest = tail;
    Ok(byte)
}

fn copy_units(rest: &mut &[u8], count: u8, kind: &str, out: &mut Vec<u8>) -> anyhow::Result<()> {
    for _ in 0..count {
        let Some((length, tail)) = rest.split_first_chunk::<2>() else {
            bail!("avcC record ends inside an {kind} length");
        };
        let Some((unit, tail)) = tail.split_at_checked(usize::from(u16::from_be_bytes(*length))) else {
            bail!("avcC record ends inside an {kind}");
        };
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
        *rest = tail;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_avcc_converts_to_sps_and_pps() {
        let avcc = std::fs::read(default_fixture_dir().join("avcC.bin")).unwrap();
        let annex_b = annex_b_parameter_sets(&avcc).unwrap();
        assert_eq!(&annex_b[..5], &[0, 0, 0, 1, 0x67]);
        let pps_start = annex_b.windows(4).skip(1).position(|w| w == [0, 0, 0, 1]).unwrap() + 1;
        assert_eq!(annex_b[pps_start + 4] & 0x1f, 8);
    }

    #[test]
    fn truncated_avcc_is_an_error() {
        assert!(annex_b_parameter_sets(&[1, 0x42, 0, 0x1e, 0xff]).is_err());
        assert!(annex_b_parameter_sets(&[1, 0x42, 0, 0x1e, 0xff, 0xe1, 0, 9, 0x67]).is_err());
        assert!(annex_b_parameter_sets(&[1, 0x42, 0, 0x1e, 0xff, 0xe0]).is_err());
    }

    #[test]
    fn avcc_without_parameter_sets_is_empty() {
        assert_eq!(
            annex_b_parameter_sets(&[1, 0x42, 0, 0x1e, 0xff, 0xe0, 0]).unwrap(),
            Vec::<u8>::new()
        );
    }
}
