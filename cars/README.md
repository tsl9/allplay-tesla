# cars

A desktop CarPlay receiver for macOS, Linux and Windows, written in Rust. It
connects an iPhone over USB, or over Bluetooth and Wi-Fi, and shows CarPlay in
a window: mouse as touch, keys as the car's knob, audio out and microphone in.

cars is a GPL-3.0-only port of [ChairPlay](https://github.com/NumberOneBot/ChairPlay)
and its protocol core, [DiPlay](https://github.com/shihabal3amri/DiPlay).

## Status

Early port. The workspace layout, the boundary traits and the shared leaf
crates (`cars-core`, `cars-crypto`) are in place; the protocol, media and
platform crates are being ported.

## Layout

| Crate | Contents |
|---|---|
| `cars-core` | byte-stream and socket traits, `OsNetStack`, clocks, diagnostics, byte helpers |
| `cars-crypto` | X25519, Ed25519, HKDF, SHA, ChaCha20-Poly1305, AES-CTR, injectable randomness |
| `cars-plist` | dynamic plist values and the bplist00 codec |
| `cars-mfi` | MFi authentication: key files, I2C coprocessor, CH341 |
| `cars-iap2` | iAP2 wire format, link, session and control clients |
| `cars-airplay` | AirPlay/CarPlay session, pairing, streams, HID, media engine |
| `cars-usb` | wired transport: mode switch, USBMUX, usbmuxd, Lockdown, NCM |
| `cars-platform` | OS glue: Bluetooth RFCOMM, USB backends, mDNS, network interfaces |
| `cars-media` | video decode, audio mixing and output, microphone |
| `cars-session` | wireless and wired bring-up, phone-facing API |
| `cars-testkit` | a fake iPhone and scripted peers for tests |
| `cars-app` | the `cars` binary |

## Building

```sh
cargo build --release
scripts/check.sh            # fmt, clippy and tests for the whole workspace
scripts/check.sh -p cars-core
```

Optional features: `cars-media/ffmpeg` (HEVC and hardware decode through
FFmpeg) and `cars-platform/usb-libusb` (a libusb backend for Windows).

## MFi identity

No Apple MFi key material is shipped with cars or stored in this repository.
To connect a phone, put your own `identity.pk8` and `certificate.p7b` in the
configuration directory, or attach an MFi authentication coprocessor.

## Licence and credits

GPL-3.0-only; see [LICENSE](LICENSE) and [NOTICE](NOTICE).

- [ChairPlay](https://github.com/NumberOneBot/ChairPlay) by NumberOneBot
- [DiPlay](https://github.com/shihabal3amri/DiPlay) by shihabal3amri
- [xcertplay](https://github.com/shilapi/xcertplay) by shilapi
- Based on LIVI by Lasse Heitgres (https://github.com/f-io/LIVI)

cars is a separate project, not affiliated with the authors of these projects.

CarPlay, iPhone, AirPlay and Siri are trademarks of Apple Inc. cars is not
affiliated with, endorsed by or certified by Apple.
