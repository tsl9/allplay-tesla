// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/body/Iap2BodyBuilder.kt).

use crate::Iap2Error;
use crate::catalog::{Iap2Endpoint, Iap2FieldSpec, Iap2WireType};
use crate::wire::codec::Iap2WireCodec;
use crate::wire::parameter::{Iap2Frame, Iap2Parameter, Iap2ParameterList};

/// Setters cannot fail: the first invalid value is kept and returned by `build`, which also validates the
/// endpoint schema when there is one.
pub struct Iap2BodyBuilder {
    message_id: Option<u16>,
    fields: &'static [Iap2FieldSpec],
    validate_schema: bool,
    entries: Vec<Entry>,
    error: Option<Iap2Error>,
}

struct Entry {
    parameter: Iap2Parameter,
    wire_type: Iap2WireType,
}

impl Iap2BodyBuilder {
    pub fn of(endpoint: Iap2Endpoint) -> Self {
        Self::with(Some(endpoint.id), endpoint.fields, true)
    }

    pub fn opaque(message_id: u16) -> Self {
        Self::with(Some(message_id), &[], false)
    }

    fn with(message_id: Option<u16>, fields: &'static [Iap2FieldSpec], validate_schema: bool) -> Self {
        Self {
            message_id,
            fields,
            validate_schema,
            entries: Vec::new(),
            error: None,
        }
    }

