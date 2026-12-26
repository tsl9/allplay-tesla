// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/catalog/Iap2Endpoint.kt) and ChairPlay (gradle/upstream.gradle.kts lane-field patch).

use super::{Iap2Direction, Iap2Endpoint, Iap2FieldSpec, Iap2WireType};
use crate::Iap2Error;

pub struct Iap2Endpoints;

impl Iap2Endpoints {
    pub const START_IDENTIFICATION: Iap2Endpoint = Iap2Endpoint::new(
        0x1d00,
        "StartIdentification",
        "Identification",
        Iap2Direction::IphoneToAccessory,
    );

    pub const IDENTIFICATION_INFORMATION: Iap2Endpoint = Iap2Endpoint::new(
        0x1d01,
        "IdentificationInformation",
        "Identification",
        Iap2Direction::AccessoryToIphone,
    )
    .fields(&[
        Iap2FieldSpec::new(0, "name", Iap2WireType::String).required(),
        Iap2FieldSpec::new(1, "modelIdentifier", Iap2WireType::String).required(),
        Iap2FieldSpec::new(2, "manufacturer", Iap2WireType::String).required(),
        Iap2FieldSpec::new(3, "serialNumber", Iap2WireType::String).required(),
        Iap2FieldSpec::new(4, "firmwareVersion", Iap2WireType::String).required(),
        Iap2FieldSpec::new(5, "hardwareVersion", Iap2WireType::String).required(),
        Iap2FieldSpec::new(6, "MessagesSentByAccessory", Iap2WireType::U16List).required(),
        Iap2FieldSpec::new(7, "MessagesReceivedFromDevice", Iap2WireType::U16List).required(),
        Iap2FieldSpec::new(8, "powerProvidingCapability", Iap2WireType::U8),
        Iap2FieldSpec::new(9, "maximumCurrentDrawnFromDevice", Iap2WireType::U16),
        Iap2FieldSpec::new(10, "externalAccessoryProtocols", Iap2WireType::Group),
        Iap2FieldSpec::new(12, "currentLanguage", Iap2WireType::String).required(),
        Iap2FieldSpec::new(13, "supportedLanguages", Iap2WireType::StringList).required(),
        Iap2FieldSpec::new(16, "USBHostTransport", Iap2WireType::Group).children(&[
            Iap2FieldSpec::new(0, "componentID", Iap2WireType::U16),
            Iap2FieldSpec::new(1, "name", Iap2WireType::String),
            Iap2FieldSpec::new(2, "isSupported", Iap2WireType::Void),
            Iap2FieldSpec::new(3, "interfaceNumber", Iap2WireType::U8),
            Iap2FieldSpec::new(4, "isAvailable", Iap2WireType::Void),
        ]),
        Iap2FieldSpec::new(17, "BluetoothTransport", Iap2WireType::Group).children(&[
            Iap2FieldSpec::new(0, "componentID", Iap2WireType::U16),
            Iap2FieldSpec::new(1, "name", Iap2WireType::String),
            Iap2FieldSpec::new(2, "isSupported", Iap2WireType::Void),
            Iap2FieldSpec::new(3, "bluetoothMAC", Iap2WireType::Bytes),
            Iap2FieldSpec::new(4, "transportName", Iap2WireType::String),
            Iap2FieldSpec::new(5, "isAvailable", Iap2WireType::Void),
        ]),
        Iap2FieldSpec::new(20, "VehicleInformation", Iap2WireType::Group),
        Iap2FieldSpec::new(21, "VehicleStatus", Iap2WireType::Group),
        Iap2FieldSpec::new(22, "LocationInformation", Iap2WireType::Group),
        Iap2FieldSpec::new(24, "WirelessCarPlayTransport", Iap2WireType::Group).children(&[
            Iap2FieldSpec::new(0, "componentID", Iap2WireType::U16),
            Iap2FieldSpec::new(1, "SSID", Iap2WireType::String),
            Iap2FieldSpec::new(2, "isSupported", Iap2WireType::Void),
            Iap2FieldSpec::new(3, "transportIdentifier", Iap2WireType::U16),
            Iap2FieldSpec::new(4, "isAvailable", Iap2WireType::Void),
            Iap2FieldSpec::new(5, "isEnabled", Iap2WireType::Void),
        ]),
        Iap2FieldSpec::new(30, "RouteGuidanceDisplayComponent", Iap2WireType::Group).children(&[
            Iap2FieldSpec::new(0, "Identifier", Iap2WireType::U16).required(),
            Iap2FieldSpec::new(1, "Name", Iap2WireType::String).required(),
            Iap2FieldSpec::new(2, "MaxCurrentRoadNameLength", Iap2WireType::U16),
            Iap2FieldSpec::new(3, "MaxDestinationNameLength", Iap2WireType::U16),
            Iap2FieldSpec::new(4, "MaxAfterManeuverRoadNameLength", Iap2WireType::U16),
            Iap2FieldSpec::new(5, "MaxManeuverDescriptionLength", Iap2WireType::U16),
            Iap2FieldSpec::new(6, "MaxGuidanceManeuverStorageCapacity", Iap2WireType::U16),
            // Declared last: the phone only sends 0x5204 lane guidance when the accessory says it can store it.
            Iap2FieldSpec::new(7, "MaxLaneGuidanceDescriptionLength", Iap2WireType::U16),
            Iap2FieldSpec::new(8, "MaxLaneGuidanceStorageCapacity", Iap2WireType::U16),
        ]),
    ]);

