// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlayInfoPlist.kt) and ChairPlay (gradle/upstream.gradle.kts patches).

use cars_plist::{Dict, Value, dict};

use crate::buffered_audio::BufferedAudioStream;
use crate::display::settings::AirPlayDisplaySettings;
use crate::hid::AirPlayHid;
use crate::java_math::java_round;
use crate::video_in_car::VideoInCar;
use crate::{AirPlayConfig, AirPlayDisplayConfig, AirPlayInsets, AirPlayViewArea};

const STREAM_TYPE_MAIN_SCREEN: i32 = 110;
const STREAM_TYPE_ALT_SCREEN: i32 = 111;
const DISPLAY_FEATURE_KNOBS: i32 = 0x02;
const DISPLAY_FEATURE_HIGH_FIDELITY_TOUCH: i32 = 0x08;
const CARPLAY_FEATURES: u64 = 0x61_5653_aee2;
const CARPLAY_AUDIO_FEATURES: u64 = 0x100_0454_0a00;
const CARPLAY_FEATURES_NO_AUDIO: u64 = CARPLAY_FEATURES & !CARPLAY_AUDIO_FEATURES;

const RESOURCE_SCREEN: i32 = 1;
const RESOURCE_AUDIO: i32 = 2;
const TRANSFER_TAKE: i32 = 1;
const PRIORITY_NICE_TO_HAVE: i32 = 100;
const CONSTRAINT_ANYTIME: i32 = 100;
const VIEW_AREA_ANIMATION_MILLIS: i32 = 300;

/// Builds the /info response the phone reads before it requests media streams.
///
/// The declaration is complete on purpose: it must carry the display, audio formats/latencies,
/// CarPlay resource modes, and the HID input devices, otherwise the phone aborts the session.
pub struct AirPlayInfoPlist;

impl AirPlayInfoPlist {
    pub const MAIN_UUID: &'static str = "b7e6c5a0-1111-4000-8000-000000000001";
    pub const ALT_UUID: &'static str = "b7e6c5a0-2222-4000-8000-000000000002";

    /// viewAreaStatusBarEdge values, as CarPlay Simulator's StatusBarEdge (automatic, bottom, driver) and as
    /// seen on a Tang with iOS 27: 1 puts the dock at the bottom, 2 on the driver's side.
    pub const DOCK_EDGE_BOTTOM: i32 = 1;
    pub const DOCK_EDGE_DRIVER_SIDE: i32 = 2;

    pub fn features(config: &AirPlayConfig) -> u64 {
        if config.disable_audio_output {
            CARPLAY_FEATURES_NO_AUDIO
        } else {
            CARPLAY_FEATURES
        }
    }

    pub fn build(config: &AirPlayConfig) -> Dict {
        let mut displays = vec![Value::Dict(display_entry(
            &config.main,
            STREAM_TYPE_MAIN_SCREEN,
            Self::MAIN_UUID,
        ))];
        if let Some(cluster) = &config.cluster {
            displays.push(Value::Dict(display_entry(
                cluster,
                STREAM_TYPE_ALT_SCREEN,
                Self::ALT_UUID,
            )));
        }

        let mut info = dict! {
            "sourceVersion" => config.source_version.as_str(),
            "features" => Self::features(config),
            "statusFlags" => 4i64,
            "model" => config.model.as_str(),
            "manufacturer" => config.manufacturer.as_str(),
            "deviceID" => config.device_id.as_str(),
            "bluetoothIDs" => vec![Value::from(config.bt_mac.as_str())],
            "name" => config.device_name.as_str(),
            "rightHandDrive" => config.right_hand_drive,
            "keepAliveLowPower" => false,
            "keepAliveSendStatsAsBody" => false,
            "modes" => modes(),
        };
        if !config.disable_audio_output {
            info.insert("audioLatencies".into(), Value::Array(audio_latencies()));
            info.insert(
                "audioFormats".into(),
                Value::Array(audio_formats(
                    config.entertainment_sample_rate,
                    config.microphone,
                    config.buffered_audio_output_enabled(),
                    config.microphone_opus,
                    config.speech_without_8_and_16_khz,
                    config.call_at_call_rate,
                )),
            );
        }
        info.insert(
            "extendedFeatures".into(),
            Value::Array(vec![Value::from("vocoderInfo"), Value::from("enhancedRequestCarUI")]),
        );
        info.insert("displays".into(), Value::Array(displays));
        info.insert(
            "hidDevices".into(),
            Value::Array(vec![
                Value::Dict(AirPlayHid::touch_hid_device(
                    config.main.width_pixels,
                    config.main.height_pixels,
                    Self::MAIN_UUID,
                )),
                Value::Dict(AirPlayHid::knob_hid_device(Self::MAIN_UUID)),
                Value::Dict(AirPlayHid::media_hid_device(Self::MAIN_UUID)),
                Value::Dict(AirPlayHid::telephony_hid_device(Self::MAIN_UUID)),
            ]),
        );
        if config.icons.is_empty() {
            info.insert("oemIconVisible".into(), Value::Bool(false));
        } else {
            info.insert("oemIconVisible".into(), Value::Bool(true));
            info.insert("oemIconLabel".into(), Value::from(config.oem_label.as_str()));
            info.insert(
                "oemIcons".into(),
                Value::Array(
                    config
                        .icons
                        .iter()
                        .map(|icon| {
                            Value::Dict(dict! {
                                "imageData" => icon.data.as_slice(),
                                "widthPixels" => icon.width_pixels,
                                "heightPixels" => icon.height_pixels,
                                "prerendered" => true,
                            })
                        })
                        .collect(),
                ),
            );
        }
        if config.hevc {
            info.insert("hevcInfo".into(), Value::Dict(Dict::new()));
        }
        if config.buffered_audio_output_enabled() {
            info.insert("mainBufferedInfo".into(), Value::Dict(Dict::new()));
        }
        if config.video_in_car {
            info.insert(
                "videoPlaybackInfo".into(),
                Value::Dict(VideoInCar::info(Self::features(config), VideoInCar::allowed())),
            );
        }
        info
    }

