// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/body/Iap2BodyReader.kt).

use crate::Iap2Error;
use crate::catalog::Iap2Endpoint;
use crate::wire::codec::Iap2WireCodec;
use crate::wire::parameter::{Iap2Frame, Iap2Parameter, Iap2ParameterList};

#[derive(Clone, Debug)]
pub struct Iap2BodyReader {
    parameters: Iap2ParameterList,
}

impl Iap2BodyReader {
    pub fn of(frame: &Iap2Frame) -> Result<Self, Iap2Error> {
        Ok(Self {
            parameters: Iap2ParameterList::parse(frame.payload())?,
        })
    }

    pub fn of_list(body: Iap2ParameterList) -> Self {
        Self { parameters: body }
    }

    pub fn of_endpoint(endpoint: Iap2Endpoint, frame: &Iap2Frame) -> Result<Self, Iap2Error> {
        if frame.message_id() != endpoint.id {
            return Err(Iap2Error::InvalidArgument(format!(
                "Frame 0x{:x} is not {}",
                frame.message_id(),
                endpoint.name
            )));
        }
        Self::of(frame)
    }

    pub fn size(&self) -> usize {
        self.parameters.len()
    }

    pub fn is_empty(&self) -> bool {
        self.parameters.is_empty()
    }

    pub fn has(&self, id: u16) -> bool {
        self.parameters.has(id)
    }

    pub fn first(&self, id: u16) -> Option<&Iap2Parameter> {
        self.parameters.first(id)
    }

    pub fn require(&self, id: u16) -> Result<&Iap2Parameter, Iap2Error> {
        self.require_described(id, &default_description(id))
    }

    pub fn require_described(&self, id: u16, description: &str) -> Result<&Iap2Parameter, Iap2Error> {
        self.parameters.require_described(id, description)
    }

    pub fn all(&self, id: u16) -> Vec<&Iap2Parameter> {
        self.parameters.all(id)
    }

    pub fn raw(&self, id: u16) -> Result<&[u8], Iap2Error> {
        Ok(self.require(id)?.payload())
    }

    pub fn optional_raw(&self, id: u16) -> Option<&[u8]> {
        self.first(id).map(Iap2Parameter::payload)
    }

    pub fn void(&self, id: u16) -> Result<bool, Iap2Error> {
        let parameter = self.require(id)?;
        require_empty(parameter, id)?;
        Ok(true)
    }

