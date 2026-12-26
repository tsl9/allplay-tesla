// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/session/WirelessBootstrapTest.kt, WirelessBootstrapBringUpTest.kt, WirelessBootstrapDataTest.kt).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use cars_airplay::{AirPlayConfig, AudioStreamId, MediaSink};
use cars_core::DuplexStream;
use cars_iap2::{Iap2ArtworkTransfer, Iap2Frame, Iap2LocationProvider};
use cars_platform::PairingPrompt;
use cars_plist::{Dict, Value, bplist, dict};
use parking_lot::Mutex;

use super::fixture::*;
use super::*;
use crate::data::feed::{DataLink, NoPhoneDataTap};

const RETRY: u64 = 300;

fn command(command_type: &str, params: Dict) -> Vec<u8> {
    bplist::encode(&Value::Dict(dict! { "type" => command_type, "params" => params })).unwrap()
}

// A new iPhone needs time for the driver to accept CarPlay on it; one that paired before only has to join the Wi-Fi,
// so a phone that lost the Wi-Fi meanwhile gets the network again after seconds, not minutes.
#[test]
fn the_bluetooth_bootstrap_waits_minutes_for_a_new_iphone_and_seconds_for_a_known_one() {
    for (known_iphone, join_timeout_millis, expected) in [
        (false, 30_000, 5 * 60_000),
        (true, 30_000, 30_000),
        (true, 20_000, 20_000),
    ] {
        let harness = Harness::with(HarnessOptions {
            known_iphone,
            join_timeout_millis,
            ..HarnessOptions::default()
        });
        let parts = harness.first_parts();
        await_true(|| !parts.bootstrap_timeouts.lock().is_empty());
        assert_eq!(parts.bootstrap_timeouts.lock()[0], expected);
    }
}

#[test]
fn ending_an_inactive_session_does_not_restart() {
    let harness = Harness::new();
    let port = harness.next_port();
    // A /info probe or a pairing retry: connects, asks, leaves without RECORD.
    assert_ok(&RtspClient::new(port).request("OPTIONS", "*", &[]));
    std::thread::sleep(Duration::from_millis(500));

    assert_eq!(harness.stacks.load(Ordering::SeqCst), 1);
    assert_ok(&RtspClient::new(port).request("OPTIONS", "*", &[]));
}

#[test]
fn ending_an_active_session_restarts_once() {
    let harness = Harness::new();
    let port = harness.next_port();
    // Both sessions go active before either ends, so both ends come from the same stack.
    let mut clients: Vec<RtspClient> = (0..2)
        .map(|_| {
            let mut client = RtspClient::new(port);
            assert_ok(&client.request("RECORD", "*", &[]));
            client
        })
        .collect();

    drop(clients.remove(0));
    harness.next_port();
    drop(clients.remove(0));
    std::thread::sleep(Duration::from_millis(500));

    assert_eq!(harness.stacks.load(Ordering::SeqCst), 2);
    assert!(
        harness.previous_port_free.load(Ordering::SeqCst),
        "the replaced listener's port {port} is still bound"
    );
}

// A session that goes active is the link, until it ends. The keyframe through the screens is CarPlayLink's (T3-02).
#[test]
fn an_active_session_is_the_link() {
    let (links_tx, links) = crossbeam_channel::unbounded::<bool>();
    let harness = Harness::with(HarnessOptions {
        on_link: Arc::new(move |link| {
            let _ = links_tx.send(link.is_some());
        }),
        ..HarnessOptions::default()
    });
    {
        let mut client = RtspClient::new(harness.next_port());
        assert_ok(&client.request("RECORD", "*", &[]));
        assert_eq!(links.recv_timeout(TIMEOUT), Ok(true));
    }
    assert_eq!(links.recv_timeout(TIMEOUT), Ok(false));
}

#[test]
fn bluetooth_loss_after_joining_keeps_the_wi_fi_session() {
    let harness = Harness::new();
    let port = harness.next_port();
    let mut client = RtspClient::new(port);
    assert_ok(&client.request("RECORD", "*", &[]));
    let parts = harness.last_parts();
    await_true(|| parts.tunnel_handler().is_some());

    parts.link.end_from_peer();
    std::thread::sleep(Duration::from_millis(500));

    assert_eq!(harness.stacks.load(Ordering::SeqCst), 1);
    assert_ok(&client.request("OPTIONS", "*", &[]));
}

