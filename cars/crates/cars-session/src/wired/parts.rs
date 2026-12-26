// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/orchestration/CarPlayController.kt).

use std::sync::Arc;

use cars_airplay::{AirPlayMediaHandler, CarPlayMediaEngine, MediaSink};
use cars_core::{Diag, DuplexStream};
use cars_iap2::{
    ArtworkSink, CsmSession, Iap2MfiAuthenticationClient, Iap2Session, Iap2WiredControlClient, Iap2WiredControlResult,
    WiredControlArgs,
};
use cars_mfi::MfiAuthenticator;
use cars_usb::direct::{DirectAttachOptions, attach_direct_using};
use cars_usb::lockdown::carkit::{TlsConnect, default_tls_connect};
use cars_usb::system::{NCM_APPEAR_TIMEOUT_MILLIS, attach_system_within};
use cars_usb::{
    DeviceConnector, LockdownPairRecord, LockdownPairingClient, PairRecordsFor, SystemNcmLookup, UsbHost, UsbmuxdAddr,
    WiredAttachment,
};

use crate::SessionError;

/// What a wired bring-up takes from the machine; tests substitute fakes.
pub trait WiredParts: Send + Sync {
    fn mfi(&self) -> Option<Arc<dyn MfiAuthenticator>>;
    /// Blocks until an iPhone is attached and its transport is open, or fails.
    fn attach(&self, on_progress: &Diag) -> Result<WiredAttachment, SessionError>;
    /// `attach` that gives up once `is_cancelled` returns true, closing whatever it opened.
    fn attach_until(
        &self,
        on_progress: &Diag,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<WiredAttachment, SessionError> {
        let _ = is_cancelled;
        self.attach(on_progress)
    }
    fn media(&self, sink: Arc<dyn MediaSink>, microphone_enabled: bool) -> Arc<dyn AirPlayMediaHandler>;
    /// How Lockdown sessions and services are upgraded to TLS with a pair record.
    fn tls(&self) -> TlsConnect {
        default_tls_connect()
    }
    /// Pairs with the iPhone behind `connector`; the user taps Trust on it within `total_timeout_millis`.
    fn pair(
        &self,
        connector: Arc<dyn DeviceConnector>,
        label: &str,
        host_id: &str,
        system_buid: &str,
        total_timeout_millis: u64,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<LockdownPairRecord, SessionError> {
        let paired = LockdownPairingClient::new(connector).pair(
            label,
            host_id,
            system_buid,
            total_timeout_millis,
            is_cancelled,
        )?;
        Ok(paired.pair_record().clone())
    }
    /// The iAP2 session on the carkit stream; `on_artwork` hears every completed artwork transfer.
    fn iap2(&self, carkit: Arc<dyn DuplexStream>, on_trace: Diag, on_artwork: ArtworkSink) -> Arc<dyn CsmSession> {
        Iap2Session::open(carkit, "wired", on_trace, on_artwork)
    }
    /// The wired iAP2 control loop on the carkit session.
    fn control(
        &self,
        session: Arc<dyn CsmSession>,
        mfi: Arc<dyn MfiAuthenticator>,
        args: WiredControlArgs,
    ) -> Result<Iap2WiredControlResult, SessionError> {
        Ok(Iap2WiredControlClient::new(session, Iap2MfiAuthenticationClient::new(mfi)).run(args)?)
    }
}

/// The DirectUsb strategy: this process switches the iPhone to CarPlay and runs USBMUX and NCM itself.
pub struct DirectUsbParts {
    host: Arc<dyn UsbHost>,
    pair_records: Arc<PairRecordsFor>,
    mfi: Option<Arc<dyn MfiAuthenticator>>,
    options: DirectAttachOptions,
}

impl DirectUsbParts {
    /// Each iPhone's Lockdown pair record is kept in the source `pair_records` gives for its UDID.
    pub fn new(
        host: Arc<dyn UsbHost>,
        pair_records: Arc<PairRecordsFor>,
        mfi: Option<Arc<dyn MfiAuthenticator>>,
    ) -> Self {
        Self::with_options(host, pair_records, mfi, DirectAttachOptions::default())
    }

    pub fn with_options(
        host: Arc<dyn UsbHost>,
        pair_records: Arc<PairRecordsFor>,
        mfi: Option<Arc<dyn MfiAuthenticator>>,
        options: DirectAttachOptions,
    ) -> Self {
        Self {
            host,
            pair_records,
            mfi,
            options,
        }
    }
}

impl WiredParts for DirectUsbParts {
    fn mfi(&self) -> Option<Arc<dyn MfiAuthenticator>> {
        self.mfi.clone()
    }

    fn attach(&self, on_progress: &Diag) -> Result<WiredAttachment, SessionError> {
        self.attach_until(on_progress, &|| false)
    }

    fn attach_until(
        &self,
        on_progress: &Diag,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<WiredAttachment, SessionError> {
        Ok(attach_direct_using(
            self.host.clone(),
            self.pair_records.as_ref(),
            self.options.clone(),
            on_progress.clone(),
            is_cancelled,
        )?)
    }

    fn media(&self, sink: Arc<dyn MediaSink>, microphone_enabled: bool) -> Arc<dyn AirPlayMediaHandler> {
        CarPlayMediaEngine::new(sink, microphone_enabled)
    }
}

/// The SystemUsbmuxd strategy: the OS keeps the iPhone; its usbmuxd, pair record and NCM interface are used.
pub struct SystemUsbmuxdParts {
    usbmuxd: UsbmuxdAddr,
    udid: Option<String>,
    ncm: Arc<dyn SystemNcmLookup>,
    mfi: Option<Arc<dyn MfiAuthenticator>>,
    ncm_timeout_millis: u64,
}

impl SystemUsbmuxdParts {
    /// The iPhone with `udid`, or the first one usbmuxd lists when it is None.
    pub fn new(
        usbmuxd: UsbmuxdAddr,
        udid: Option<String>,
        ncm: Arc<dyn SystemNcmLookup>,
        mfi: Option<Arc<dyn MfiAuthenticator>>,
    ) -> Self {
        Self {
            usbmuxd,
            udid,
            ncm,
            mfi,
            ncm_timeout_millis: NCM_APPEAR_TIMEOUT_MILLIS,
        }
    }
}

impl WiredParts for SystemUsbmuxdParts {
    fn mfi(&self) -> Option<Arc<dyn MfiAuthenticator>> {
        self.mfi.clone()
    }

    fn attach(&self, on_progress: &Diag) -> Result<WiredAttachment, SessionError> {
        self.attach_until(on_progress, &|| false)
    }

    fn attach_until(
        &self,
        on_progress: &Diag,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<WiredAttachment, SessionError> {
        Ok(attach_system_within(
            self.usbmuxd.clone(),
            self.udid.as_deref(),
            self.ncm.as_ref(),
            self.ncm_timeout_millis,
            on_progress.clone(),
            is_cancelled,
        )?)
    }

    fn media(&self, sink: Arc<dyn MediaSink>, microphone_enabled: bool) -> Arc<dyn AirPlayMediaHandler> {
        CarPlayMediaEngine::new(sink, microphone_enabled)
    }
}
