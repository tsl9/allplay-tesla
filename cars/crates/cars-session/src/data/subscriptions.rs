// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/DataSubscriptions.kt).

use cars_iap2::catalog::endpoint::Iap2Endpoints;
use cars_iap2::message::messages::Iap2Messages;
use cars_iap2::{Iap2Error, Iap2Frame};

/// More of three subscriptions upstream's control client already sends (`Iap2ControlMessages::subscriptions`), sent
/// again on the same link right after them. A second Start replaces the first, as upstream's album recovery
/// relies on for now playing. Only the requested parameters grow: every message here is already in the
/// identification's MessagesSentByAccessory, which upstream builds with no way to add to it, so nothing new is
/// declared and the identification the iPhone accepts stays as it is. The parameter ids are Apple's order, the
/// same as the fields of `CarPlayDataMessages`; upstream's own requests are all included.
///
/// Not asked for: StartRouteGuidanceUpdates already requests all three of its parameters; StartPowerUpdates' other
/// parameters are about current drawn over a cable; persistent ids, likes and bans of the media item; the call's
/// address-book id; and the call-control flags of CommunicationsUpdate, for calls this accessory cannot place.
/// Lane guidance (0x5204), lists (0x4171) and every other message need the identification to declare them.
pub struct DataSubscriptions;

impl DataSubscriptions {
    pub fn frames() -> Result<Vec<Iap2Frame>, Iap2Error> {
        Ok(vec![
            Iap2Messages::build(Iap2Endpoints::START_NOW_PLAYING_UPDATES, |body| {
                body.group(0, |group| {
                    // Title, media type, duration, album, track and disc number and count, artist, album artist,
                    // genre, composer, artwork transfer, chapter count.
                    for id in [1, 2, 4, 6, 7, 8, 9, 10, 12, 14, 16, 18, 26, 27] {
                        group.void(id);
                    }
                });
                body.group(1, |group| {
                    // Status, elapsed time, queue index and count, shuffle, repeat, app name, speed, app bundle id.
                    for id in [0, 1, 2, 3, 5, 6, 7, 12, 16] {
                        group.void(id);
                    }
                });
            })?,
            // Signal, registration, airplane mode, carrier name, carrier id, telephony, mute, call count, voicemail count.
            Iap2Messages::build(Iap2Endpoints::START_COMMUNICATIONS_UPDATES, |body| {
                for id in [0, 1, 2, 3, 4, 5, 8, 9, 10] {
                    body.void(id);
                }
            })?,
            // Remote id, name, status, direction, UUID, label, service, conference, conference group, disconnect reason.
            Iap2Messages::build(Iap2Endpoints::START_CALL_STATE_UPDATES, |body| {
                for id in [0, 1, 2, 3, 4, 7, 8, 9, 10, 11] {
                    body.void(id);
                }
            })?,
        ])
    }

    /// Sends `frames` with `send`; a failure is logged and left to the control loop, which notices a dead link.
    pub fn send(mut send: impl FnMut(&Iap2Frame) -> Result<(), Iap2Error>, mut log: impl FnMut(&str)) {
        let result = Self::frames().and_then(|frames| frames.iter().try_for_each(&mut send));
        match result {
            Ok(()) => log("iap2 extra data subscriptions sent"),
            Err(error) => log(&format!(
                "iap2 extra data subscriptions not sent: {}: {error}",
                exception_name(&error)
            )),
        }
    }
}