#[test]
fn handoff_closes_the_bluetooth_bootstrap_once_and_keeps_the_wi_fi_session() {
    let harness = Harness::new();
    let port = harness.next_port();
    let mut client = RtspClient::new(port);
    assert_ok(&client.request("RECORD", "*", &[]));
    let parts = harness.last_parts();
    await_true(|| parts.tunnel_handler().is_some());
    let tunnel = Arc::new(SilentStream::default());
    assert!((parts.tunnel_handler().unwrap())(
        tunnel.clone() as Arc<dyn DuplexStream>
    ));
    await_true(|| parts.ready_runs.load(Ordering::SeqCst) == 1);

    let disable_bluetooth = command("disableBluetooth", Dict::new());
    assert_ok(&client.request("POST", "/command", &disable_bluetooth));
    await_true(|| parts.link.closes.load(Ordering::SeqCst) > 0);
    assert_ok(&client.request("POST", "/command", &disable_bluetooth));
    std::thread::sleep(Duration::from_millis(300));

    assert_eq!(parts.link.closes.load(Ordering::SeqCst), 1);
    assert_eq!(tunnel.closes.load(Ordering::SeqCst), 0);
    assert_eq!(harness.stacks.load(Ordering::SeqCst), 1);
    assert_ok(&client.request("OPTIONS", "*", &[]));
    assert!(harness.logged("wireless handoff ready; closing Bluetooth bootstrap transport"));
}

// The start screen tells the driver what the app is waiting for.
#[test]
fn the_bring_up_reports_its_progress() {
    let harness = Harness::new();
    harness.next_port();

    assert_eq!(harness.status(), Some(LinkStatus::Starting));
    assert_eq!(harness.status(), Some(LinkStatus::CallingPhone));
    assert_eq!(harness.status(), Some(LinkStatus::Joining { known_phone: false }));
}

#[test]
fn the_bring_up_passes_on_what_pairing_asks_of_the_user() {
    let harness = Harness::with(HarnessOptions {
        pairing_prompts: vec![PairingPrompt::Unlock, PairingPrompt::ConfirmCode(892_734)],
        ..HarnessOptions::default()
    });
    harness.next_port();

    assert_eq!(harness.status(), Some(LinkStatus::Starting));
    assert_eq!(harness.status(), Some(LinkStatus::CallingPhone));
    assert_eq!(
        harness.status(),
        Some(LinkStatus::BluetoothPairing(PairingPrompt::Unlock))
    );
    assert_eq!(
        harness.status(),
        Some(LinkStatus::BluetoothPairing(PairingPrompt::ConfirmCode(892_734)))
    );
    assert_eq!(harness.status(), Some(LinkStatus::Joining { known_phone: false }));
}

fn changing_settings() -> (Arc<Mutex<SessionConfig>>, ReadConfig) {
    let settings = Arc::new(Mutex::new(session_config(30_000)));
    let reading = settings.clone();
    (settings, Arc::new(move || Ok(reading.lock().clone())))
}

// Not ported: "a game's display taken after the reading reaches the app as the iPhone connects" (AltScreen and game
// displays are left out of this port).
#[test]
fn each_bring_up_advertises_the_screens_the_settings_have_as_it_starts() {
    let (settings, read_config) = changing_settings();
    let harness = Harness::with(HarnessOptions {
        read_config: Some(read_config),
        ..HarnessOptions::default()
    });
    let first: AirPlayConfig = harness.advertised.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(first.main.width_pixels, 1280);
    assert_eq!(first.bt_mac, RADIO);
    assert_ne!(first.port, 0);

    settings.lock().screen.width = 1920;
    settings.lock().screen.height = 1080;
    harness.restart();

    let next = harness.advertised.recv_timeout(TIMEOUT).unwrap();
    assert_eq!((next.main.width_pixels, next.main.height_pixels), (1920, 1080));
}

#[test]
fn a_bring_up_takes_the_network_from_its_reading_of_the_settings() {
    let (settings, read_config) = changing_settings();
    let harness = Harness::with(HarnessOptions {
        read_config: Some(read_config),
        ..HarnessOptions::default()
    });
    let first = harness.first_parts();
    await_true(|| !first.networks.lock().is_empty());
    assert_eq!(*first.networks.lock(), vec!["Home".to_owned()]);

    if let Some(wifi) = settings.lock().wifi.as_mut() {
        wifi.ssid = "Office".to_owned();
    }
    harness.restart();

    await_true(|| harness.parts.lock().len() == 2);
    let next = harness.last_parts();
    await_true(|| !next.networks.lock().is_empty());
    assert_eq!(*next.networks.lock(), vec!["Office".to_owned()]);
}