    pub fn optional_void(&self, id: u16) -> Result<bool, Iap2Error> {
        match self.first(id) {
            Some(parameter) => {
                require_empty(parameter, id)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub fn u8(&self, id: u16) -> Result<u8, Iap2Error> {
        Iap2WireCodec::read_u8(self.scalar(id, 1)?, 0)
    }

    pub fn optional_u8(&self, id: u16) -> Result<Option<u8>, Iap2Error> {
        self.optional_scalar(id, 1, |payload| Iap2WireCodec::read_u8(payload, 0))
    }

    pub fn i8(&self, id: u16) -> Result<i8, Iap2Error> {
        Iap2WireCodec::read_i8(self.scalar(id, 1)?, 0)
    }

    pub fn optional_i8(&self, id: u16) -> Result<Option<i8>, Iap2Error> {
        self.optional_scalar(id, 1, |payload| Iap2WireCodec::read_i8(payload, 0))
    }

    pub fn bool(&self, id: u16) -> Result<bool, Iap2Error> {
        Ok(self.u8(id)? != 0)
    }

    pub fn optional_bool(&self, id: u16) -> Result<Option<bool>, Iap2Error> {
        Ok(self.optional_u8(id)?.map(|value| value != 0))
    }

    pub fn u16(&self, id: u16) -> Result<u16, Iap2Error> {
        Iap2WireCodec::read_u16(self.scalar(id, 2)?, 0)
    }

    pub fn optional_u16(&self, id: u16) -> Result<Option<u16>, Iap2Error> {
        self.optional_scalar(id, 2, |payload| Iap2WireCodec::read_u16(payload, 0))
    }

    pub fn i16(&self, id: u16) -> Result<i16, Iap2Error> {
        Iap2WireCodec::read_i16(self.scalar(id, 2)?, 0)
    }

    pub fn optional_i16(&self, id: u16) -> Result<Option<i16>, Iap2Error> {
        self.optional_scalar(id, 2, |payload| Iap2WireCodec::read_i16(payload, 0))
    }

    pub fn u32(&self, id: u16) -> Result<u32, Iap2Error> {
        Iap2WireCodec::read_u32(self.scalar(id, 4)?, 0)
    }

    pub fn optional_u32(&self, id: u16) -> Result<Option<u32>, Iap2Error> {
        self.optional_scalar(id, 4, |payload| Iap2WireCodec::read_u32(payload, 0))
    }

    pub fn i32(&self, id: u16) -> Result<i32, Iap2Error> {
        Iap2WireCodec::read_i32(self.scalar(id, 4)?, 0)
    }

    pub fn optional_i32(&self, id: u16) -> Result<Option<i32>, Iap2Error> {
        self.optional_scalar(id, 4, |payload| Iap2WireCodec::read_i32(payload, 0))
    }

    pub fn u64(&self, id: u16) -> Result<u64, Iap2Error> {
        Iap2WireCodec::read_u64(self.scalar(id, 8)?, 0)
    }

    pub fn optional_u64(&self, id: u16) -> Result<Option<u64>, Iap2Error> {
        self.optional_scalar(id, 8, |payload| Iap2WireCodec::read_u64(payload, 0))
    }

    pub fn bytes(&self, id: u16) -> Result<&[u8], Iap2Error> {
        self.raw(id)
    }

    pub fn optional_bytes(&self, id: u16) -> Option<&[u8]> {
        self.optional_raw(id)
    }

    pub fn string(&self, id: u16) -> Result<String, Iap2Error> {
        Iap2WireCodec::read_string(self.raw(id)?).map_err(|_| malformed(id))
    }

    pub fn optional_string(&self, id: u16) -> Result<Option<String>, Iap2Error> {
        self.optional_raw(id)
            .map(|payload| Iap2WireCodec::read_string(payload).map_err(|_| malformed(id)))
            .transpose()
    }

    pub fn strings(&self, id: u16) -> Result<Vec<String>, Iap2Error> {
        Iap2WireCodec::read_strings(self.raw(id)?).map_err(|_| malformed(id))
    }

    pub fn optional_strings(&self, id: u16) -> Result<Option<Vec<String>>, Iap2Error> {
        self.optional_raw(id)
            .map(|payload| Iap2WireCodec::read_strings(payload).map_err(|_| malformed(id)))
            .transpose()
    }

    pub fn u16_list(&self, id: u16) -> Result<Vec<u16>, Iap2Error> {
        Iap2WireCodec::read_u16_list(self.raw(id)?).map_err(|_| malformed(id))
    }

    pub fn optional_u16_list(&self, id: u16) -> Result<Option<Vec<u16>>, Iap2Error> {
        self.optional_raw(id)
            .map(|payload| Iap2WireCodec::read_u16_list(payload).map_err(|_| malformed(id)))
            .transpose()
    }

    pub fn group(&self, id: u16) -> Result<Iap2BodyReader, Iap2Error> {
        Ok(Iap2BodyReader::of_list(Iap2ParameterList::parse(self.raw(id)?)?))
    }

    pub fn optional_group(&self, id: u16) -> Result<Option<Iap2BodyReader>, Iap2Error> {
        self.optional_raw(id)
            .map(|payload| Iap2ParameterList::parse(payload).map(Iap2BodyReader::of_list))
            .transpose()
    }

    pub fn list(&self) -> &[Iap2Parameter] {
        self.parameters.as_slice()
    }

    fn scalar(&self, id: u16, expected_bytes: usize) -> Result<&[u8], Iap2Error> {
        let parameter = self.require(id)?;
        require_size(parameter, id, expected_bytes)?;
        Ok(parameter.payload())
    }

    fn optional_scalar<T>(
        &self,
        id: u16,
        expected_bytes: usize,
        read: impl FnOnce(&[u8]) -> Result<T, Iap2Error>,
    ) -> Result<Option<T>, Iap2Error> {
        match self.first(id) {
            Some(parameter) => {
                require_size(parameter, id, expected_bytes)?;
                read(parameter.payload()).map(Some)
            }
            None => Ok(None),
        }
    }
}

fn require_size(parameter: &Iap2Parameter, id: u16, expected_bytes: usize) -> Result<(), Iap2Error> {
    if parameter.payload().len() != expected_bytes {
        return Err(Iap2Error::Protocol(format!(
            "Parameter 0x{id:04x} expected {expected_bytes} bytes, got {}",
            parameter.payload().len()
        )));
    }
    Ok(())
}

fn require_empty(parameter: &Iap2Parameter, id: u16) -> Result<(), Iap2Error> {
    if !parameter.payload().is_empty() {
        return Err(Iap2Error::Protocol(format!("Parameter 0x{id:04x} must be void")));
    }
    Ok(())
}

fn malformed(id: u16) -> Iap2Error {
    Iap2Error::Protocol(format!("Malformed parameter 0x{id:04x}"))
}

fn default_description(id: u16) -> String {
    format!("parameter 0x{id:04x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::builder::Iap2BodyBuilder;
    use crate::catalog::endpoint::Iap2Endpoints;

    fn reader_of(build: impl FnOnce(&mut Iap2BodyBuilder)) -> Iap2BodyReader {
        let mut builder = Iap2BodyBuilder::opaque(1);
        build(&mut builder);
        Iap2BodyReader::of(&builder.build().unwrap()).unwrap()
    }

    #[test]
    fn scalars_round_trip_through_the_builder() {
        let reader = reader_of(|b| {
            b.void(0)
                .u8(1, 200)
                .i8(2, -5)
                .u16(3, 0xbeef)
                .i16(4, -300)
                .u32(5, 0xdead_beef)
                .i32(6, -7)
                .u64(7, 0x0102_0304_0506_0708)
                .bool(8, true)
                .bytes(9, &[1, 2, 3])
                .string(10, "héllo")
                .strings(11, &["a", "b"])
                .u16_list(12, &[1, 0xffff]);
        });
        assert!(reader.void(0).unwrap());
        assert_eq!(reader.u8(1).unwrap(), 200);
        assert_eq!(reader.i8(2).unwrap(), -5);
        assert_eq!(reader.u16(3).unwrap(), 0xbeef);
        assert_eq!(reader.i16(4).unwrap(), -300);
        assert_eq!(reader.u32(5).unwrap(), 0xdead_beef);
        assert_eq!(reader.i32(6).unwrap(), -7);
        assert_eq!(reader.u64(7).unwrap(), 0x0102_0304_0506_0708);
        assert!(reader.bool(8).unwrap());
        assert_eq!(reader.bytes(9).unwrap(), &[1, 2, 3]);
        assert_eq!(reader.string(10).unwrap(), "héllo");
        assert_eq!(reader.strings(11).unwrap(), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(reader.u16_list(12).unwrap(), vec![1, 0xffff]);
        assert_eq!(reader.size(), 13);
        assert_eq!(reader.list().len(), 13);
    }

    #[test]
    fn optional_accessors_return_none_when_absent() {
        let reader = reader_of(|b| {
            b.u8(0, 1);
        });
        assert_eq!(reader.optional_u8(0).unwrap(), Some(1));
        assert_eq!(reader.optional_u8(1).unwrap(), None);
        assert_eq!(reader.optional_u16(1).unwrap(), None);
        assert_eq!(reader.optional_string(1).unwrap(), None);
        assert_eq!(reader.optional_strings(1).unwrap(), None);
        assert!(reader.optional_group(1).unwrap().is_none());
        assert!(!reader.optional_void(1).unwrap());
        assert!(reader.optional_bytes(1).is_none());
        assert_eq!(reader.optional_bool(0).unwrap(), Some(true));
    }

    #[test]
    fn missing_and_mis_sized_parameters_are_protocol_errors() {
        let reader = reader_of(|b| {
            b.u16(0, 1).bytes(1, &[1]).string(2, "x");
        });
        assert!(matches!(
            reader.u8(9),
            Err(Iap2Error::Protocol(message)) if message == "Missing required parameter 0x0009"
        ));
        assert!(matches!(
            reader.u8(0),
            Err(Iap2Error::Protocol(message)) if message == "Parameter 0x0000 expected 1 bytes, got 2"
        ));
        assert!(matches!(
            reader.optional_u32(0),
            Err(Iap2Error::Protocol(message)) if message == "Parameter 0x0000 expected 4 bytes, got 2"
        ));
        assert!(matches!(
            reader.void(0),
            Err(Iap2Error::Protocol(message)) if message == "Parameter 0x0000 must be void"
        ));
        assert!(matches!(
            reader.string(1),
            Err(Iap2Error::Protocol(message)) if message == "Malformed parameter 0x0001"
        ));
        assert!(matches!(
            reader.u16_list(1),
            Err(Iap2Error::Protocol(message)) if message == "Malformed parameter 0x0001"
        ));
        assert_eq!(reader.string(2).unwrap(), "x");
    }

    #[test]
    fn groups_nest_and_malformed_groups_fail() {
        let reader = reader_of(|b| {
            b.group(4, |g| {
                g.u32(0, 7).u8(1, 2);
            })
            .bytes(5, &[0, 9]);
        });
        let group = reader.group(4).unwrap();
        assert_eq!(group.u32(0).unwrap(), 7);
        assert_eq!(group.u8(1).unwrap(), 2);
        assert!(reader.optional_group(4).unwrap().is_some());
        assert!(reader.group(5).is_err());
        assert!(reader.optional_group(5).is_err());
    }

    #[test]
    fn of_endpoint_checks_the_message_id() {
        let frame = Iap2Frame::new(0x4300, Vec::new()).unwrap();
        assert!(Iap2BodyReader::of_endpoint(Iap2Endpoints::CARPLAY_AVAILABILITY, &frame).is_ok());
        assert!(matches!(
            Iap2BodyReader::of_endpoint(Iap2Endpoints::CARPLAY_START_SESSION, &frame),
            Err(Iap2Error::InvalidArgument(message)) if message == "Frame 0x4300 is not CarPlayStartSession"
        ));
    }
}