    pub fn void(&mut self, id: u16) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::void()), Iap2WireType::Void)
    }

    pub fn u8(&mut self, id: u16, value: u8) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::u8(value)), Iap2WireType::U8)
    }

    pub fn bool(&mut self, id: u16, value: bool) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::bool(value)), Iap2WireType::U8)
    }

    pub fn i8(&mut self, id: u16, value: i8) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::i8(value)), Iap2WireType::I8)
    }

    pub fn u16(&mut self, id: u16, value: u16) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::u16(value)), Iap2WireType::U16)
    }

    pub fn i16(&mut self, id: u16, value: i16) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::i16(value)), Iap2WireType::I16)
    }

    pub fn u32(&mut self, id: u16, value: u32) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::u32(value)), Iap2WireType::U32)
    }

    pub fn i32(&mut self, id: u16, value: i32) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::i32(value)), Iap2WireType::I32)
    }

    pub fn u64(&mut self, id: u16, value: u64) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::u64(value)), Iap2WireType::U64)
    }

    pub fn bytes(&mut self, id: u16, value: &[u8]) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::bytes(value)), Iap2WireType::Bytes)
    }

    pub fn string(&mut self, id: u16, value: &str) -> &mut Self {
        self.add(id, Iap2WireCodec::string(value), Iap2WireType::String)
    }

    pub fn strings<S: AsRef<str>>(&mut self, id: u16, values: &[S]) -> &mut Self {
        self.add(id, Iap2WireCodec::strings(values), Iap2WireType::StringList)
    }

    pub fn u16_list(&mut self, id: u16, values: &[u16]) -> &mut Self {
        self.add(id, Ok(Iap2WireCodec::u16_list(values)), Iap2WireType::U16List)
    }

    pub fn raw(&mut self, id: u16, payload: &[u8]) -> &mut Self {
        self.add(id, Ok(payload.to_vec()), Iap2WireType::Opaque)
    }

    pub fn group(&mut self, id: u16, block: impl FnOnce(&mut Iap2BodyBuilder)) -> &mut Self {
        let children = self.schema_field(id).map(|spec| spec.children).unwrap_or(&[]);
        let mut child = Iap2BodyBuilder::with(None, children, self.validate_schema);
        block(&mut child);
        let encoded = child.encode_validated();
        self.add(id, encoded, Iap2WireType::Group)
    }

    pub fn optional_void(&mut self, id: u16, present: bool) -> &mut Self {
        if present { self.void(id) } else { self }
    }

    pub fn optional_u8(&mut self, id: u16, value: Option<u8>) -> &mut Self {
        match value {
            Some(value) => self.u8(id, value),
            None => self,
        }
    }

    pub fn optional_i8(&mut self, id: u16, value: Option<i8>) -> &mut Self {
        match value {
            Some(value) => self.i8(id, value),
            None => self,
        }
    }

    pub fn optional_u16(&mut self, id: u16, value: Option<u16>) -> &mut Self {
        match value {
            Some(value) => self.u16(id, value),
            None => self,
        }
    }

    pub fn optional_i16(&mut self, id: u16, value: Option<i16>) -> &mut Self {
        match value {
            Some(value) => self.i16(id, value),
            None => self,
        }
    }

    pub fn optional_u32(&mut self, id: u16, value: Option<u32>) -> &mut Self {
        match value {
            Some(value) => self.u32(id, value),
            None => self,
        }
    }

    pub fn optional_i32(&mut self, id: u16, value: Option<i32>) -> &mut Self {
        match value {
            Some(value) => self.i32(id, value),
            None => self,
        }
    }

    pub fn optional_u64(&mut self, id: u16, value: Option<u64>) -> &mut Self {
        match value {
            Some(value) => self.u64(id, value),
            None => self,
        }
    }

    pub fn optional_bytes(&mut self, id: u16, value: Option<&[u8]>) -> &mut Self {
        match value {
            Some(value) => self.bytes(id, value),
            None => self,
        }
    }

    pub fn optional_string(&mut self, id: u16, value: Option<&str>) -> &mut Self {
        match value {
            Some(value) => self.string(id, value),
            None => self,
        }
    }

    pub fn build(&self) -> Result<Iap2Frame, Iap2Error> {
        let target = self
            .message_id
            .ok_or_else(|| Iap2Error::IllegalState("A raw body builder needs an explicit message id".to_string()))?;
        self.build_with_id(target)
    }

    pub fn build_with_id(&self, message_id: u16) -> Result<Iap2Frame, Iap2Error> {
        Iap2Frame::new(message_id, self.encode_validated()?)
    }

    fn encode_validated(&self) -> Result<Vec<u8>, Iap2Error> {
        if let Some(error) = &self.error {
            return Err(clone_error(error));
        }
        if self.validate_schema && !self.fields.is_empty() {
            self.validate(self.fields)?;
        }
        let parameters = self.entries.iter().map(|entry| entry.parameter.clone()).collect();
        Iap2ParameterList::of(parameters).encode()
    }

    fn add(&mut self, id: u16, payload: Result<Vec<u8>, Iap2Error>, wire_type: Iap2WireType) -> &mut Self {
        if self.error.is_some() {
            return self;
        }
        match payload.and_then(|payload| Iap2Parameter::new(id, payload)) {
            Ok(parameter) => self.entries.push(Entry { parameter, wire_type }),
            Err(error) => self.error = Some(error),
        }
        self
    }

    fn schema_field(&self, id: u16) -> Option<&'static Iap2FieldSpec> {
        self.fields.iter().find(|spec| spec.id == id)
    }

    fn validate(&self, specs: &[Iap2FieldSpec]) -> Result<(), Iap2Error> {
        for entry in &self.entries {
            let id = entry.parameter.id();
            let spec = specs
                .iter()
                .rev()
                .find(|spec| spec.id == id)
                .ok_or_else(|| Iap2Error::Protocol(format!("Unknown body parameter 0x{id:04x}")))?;
            if !wire_type_matches(spec.wire_type, entry.wire_type) {
                return Err(Iap2Error::Protocol(format!(
                    "Body parameter 0x{:04x} expected {}, got {}",
                    spec.id,
                    wire_type_name(spec.wire_type),
                    wire_type_name(entry.wire_type)
                )));
            }
            if !spec.repeatable && self.count_of(spec.id) > 1 {
                return Err(Iap2Error::Protocol(format!(
                    "Body parameter 0x{:04x} is not repeatable",
                    spec.id
                )));
            }
        }
        for spec in specs.iter().filter(|spec| spec.required) {
            if self.count_of(spec.id) == 0 {
                return Err(Iap2Error::Protocol(format!(
                    "Missing required body parameter 0x{:04x} ({})",
                    spec.id, spec.name
                )));
            }
        }
        Ok(())
    }

    fn count_of(&self, id: u16) -> usize {
        self.entries.iter().filter(|entry| entry.parameter.id() == id).count()
    }
}

fn wire_type_matches(expected: Iap2WireType, actual: Iap2WireType) -> bool {
    expected == Iap2WireType::Opaque || expected == actual
}

fn wire_type_name(wire_type: Iap2WireType) -> &'static str {
    match wire_type {
        Iap2WireType::Void => "VOID",
        Iap2WireType::U8 => "U8",
        Iap2WireType::I8 => "I8",
        Iap2WireType::U16 => "U16",
        Iap2WireType::I16 => "I16",
        Iap2WireType::U32 => "U32",
        Iap2WireType::I32 => "I32",
        Iap2WireType::U64 => "U64",
        Iap2WireType::U16List => "U16_LIST",
        Iap2WireType::Bytes => "BYTES",
        Iap2WireType::String => "STRING",
        Iap2WireType::StringList => "STRING_LIST",
        Iap2WireType::Group => "GROUP",
        Iap2WireType::Opaque => "OPAQUE",
    }
}