    pub const IDENTIFICATION_ACCEPTED: Iap2Endpoint = Iap2Endpoint::new(
        0x1d02,
        "IdentificationAccepted",
        "Identification",
        Iap2Direction::IphoneToAccessory,
    );

    pub const IDENTIFICATION_REJECTED: Iap2Endpoint = Iap2Endpoint::new(
        0x1d03,
        "IdentificationRejected",
        "Identification",
        Iap2Direction::Bidirectional,
    );

    pub const CANCEL_IDENTIFICATION: Iap2Endpoint = Iap2Endpoint::new(
        0x1d05,
        "CancelIdentification",
        "Identification",
        Iap2Direction::AccessoryToIphone,
    );

    pub const IDENTIFICATION_INFORMATION_UPDATE: Iap2Endpoint = Iap2Endpoint::new(
        0x1d06,
        "IdentificationInformationUpdate",
        "Identification",
        Iap2Direction::AccessoryToIphone,
    );

    pub const REQUEST_AUTHENTICATION_CERTIFICATE: Iap2Endpoint = Iap2Endpoint::new(
        0xaa00,
        "RequestAuthenticationCertificate",
        "AccAuthentication",
        Iap2Direction::IphoneToAccessory,
    );

    pub const AUTHENTICATION_CERTIFICATE: Iap2Endpoint = Iap2Endpoint::new(
        0xaa01,
        "AuthenticationCertificate",
        "AccAuthentication",
        Iap2Direction::AccessoryToIphone,
    )
    .fields(&[Iap2FieldSpec::new(0, "certificate", Iap2WireType::Bytes).required()]);

    pub const REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE: Iap2Endpoint = Iap2Endpoint::new(
        0xaa02,
        "RequestAuthenticationChallengeResponse",
        "AccAuthentication",
        Iap2Direction::IphoneToAccessory,
    )
    .fields(&[Iap2FieldSpec::new(0, "challenge", Iap2WireType::Bytes).required()]);

    pub const AUTHENTICATION_RESPONSE: Iap2Endpoint = Iap2Endpoint::new(
        0xaa03,
        "AuthenticationResponse",
        "AccAuthentication",
        Iap2Direction::AccessoryToIphone,
    )
    .fields(&[Iap2FieldSpec::new(0, "signatureResponse", Iap2WireType::Bytes).required()]);

    pub const AUTHENTICATION_FAILED: Iap2Endpoint = Iap2Endpoint::new(
        0xaa04,
        "AuthenticationFailed",
        "AccAuthentication",
        Iap2Direction::IphoneToAccessory,
    );

    pub const AUTHENTICATION_SUCCEEDED: Iap2Endpoint = Iap2Endpoint::new(
        0xaa05,
        "AuthenticationSucceeded",
        "AccAuthentication",
        Iap2Direction::IphoneToAccessory,
    );

    pub const AUTHENTICATION_CERTIFICATE_SERIAL: Iap2Endpoint = Iap2Endpoint::new(
        0xaa06,
        "AuthenticationCertificateSerial",
        "AccAuthentication",
        Iap2Direction::AccessoryToIphone,
    );

    pub const REQUEST_DEVICE_CERTIFICATE: Iap2Endpoint = Iap2Endpoint::new(
        0xaa10,
        "RequestDeviceCertificate",
        "DeviceAuthentication",
        Iap2Direction::AccessoryToIphone,
    );

    pub const DEVICE_AUTHENTICATION_CERTIFICATE: Iap2Endpoint = Iap2Endpoint::new(
        0xaa11,
        "AuthenticationCertificate",
        "DeviceAuthentication",
        Iap2Direction::IphoneToAccessory,
    );

    pub const REQUEST_DEVICE_CHALLENGE_RESPONSE: Iap2Endpoint = Iap2Endpoint::new(
        0xaa12,
        "RequestDeviceChallengeResponse",
        "DeviceAuthentication",
        Iap2Direction::AccessoryToIphone,
    );

    pub const DEVICE_AUTHENTICATION_RESPONSE: Iap2Endpoint = Iap2Endpoint::new(
        0xaa13,
        "AuthenticationResponse",
        "DeviceAuthentication",
        Iap2Direction::IphoneToAccessory,
    );

    pub const DEVICE_AUTHENTICATION_FAILED: Iap2Endpoint = Iap2Endpoint::new(
        0xaa14,
        "DeviceAuthenticationFailed",
        "DeviceAuthentication",
        Iap2Direction::AccessoryToIphone,
    );

    pub const DEVICE_AUTHENTICATION_SUCCEEDED: Iap2Endpoint = Iap2Endpoint::new(
        0xaa15,
        "DeviceAuthenticationSucceeded",
        "DeviceAuthentication",
        Iap2Direction::AccessoryToIphone,
    );

    pub const CARPLAY_AVAILABILITY: Iap2Endpoint = Iap2Endpoint::new(
        0x4300,
        "CarPlayAvailability",
        "CarPlayConnectionRequest",
        Iap2Direction::IphoneToAccessory,
    )
    .fields(&[
        Iap2FieldSpec::new(0, "wired", Iap2WireType::Group).children(&[
            Iap2FieldSpec::new(0, "wiredAvailable", Iap2WireType::U8),
            Iap2FieldSpec::new(1, "usbIdentifier", Iap2WireType::String),
        ]),
        Iap2FieldSpec::new(1, "wireless", Iap2WireType::Group).children(&[
            Iap2FieldSpec::new(0, "wirelessAvailable", Iap2WireType::U8),
            Iap2FieldSpec::new(1, "bluetoothIdentifier", Iap2WireType::String),
        ]),
        Iap2FieldSpec::new(2, "themeAssets", Iap2WireType::Group).children(&[Iap2FieldSpec::new(
            0,
            "themeAssetsAvailable",
            Iap2WireType::U8,
        )]),
    ]);