#[test]
fn settings_that_cannot_be_read_fail_the_bring_up_with_the_reason() {
    let harness = Harness::with(HarnessOptions {
        read_config: Some(Arc::new(|| {
            Err(SessionError::InvalidArgument("screen.width must be even".to_owned()))
        })),
        ..HarnessOptions::default()
    });

    assert_eq!(harness.status(), Some(LinkStatus::Starting));
    assert_eq!(
        harness.status(),
        Some(LinkStatus::Failed {
            message: "screen.width must be even".to_owned(),
            retry_millis: RETRY_DELAY_MILLIS,
        })
    );
}

// The app logs a failure from its status; a log line of its own made every failure appear twice.
#[test]
fn a_failed_bring_up_reaches_the_log_only_through_its_status() {
    let harness = Harness::with(HarnessOptions {
        read_config: Some(Arc::new(|| {
            Err(SessionError::InvalidArgument("screen.width must be even".to_owned()))
        })),
        ..HarnessOptions::default()
    });

    assert_eq!(harness.status(), Some(LinkStatus::Starting));
    assert!(matches!(harness.status(), Some(LinkStatus::Failed { .. })));
    let logs = harness.logs.lock().clone();
    assert!(
        !logs.iter().any(|line| line.contains("screen.width must be even")),
        "{logs:#?}"
    );
}

fn failing_bootstrap(
    retry_millis: u64,
    error: fn() -> SessionError,
) -> (Arc<WirelessBootstrap>, crossbeam_channel::Receiver<LinkStatus>) {
    let (status_tx, statuses) = crossbeam_channel::unbounded();
    let bootstrap = WirelessBootstrap::new(
        session_config(30_000),
        Arc::new(NoSink),
        Arc::new(NoListener),
        Arc::new(NoPhoneDataTap),
        carplay(false),
        retry_millis,
        Arc::new(move || Err(error())),
    );
    bootstrap.set_on_status(Arc::new(move |status| {
        let _ = status_tx.send(status);
    }));
    (bootstrap, statuses)
}

// Missing MFi files stopped the start in the caller's thread, so the reason reached only the console.
#[test]
fn parts_that_cannot_be_made_fail_the_bring_up_with_the_reason() {
    let (bootstrap, statuses) = failing_bootstrap(RETRY_DELAY_MILLIS, || {
        SessionError::InvalidArgument("Offline MFi directory is missing or invalid".to_owned())
    });

    bootstrap.start();

    assert_eq!(statuses.recv_timeout(TIMEOUT), Ok(LinkStatus::Starting));
    assert_eq!(
        statuses.recv_timeout(TIMEOUT),
        Ok(LinkStatus::Failed {
            message: "Offline MFi directory is missing or invalid".to_owned(),
            retry_millis: 5_000,
        })
    );
    bootstrap.close();
}

// The iPhone away: each failed bring-up starts the next one after its wait, on and on.
#[test]
fn bring_up_retries_after_a_failure() {
    let (bootstrap, statuses) = failing_bootstrap(RETRY, || {
        SessionError::Io(std::io::Error::other("RFCOMM connect failed"))
    });
    let failed = LinkStatus::Failed {
        message: "RFCOMM connect failed".to_owned(),
        retry_millis: RETRY,
    };
    bootstrap.start();
    assert_eq!(statuses.recv_timeout(TIMEOUT), Ok(LinkStatus::Starting));
    assert_eq!(statuses.recv_timeout(TIMEOUT), Ok(failed.clone()));
    let failed_at = Instant::now();

    assert_eq!(statuses.recv_timeout(TIMEOUT), Ok(LinkStatus::Starting));
    assert!(
        failed_at.elapsed() >= Duration::from_millis(RETRY * 9 / 10),
        "retried before its wait"
    );
    assert_eq!(statuses.recv_timeout(TIMEOUT), Ok(failed));
    bootstrap.close();
}

// Disconnect: a failed bring-up retries after its wait, but not once stopped; Connect starts it again.
#[test]
fn a_stopped_bring_up_stays_stopped_until_it_is_started() {
    let (bootstrap, statuses) = failing_bootstrap(RETRY, || SessionError::InvalidArgument("no MFi files".to_owned()));
    bootstrap.start();
    assert_eq!(statuses.recv_timeout(TIMEOUT), Ok(LinkStatus::Starting));
    assert!(matches!(statuses.recv_timeout(TIMEOUT), Ok(LinkStatus::Failed { .. })));

    bootstrap.stop();

    assert!(
        statuses.recv_timeout(Duration::from_millis(RETRY * 3)).is_err(),
        "no retry after the stop"
    );
    bootstrap.start();
    assert_eq!(statuses.recv_timeout(TIMEOUT), Ok(LinkStatus::Starting));
    bootstrap.close();
    await_true(|| bootstrap.threads_finished());
}