fn clone_error(error: &Iap2Error) -> Iap2Error {
    match error {
        Iap2Error::InvalidArgument(message) => Iap2Error::InvalidArgument(message.clone()),
        Iap2Error::Protocol(message) => Iap2Error::Protocol(message.clone()),
        other => Iap2Error::IllegalState(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::endpoint::Iap2Endpoints;

    #[test]
    fn opaque_builder_keeps_order_and_repeated_ids() {
        let frame = Iap2BodyBuilder::opaque(0x0d01)
            .u8(5, 1)
            .u8(5, 2)
            .u16(1, 0x0304)
            .build()
            .unwrap();
        assert_eq!(frame.message_id(), 0x0d01);
        assert_eq!(frame.payload(), &[0, 5, 0, 5, 1, 0, 5, 0, 5, 2, 0, 6, 0, 1, 3, 4]);
    }

    #[test]
    fn schema_rejects_unknown_wrong_typed_repeated_and_missing_parameters() {
        let unknown = Iap2BodyBuilder::of(Iap2Endpoints::AUTHENTICATION_RESPONSE)
            .bytes(0, &[1])
            .u8(9, 1)
            .build();
        assert!(matches!(unknown, Err(Iap2Error::Protocol(message)) if message == "Unknown body parameter 0x0009"));

        let wrong_type = Iap2BodyBuilder::of(Iap2Endpoints::AUTHENTICATION_RESPONSE)
            .u8(0, 1)
            .build();
        assert!(matches!(
            wrong_type,
            Err(Iap2Error::Protocol(message)) if message == "Body parameter 0x0000 expected BYTES, got U8"
        ));

        let repeated = Iap2BodyBuilder::of(Iap2Endpoints::AUTHENTICATION_RESPONSE)
            .bytes(0, &[1])
            .bytes(0, &[2])
            .build();
        assert!(matches!(
            repeated,
            Err(Iap2Error::Protocol(message)) if message == "Body parameter 0x0000 is not repeatable"
        ));

        let missing = Iap2BodyBuilder::of(Iap2Endpoints::AUTHENTICATION_RESPONSE).build();
        assert!(matches!(
            missing,
            Err(Iap2Error::Protocol(message))
                if message == "Missing required body parameter 0x0000 (signatureResponse)"
        ));
    }

    #[test]
    fn opaque_schema_fields_accept_any_wire_type() {
        const SYNTHETIC: Iap2Endpoint = Iap2Endpoint::new(
            0x7777,
            "Synthetic",
            "Test",
            crate::catalog::Iap2Direction::AccessoryToIphone,
        )
        .fields(&[Iap2FieldSpec::new(1, "anything", Iap2WireType::Opaque)]);
        let frame = Iap2BodyBuilder::of(SYNTHETIC).u32(1, 9).build().unwrap();
        assert_eq!(frame.payload(), &[0, 8, 0, 1, 0, 0, 0, 9]);
    }

    #[test]
    fn groups_validate_against_their_children_and_nest() {
        let mut builder = Iap2BodyBuilder::of(Iap2Endpoints::CARPLAY_START_SESSION);
        builder.group(1, |wireless| {
            wireless.string(0, "LIVI").u8(2, 36);
        });
        builder.u32(2, 7000).string(4, "pub").string(5, "1.0");
        let frame = builder.build().unwrap();
        assert_eq!(frame.body().unwrap().len(), 4);

        let bad_child = Iap2BodyBuilder::of(Iap2Endpoints::CARPLAY_START_SESSION)
            .group(1, |wireless| {
                wireless.u8(0, 1);
            })
            .build();
        assert!(matches!(
            bad_child,
            Err(Iap2Error::Protocol(message)) if message == "Body parameter 0x0000 expected STRING, got U8"
        ));
    }

    #[test]
    fn invalid_values_surface_at_build() {
        let nul = Iap2BodyBuilder::opaque(1).string(0, "a\0b").u8(1, 1).build();
        assert!(matches!(nul, Err(Iap2Error::InvalidArgument(_))));

        let oversize = Iap2BodyBuilder::opaque(1).bytes(0, &vec![0; 0xffff]).build();
        assert!(matches!(oversize, Err(Iap2Error::InvalidArgument(_))));

        let nested = Iap2BodyBuilder::opaque(1)
            .group(0, |child| {
                child.string(0, "\0");
            })
            .build();
        assert!(matches!(nested, Err(Iap2Error::InvalidArgument(_))));
    }

    #[test]
    fn optional_setters_skip_none() {
        let frame = Iap2BodyBuilder::opaque(2)
            .optional_u8(0, None)
            .optional_u16(1, Some(7))
            .optional_void(2, false)
            .optional_void(3, true)
            .optional_string(4, None)
            .build()
            .unwrap();
        assert_eq!(frame.payload(), &[0, 6, 0, 1, 0, 7, 0, 4, 0, 3]);
    }
}