    pub const CARPLAY_START_SESSION: Iap2Endpoint = Iap2Endpoint::new(
        0x4301,
        "CarPlayStartSession",
        "CarPlayConnectionRequest",
        Iap2Direction::AccessoryToIphone,
    )
    .fields(&[
        Iap2FieldSpec::new(0, "wired", Iap2WireType::Group).children(&[
            Iap2FieldSpec::new(0, "wiredIP", Iap2WireType::String).repeatable(),
            Iap2FieldSpec::new(1, "reserved", Iap2WireType::U32),
        ]),
        Iap2FieldSpec::new(1, "wireless", Iap2WireType::Group).children(&[
            Iap2FieldSpec::new(0, "SSID", Iap2WireType::String),
            Iap2FieldSpec::new(1, "passphrase", Iap2WireType::String),
            Iap2FieldSpec::new(2, "channel", Iap2WireType::U8),
            Iap2FieldSpec::new(3, "wirelessIP", Iap2WireType::String).repeatable(),
            Iap2FieldSpec::new(4, "securityType", Iap2WireType::U8),
        ]),
        Iap2FieldSpec::new(2, "airPlayPort", Iap2WireType::U32),
        Iap2FieldSpec::new(3, "deviceIdentifier", Iap2WireType::String),
        Iap2FieldSpec::new(4, "publicKey", Iap2WireType::String),
        Iap2FieldSpec::new(5, "sourceVersion", Iap2WireType::String),
        Iap2FieldSpec::new(6, "SDKVersion", Iap2WireType::String),
        Iap2FieldSpec::new(7, "clusterAsset", Iap2WireType::Group).children(&[
            Iap2FieldSpec::new(0, "assetID", Iap2WireType::String),
            Iap2FieldSpec::new(1, "assetVersion", Iap2WireType::U32),
        ]),
        Iap2FieldSpec::new(8, "mutualAuth", Iap2WireType::U8),
    ]);

    pub const AVAILABLE_DIGITAL_CAR_KEYS: Iap2Endpoint = Iap2Endpoint::new(
        0x4302,
        "AvailableDigitalCarKeys",
        "DigitalCarKey_Matching",
        Iap2Direction::AccessoryToIphone,
    );

    pub const MATCHED_DIGITAL_CAR_KEYS: Iap2Endpoint = Iap2Endpoint::new(
        0x4303,
        "MatchedDigitalCarKeys",
        "DigitalCarKey_Matching",
        Iap2Direction::IphoneToAccessory,
    );

    pub const REQUEST_WIFI_INFORMATION: Iap2Endpoint = Iap2Endpoint::new(
        0x5700,
        "RequestWiFiInformation",
        "WiFiSharing",
        Iap2Direction::AccessoryToIphone,
    );

    pub const WIFI_INFORMATION: Iap2Endpoint = Iap2Endpoint::new(
        0x5701,
        "WiFiInformation",
        "WiFiSharing",
        Iap2Direction::IphoneToAccessory,
    )
    .fields(&[
        Iap2FieldSpec::new(0, "status", Iap2WireType::U8).required(),
        Iap2FieldSpec::new(1, "securityType", Iap2WireType::U8),
        Iap2FieldSpec::new(2, "SSID", Iap2WireType::String),
        Iap2FieldSpec::new(3, "passphrase", Iap2WireType::String),
    ]);

    pub const REQUEST_ACCESSORY_WIFI_CONFIGURATION: Iap2Endpoint = Iap2Endpoint::new(
        0x5702,
        "RequestAccessoryWiFiConfigurationInformation",
        "WiFiSharing",
        Iap2Direction::IphoneToAccessory,
    );

    pub const ACCESSORY_WIFI_CONFIGURATION: Iap2Endpoint = Iap2Endpoint::new(
        0x5703,
        "AccessoryWiFiConfigurationInformation",
        "WiFiSharing",
        Iap2Direction::AccessoryToIphone,
    )
    .fields(&[
        Iap2FieldSpec::new(0, "BSSID", Iap2WireType::Bytes),
        Iap2FieldSpec::new(1, "SSID", Iap2WireType::String),
        Iap2FieldSpec::new(2, "passphrase", Iap2WireType::String),
        Iap2FieldSpec::new(3, "securityType", Iap2WireType::U8),
        Iap2FieldSpec::new(4, "channel", Iap2WireType::U8),
    ]);

    pub const GPRMC_DATA_STATUS_VALUES: Iap2Endpoint = Iap2Endpoint::new(
        0xfff0,
        "GPRMCDataStatusValues",
        "Location",
        Iap2Direction::IphoneToAccessory,
    );

    pub const START_LOCATION_INFORMATION: Iap2Endpoint = Iap2Endpoint::new(
        0xfffa,
        "StartLocationInformation",
        "Location",
        Iap2Direction::IphoneToAccessory,
    );

    pub const LOCATION_INFORMATION: Iap2Endpoint = Iap2Endpoint::new(
        0xfffb,
        "LocationInformation",
        "Location",
        Iap2Direction::AccessoryToIphone,
    )
    .fields(&[Iap2FieldSpec::new(0, "NMEA", Iap2WireType::String)]);

    pub const STOP_LOCATION_INFORMATION: Iap2Endpoint = Iap2Endpoint::new(
        0xfffc,
        "StopLocationInformation",
        "Location",
        Iap2Direction::IphoneToAccessory,
    );