#[derive(Default)]
struct DuckingSink {
    ducks: Mutex<Vec<(bool, Dict)>>,
}

impl MediaSink for DuckingSink {
    fn on_audio_duck(&self, ducked: bool, params: &Dict) {
        self.ducks.lock().push((ducked, params.clone()));
    }

    fn on_audio_stopped(&self, _id: &AudioStreamId) {}
}

// The iPhone brackets each navigation prompt with duckAudio and unduckAudio; every command reaches the log.
#[test]
fn duck_commands_reach_a_sink_that_ducks_and_the_sessions_end_unducks() {
    let sink = Arc::new(DuckingSink::default());
    let harness = Harness::with(HarnessOptions {
        sink: sink.clone(),
        ..HarnessOptions::default()
    });
    let port = harness.next_port();
    {
        let mut client = RtspClient::new(port);
        assert_ok(&client.request("RECORD", "*", &[]));
        let duck = command("duckAudio", dict! { "durationMs" => 500i64, "volume" => 0.2 });
        assert_ok(&client.request("POST", "/command", &duck));

        await_true(|| !sink.ducks.lock().is_empty());
        assert_eq!(
            sink.ducks.lock()[0],
            (true, dict! { "durationMs" => 500i64, "volume" => 0.2 })
        );
        assert!(
            harness.logged("airplay command duckAudio: durationMs=500, volume=0.2"),
            "{:?}",
            harness.logs.lock()
        );
    }
    // The connection dropped mid-prompt: no unduckAudio will come.
    await_true(|| sink.ducks.lock().len() >= 2);
    assert!(!sink.ducks.lock()[1].0);
}

#[derive(Default)]
struct RecordingTap {
    frames: Mutex<Vec<(DataLink, u16)>>,
    ends: AtomicUsize,
}

impl PhoneDataTap for RecordingTap {
    fn on_frame(&self, link: DataLink, frame: &Iap2Frame) {
        self.frames.lock().push((link, frame.message_id()));
    }

    fn on_artwork(&self, _link: DataLink, _transfer: &Iap2ArtworkTransfer) {}