fn exception_name(error: &Iap2Error) -> &'static str {
    match error {
        Iap2Error::Protocol(_) => "Iap2ProtocolException",
        Iap2Error::InvalidArgument(_) => "IllegalArgumentException",
        Iap2Error::IllegalState(_) => "IllegalStateException",
        _ => "IOException",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use cars_iap2::body::reader::Iap2BodyReader;
    use cars_iap2::control::identification::{
        Iap2IdentificationClient, Iap2IdentificationConfig, Iap2WirelessIdentification, Iap2WirelessLinkRole,
    };
    use cars_iap2::message::messages::Iap2ControlMessages;

    use super::*;

    /// A Start message's parameters, each with the ids of its children when it is a group.
    fn parameters(frame: &Iap2Frame) -> BTreeMap<u16, BTreeSet<u16>> {
        let body = Iap2BodyReader::of(frame).unwrap();
        body.list()
            .iter()
            .map(|parameter| {
                let children = if parameter.payload().is_empty() {
                    BTreeSet::new()
                } else {
                    body.group(parameter.id())
                        .unwrap()
                        .list()
                        .iter()
                        .map(|child| child.id())
                        .collect()
                };
                (parameter.id(), children)
            })
            .collect()
    }

    fn set(ids: &[u16]) -> BTreeSet<u16> {
        ids.iter().copied().collect()
    }

    // Each request only asks for more of a message upstream already starts; none needs a new identification.
    #[test]
    fn the_extra_subscriptions_ask_for_more_of_what_upstream_subscribes_to() {
        let upstream: BTreeMap<u16, Iap2Frame> = Iap2ControlMessages::subscriptions()
            .unwrap()
            .into_iter()
            .map(|frame| (frame.message_id(), frame))
            .collect();
        let extra = DataSubscriptions::frames().unwrap();

        let ids: Vec<u16> = extra.iter().map(Iap2Frame::message_id).collect();
        assert_eq!(vec![0x5000, 0x4157, 0x4154], ids);
        for frame in &extra {
            let asked = parameters(frame);
            let before = parameters(&upstream[&frame.message_id()]);
            let missing: Vec<u16> = before.keys().filter(|id| !asked.contains_key(id)).copied().collect();
            assert!(missing.is_empty(), "0x{:x} drops {before:?}", frame.message_id());
            for (id, children) in &before {
                assert!(asked[id].is_superset(children), "group {id}");
            }
        }
        assert_eq!(
            BTreeMap::from([
                (0, set(&[1, 2, 4, 6, 7, 8, 9, 10, 12, 14, 16, 18, 26, 27])),
                (1, set(&[0, 1, 2, 3, 5, 6, 7, 12, 16])),
            ]),
            parameters(&extra[0]),
        );
        assert_eq!(
            set(&[0, 1, 2, 3, 4, 5, 8, 9, 10]),
            parameters(&extra[1]).keys().copied().collect()
        );
        assert_eq!(
            set(&[0, 1, 2, 3, 4, 7, 8, 9, 10, 11]),
            parameters(&extra[2]).keys().copied().collect()
        );
    }

    #[test]
    fn identification_declares_every_extra_subscription_on_both_wireless_links() {
        let config = Iap2IdentificationConfig::new(
            "ChairPlay",
            "ChairPlay",
            "ChairPlay",
            "CHAIRPLAY-105A9575B2AA",
            "0.1.0",
            "1.0",
            3,
        );
        let wireless = Iap2WirelessIdentification::new("10:5A:95:75:B2:AA", "Home").unwrap();
        let extra = DataSubscriptions::frames().unwrap();

        for role in [
            Iap2WirelessLinkRole::BluetoothBootstrap,
            Iap2WirelessLinkRole::RuntimeTunnel,
        ] {
            let config = config.for_wireless_link(role, &wireless);
            let frame = Iap2IdentificationClient::identification_information(&config, &BTreeSet::new()).unwrap();
            let sent = Iap2BodyReader::of(&frame).unwrap().u16_list(6).unwrap();
            for subscription in &extra {
                let id = subscription.message_id();
                assert!(sent.contains(&id), "{role:?} does not declare 0x{id:04x}");
            }
        }
    }

    #[test]
    fn the_extra_subscriptions_go_out_in_order_and_a_failed_send_is_logged_not_thrown() {
        let mut sent = Vec::new();
        let mut messages: Vec<String> = Vec::new();

        DataSubscriptions::send(
            |frame| {
                sent.push(frame.message_id());
                Ok(())
            },
            |message| messages.push(message.to_string()),
        );
        assert_eq!(vec![0x5000, 0x4157, 0x4154], sent);
        assert_eq!(vec!["iap2 extra data subscriptions sent"], messages);

        DataSubscriptions::send(
            |_| Err(Iap2Error::Io(std::io::Error::other("link closed"))),
            |message| messages.push(message.to_string()),
        );
        assert_eq!(
            Some("iap2 extra data subscriptions not sent: IOException: link closed"),
            messages.last().map(String::as_str)
        );
    }
}