    pub const START_POWER_UPDATES: Iap2Endpoint =
        Iap2Endpoint::new(0xae00, "StartPowerUpdates", "Power", Iap2Direction::AccessoryToIphone);

    pub const POWER_UPDATE: Iap2Endpoint =
        Iap2Endpoint::new(0xae01, "PowerUpdate", "Power", Iap2Direction::IphoneToAccessory);

    pub const STOP_POWER_UPDATES: Iap2Endpoint =
        Iap2Endpoint::new(0xae02, "StopPowerUpdates", "Power", Iap2Direction::AccessoryToIphone);

    pub const POWER_SOURCE_UPDATE: Iap2Endpoint =
        Iap2Endpoint::new(0xae03, "PowerSourceUpdate", "Power", Iap2Direction::AccessoryToIphone).fields(&[
            Iap2FieldSpec::new(0, "AvailableCurrentForDevice", Iap2WireType::U16),
            Iap2FieldSpec::new(1, "IsDeviceBatteryCharging", Iap2WireType::U8),
            Iap2FieldSpec::new(3, "AvailableSiphoningCurrent", Iap2WireType::U16),
            Iap2FieldSpec::new(4, "ReserveCurrent", Iap2WireType::U16),
            Iap2FieldSpec::new(5, "MaxNonSiphoningCurrentExceeded", Iap2WireType::Void),
        ]);

    pub const ACCESSORY_POWER_UPDATE: Iap2Endpoint = Iap2Endpoint::new(
        0xae05,
        "AccessoryPowerUpdate",
        "Power",
        Iap2Direction::AccessoryToIphone,
    );

    pub const ACCESSORY_RESET_BASE_CURRENT: Iap2Endpoint = Iap2Endpoint::new(
        0xae06,
        "AccessoryResetBaseCurrent",
        "Power",
        Iap2Direction::AccessoryToIphone,
    );

    pub const START_ROUTE_GUIDANCE_UPDATES: Iap2Endpoint = Iap2Endpoint::new(
        0x5200,
        "StartRouteGuidanceUpdates",
        "Navigation",
        Iap2Direction::AccessoryToIphone,
    );

    pub const STOP_ROUTE_GUIDANCE_UPDATES: Iap2Endpoint = Iap2Endpoint::new(
        0x5203,
        "StopRouteGuidanceUpdates",
        "Navigation",
        Iap2Direction::AccessoryToIphone,
    );

    pub const START_NOW_PLAYING_UPDATES: Iap2Endpoint = Iap2Endpoint::new(
        0x5000,
        "StartNowPlayingUpdates",
        "Now Playing",
        Iap2Direction::AccessoryToIphone,
    );

    pub const STOP_NOW_PLAYING_UPDATES: Iap2Endpoint = Iap2Endpoint::new(
        0x5002,
        "StopNowPlayingUpdates",
        "Now Playing",
        Iap2Direction::AccessoryToIphone,
    );

    pub const START_COMMUNICATIONS_UPDATES: Iap2Endpoint = Iap2Endpoint::new(
        0x4157,
        "startCommunicationsUpdatesHandler",
        "Communications",
        Iap2Direction::AccessoryToIphone,
    );

    pub const START_CALL_STATE_UPDATES: Iap2Endpoint = Iap2Endpoint::new(
        0x4154,
        "startCallStateUpdatesHandler",
        "Communications",
        Iap2Direction::AccessoryToIphone,
    );

    pub const STOP_COMMUNICATIONS_UPDATES: Iap2Endpoint = Iap2Endpoint::new(
        0x4159,
        "stopCommunicationsUpdatesHandler",
        "Communications",
        Iap2Direction::AccessoryToIphone,
    );

    pub const STOP_CALL_STATE_UPDATES: Iap2Endpoint = Iap2Endpoint::new(
        0x4156,
        "stopCallStateUpdatesHandler",
        "Communications",
        Iap2Direction::AccessoryToIphone,
    );

    pub const DEVICE_INFORMATION_UPDATE: Iap2Endpoint = Iap2Endpoint::new(
        0x4e09,
        "DeviceInformationUpdate",
        "DeviceNotifications",
        Iap2Direction::IphoneToAccessory,
    )
    .fields(&[Iap2FieldSpec::new(0, "deviceName", Iap2WireType::String)]);

    pub const DEVICE_LANGUAGE_UPDATE: Iap2Endpoint = Iap2Endpoint::new(
        0x4e0a,
        "DeviceLanguageUpdate",
        "DeviceNotifications",
        Iap2Direction::IphoneToAccessory,
    )
    .fields(&[Iap2FieldSpec::new(0, "language", Iap2WireType::String)]);

    pub const DEVICE_TIME_UPDATE: Iap2Endpoint = Iap2Endpoint::new(
        0x4e0b,
        "DeviceTimeUpdate",
        "DeviceNotifications",
        Iap2Direction::IphoneToAccessory,
    )
    .fields(&[
        Iap2FieldSpec::new(0, "secondsSinceReferenceDate", Iap2WireType::U64),
        Iap2FieldSpec::new(1, "timeZoneOffsetMinutes", Iap2WireType::I16),
        Iap2FieldSpec::new(2, "daylightSavingsOffsetMinutes", Iap2WireType::I8),
    ]);

    pub const DEVICE_UUID_UPDATE: Iap2Endpoint = Iap2Endpoint::new(
        0x4e0c,
        "DeviceUuidUpdate",
        "DeviceNotifications",
        Iap2Direction::IphoneToAccessory,
    )
    .fields(&[Iap2FieldSpec::new(0, "deviceUUID", Iap2WireType::String)]);