    /// updateViewArea for the main screen. Seen on a Tang with iOS 27: the iPhone acts on it only with an
    /// animation duration and the adjacent areas, the arguments CarPlaySDK's ViewAreaUpdate takes.
    pub fn view_area_command(index: usize, area_count: usize) -> Dict {
        dict! {
            "type" => "updateViewArea",
            "params" => dict! {
                "uuid" => Self::MAIN_UUID,
                "viewAreaIndex" => index,
                "animationDurationMillis" => VIEW_AREA_ANIMATION_MILLIS,
                "adjacentViewAreas" => (0..area_count)
                    .filter(|area| *area != index)
                    .map(Value::from)
                    .collect::<Vec<Value>>(),
            },
        }
    }
}

fn resource(resource_id: i32) -> Value {
    Value::Dict(dict! {
        "resourceID" => resource_id,
        "transferType" => TRANSFER_TAKE,
        "transferPriority" => PRIORITY_NICE_TO_HAVE,
        "takeConstraint" => CONSTRAINT_ANYTIME,
        "borrowConstraint" => CONSTRAINT_ANYTIME,
        "unborrowConstraint" => CONSTRAINT_ANYTIME,
    })
}

fn modes() -> Dict {
    dict! {
        "resources" => vec![resource(RESOURCE_SCREEN), resource(RESOURCE_AUDIO)],
        "appStates" => vec![
            Value::Dict(dict! { "appStateID" => 2, "state" => false }),
            Value::Dict(dict! { "appStateID" => 1, "speechMode" => -1 }),
            Value::Dict(dict! { "appStateID" => 3, "state" => false }),
        ],
    }
}

fn audio_latencies() -> Vec<Value> {
    fn base(stream_type: i32, audio_type: Option<&str>) -> Value {
        let mut entry = dict! {
            "type" => stream_type,
            "inputLatencyMicros" => 0i64,
            "outputLatencyMicros" => 0i64,
        };
        if let Some(audio_type) = audio_type {
            entry.insert("audioType".into(), Value::from(audio_type));
        }
        Value::Dict(entry)
    }
    vec![
        base(100, None),
        base(100, Some("default")),
        base(100, Some("media")),
        base(100, Some("telephony")),
        base(100, Some("speechRecognition")),
        base(100, Some("alert")),
        base(101, None),
        base(101, Some("default")),
        base(102, Some("default")),
    ]
}

fn audio_formats(
    entertainment_rate: u32,
    microphone: bool,
    main_buffered: bool,
    microphone_opus: bool,
    speech_without_8_and_16_khz: bool,
    call_at_call_rate: bool,
) -> Vec<Value> {
    fn format(stream_type: i32, audio_type: &str, output_formats: i32, input_formats: Option<i32>) -> Value {
        let mut entry = dict! {
            "type" => stream_type,
            "audioType" => audio_type,
            "audioOutputFormats" => output_formats,
        };
        if let Some(input_formats) = input_formats {
            entry.insert("audioInputFormats".into(), Value::from(input_formats));
        }
        Value::Dict(entry)
    }

    let is_48 = entertainment_rate == 48000;
    let pcm_voice = 0x3fc;
    let pcm = pcm_voice | if is_48 { 0xc000 } else { 0xc00 };
    let speech = if speech_without_8_and_16_khz { pcm & !0x3c } else { pcm };
    let pcm_mono = 0x154 | if is_48 { 0x4000 } else { 0x400 };
    let opus = 0x7000_0000;
    let aac_lc = if is_48 { 0x80_0000 } else { 0x40_0000 };
    let telephony_output = if call_at_call_rate { 0x154 } else { pcm_mono | opus };
    let pcm_input = microphone.then_some(pcm_mono);
    let wireless_input = microphone.then_some(if microphone_opus { pcm_mono | opus } else { pcm_mono });
    let telephony_input = if call_at_call_rate && microphone {
        Some(0x154)
    } else {
        wireless_input
    };

    let mut formats = vec![
        format(100, "compatibility", pcm, pcm_input),
        format(101, "compatibility", pcm, None),
        format(100, "default", speech | opus, wireless_input),
        format(100, "alert", speech | opus, None),
        format(100, "media", pcm, None),
        format(100, "telephony", telephony_output, telephony_input),
        format(100, "speechRecognition", pcm_mono | opus, wireless_input),
        format(101, "default", speech | opus, None),
        format(102, "media", aac_lc, None),
    ];
    if main_buffered {
        formats.push(format(BufferedAudioStream::STREAM_TYPE, "media", aac_lc, None));
    }
    formats
}

