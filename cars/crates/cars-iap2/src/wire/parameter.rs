// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/wire/Iap2Wire.kt).

use super::codec::Iap2WireCodec;
use super::csm_framer::Iap2CsmFramer;
use crate::Iap2Error;

const MAX_PARAM_BYTES: usize = Iap2CsmFramer::MAX_PARAM_BYTES;
const MAX_BODY_BYTES: usize = Iap2CsmFramer::MAX_BODY_BYTES;

/// An iAP2 CSM body parameter: `u16 length | u16 parameterId | payload`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Iap2Parameter {
    id: u16,
    payload: Vec<u8>,
}

impl Iap2Parameter {
    pub const HEADER_BYTES: usize = 4;

    pub fn new(id: u16, payload: Vec<u8>) -> Result<Self, Iap2Error> {
        let limit = MAX_PARAM_BYTES - Self::HEADER_BYTES;
        if payload.len() > limit {
            return Err(Iap2Error::InvalidArgument(format!(
                "CSM parameter payload exceeds {limit} bytes"
            )));
        }
        Ok(Self { id, payload })
    }

    pub fn id(&self) -> u16 {
        self.id
    }

    /// The payload, excluding the parameter header.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }
}

impl std::fmt::Debug for Iap2Parameter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Iap2Parameter(id=0x{:04x}, payload={} bytes)",
            self.id,
            self.payload.len()
        )
    }
}

/// An ordered CSM parameter collection; repeated ids keep wire order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Iap2ParameterList {
    parameters: Vec<Iap2Parameter>,
}

impl Iap2ParameterList {
    pub fn of(parameters: Vec<Iap2Parameter>) -> Self {
        Self { parameters }
    }

    pub fn len(&self) -> usize {
        self.parameters.len()
    }

    pub fn is_empty(&self) -> bool {
        self.parameters.is_empty()
    }

    pub fn as_slice(&self) -> &[Iap2Parameter] {
        &self.parameters
    }

    pub fn get(&self, index: usize) -> Option<&Iap2Parameter> {
        self.parameters.get(index)
    }

    pub fn has(&self, id: u16) -> bool {
        self.parameters.iter().any(|parameter| parameter.id == id)
    }

    pub fn first(&self, id: u16) -> Option<&Iap2Parameter> {
        self.parameters.iter().find(|parameter| parameter.id == id)
    }

    pub fn require(&self, id: u16) -> Result<&Iap2Parameter, Iap2Error> {
        self.require_described(id, &format!("parameter 0x{id:04x}"))
    }

    pub fn require_described(&self, id: u16, description: &str) -> Result<&Iap2Parameter, Iap2Error> {
        self.first(id)
            .ok_or_else(|| Iap2Error::Protocol(format!("Missing required {description}")))
    }

    pub fn all(&self, id: u16) -> Vec<&Iap2Parameter> {
        self.parameters.iter().filter(|parameter| parameter.id == id).collect()
    }

    pub fn encode(&self) -> Result<Vec<u8>, Iap2Error> {
        let mut encoded: Vec<u8> = Vec::new();
        for parameter in &self.parameters {
            let next = Iap2CsmFramer::encode_param(parameter.id, &parameter.payload)?;
            if next.len() > MAX_BODY_BYTES - encoded.len() {
                return Err(Iap2Error::InvalidArgument(format!(
                    "Encoded CSM parameters exceed the {MAX_BODY_BYTES}-byte message body limit"
                )));
            }
            encoded.extend_from_slice(&next);
        }
        Ok(encoded)
    }

    /// Parses a complete body and rejects truncated headers, invalid lengths and trailing bytes.
    pub fn parse(encoded: &[u8]) -> Result<Self, Iap2Error> {
        let mut parameters = Vec::new();
        let mut offset = 0;
        while offset < encoded.len() {
            if encoded.len() - offset < Iap2Parameter::HEADER_BYTES {
                return Err(Iap2Error::Protocol("Truncated CSM parameter header".to_string()));
            }
            let length = usize::from(Iap2WireCodec::read_u16(encoded, offset)?);
            if length < Iap2Parameter::HEADER_BYTES || length > encoded.len() - offset {
                return Err(Iap2Error::Protocol(format!("Invalid CSM parameter length {length}")));
            }
            let id = Iap2WireCodec::read_u16(encoded, offset + 2)?;
            let payload = encoded[offset + Iap2Parameter::HEADER_BYTES..offset + length].to_vec();
            parameters.push(Iap2Parameter::new(id, payload)?);
            offset += length;
        }
        Ok(Self { parameters })
    }
}

/// One decoded iAP2 Control Session Message (CSM).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Iap2Frame {
    message_id: u16,
    payload: Vec<u8>,
}