    pub const WIRELESS_CARPLAY_UPDATE: Iap2Endpoint = Iap2Endpoint::new(
        0x4e0d,
        "WirelessCarPlayUpdate",
        "DeviceNotifications",
        Iap2Direction::IphoneToAccessory,
    )
    .fields(&[Iap2FieldSpec::new(0, "availability", Iap2WireType::U8).required()]);

    pub const DEVICE_TRANSPORT_IDENTIFIER: Iap2Endpoint = Iap2Endpoint::new(
        0x4e0e,
        "DeviceTransportIdentifierNotification",
        "DeviceNotifications",
        Iap2Direction::IphoneToAccessory,
    )
    .fields(&[
        Iap2FieldSpec::new(0, "bluetoothMAC", Iap2WireType::String),
        Iap2FieldSpec::new(1, "usbTransportIdentifier", Iap2WireType::String),
    ]);

    pub const EXTERNAL_ACCESSORY_OPEN_SESSION: Iap2Endpoint = Iap2Endpoint::new(
        0xea00,
        "externalAccessory_openEASession",
        "ExternalAccessory",
        Iap2Direction::IphoneToAccessory,
    );

    pub const EXTERNAL_ACCESSORY_CLOSE_SESSION: Iap2Endpoint = Iap2Endpoint::new(
        0xea01,
        "externalAccessory_closeEASession",
        "ExternalAccessory",
        Iap2Direction::IphoneToAccessory,
    );

    pub const EXTERNAL_ACCESSORY_STATUS_SESSION: Iap2Endpoint = Iap2Endpoint::new(
        0xea03,
        "externalaccessory_statusEASessionHandler",
        "ExternalAccessory",
        Iap2Direction::AccessoryToIphone,
    );

    pub const PING: Iap2Endpoint = Iap2Endpoint::new(0x0000, "pingHandler", "Test", Iap2Direction::AccessoryToIphone);

    pub const USER_NOTIFICATION: Iap2Endpoint = Iap2Endpoint::new(
        0x0001,
        "userNotificationHandler",
        "Test",
        Iap2Direction::AccessoryToIphone,
    );

    pub const SEND_PING_ACC: Iap2Endpoint =
        Iap2Endpoint::new(0x0004, "sendPingAccHandler", "Test", Iap2Direction::AccessoryToIphone);

    pub const PING_ACC: Iap2Endpoint =
        Iap2Endpoint::new(0x0005, "pingAccHandler", "Test", Iap2Direction::AccessoryToIphone);

    pub const DIGITAL_AUDIO_START: Iap2Endpoint = Iap2Endpoint::new(
        0xda00,
        "digitalAudio_start",
        "DigitalAudio",
        Iap2Direction::AccessoryToIphone,
    );

    pub const DIGITAL_AUDIO_INFORMATION_UPDATE: Iap2Endpoint = Iap2Endpoint::new(
        0xda01,
        "DigitalAudioInformationUpdate",
        "DigitalAudio",
        Iap2Direction::IphoneToAccessory,
    );

    pub const DIGITAL_AUDIO_STOP: Iap2Endpoint = Iap2Endpoint::new(
        0xda02,
        "digitalAudio_stop",
        "DigitalAudio",
        Iap2Direction::AccessoryToIphone,
    );