fn display_entry(display: &AirPlayDisplayConfig, stream_type: i32, uuid: &str) -> Dict {
    let width_physical = AirPlayDisplaySettings::sanitize_reported_physical_mm(
        display
            .width_physical_mm
            .unwrap_or(AirPlayDisplaySettings::DEFAULT_WIDTH_PHYSICAL_MM),
    );
    let height_physical =
        AirPlayDisplaySettings::sanitize_reported_physical_mm(display.height_physical_mm.unwrap_or_else(|| {
            java_round(f64::from(width_physical) * f64::from(display.height_pixels) / f64::from(display.width_pixels))
                as i32
        }));
    let fps = AirPlayDisplaySettings::sanitize_fps(display.fps);

    let mut entry = dict! {
        "uuid" => uuid,
        "type" => stream_type,
        "maxFPS" => fps,
        "widthPixels" => display.width_pixels,
        "heightPixels" => display.height_pixels,
        "widthPhysical" => width_physical,
        "heightPhysical" => height_physical,
        "features" => display
            .features
            .unwrap_or(DISPLAY_FEATURE_HIGH_FIDELITY_TOUCH | DISPLAY_FEATURE_KNOBS),
        "primaryInputDevice" => display.primary_input_device,
        "uiAppearanceMode" => 0,
        "uiAppearanceSetting" => 0,
        "mapAppearanceMode" => 0,
        "mapAppearanceSetting" => 0,
    };

    let areas = display.view_areas.as_deref().filter(|areas| !areas.is_empty());
    let is_main = uuid == AirPlayInfoPlist::MAIN_UUID;
    let disable_safe_area = is_main && display.main_display_disable_safe_area;
    let view_areas = match areas {
        Some(areas) => areas
            .iter()
            .map(|area| Value::Dict(area_dict(display, Some(area), disable_safe_area)))
            .collect(),
        None => vec![Value::Dict(area_dict(display, None, disable_safe_area))],
    };
    if is_main && fps > 0 {
        entry.insert("refreshRate".into(), Value::Real(1.0 / f64::from(fps)));
        if view_areas.len() > 1 {
            let current = display.initial_view_area.min(view_areas.len() - 1);
            entry.insert("adjacentViewAreas".into(), Value::Array((0..view_areas.len())
                .filter(|&i| i != current).map(Value::from).collect()));
        }
    }
    entry.insert("viewAreas".into(), Value::Array(view_areas));
    let initial_view_area = areas.map_or(0, |areas| display.initial_view_area.min(areas.len() - 1));
    entry.insert("initialViewArea".into(), Value::from(initial_view_area));
    if is_main && let Some(corner_masks) = display.main_display_corner_masks {
        entry.insert("cornerMasks".into(), Value::Bool(corner_masks));
    }
    if areas.is_some_and(|areas| areas.len() > 1) {
        entry.insert("viewAreaTransitionControl".into(), Value::Bool(true));
    }
    if let Some(initial_url) = &display.initial_url {
        entry.insert("initialURL".into(), Value::from(initial_url.as_str()));
    }
    entry
}