impl Iap2Frame {
    pub fn new(message_id: u16, payload: Vec<u8>) -> Result<Self, Iap2Error> {
        if payload.len() > MAX_BODY_BYTES {
            return Err(Iap2Error::InvalidArgument(format!(
                "CSM payload exceeds {MAX_BODY_BYTES} bytes"
            )));
        }
        Ok(Self { message_id, payload })
    }

    pub fn message_id(&self) -> u16 {
        self.message_id
    }

    /// The body, excluding the CSM header.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    pub fn body(&self) -> Result<Iap2ParameterList, Iap2Error> {
        Iap2ParameterList::parse(&self.payload)
    }

    /// The frame's complete six-byte-header CSM encoding.
    pub fn encoded_frame(&self) -> Result<Vec<u8>, Iap2Error> {
        Iap2CsmFramer::encode_frame(self.message_id, &self.payload)
    }
}

impl std::fmt::Debug for Iap2Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Iap2Frame(messageId=0x{:04x}, payload={} bytes)",
            self.message_id,
            self.payload.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_and_parameter_limits() {
        assert!(Iap2Frame::new(0x1d00, vec![0; MAX_BODY_BYTES]).is_ok());
        assert!(Iap2Frame::new(0x1d00, vec![0; MAX_BODY_BYTES + 1]).is_err());
        assert!(Iap2Parameter::new(1, vec![0; MAX_PARAM_BYTES - 4]).is_ok());
        assert!(Iap2Parameter::new(1, vec![0; MAX_PARAM_BYTES - 3]).is_err());
        assert_eq!(
            format!("{:?}", Iap2Frame::new(0x1d00, vec![1, 2]).unwrap()),
            "Iap2Frame(messageId=0x1d00, payload=2 bytes)"
        );
    }

    #[test]
    fn ordered_parameter_list_preserves_repeated_and_unknown_ids() {
        let original = vec![
            Iap2Parameter::new(0, vec![1]).unwrap(),
            Iap2Parameter::new(0, vec![2]).unwrap(),
            Iap2Parameter::new(0x7fff, vec![3, 4]).unwrap(),
        ];
        let decoded = Iap2ParameterList::parse(&Iap2ParameterList::of(original).encode().unwrap()).unwrap();

        assert_eq!(
            decoded.as_slice().iter().map(Iap2Parameter::id).collect::<Vec<_>>(),
            vec![0, 0, 0x7fff]
        );
        assert_eq!(decoded.all(0)[0].payload(), &[1]);
        assert_eq!(decoded.all(0)[1].payload(), &[2]);
        assert_eq!(decoded.first(0x7fff).map(Iap2Parameter::payload), Some(&[3u8, 4][..]));
    }

    #[test]
    fn parse_rejects_truncated_and_invalid_parameters() {
        assert!(matches!(
            Iap2ParameterList::parse(&[0, 4, 0]),
            Err(Iap2Error::Protocol(message)) if message == "Truncated CSM parameter header"
        ));
        assert!(matches!(
            Iap2ParameterList::parse(&[0, 3, 0, 1]),
            Err(Iap2Error::Protocol(message)) if message == "Invalid CSM parameter length 3"
        ));
        assert!(matches!(
            Iap2ParameterList::parse(&[0, 9, 0, 1, 7]),
            Err(Iap2Error::Protocol(message)) if message == "Invalid CSM parameter length 9"
        ));
        assert!(Iap2ParameterList::parse(&[0, 4, 0, 1, 0]).is_err());
        assert!(Iap2ParameterList::parse(&[]).unwrap().is_empty());
    }

    #[test]
    fn require_reports_the_missing_parameter() {
        let list = Iap2ParameterList::of(vec![Iap2Parameter::new(1, vec![]).unwrap()]);
        assert!(list.require(1).is_ok());
        assert!(matches!(
            list.require(0x2a),
            Err(Iap2Error::Protocol(message)) if message == "Missing required parameter 0x002a"
        ));
        assert!(matches!(
            list.require_described(2, "the thing"),
            Err(Iap2Error::Protocol(message)) if message == "Missing required the thing"
        ));
    }

    #[test]
    fn encode_rejects_a_body_over_the_message_limit() {
        let big = Iap2Parameter::new(1, vec![0; MAX_PARAM_BYTES - Iap2Parameter::HEADER_BYTES]).unwrap();
        let list = Iap2ParameterList::of(vec![big]);
        assert!(matches!(list.encode(), Err(Iap2Error::InvalidArgument(_))));
    }

    #[test]
    fn encoded_frame_has_the_csm_header() {
        let frame = Iap2Frame::new(0x4300, vec![0, 4, 0, 0]).unwrap();
        assert_eq!(
            frame.encoded_frame().unwrap(),
            vec![0x40, 0x40, 0, 10, 0x43, 0x00, 0, 4, 0, 0]
        );
        assert_eq!(frame.body().unwrap().len(), 1);
    }
}