    fn on_session_ended(&self) {
        self.ends.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn data_frames_from_both_iap2_links_reach_the_data_tap() {
    let tap = Arc::new(RecordingTap::default());
    let harness = Harness::with(HarnessOptions {
        tap: tap.clone(),
        ..HarnessOptions::default()
    });
    let mut client = RtspClient::new(harness.next_port());
    assert_ok(&client.request("RECORD", "*", &[]));
    let parts = harness.last_parts();
    await_true(|| parts.tunnel_handler().is_some());
    assert!((parts.tunnel_handler().unwrap())(Arc::new(SilentStream::default())));
    await_true(|| tap.frames.lock().len() >= 2);

    let mut frames = tap.frames.lock().clone();
    frames.sort_by_key(|(link, _)| link.label());
    assert_eq!(
        frames,
        vec![(DataLink::Bluetooth, POWER_UPDATE), (DataLink::Wifi, POWER_UPDATE)]
    );
}

struct Gps;

impl Iap2LocationProvider for Gps {
    fn start(&self) -> bool {
        true
    }

    fn stop(&self) {}

    fn latest_nmea(&self) -> Option<String> {
        None
    }
}

// The location the tunnel identifies with and runs with; the Bluetooth link offers none, so it gets none. The paced
// GPS and wheel speed of ChairPlay's spoofed GPS are not ported.
#[test]
fn the_tunnel_offers_the_location_when_there_is_one() {
    let harness = Harness::new();
    harness
        .bootstrap
        .set_new_location(Arc::new(|| Some(Arc::new(Gps) as Arc<dyn Iap2LocationProvider>)));
    let mut client = RtspClient::new(harness.next_port());
    assert_ok(&client.request("RECORD", "*", &[]));
    let parts = harness.last_parts();
    await_true(|| parts.tunnel_handler().is_some());
    assert!((parts.tunnel_handler().unwrap())(Arc::new(SilentStream::default())));
    await_true(|| parts.runs.lock().len() >= 2);

    let runs = parts.runs.lock();
    let (bluetooth, bluetooth_location) = &runs[0];
    let (tunnel, tunnel_location) = &runs[1];
    assert!(!bluetooth_location);
    assert!(!bluetooth.location_information_enabled);
    assert!(tunnel_location);
    assert!(tunnel.location_information_enabled);
}

#[test]
fn the_tunnel_offers_no_location_without_one() {
    let harness = Harness::new();
    let mut client = RtspClient::new(harness.next_port());
    assert_ok(&client.request("RECORD", "*", &[]));
    let parts = harness.last_parts();
    await_true(|| parts.tunnel_handler().is_some());
    assert!((parts.tunnel_handler().unwrap())(Arc::new(SilentStream::default())));
    await_true(|| parts.runs.lock().len() >= 2);

    let runs = parts.runs.lock();
    assert!(!runs[1].1);
    assert!(!runs[1].0.location_information_enabled);
}

#[test]
fn the_end_of_an_active_session_clears_the_data() {
    let tap = Arc::new(RecordingTap::default());
    let harness = Harness::with(HarnessOptions {
        tap: tap.clone(),
        ..HarnessOptions::default()
    });
    let port = harness.next_port();
    assert_ok(&RtspClient::new(port).request("RECORD", "*", &[]));
    harness.next_port();

    assert_eq!(tap.ends.load(Ordering::SeqCst), 1);
}

// An iPhone that takes CarPlayStartSession but never opens AirPlay held the bring-up for the whole join timeout.
#[test]
fn no_airplay_connection_after_the_start_session_fails_the_bring_up() {
    let harness = Harness::with(HarnessOptions {
        start_session: true,
        first_tcp_millis: Some(200),
        retry_millis: RETRY,
        ..HarnessOptions::default()
    });
    let started = Instant::now();

    assert_eq!(harness.status(), Some(LinkStatus::Starting));
    assert_eq!(harness.status(), Some(LinkStatus::CallingPhone));
    assert_eq!(harness.status(), Some(LinkStatus::Joining { known_phone: false }));
    assert_eq!(
        harness.status(),
        Some(LinkStatus::Failed {
            message: "No AirPlay TCP after CarPlay StartSession".to_owned(),
            retry_millis: RETRY,
        })
    );
    assert!(started.elapsed() < Duration::from_millis(30_000 / 2));
    assert!(harness.first_parts().link.closes.load(Ordering::SeqCst) >= 1);
    assert_eq!(harness.status(), Some(LinkStatus::Starting));

    harness.bootstrap.close();
    await_true(|| harness.bootstrap.threads_finished());
}

#[test]
fn a_closed_stack_stops_its_first_connection_limit() {
    let harness = Harness::with(HarnessOptions {
        start_session: true,
        first_tcp_millis: Some(5_000),
        retry_millis: RETRY,
        ..HarnessOptions::default()
    });
    let parts = harness.last_parts();
    await_true(|| !parts.runs.lock().is_empty());

    harness.bootstrap.stop();

    let deadline = Instant::now() + Duration::from_millis(2_000);
    while !harness.bootstrap.threads_finished() {
        assert!(Instant::now() < deadline, "the limit's timer outlived its stack");
        std::thread::sleep(Duration::from_millis(10));
    }
    while let Ok(status) = harness.statuses.try_recv() {
        assert!(!matches!(status, LinkStatus::Failed { .. }), "{status:?}");
    }
}

/// Stops a bring-up held at `stage`, lets the stage go on, and checks that nothing of it is left.
fn stop_at(stage: Stage) {
    let (gate, handle) = gate(stage);
    let harness = Harness::with(HarnessOptions {
        gate: Some(gate),
        retry_millis: RETRY,
        ..HarnessOptions::default()
    });
    assert_eq!(harness.status(), Some(LinkStatus::Starting));
    handle.reached.recv_timeout(TIMEOUT).unwrap();
    let port = harness.advertised.try_recv().ok().map(|config| config.port);
    while harness.statuses.try_recv().is_ok() {}

    harness.bootstrap.stop();
    handle.release.send(()).unwrap();

    await_true(|| harness.bootstrap.threads_finished());
    if let Some(port) = port {
        assert!(bindable(port), "{stage:?}: port {port} is still bound");
    }
    if let Some(parts) = harness.parts.lock().last() {
        await_true(|| parts.network_closes.load(Ordering::SeqCst) == 1);
        if parts.connected.load(Ordering::SeqCst) {
            await_true(|| parts.link.closes.load(Ordering::SeqCst) >= 1);
        }
    }
    std::thread::sleep(Duration::from_millis(RETRY * 2));
    assert!(
        harness.statuses.try_recv().is_err(),
        "{stage:?}: a stopped stack said more"
    );
    assert_eq!(
        harness.stacks.load(Ordering::SeqCst),
        1,
        "{stage:?}: retried after the stop"
    );
    assert!(harness.bootstrap.threads_finished());
}

#[test]
fn stop_during_every_bring_up_stage_leaves_no_thread_and_no_listening_socket() {
    for stage in [
        Stage::MakeParts,
        Stage::Network,
        Stage::Media,
        Stage::Radio,
        Stage::Advertise,
        Stage::ConnectIphone,
    ] {
        stop_at(stage);
    }
}

#[test]
fn stop_during_the_bluetooth_control_loop_closes_its_session_and_the_listener() {
    let harness = Harness::with(HarnessOptions {
        retry_millis: RETRY,
        ..HarnessOptions::default()
    });
    let port = harness.next_port();
    let parts = harness.last_parts();
    await_true(|| !parts.runs.lock().is_empty());

    harness.bootstrap.stop();

    await_true(|| harness.bootstrap.threads_finished());
    assert_eq!(parts.link.closes.load(Ordering::SeqCst), 1);
    assert_eq!(parts.advertisement_closes.load(Ordering::SeqCst), 1);
    assert_eq!(parts.network_closes.load(Ordering::SeqCst), 1);
    assert!(bindable(port));
    assert!(parts.tunnel_handler().is_none());
    std::thread::sleep(Duration::from_millis(RETRY * 2));
    assert_eq!(harness.stacks.load(Ordering::SeqCst), 1);
}

#[test]
fn stop_during_the_tunnel_control_loop_closes_the_tunnel_and_the_session() {
    let harness = Harness::with(HarnessOptions {
        retry_millis: RETRY,
        ..HarnessOptions::default()
    });
    let port = harness.next_port();
    let mut client = RtspClient::new(port);
    assert_ok(&client.request("RECORD", "*", &[]));
    let parts = harness.last_parts();
    await_true(|| parts.tunnel_handler().is_some());
    let tunnel = Arc::new(SilentStream::default());
    assert!((parts.tunnel_handler().unwrap())(tunnel.clone()));
    await_true(|| parts.ready_runs.load(Ordering::SeqCst) == 1);

    harness.bootstrap.stop();

    await_true(|| harness.bootstrap.threads_finished());
    assert_eq!(tunnel.closes.load(Ordering::SeqCst), 1);
    assert!(bindable(port));
    std::thread::sleep(Duration::from_millis(RETRY * 2));
    assert_eq!(harness.stacks.load(Ordering::SeqCst), 1);
}

#[test]
fn a_closed_bootstrap_does_not_start_and_a_tunnel_after_the_stop_is_refused() {
    let harness = Harness::new();
    harness.next_port();
    let parts = harness.last_parts();
    await_true(|| parts.tunnel_handler().is_some());
    let handler = parts.tunnel_handler().unwrap();

    harness.bootstrap.close();
    harness.bootstrap.start();

    let tunnel = Arc::new(SilentStream::default());
    assert!(!handler(tunnel.clone()));
    assert_eq!(tunnel.closes.load(Ordering::SeqCst), 1);
    await_true(|| harness.bootstrap.threads_finished());
    assert_eq!(harness.stacks.load(Ordering::SeqCst), 1);
}

#[test]
fn screaming_names_match_the_kotlin_enums() {
    assert_eq!(screaming("ChannelClosed"), "CHANNEL_CLOSED");
    assert_eq!(screaming("WifiConfigSent"), "WIFI_CONFIG_SENT");
}

#[test]
fn the_carplay_mapping_knows_a_paired_iphone_and_keeps_the_name_it_started_with() {
    let started = session_config(30_000);
    let carplay = WirelessCarPlay::new(&started, Arc::new(|_| {}));
    assert!(!(carplay.iphone_known)());

    started.pairings.save("iphone", &[1; 32]);
    assert!((carplay.iphone_known)());

    let now = SessionConfig {
        device_name: "renamed".to_owned(),
        car_label: "Car".to_owned(),
        ..session_config(30_000)
    };
    let air_play = (carplay.air_play)(&now).unwrap();
    assert_eq!(air_play.device_name, started.device_name);
    assert_eq!(air_play.oem_label, "Car");
    assert_eq!(air_play.port, CarPlayConfig::PORT);
}
