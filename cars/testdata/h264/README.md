# H.264 fixture for VideoDecoderTest

320x240, 3 frames (one IDR, two P), produced once with the ffmpeg 7.1 program bundled in `org.bytedeco:ffmpeg:7.1-1.5.11` (windows-x86_64 jar, `ffmpeg.exe`), because no ffmpeg CLI is installed:

    ffmpeg -f lavfi -i testsrc=size=320x240:rate=30 -frames:v 3 -c:v libopenh264 -pix_fmt yuv420p -f h264 raw.h264

(The `h264_mp4toannexb` filter is unnecessary: `-f h264` already writes Annex B.) A short Python script then split `raw.h264` on start codes:

- `avcC.bin`: an AVCDecoderConfigurationRecord built from the stream's SPS and PPS (lengthSizeMinusOne = 3), i.e. what `onVideoConfig` receives;
- `frame0.h264` .. `frame2.h264`: the three slice NAL units, each with a 4-byte `00 00 00 01` prefix and no SPS/PPS, i.e. what `onVideoFrame` receives.

# carplay-home.h264

1280x720 High profile, 34 frames (one IDR, 33 P) of an iPhone's CarPlay home screen opening, captured with `CARS_DUMP_H264` from a wired session. The iPhone marks long-term references (MMCO 4 and 6) and reorders its reference lists by `long_term_pic_num`, which stock OpenH264 got wrong. One edit: from frame 5 on, `pic_order_cnt_lsb` is one higher, a gap like the one the iPhone itself sent at frame 466 of a longer capture; it changes no picture (P frames only) but made stock OpenH264 leak a DPB slot. `carplay-home.fnv` holds each frame's FNV-1a 64 over its tightly packed I420 planes, as FFmpeg 9.1 decodes them.