    pub const ALL: &'static [Iap2Endpoint] = &[
        Self::START_IDENTIFICATION,
        Self::IDENTIFICATION_INFORMATION,
        Self::IDENTIFICATION_ACCEPTED,
        Self::IDENTIFICATION_REJECTED,
        Self::CANCEL_IDENTIFICATION,
        Self::IDENTIFICATION_INFORMATION_UPDATE,
        Self::REQUEST_AUTHENTICATION_CERTIFICATE,
        Self::AUTHENTICATION_CERTIFICATE,
        Self::REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE,
        Self::AUTHENTICATION_RESPONSE,
        Self::AUTHENTICATION_FAILED,
        Self::AUTHENTICATION_SUCCEEDED,
        Self::AUTHENTICATION_CERTIFICATE_SERIAL,
        Self::REQUEST_DEVICE_CERTIFICATE,
        Self::DEVICE_AUTHENTICATION_CERTIFICATE,
        Self::REQUEST_DEVICE_CHALLENGE_RESPONSE,
        Self::DEVICE_AUTHENTICATION_RESPONSE,
        Self::DEVICE_AUTHENTICATION_FAILED,
        Self::DEVICE_AUTHENTICATION_SUCCEEDED,
        Self::CARPLAY_AVAILABILITY,
        Self::CARPLAY_START_SESSION,
        Self::AVAILABLE_DIGITAL_CAR_KEYS,
        Self::MATCHED_DIGITAL_CAR_KEYS,
        Self::REQUEST_WIFI_INFORMATION,
        Self::WIFI_INFORMATION,
        Self::REQUEST_ACCESSORY_WIFI_CONFIGURATION,
        Self::ACCESSORY_WIFI_CONFIGURATION,
        Self::GPRMC_DATA_STATUS_VALUES,
        Self::START_LOCATION_INFORMATION,
        Self::LOCATION_INFORMATION,
        Self::STOP_LOCATION_INFORMATION,
        Self::START_POWER_UPDATES,
        Self::POWER_UPDATE,
        Self::STOP_POWER_UPDATES,
        Self::POWER_SOURCE_UPDATE,
        Self::ACCESSORY_POWER_UPDATE,
        Self::ACCESSORY_RESET_BASE_CURRENT,
        Self::START_ROUTE_GUIDANCE_UPDATES,
        Self::STOP_ROUTE_GUIDANCE_UPDATES,
        Self::START_NOW_PLAYING_UPDATES,
        Self::STOP_NOW_PLAYING_UPDATES,
        Self::START_COMMUNICATIONS_UPDATES,
        Self::START_CALL_STATE_UPDATES,
        Self::STOP_COMMUNICATIONS_UPDATES,
        Self::STOP_CALL_STATE_UPDATES,
        Self::DEVICE_INFORMATION_UPDATE,
        Self::DEVICE_LANGUAGE_UPDATE,
        Self::DEVICE_TIME_UPDATE,
        Self::DEVICE_UUID_UPDATE,
        Self::WIRELESS_CARPLAY_UPDATE,
        Self::DEVICE_TRANSPORT_IDENTIFIER,
        Self::EXTERNAL_ACCESSORY_OPEN_SESSION,
        Self::EXTERNAL_ACCESSORY_CLOSE_SESSION,
        Self::EXTERNAL_ACCESSORY_STATUS_SESSION,
        Self::PING,
        Self::USER_NOTIFICATION,
        Self::SEND_PING_ACC,
        Self::PING_ACC,
        Self::DIGITAL_AUDIO_START,
        Self::DIGITAL_AUDIO_INFORMATION_UPDATE,
        Self::DIGITAL_AUDIO_STOP,
        Iap2Endpoint::new(
            0xa100,
            "StartVehicleStatusUpdates",
            "Vehicle",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0xa101,
            "VehicleStatusUpdate",
            "Vehicle",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0xa102,
            "StopVehicleStatusUpdates",
            "Vehicle",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x5001,
            "NowPlayingUpdate",
            "Now Playing",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x5003,
            "SetNowPlayingInfo",
            "Now Playing",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4c00,
            "StartMediaLibraryInformation",
            "Media Library",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4c01,
            "MediaLibraryInformation",
            "Media Library",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x4c02,
            "StopMediaLibraryInformation",
            "Media Library",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4c03,
            "StartMediaLibraryUpdates",
            "Media Library",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4c04,
            "MediaLibraryUpdate",
            "Media Library",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x4c05,
            "StopMediaLibraryUpdates",
            "Media Library",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4c06,
            "PlayMediaLibraryCurrentSelection",
            "Media Library",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4c07,
            "PlayMediaLibraryItems",
            "Media Library",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4c08,
            "PlayMediaLibraryCollection",
            "Media Library",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4c09,
            "PlayMediaLibrarySpecial",
            "Media Library",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5201,
            "RouteGuidanceUpdate",
            "Navigation",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x5202,
            "RouteGuidanceManeuverUpdate",
            "Navigation",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x5204,
            "LaneGuidanceInfoUpdate",
            "Navigation",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x4155,
            "CallStateUpdate",
            "Communications",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x4158,
            "CommunicationsUpdate",
            "Communications",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x415a,
            "initiateCallHandler",
            "Communications",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x415b,
            "acceptCallHandler",
            "Communications",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x415c,
            "endCallHandler",
            "Communications",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x415d,
            "swapCallHandler",
            "Communications",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x415e,
            "mergeCallHandler",
            "Communications",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x415f,
            "holdStatusUpdateHandler",
            "Communications",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4160,
            "muteStatusUpdateHandler",
            "Communications",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4161,
            "sendDTMFHandler",
            "Communications",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4170,
            "startListUpdatesHandler",
            "Communications",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(0x4171, "ListUpdate", "Communications", Iap2Direction::IphoneToAccessory),
        Iap2Endpoint::new(
            0x4172,
            "stopListUpdatesHandler",
            "Communications",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4e01,
            "BluetoothComponentInfo",
            "Bluetooth connection status",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4e03,
            "StartBluetoothConnectionUpdates",
            "Bluetooth connection status",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x4e04,
            "BluetoothConnectionUpdate",
            "Bluetooth connection status",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x4e05,
            "StopBluetoothConnectionUpdates",
            "Bluetooth connection status",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0xad00,
            "appLinks_start",
            "App links and launch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0xad01,
            "AppLinksUpdate",
            "App links and launch",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0xad02,
            "appLinks_stop",
            "App links and launch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0xad03,
            "appLinks_requestAppIcons",
            "App links and launch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0xad04,
            "AppIconResponse",
            "App links and launch",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0xea02,
            "requestAppLaunchHandler",
            "External Accessory",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x6800,
            "hid_StartHIDMsgHandler",
            "HID and USB host",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x6801,
            "hid_OutReport",
            "HID and USB host",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x6802,
            "hid_AccessoryHIDReportHandler",
            "HID and USB host",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x6803,
            "hid_StopHIDMsgHandler",
            "HID and USB host",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x6804,
            "hid_GetReport",
            "HID and USB host",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x6805,
            "hid_AccessoryHIDGetReportResponseHandler",
            "HID and USB host",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x6807,
            "hid_ComponentUpdate",
            "HID and USB host",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x7e00,
            "usbHostMode_StartUSBHostModeHandler",
            "HID and USB host",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x7e02,
            "usbHostMode_StopUSBHostModeHandler",
            "HID and USB host",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5400,
            "assistiveTouch_startAssistiveTouchHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5401,
            "assistiveTouch_stopAssistiveTouchHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5402,
            "assistiveTouch_startAssistiveTouchUpdateHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5403,
            "NotifyStatusUpdate",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x5404,
            "assistiveTouch_stopAssistiveTouchUpdateHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5601,
            "voiceOver_moveCursorHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5602,
            "voiceOver_selectCursorHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5603,
            "voiceOver_scrollPageHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5606,
            "voiceOver_speakTextHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5608,
            "voiceOver_pauseSpeakingHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5609,
            "voiceOver_resumeSpeakingHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x560b,
            "voiceOver_startInformationHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x560c,
            "VoiceOverInformation",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x560d,
            "voiceOver_stopInformationHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x560e,
            "voiceOver_updateInformationHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x560f,
            "voiceOver_startCursorInformationHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5610,
            "VoiceOverCursorInformation",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x5611,
            "voiceOver_stopCursorInformationHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5612,
            "VoiceOver_startVoiceOverHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x5613,
            "VoiceOver_stopVoiceOverHandler",
            "VoiceOver and AssistiveTouch",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x0b00,
            "oobBtPairing2_startPairing",
            "BLE and OOB pairing",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x0b01,
            "oobBtPairing2_accessoryInfoHandler",
            "BLE and OOB pairing",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x0b02,
            "oobBtPairing2_statusHandler",
            "BLE and OOB pairing",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x0b03,
            "oobBtPairing2_stopPairing",
            "BLE and OOB pairing",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x10da,
            "destinationSharing_StartDestinationInformation",
            "Destination sharing",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x10db,
            "DestinationInformationUpdate",
            "Destination sharing",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x10dc,
            "destinationSharing_StopDestinationInformation",
            "Destination sharing",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x10dd,
            "destinationSharing_DestinationInformationStatus",
            "Destination sharing",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x00b0,
            "oobBtPairing_startPairing",
            "Other endpoints",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x00b1,
            "oobBtPairing_accessoryInfoHandler",
            "Other endpoints",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x00b2,
            "oobBtPairing_pairingLinkKeyInfo",
            "Other endpoints",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x00b3,
            "oobBtPairing_completionInfoHandler",
            "Other endpoints",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0x00b4,
            "oobBtPairing_stopPairing",
            "Other endpoints",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x0d00,
            "StartRoadObjectDetection",
            "Other endpoints",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x0d01,
            "RoadObjectDetectionUpdate",
            "Other endpoints",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0x0d02,
            "StopRoadObjectDetection",
            "Other endpoints",
            Iap2Direction::IphoneToAccessory,
        ),
        Iap2Endpoint::new(
            0xb102,
            "blePairing_accessoryStateUpdateHandler",
            "Other endpoints",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0xb103,
            "blePairing_accessoryPairingInfoHandler",
            "Other endpoints",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0xb105,
            "blePairing_accessoryPairingDataHandler",
            "Other endpoints",
            Iap2Direction::AccessoryToIphone,
        ),
        Iap2Endpoint::new(
            0xb107,
            "blePairing_stopBLEUpdates",
            "Other endpoints",
            Iap2Direction::IphoneToAccessory,
        ),
    ];
}

