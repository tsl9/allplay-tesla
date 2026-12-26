// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/catalog/Iap2Endpoint.kt).

pub mod endpoint;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Iap2Direction {
    IphoneToAccessory,
    AccessoryToIphone,
    Bidirectional,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Iap2Confidence {
    #[default]
    High,
    Medium,
}

/// A wire-level body value kind from the endpoint reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Iap2WireType {
    Void,
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    U64,
    U16List,
    Bytes,
    String,
    StringList,
    Group,
    Opaque,
}

/// One endpoint field description. A group's `children` use the same parameter namespace as its parent;
/// `repeatable` describes repeated parameter ids or repeated group records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Iap2FieldSpec {
    pub id: u16,
    pub name: &'static str,
    pub wire_type: Iap2WireType,
    pub required: bool,
    pub repeatable: bool,
    pub children: &'static [Iap2FieldSpec],
}

impl Iap2FieldSpec {
    pub const fn new(id: u16, name: &'static str, wire_type: Iap2WireType) -> Self {
        Self {
            id,
            name,
            wire_type,
            required: false,
            repeatable: false,
            children: &[],
        }
    }

    pub const fn required(self) -> Self {
        Self { required: true, ..self }
    }

    pub const fn repeatable(self) -> Self {
        Self {
            repeatable: true,
            ..self
        }
    }

    pub const fn children(self, children: &'static [Iap2FieldSpec]) -> Self {
        Self { children, ..self }
    }
}

/// Metadata for one CSM endpoint. `fields` may be empty for endpoints whose body is opaque or not yet typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Iap2Endpoint {
    pub id: u16,
    pub name: &'static str,
    pub feature: &'static str,
    pub direction: Iap2Direction,
    pub confidence: Iap2Confidence,
    pub fields: &'static [Iap2FieldSpec],
}

impl Iap2Endpoint {
    pub const fn new(id: u16, name: &'static str, feature: &'static str, direction: Iap2Direction) -> Self {
        Self {
            id,
            name,
            feature,
            direction,
            confidence: Iap2Confidence::High,
            fields: &[],
        }
    }

    pub const fn confidence(self, confidence: Iap2Confidence) -> Self {
        Self { confidence, ..self }
    }

    pub const fn fields(self, fields: &'static [Iap2FieldSpec]) -> Self {
        Self { fields, ..self }
    }
}