fn area_dict(display: &AirPlayDisplayConfig, area: Option<&AirPlayViewArea>, disable_safe_area: bool) -> Dict {
    let width = display.width_pixels;
    let height = display.height_pixels;
    let view = match area {
        Some(area) => AirPlayInsets {
            top: area.origin_y,
            bottom: height.wrapping_sub(area.origin_y).wrapping_sub(area.height),
            left: area.origin_x,
            right: width.wrapping_sub(area.origin_x).wrapping_sub(area.width),
        },
        None => display.view_area.unwrap_or_default(),
    };
    let mut result = dict! {
        "widthPixels" => width.wrapping_sub(view.left).wrapping_sub(view.right),
        "heightPixels" => height.wrapping_sub(view.top).wrapping_sub(view.bottom),
        "originXPixels" => view.left,
        "originYPixels" => view.top,
    };
    if let Some(dock_edge) = area.and_then(|area| area.dock_edge) {
        result.insert("viewAreaStatusBarEdge".into(), Value::from(dock_edge));
    }
    if !disable_safe_area {
        let display_safe = area
            .and_then(|area| area.safe_area)
            .or(display.safe_area)
            .unwrap_or_default();
        let clipped = if area.is_none() {
            display_safe
        } else {
            AirPlayInsets {
                top: display_safe.top.max(view.top),
                bottom: display_safe.bottom.max(view.bottom),
                left: display_safe.left.max(view.left),
                right: display_safe.right.max(view.right),
            }
        };
        let empty = area.is_some()
            && (clipped.left.wrapping_add(clipped.right) >= width
                || clipped.top.wrapping_add(clipped.bottom) >= height);
        let safe = if empty { view } else { clipped };
        result.insert(
            "safeArea".into(),
            Value::Dict(dict! {
                "widthPixels" => width.wrapping_sub(safe.left).wrapping_sub(safe.right),
                "heightPixels" => height.wrapping_sub(safe.top).wrapping_sub(safe.bottom),
                "originXPixels" => safe.left,
                "originYPixels" => safe.top,
                "drawUIOutsideSafeArea" => display.safe_area_draw_outside.unwrap_or(true),
            }),
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AirPlayIcon;
    use crate::display::cluster::CarPlayClusterDisplay;
    use crate::display::safe_area::{AirPlaySafeArea, SafeAreaRect};
    use crate::display::ui_scale::CarPlayUiScale;

    fn config() -> AirPlayConfig {
        AirPlayConfig::new(
            "test",
            "02:00:00:00:00:02",
            "02:00:00:00:00:02",
            "366.0",
            AirPlayDisplayConfig::new(1280, 720),
        )
    }

    fn with_main(main: AirPlayDisplayConfig) -> AirPlayConfig {
        AirPlayConfig { main, ..config() }
    }

    fn array<'a>(dict: &'a Dict, key: &str) -> &'a [Value] {
        dict[key].as_array().unwrap()
    }

    fn dicts<'a>(dict: &'a Dict, key: &str) -> Vec<&'a Dict> {
        array(dict, key).iter().map(|value| value.as_dict().unwrap()).collect()
    }

    fn single_display(info: &Dict) -> &Dict {
        let displays = dicts(info, "displays");
        assert_eq!(displays.len(), 1);
        displays[0]
    }

    fn single_safe_area(config: &AirPlayConfig) -> Dict {
        let info = AirPlayInfoPlist::build(config);
        let display = single_display(&info);
        dicts(display, "viewAreas")[0]["safeArea"].as_dict().unwrap().clone()
    }

    fn main_display_with_areas(
        areas: Option<Vec<AirPlayViewArea>>,
        initial: usize,
        safe_area: Option<AirPlayInsets>,
    ) -> Dict {
        let mut main = AirPlayDisplayConfig::new(2560, 1440);
        main.safe_area = safe_area;
        main.view_areas = areas;
        main.initial_view_area = initial;
        single_display(&AirPlayInfoPlist::build(&with_main(main))).clone()
    }

    fn format<'a>(info: &'a Dict, stream_type: i64, audio_type: &str) -> &'a Dict {
        let matches: Vec<&Dict> = dicts(info, "audioFormats")
            .into_iter()
            .filter(|format| {
                format["type"] == Value::Int(stream_type) && format["audioType"].as_str() == Some(audio_type)
            })
            .collect();
        assert_eq!(matches.len(), 1, "{stream_type} {audio_type}");
        matches[0]
    }

    fn outputs(config: &AirPlayConfig, stream_type: i64, audio_type: &str) -> i64 {
        format(&AirPlayInfoPlist::build(config), stream_type, audio_type)["audioOutputFormats"]
            .as_i64()
            .unwrap()
    }

    fn keys(dict: &Dict) -> Vec<&str> {
        dict.keys().map(String::as_str).collect()
    }

    #[test]
    fn features_drop_audio_bits_when_audio_output_is_disabled() {
        assert_eq!(AirPlayInfoPlist::features(&config()), 0x615653aee2);
        let silent = AirPlayConfig {
            disable_audio_output: true,
            ..config()
        };
        assert_eq!(AirPlayInfoPlist::features(&silent), 0x615653aee2 & !0x10004540a00);
    }

    #[test]
    fn both_displays_declare_automatic_appearance_at_connection() {
        let both = AirPlayConfig {
            cluster: Some(AirPlayDisplayConfig::new(960, 360)),
            ..config()
        };
        let info = AirPlayInfoPlist::build(&both);
        let displays = dicts(&info, "displays");
        assert_eq!(displays.len(), 2);
        for display in displays {
            for key in [
                "uiAppearanceMode",
                "uiAppearanceSetting",
                "mapAppearanceMode",
                "mapAppearanceSetting",
            ] {
                assert_eq!(display[key], Value::Int(0), "{key}");
            }
        }
    }

    #[test]
    fn default_display_includes_full_view_and_safe_areas() {
        let info = AirPlayInfoPlist::build(&config());
        let display = single_display(&info);
        let views = dicts(display, "viewAreas");
        assert_eq!(views.len(), 1);
        let view = views[0];
        let safe = view["safeArea"].as_dict().unwrap();
        assert_eq!(display["initialViewArea"], Value::Int(0));
        assert!(!display.contains_key("cornerMasks"));
        assert_eq!(view["widthPixels"], Value::Int(1280));
        assert_eq!(view["heightPixels"], Value::Int(720));
        assert_eq!(view["originXPixels"], Value::Int(0));
        assert_eq!(view["originYPixels"], Value::Int(0));
        assert_eq!(display["primaryInputDevice"], Value::Int(1));
        assert_eq!(safe["widthPixels"], Value::Int(1280));
        assert_eq!(safe["heightPixels"], Value::Int(720));
        assert_eq!(safe["drawUIOutsideSafeArea"], Value::Bool(true));
    }

    #[test]
    fn hevc_capability_is_advertised_only_when_enabled() {
        assert!(!AirPlayInfoPlist::build(&config()).contains_key("hevcInfo"));
        let hevc = AirPlayConfig { hevc: true, ..config() };
        assert!(AirPlayInfoPlist::build(&hevc).contains_key("hevcInfo"));
    }

    #[test]
    fn driving_side_and_display_values_are_advertised() {
        let mut main = AirPlayDisplayConfig::new(1280, 720);
        main.fps = 37;
        main.width_physical_mm = Some(125);
        let info = AirPlayInfoPlist::build(&AirPlayConfig {
            right_hand_drive: true,
            manufacturer: "Example".to_owned(),
            model: "HeadUnit".to_owned(),
            ..with_main(main)
        });
        let display = single_display(&info);
        assert_eq!(info["rightHandDrive"], Value::Bool(true));
        assert_eq!(info["manufacturer"], Value::from("Example"));
        assert_eq!(info["model"], Value::from("HeadUnit"));
        assert_eq!(display["maxFPS"], Value::Int(35));
        assert_eq!(display["widthPhysical"], Value::Int(125));
        assert_eq!(display["heightPhysical"], Value::Int(70));
    }

    #[test]
    fn square_oem_icon_is_advertised_with_its_original_bytes() {
        let icon_bytes = vec![0x01, 0x02, 0x03, 0x04];
        let info = AirPlayInfoPlist::build(&AirPlayConfig {
            icons: vec![AirPlayIcon {
                width_pixels: 1,
                height_pixels: 1,
                data: icon_bytes.clone(),
            }],
            oem_label: "xcertplay".to_owned(),
            ..config()
        });
        let icons = dicts(&info, "oemIcons");
        assert_eq!(icons.len(), 1);
        assert_eq!(info["oemIconVisible"], Value::Bool(true));
        assert_eq!(info["oemIconLabel"], Value::from("xcertplay"));
        assert_eq!(icons[0]["widthPixels"], Value::Int(1));
        assert_eq!(icons[0]["heightPixels"], Value::Int(1));
        assert_eq!(icons[0]["imageData"], Value::Data(icon_bytes));
        assert_eq!(icons[0]["prerendered"], Value::Bool(true));
    }

    #[test]
    fn without_icons_the_oem_icon_is_hidden() {
        let info = AirPlayInfoPlist::build(&config());
        assert_eq!(info["oemIconVisible"], Value::Bool(false));
        assert!(!info.contains_key("oemIcons"));
        assert!(!info.contains_key("oemIconLabel"));
    }

    #[test]
    fn safe_area_insets_reach_the_air_play_view_area() {
        let mut main = AirPlayDisplayConfig::new(960, 540);
        main.safe_area = Some(AirPlayInsets {
            top: 10,
            bottom: 15,
            left: 20,
            right: 25,
        });
        main.safe_area_draw_outside = Some(false);
        let safe = single_safe_area(&with_main(main));
        assert_eq!(safe["widthPixels"], Value::Int(915));
        assert_eq!(safe["heightPixels"], Value::Int(515));
        assert_eq!(safe["originXPixels"], Value::Int(20));
        assert_eq!(safe["originYPixels"], Value::Int(10));
        assert_eq!(safe["drawUIOutsideSafeArea"], Value::Bool(false));
    }

    #[test]
    fn reported_safe_area_uses_activity_mapping_and_even_alignment() {
        let full_hd_insets = AirPlaySafeArea::to_insets(
            Some(&SafeAreaRect::new(0, 0, 1920, 975).unwrap()),
            1920,
            1080,
            1920,
            1080,
        )
        .unwrap();
        let compact_insets =
            AirPlaySafeArea::to_insets(Some(&SafeAreaRect::new(34, 75, 734, 725).unwrap()), 768, 800, 768, 800)
                .unwrap();
        let safe_area = |width: i32, height: i32, insets: AirPlayInsets| {
            let mut main = AirPlayDisplayConfig::new(width, height);
            main.safe_area = Some(insets);
            single_safe_area(&with_main(main))
        };

        let full_hd = safe_area(1920, 1080, full_hd_insets);
        let compact = safe_area(768, 800, compact_insets);

        assert_eq!(full_hd["widthPixels"], Value::Int(1920));
        assert_eq!(full_hd["heightPixels"], Value::Int(976));
        assert_eq!(compact["widthPixels"], Value::Int(700));
        assert_eq!(compact["heightPixels"], Value::Int(650));
        assert_eq!(compact["originXPixels"], Value::Int(34));
        assert_eq!(compact["originYPixels"], Value::Int(75));
    }

    #[test]
    fn negotiated_display_and_areas_use_the_same_canvas() {
        let display = AirPlayDisplayConfig {
            width_physical_mm: Some(200),
            height_physical_mm: Some(113),
            fps: 30,
            ..AirPlayDisplayConfig::new(1920, 1080)
        };
        let main = CarPlayUiScale::apply(&display, 75).unwrap();
        let info = AirPlayInfoPlist::build(&with_main(main));
        let screen = single_display(&info);
        let view = dicts(screen, "viewAreas")[0];
        let safe = view["safeArea"].as_dict().unwrap();
        for area in [screen, view, safe] {
            assert_eq!(area["widthPixels"], Value::Int(2560));
            assert_eq!(area["heightPixels"], Value::Int(1440));
        }
        assert!(!screen.contains_key("zoomFactor"));
    }

    #[test]
    fn default_cluster_is_advertised_as_an_inputless_map_screen() {
        let info = AirPlayInfoPlist::build(&AirPlayConfig {
            main: AirPlayDisplayConfig::new(1280, 720),
            cluster: Some(CarPlayClusterDisplay::config(1920, 720)),
            ..config()
        });

        let displays = dicts(&info, "displays");
        assert_eq!(displays.len(), 2);
        let alt = displays[1];
        assert_eq!(alt["type"], Value::Int(111));
        assert_eq!(alt["widthPixels"], Value::Int(1600));
        assert_eq!(alt["heightPixels"], Value::Int(600));
        assert_eq!(alt["features"], Value::Int(0));
        assert_eq!(alt["primaryInputDevice"], Value::Int(0));
        assert_eq!(alt["initialURL"].as_str(), Some("maps:/car/instrumentcluster/map"));
        assert_eq!(alt["widthPhysical"], Value::Int(292));
        assert_eq!(alt["heightPhysical"], Value::Int(110));

        let view = dicts(alt, "viewAreas")[0];
        assert_eq!(view["widthPixels"], Value::Int(1600));
        assert_eq!(view["heightPixels"], Value::Int(600));
        let safe = view["safeArea"].as_dict().unwrap();
        assert_eq!(safe["originXPixels"], Value::Int(560));
        assert_eq!(safe["originYPixels"], Value::Int(96));
        assert_eq!(safe["widthPixels"], Value::Int(464));
        assert_eq!(safe["heightPixels"], Value::Int(354));
        assert_eq!(safe["drawUIOutsideSafeArea"], Value::Bool(true));

        assert_eq!(displays[0]["features"], Value::Int(0x0A));
    }

    #[test]
    fn microphone_inputs_are_advertised_only_when_enabled() {
        let base = config();
        let telephony = |config: &AirPlayConfig| format(&AirPlayInfoPlist::build(config), 100, "telephony").clone();
        let default_audio = |config: &AirPlayConfig| format(&AirPlayInfoPlist::build(config), 100, "default").clone();
        let with_microphone = AirPlayConfig {
            microphone: true,
            ..base.clone()
        };

        assert!(!telephony(&base).contains_key("audioInputFormats"));
        assert!(telephony(&with_microphone).contains_key("audioInputFormats"));
        assert_eq!(
            default_audio(&with_microphone)["audioInputFormats"],
            Value::Int(0x70004154)
        );
        assert_eq!(telephony(&with_microphone)["audioInputFormats"], Value::Int(0x70004154));

        let without_opus = AirPlayConfig {
            microphone: true,
            microphone_opus: false,
            ..base.clone()
        };
        assert_eq!(telephony(&without_opus)["audioInputFormats"], Value::Int(0x4154));
        assert_eq!(default_audio(&without_opus)["audioInputFormats"], Value::Int(0x4154));
        let without_opus_info = AirPlayInfoPlist::build(&without_opus);
        assert_eq!(
            format(&without_opus_info, 100, "speechRecognition")["audioInputFormats"],
            Value::Int(0x4154)
        );
        assert_eq!(
            telephony(&with_microphone)["audioOutputFormats"],
            telephony(&without_opus)["audioOutputFormats"]
        );
        let opus_without_microphone = AirPlayConfig {
            microphone_opus: false,
            ..base
        };
        assert!(!telephony(&opus_without_microphone).contains_key("audioInputFormats"));
    }

    #[test]
    fn bundled_encoder_keeps_wireless_microphone_opus_without_a_platform_encoder() {
        let info = AirPlayInfoPlist::build(&AirPlayConfig {
            microphone: true,
            microphone_opus: true,
            ..config()
        });
        for audio_type in ["telephony", "speechRecognition", "default"] {
            assert_eq!(
                format(&info, 100, audio_type)["audioInputFormats"],
                Value::Int(0x70004154),
                "{audio_type}"
            );
        }
    }

    #[test]
    fn main_alt_and_high_audio_streams_are_declared() {
        let info = AirPlayInfoPlist::build(&config());
        let mut types: Vec<i64> = dicts(&info, "audioFormats")
            .iter()
            .map(|format| format["type"].as_i64().unwrap())
            .collect();
        types.sort_unstable();
        types.dedup();
        assert_eq!(types, vec![100, 101, 102]);
    }

    #[test]
    fn buffered_audio_adds_the_music_stream_and_main_buffered_info() {
        let info = AirPlayInfoPlist::build(&AirPlayConfig {
            main_buffered_audio: true,
            ..config()
        });
        assert_eq!(info["mainBufferedInfo"], Value::Dict(Dict::new()));
        assert_eq!(format(&info, 103, "media")["audioOutputFormats"], Value::Int(0x80_0000));
        let off = AirPlayInfoPlist::build(&config());
        assert!(!off.contains_key("mainBufferedInfo"));
        assert!(
            !dicts(&off, "audioFormats")
                .iter()
                .any(|format| format["type"] == Value::Int(103))
        );
    }

    #[test]
    fn disabling_audio_output_omits_the_audio_declarations() {
        let info = AirPlayInfoPlist::build(&AirPlayConfig {
            disable_audio_output: true,
            main_buffered_audio: true,
            ..config()
        });
        assert!(!info.contains_key("audioLatencies"));
        assert!(!info.contains_key("audioFormats"));
        assert!(!info.contains_key("mainBufferedInfo"));
        assert_eq!(info["features"], Value::Int(CARPLAY_FEATURES_NO_AUDIO as i64));
    }

    #[test]
    fn without_areas_the_whole_screen_is_one_area_without_an_edge() {
        let display = main_display_with_areas(None, 0, None);
        let areas = dicts(&display, "viewAreas");
        assert_eq!(areas.len(), 1);
        assert!(!areas[0].contains_key("viewAreaStatusBarEdge"));
        assert!(!display.contains_key("viewAreaTransitionControl"));
        assert_eq!(display["initialViewArea"], Value::Int(0));
    }

    #[test]
    fn areas_carry_their_rectangle_dock_edge_and_a_clipped_safe_area() {
        let mut full = AirPlayViewArea::new(2560, 1440);
        full.dock_edge = Some(AirPlayInfoPlist::DOCK_EDGE_DRIVER_SIDE);
        let mut split = AirPlayViewArea::new(1270, 1208);
        split.dock_edge = Some(AirPlayInfoPlist::DOCK_EDGE_BOTTOM);
        let display = main_display_with_areas(
            Some(vec![full, split]),
            1,
            Some(AirPlayInsets {
                top: 10,
                left: 20,
                ..AirPlayInsets::default()
            }),
        );
        let areas = dicts(&display, "viewAreas");
        assert_eq!(areas[0]["viewAreaStatusBarEdge"], Value::Int(2));
        assert_eq!(areas[1]["viewAreaStatusBarEdge"], Value::Int(1));
        assert_eq!(areas[1]["widthPixels"], Value::Int(1270));
        assert_eq!(areas[1]["heightPixels"], Value::Int(1208));
        assert_eq!(areas[1]["originXPixels"], Value::Int(0));
        let safe = areas[1]["safeArea"].as_dict().unwrap();
        assert_eq!(safe["originXPixels"], Value::Int(20));
        assert_eq!(safe["originYPixels"], Value::Int(10));
        assert_eq!(safe["widthPixels"], Value::Int(1270 - 20));
        assert_eq!(safe["heightPixels"], Value::Int(1208 - 10));
        assert_eq!(display["initialViewArea"], Value::Int(1));
        assert_eq!(display["viewAreaTransitionControl"], Value::Bool(true));
    }

    #[test]
    fn an_areas_own_safe_area_wins_over_the_displays() {
        let mut own = AirPlayViewArea::new(2560, 1440);
        own.safe_area = Some(AirPlayInsets {
            top: 30,
            bottom: 40,
            left: 50,
            right: 60,
        });
        let display = main_display_with_areas(
            Some(vec![own, AirPlayViewArea::new(1270, 1208)]),
            0,
            Some(AirPlayInsets {
                top: 10,
                left: 20,
                ..AirPlayInsets::default()
            }),
        );
        let areas = dicts(&display, "viewAreas");
        let safe = areas[0]["safeArea"].as_dict().unwrap();
        assert_eq!(safe["originXPixels"], Value::Int(50));
        assert_eq!(safe["originYPixels"], Value::Int(30));
        assert_eq!(safe["widthPixels"], Value::Int(2560 - 50 - 60));
        assert_eq!(safe["heightPixels"], Value::Int(1440 - 30 - 40));
        let other = areas[1]["safeArea"].as_dict().unwrap();
        assert_eq!(other["originXPixels"], Value::Int(20));
        assert_eq!(other["originYPixels"], Value::Int(10));
    }

    #[test]
    fn view_area_command_carries_animation_and_the_other_areas() {
        let command = AirPlayInfoPlist::view_area_command(1, 2);
        assert_eq!(command["type"], Value::from("updateViewArea"));
        let params = command["params"].as_dict().unwrap();
        assert_eq!(params["uuid"], Value::from(AirPlayInfoPlist::MAIN_UUID));
        assert_eq!(params["viewAreaIndex"], Value::Int(1));
        assert_eq!(params["animationDurationMillis"], Value::Int(300));
        assert_eq!(params["adjacentViewAreas"], Value::Array(vec![Value::Int(0)]));
        let wide = AirPlayInfoPlist::view_area_command(2, 4);
        assert_eq!(
            wide["params"].get("adjacentViewAreas"),
            Some(&Value::Array(vec![Value::Int(0), Value::Int(1), Value::Int(3)]))
        );
    }

    #[test]
    fn a_saved_mapping_outside_the_split_area_uses_its_bounds_without_changing_the_full_area() {
        let split = AirPlayViewArea::new(1270, 1208);
        for (left, top, right, bottom) in [(1280, 0, 2560, 1440), (0, 1300, 2560, 1440), (1270, 0, 2560, 1440)] {
            let insets = AirPlayInsets {
                top,
                bottom: 1440 - bottom,
                left,
                right: 2560 - right,
            };
            let display = main_display_with_areas(Some(vec![AirPlayViewArea::new(2560, 1440), split]), 0, Some(insets));
            let areas = dicts(&display, "viewAreas");
            let full_safe = areas[0]["safeArea"].as_dict().unwrap();
            assert_eq!(full_safe["widthPixels"], Value::Int(i64::from(right - left)));
            assert_eq!(full_safe["heightPixels"], Value::Int(i64::from(bottom - top)));
            assert_eq!(full_safe["originXPixels"], Value::Int(i64::from(left)));
            assert_eq!(full_safe["originYPixels"], Value::Int(i64::from(top)));
            let split_safe = areas[1]["safeArea"].as_dict().unwrap();
            assert_eq!(split_safe["widthPixels"], Value::Int(i64::from(split.width)));
            assert_eq!(split_safe["heightPixels"], Value::Int(i64::from(split.height)));
            assert_eq!(split_safe["originXPixels"], Value::Int(i64::from(split.origin_x)));
            assert_eq!(split_safe["originYPixels"], Value::Int(i64::from(split.origin_y)));
        }
    }

    #[test]
    fn corner_masks_is_advertised_when_configured() {
        let display_with_masks = |enabled: Option<bool>| {
            let mut main = AirPlayDisplayConfig::new(1280, 720);
            main.main_display_corner_masks = enabled;
            let mut cluster = AirPlayDisplayConfig::new(960, 360);
            cluster.main_display_corner_masks = Some(true);
            let info = AirPlayInfoPlist::build(&AirPlayConfig {
                cluster: Some(cluster),
                ..with_main(main)
            });
            let displays = dicts(&info, "displays");
            let main_display = displays
                .iter()
                .find(|display| display["uuid"].as_str() == Some(AirPlayInfoPlist::MAIN_UUID))
                .unwrap();
            let cluster_display = displays
                .iter()
                .find(|display| display["uuid"].as_str() == Some(AirPlayInfoPlist::ALT_UUID))
                .unwrap();
            assert!(!cluster_display.contains_key("cornerMasks"));
            (*main_display).clone()
        };

        assert_eq!(display_with_masks(Some(true))["cornerMasks"], Value::Bool(true));
        assert_eq!(display_with_masks(Some(false))["cornerMasks"], Value::Bool(false));
        assert!(!display_with_masks(None).contains_key("cornerMasks"));
    }

    #[test]
    fn main_display_disable_safe_area_omits_safe_area_from_view_areas_while_keeping_cluster_intact() {
        let main = AirPlayDisplayConfig::new(1280, 720).with_corner_masks(Some(true));
        let mut cluster = AirPlayDisplayConfig::new(960, 360);
        cluster.main_display_disable_safe_area = true;
        let info = AirPlayInfoPlist::build(&AirPlayConfig {
            cluster: Some(cluster),
            ..with_main(main)
        });
        let displays = dicts(&info, "displays");
        let main_display = displays
            .iter()
            .find(|display| display["uuid"].as_str() == Some(AirPlayInfoPlist::MAIN_UUID))
            .unwrap();
        let cluster_display = displays
            .iter()
            .find(|display| display["uuid"].as_str() == Some(AirPlayInfoPlist::ALT_UUID))
            .unwrap();

        assert!(!dicts(main_display, "viewAreas")[0].contains_key("safeArea"));
        assert!(dicts(cluster_display, "viewAreas")[0].contains_key("safeArea"));
    }

    #[test]
    fn speech_without_8_and_16_khz_leaves_higher_rates_and_other_streams() {
        let base = config();
        let on = AirPlayConfig {
            speech_without_8_and_16_khz: true,
            ..base.clone()
        };
        for (stream_type, audio_type) in [(100, "default"), (100, "alert"), (101, "default")] {
            assert_eq!(outputs(&base, stream_type, audio_type) & 0x3c, 0x3c);
            assert_eq!(outputs(&on, stream_type, audio_type) & 0x3c, 0);
            assert_eq!(
                outputs(&base, stream_type, audio_type) & !0x3c,
                outputs(&on, stream_type, audio_type)
            );
        }
        assert_eq!(outputs(&base, 100, "telephony"), outputs(&on, 100, "telephony"));
        assert_eq!(outputs(&base, 100, "media"), outputs(&on, 100, "media"));
    }

    #[test]
    fn call_at_call_rate_offers_telephony_only_as_pcm_at_the_vocoder_rates() {
        let base = AirPlayConfig {
            microphone: true,
            ..config()
        };
        let on = AirPlayConfig {
            call_at_call_rate: true,
            ..base.clone()
        };
        let telephony = |config: &AirPlayConfig| format(&AirPlayInfoPlist::build(config), 100, "telephony").clone();

        assert_eq!(telephony(&base)["audioOutputFormats"], Value::Int(0x70004154));
        assert_eq!(telephony(&on)["audioOutputFormats"], Value::Int(0x154));
        assert_eq!(telephony(&base)["audioInputFormats"], Value::Int(0x70004154));
        assert_eq!(telephony(&on)["audioInputFormats"], Value::Int(0x154));
        let silent = AirPlayConfig {
            microphone: false,
            ..on.clone()
        };
        assert!(!telephony(&silent).contains_key("audioInputFormats"));
        let base_info = AirPlayInfoPlist::build(&base);
        let on_info = AirPlayInfoPlist::build(&on);
        for audio_type in ["default", "alert", "media", "speechRecognition", "compatibility"] {
            assert_eq!(
                format(&base_info, 100, audio_type),
                format(&on_info, 100, audio_type),
                "{audio_type}"
            );
        }
    }

    #[test]
    fn top_level_keys_keep_the_kotlin_order() {
        let mut full = config();
        full.hevc = true;
        full.main_buffered_audio = true;
        full.video_in_car = true;
        full.icons = vec![AirPlayIcon {
            width_pixels: 1,
            height_pixels: 1,
            data: vec![1],
        }];
        assert_eq!(
            keys(&AirPlayInfoPlist::build(&full)),
            [
                "sourceVersion",
                "features",
                "statusFlags",
                "model",
                "manufacturer",
                "deviceID",
                "bluetoothIDs",
                "name",
                "rightHandDrive",
                "keepAliveLowPower",
                "keepAliveSendStatsAsBody",
                "modes",
                "audioLatencies",
                "audioFormats",
                "extendedFeatures",
                "displays",
                "hidDevices",
                "oemIconVisible",
                "oemIconLabel",
                "oemIcons",
                "hevcInfo",
                "mainBufferedInfo",
                "videoPlaybackInfo",
            ]
        );
        assert_eq!(
            keys(&AirPlayInfoPlist::build(&AirPlayConfig {
                disable_audio_output: true,
                ..config()
            })),
            [
                "sourceVersion",
                "features",
                "statusFlags",
                "model",
                "manufacturer",
                "deviceID",
                "bluetoothIDs",
                "name",
                "rightHandDrive",
                "keepAliveLowPower",
                "keepAliveSendStatsAsBody",
                "modes",
                "extendedFeatures",
                "displays",
                "hidDevices",
                "oemIconVisible",
            ]
        );
    }

    #[test]
    fn nested_key_orders_and_value_types_match_the_kotlin() {
        let mut main = AirPlayDisplayConfig::new(1280, 720);
        main.initial_url = Some("carplay://".to_owned());
        main.main_display_corner_masks = Some(true);
        let mut areas = AirPlayViewArea::new(1280, 720);
        areas.dock_edge = Some(1);
        main.view_areas = Some(vec![areas, AirPlayViewArea::new(640, 720)]);
        let info = AirPlayInfoPlist::build(&with_main(main));
        let display = single_display(&info);
        assert_eq!(
            keys(display),
            [
                "uuid",
                "type",
                "maxFPS",
                "widthPixels",
                "heightPixels",
                "widthPhysical",
                "heightPhysical",
                "features",
                "primaryInputDevice",
                "uiAppearanceMode",
                "uiAppearanceSetting",
                "mapAppearanceMode",
                "mapAppearanceSetting",
                "viewAreas",
                "initialViewArea",
                "cornerMasks",
                "viewAreaTransitionControl",
                "initialURL",
            ]
        );
        assert_eq!(display["features"], Value::Int(0x0a));
        assert_eq!(display["type"], Value::Int(110));
        assert_eq!(
            keys(dicts(display, "viewAreas")[0]),
            [
                "widthPixels",
                "heightPixels",
                "originXPixels",
                "originYPixels",
                "viewAreaStatusBarEdge",
                "safeArea"
            ]
        );
        assert_eq!(
            keys(dicts(display, "viewAreas")[0]["safeArea"].as_dict().unwrap()),
            [
                "widthPixels",
                "heightPixels",
                "originXPixels",
                "originYPixels",
                "drawUIOutsideSafeArea"
            ]
        );
        assert_eq!(info["statusFlags"], Value::Int(4));
        assert_eq!(
            info["bluetoothIDs"],
            Value::Array(vec![Value::from("02:00:00:00:00:02")])
        );
        let modes = info["modes"].as_dict().unwrap();
        assert_eq!(keys(modes), ["resources", "appStates"]);
        assert_eq!(
            keys(dicts(modes, "resources")[0]),
            [
                "resourceID",
                "transferType",
                "transferPriority",
                "takeConstraint",
                "borrowConstraint",
                "unborrowConstraint"
            ]
        );
        assert_eq!(info["hidDevices"].as_array().map(<[Value]>::len), Some(4));
        let latencies = dicts(&info, "audioLatencies");
        assert_eq!(latencies.len(), 9);
        assert_eq!(
            keys(latencies[0]),
            ["type", "inputLatencyMicros", "outputLatencyMicros"]
        );
        assert_eq!(
            keys(latencies[1]),
            ["type", "inputLatencyMicros", "outputLatencyMicros", "audioType"]
        );
        assert_eq!(
            keys(format(&info, 100, "telephony")),
            ["type", "audioType", "audioOutputFormats"]
        );
        assert_eq!(
            AirPlayInfoPlist::view_area_command(0, 2)
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["type", "params"]
        );
    }
}
