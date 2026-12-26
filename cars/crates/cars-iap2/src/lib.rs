// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/wire/Iap2Wire.kt, com/shilapi/xcertplay/iap2/session/Iap2Session.kt).

pub mod body;
pub mod catalog;
pub mod control;
pub mod csm_channel;
pub mod link;
pub mod message;
pub mod session;
pub mod testing;
pub mod trace;
pub mod wire;

pub use catalog::{Iap2Confidence, Iap2Direction, Iap2Endpoint, Iap2FieldSpec, Iap2WireType};
pub use control::identification::{
    Iap2IdentificationClient, Iap2IdentificationConfig, Iap2IdentificationError, Iap2RejectedMessageList,
    Iap2WirelessIdentification, Iap2WirelessLinkRole,
};
pub use control::location::Iap2LocationProvider;
pub use control::mfi_auth::Iap2MfiAuthenticationClient;
pub use control::vehicle_status::{EvChargingConnectors, VehicleStatusProvider, VehicleStatusSnapshot};
pub use control::wired::{
    Iap2WiredCarPlayEndpoint, Iap2WiredControlClient, Iap2WiredControlResult, Iap2WiredControlStage,
    Iap2WiredControlTerminal, StartAgain, WiredControlArgs,
};
pub use control::wireless::{
    Iap2StartSessionSent, Iap2WirelessCarPlayEndpoint, Iap2WirelessControlClient, Iap2WirelessControlResult,
    Iap2WirelessControlStage, Iap2WirelessControlTerminal, Iap2WirelessSecurity, WirelessControlArgs,
};
pub use link::file_transfer::{ArtworkSink, Iap2ArtworkTransfer};
pub use session::Iap2Session;
pub use wire::parameter::{Iap2Frame, Iap2Parameter, Iap2ParameterList};

#[derive(Debug, thiserror::Error)]
pub enum Iap2Error {
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Closed(String),
    #[error("{0}")]
    TimedOut(String),
    #[error(transparent)]
    Identification(Box<Iap2IdentificationError>),
    #[error(transparent)]
    Mfi(#[from] cars_mfi::MfiError),
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    IllegalState(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<Iap2IdentificationError> for Iap2Error {
    fn from(error: Iap2IdentificationError) -> Self {
        Iap2Error::Identification(Box::new(error))
    }
}

/// What the control clients need from a session; lets them be tested against scripted peers.
pub trait CsmSession: Send + Sync {
    fn await_ready(&self, timeout_millis: u64) -> bool;
    fn send(&self, frame: &Iap2Frame, timeout_millis: u64) -> Result<(), Iap2Error>;
    fn recv(&self, timeout_millis: u64) -> Result<Option<Iap2Frame>, Iap2Error>;
    fn is_closed(&self) -> bool;
    fn close(&self);
}