impl Iap2Endpoints {
    pub fn by_id(id: u16) -> Option<&'static Iap2Endpoint> {
        Self::ALL.iter().find(|endpoint| endpoint.id == id)
    }

    pub fn require(id: u16) -> Result<&'static Iap2Endpoint, Iap2Error> {
        Self::by_id(id).ok_or_else(|| Iap2Error::InvalidArgument(format!("Unknown iAP2 endpoint 0x{id:04x}")))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn catalog_registers_every_reference_endpoint_once() {
        assert_eq!(Iap2Endpoints::ALL.len(), 151);
        let ids: HashSet<u16> = Iap2Endpoints::ALL.iter().map(|endpoint| endpoint.id).collect();
        assert_eq!(ids.len(), 151);
    }

    #[test]
    fn catalog_spot_checks_ids_names_features_and_directions() {
        let expect = |id: u16, name: &str, feature: &str, direction: Iap2Direction| {
            let endpoint = Iap2Endpoints::by_id(id).unwrap_or_else(|| panic!("missing endpoint 0x{id:04x}"));
            assert_eq!(endpoint.name, name, "0x{id:04x}");
            assert_eq!(endpoint.feature, feature, "0x{id:04x}");
            assert_eq!(endpoint.direction, direction, "0x{id:04x}");
        };
        use Iap2Direction::{AccessoryToIphone, Bidirectional, IphoneToAccessory};

        expect(0x1d00, "StartIdentification", "Identification", IphoneToAccessory);
        expect(0x1d01, "IdentificationInformation", "Identification", AccessoryToIphone);
        expect(0x1d03, "IdentificationRejected", "Identification", Bidirectional);
        expect(
            0x4300,
            "CarPlayAvailability",
            "CarPlayConnectionRequest",
            IphoneToAccessory,
        );
        expect(
            0x4301,
            "CarPlayStartSession",
            "CarPlayConnectionRequest",
            AccessoryToIphone,
        );
        expect(
            0x5703,
            "AccessoryWiFiConfigurationInformation",
            "WiFiSharing",
            AccessoryToIphone,
        );
        expect(
            0xaa00,
            "RequestAuthenticationCertificate",
            "AccAuthentication",
            IphoneToAccessory,
        );
        expect(
            0xaa01,
            "AuthenticationCertificate",
            "AccAuthentication",
            AccessoryToIphone,
        );
        expect(
            0xaa02,
            "RequestAuthenticationChallengeResponse",
            "AccAuthentication",
            IphoneToAccessory,
        );
        expect(0xaa03, "AuthenticationResponse", "AccAuthentication", AccessoryToIphone);
        expect(0xaa04, "AuthenticationFailed", "AccAuthentication", IphoneToAccessory);
        expect(
            0xaa05,
            "AuthenticationSucceeded",
            "AccAuthentication",
            IphoneToAccessory,
        );
        expect(0x5200, "StartRouteGuidanceUpdates", "Navigation", AccessoryToIphone);
        expect(0x5201, "RouteGuidanceUpdate", "Navigation", IphoneToAccessory);
        expect(0x5202, "RouteGuidanceManeuverUpdate", "Navigation", IphoneToAccessory);
        expect(0x5203, "StopRouteGuidanceUpdates", "Navigation", AccessoryToIphone);
        expect(0x5204, "LaneGuidanceInfoUpdate", "Navigation", IphoneToAccessory);
        expect(0xfffb, "LocationInformation", "Location", AccessoryToIphone);
        expect(
            0xb107,
            "blePairing_stopBLEUpdates",
            "Other endpoints",
            IphoneToAccessory,
        );
    }

    #[test]
    fn lookup_by_id_matches_the_associated_constants() {
        assert_eq!(
            Iap2Endpoints::by_id(0x4301),
            Some(&Iap2Endpoints::CARPLAY_START_SESSION)
        );
        assert!(Iap2Endpoints::by_id(0x9999).is_none());
        assert!(matches!(
            Iap2Endpoints::require(0x9999),
            Err(Iap2Error::InvalidArgument(message)) if message == "Unknown iAP2 endpoint 0x9999"
        ));
        assert_eq!(Iap2Endpoints::require(0x0000).unwrap().name, "pingHandler");
    }

    fn field(fields: &'static [Iap2FieldSpec], id: u16) -> &'static Iap2FieldSpec {
        fields.iter().find(|spec| spec.id == id).unwrap()
    }

    #[test]
    fn identification_information_carries_the_patched_route_guidance_fields() {
        let endpoint = Iap2Endpoints::IDENTIFICATION_INFORMATION;
        assert_eq!(endpoint.fields.len(), 20);
        let ids: Vec<u16> = endpoint.fields.iter().map(|spec| spec.id).collect();
        assert_eq!(
            ids,
            vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 13, 16, 17, 20, 21, 22, 24, 30]
        );

        let display = field(endpoint.fields, 30);
        assert_eq!(display.name, "RouteGuidanceDisplayComponent");
        assert_eq!(display.wire_type, Iap2WireType::Group);
        let children: Vec<(u16, &str)> = display.children.iter().map(|spec| (spec.id, spec.name)).collect();
        assert_eq!(
            children,
            vec![
                (0, "Identifier"),
                (1, "Name"),
                (2, "MaxCurrentRoadNameLength"),
                (3, "MaxDestinationNameLength"),
                (4, "MaxAfterManeuverRoadNameLength"),
                (5, "MaxManeuverDescriptionLength"),
                (6, "MaxGuidanceManeuverStorageCapacity"),
                (7, "MaxLaneGuidanceDescriptionLength"),
                (8, "MaxLaneGuidanceStorageCapacity"),
            ]
        );
        assert_eq!(display.children.iter().filter(|spec| spec.required).count(), 2);
        assert!(
            display
                .children
                .iter()
                .filter(|spec| spec.id >= 2)
                .all(|spec| spec.wire_type == Iap2WireType::U16 && !spec.required)
        );
    }

    #[test]
    fn field_specs_carry_types_requirements_and_repeatability() {
        let start_session = Iap2Endpoints::CARPLAY_START_SESSION;
        let wired = field(start_session.fields, 0);
        assert_eq!(wired.name, "wired");
        assert_eq!(wired.wire_type, Iap2WireType::Group);
        let wired_ip = field(wired.children, 0);
        assert_eq!(wired_ip.name, "wiredIP");
        assert!(wired_ip.repeatable);
        assert_eq!(field(wired.children, 1).wire_type, Iap2WireType::U32);
        assert!(field(field(start_session.fields, 1).children, 3).repeatable);
        assert_eq!(field(start_session.fields, 2).wire_type, Iap2WireType::U32);
        assert_eq!(field(start_session.fields, 8).name, "mutualAuth");

        let wifi = Iap2Endpoints::ACCESSORY_WIFI_CONFIGURATION;
        assert_eq!(
            wifi.fields.iter().map(|spec| (spec.id, spec.name)).collect::<Vec<_>>(),
            vec![
                (0, "BSSID"),
                (1, "SSID"),
                (2, "passphrase"),
                (3, "securityType"),
                (4, "channel")
            ]
        );
        assert_eq!(field(wifi.fields, 0).wire_type, Iap2WireType::Bytes);

        let certificate = Iap2Endpoints::AUTHENTICATION_CERTIFICATE;
        assert!(field(certificate.fields, 0).required);

        let ident = Iap2Endpoints::IDENTIFICATION_INFORMATION;
        assert_eq!(field(ident.fields, 6).wire_type, Iap2WireType::U16List);
        assert_eq!(field(ident.fields, 13).wire_type, Iap2WireType::StringList);
        assert_eq!(
            field(field(ident.fields, 17).children, 3).wire_type,
            Iap2WireType::Bytes
        );
        assert_eq!(field(field(ident.fields, 24).children, 5).name, "isEnabled");

        assert!(Iap2Endpoints::START_ROUTE_GUIDANCE_UPDATES.fields.is_empty());
        assert_eq!(Iap2Endpoints::POWER_SOURCE_UPDATE.fields.len(), 5);
        assert_eq!(Iap2Endpoints::DEVICE_TIME_UPDATE.fields.len(), 3);
        assert_eq!(
            field(Iap2Endpoints::DEVICE_TIME_UPDATE.fields, 2).wire_type,
            Iap2WireType::I8
        );
    }
}
