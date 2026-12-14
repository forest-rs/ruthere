// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::{self, Debug};
use core::hash::Hash;
use core::marker::PhantomData;

use ruthere::{
    InMemoryStore, PresenceEntryKey, RetainedGap, StoreChange, StoreChangeKind, StoreExpired,
    StoreHidden, StoreRetracted, WatchScope, by_visibility_label,
};
use ruthere_core::{
    Activity, Availability, BuiltinFacet, BuiltinFacetKind, Expiry, ExtensionFacet, FacetChange,
    Never, PresenceAddress, PresenceFacet, PresenceSchema, PresenceSnapshot, PresenceUpdate,
    Schema, Timestamp, Visibility,
};
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess,
    Visitor,
};
use serde::ser::{
    self, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant, SerializeTuple,
    SerializeTupleStruct, SerializeTupleVariant,
};
use serde::{Deserialize, Serialize};

use crate::v1::{
    ResyncReason, ViewToken, WatchPosition, WireActivity, WireAddress, WireAvailability,
    WireBaseline, WireBuiltinFacet, WireChange, WireChangeKind, WireDeltaBatch, WireEntryKey,
    WireExpiry, WireFacet, WireFacetChange, WireSnapshot, WireSubjectSummary, WireTimestamp,
    WireUpdate, WireVisibility, WireWatchEvent, WireWatchRequest, WireWatchScope,
};
use crate::{
    ClockDomain, PROTOCOL_VERSION_V1, WireEnvelope, WireError, WireExtension, WireLimitKind,
    WireLimits, WireNever,
};

// -----------------------------------------------------------------------------
// Minimal in-crate Serde value codec (keeps ruthere_wire dev-deps at zero)
// -----------------------------------------------------------------------------

/// JSON/CBOR-faithful Serde value model where `None` and `()` both serialize to
/// `Null` and `Some(v)` serializes transparently as `v`, exercising the exact
/// `null`-collapsing edge cases of self-describing formats.
#[derive(Clone, Debug, PartialEq)]
enum TestValue {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    Str(String),
    Seq(Vec<Self>),
    Map(Vec<(Self, Self)>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CodecError(String);

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for CodecError {}

impl ser::Error for CodecError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

impl de::Error for CodecError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

struct ValueSerializer;

impl ser::Serializer for ValueSerializer {
    type Ok = TestValue;
    type Error = CodecError;
    type SerializeSeq = SeqSer;
    type SerializeTuple = SeqSer;
    type SerializeTupleStruct = SeqSer;
    type SerializeTupleVariant = VariantSeqSer;
    type SerializeMap = MapSer;
    type SerializeStruct = MapSer;
    type SerializeStructVariant = VariantMapSer;

    fn serialize_bool(self, v: bool) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Bool(v))
    }
    fn serialize_i8(self, v: i8) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::I64(i64::from(v)))
    }
    fn serialize_i16(self, v: i16) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::I64(i64::from(v)))
    }
    fn serialize_i32(self, v: i32) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::I64(i64::from(v)))
    }
    fn serialize_i64(self, v: i64) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::I64(v))
    }
    fn serialize_u8(self, v: u8) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::U64(u64::from(v)))
    }
    fn serialize_u16(self, v: u16) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::U64(u64::from(v)))
    }
    fn serialize_u32(self, v: u32) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::U64(u64::from(v)))
    }
    fn serialize_u64(self, v: u64) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::U64(v))
    }
    fn serialize_f32(self, _v: f32) -> Result<Self::Ok, Self::Error> {
        Err(CodecError("f32 unused in tests".into()))
    }
    fn serialize_f64(self, _v: f64) -> Result<Self::Ok, Self::Error> {
        Err(CodecError("f64 unused in tests".into()))
    }
    fn serialize_char(self, v: char) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Str(v.to_string()))
    }
    fn serialize_str(self, v: &str) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Str(v.to_string()))
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Seq(
            v.iter().map(|&b| TestValue::U64(u64::from(b))).collect(),
        ))
    }
    fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Null)
    }
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<Self::Ok, Self::Error> {
        value.serialize(Self)
    }
    fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Null)
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Null)
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Str(variant.to_string()))
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error> {
        value.serialize(Self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Map(vec![(
            TestValue::Str(variant.to_string()),
            value.serialize(Self)?,
        )]))
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Ok(SeqSer(Vec::with_capacity(len.unwrap_or(0))))
    }
    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Ok(SeqSer(Vec::with_capacity(len)))
    }
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Ok(SeqSer(Vec::with_capacity(len)))
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        Ok(VariantSeqSer {
            variant: variant.to_string(),
            items: Vec::with_capacity(len),
        })
    }
    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Ok(MapSer {
            entries: Vec::with_capacity(len.unwrap_or(0)),
            pending_key: None,
        })
    }
    fn serialize_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        Ok(MapSer {
            entries: Vec::with_capacity(len),
            pending_key: None,
        })
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        Ok(VariantMapSer {
            variant: variant.to_string(),
            entries: Vec::with_capacity(len),
        })
    }
}

struct SeqSer(Vec<TestValue>);

impl SerializeSeq for SeqSer {
    type Ok = TestValue;
    type Error = CodecError;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.0.push(value.serialize(ValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Seq(self.0))
    }
}

impl SerializeTuple for SeqSer {
    type Ok = TestValue;
    type Error = CodecError;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.0.push(value.serialize(ValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Seq(self.0))
    }
}

impl SerializeTupleStruct for SeqSer {
    type Ok = TestValue;
    type Error = CodecError;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.0.push(value.serialize(ValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Seq(self.0))
    }
}

struct VariantSeqSer {
    variant: String,
    items: Vec<TestValue>,
}

impl SerializeTupleVariant for VariantSeqSer {
    type Ok = TestValue;
    type Error = CodecError;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.items.push(value.serialize(ValueSerializer)?);
        Ok(())
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Map(vec![(
            TestValue::Str(self.variant),
            TestValue::Seq(self.items),
        )]))
    }
}

struct MapSer {
    entries: Vec<(TestValue, TestValue)>,
    pending_key: Option<TestValue>,
}

impl SerializeMap for MapSer {
    type Ok = TestValue;
    type Error = CodecError;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Self::Error> {
        self.pending_key = Some(key.serialize(ValueSerializer)?);
        Ok(())
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
        let key = self
            .pending_key
            .take()
            .ok_or_else(|| CodecError("value without key".into()))?;
        self.entries.push((key, value.serialize(ValueSerializer)?));
        Ok(())
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Map(self.entries))
    }
}

impl SerializeStruct for MapSer {
    type Ok = TestValue;
    type Error = CodecError;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        self.entries.push((
            TestValue::Str(key.to_string()),
            value.serialize(ValueSerializer)?,
        ));
        Ok(())
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Map(self.entries))
    }
}

struct VariantMapSer {
    variant: String,
    entries: Vec<(TestValue, TestValue)>,
}

impl SerializeStructVariant for VariantMapSer {
    type Ok = TestValue;
    type Error = CodecError;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        self.entries.push((
            TestValue::Str(key.to_string()),
            value.serialize(ValueSerializer)?,
        ));
        Ok(())
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(TestValue::Map(vec![(
            TestValue::Str(self.variant),
            TestValue::Map(self.entries),
        )]))
    }
}

impl<'de> de::Deserializer<'de> for TestValue {
    type Error = CodecError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::Null => visitor.visit_unit(),
            Self::Bool(b) => visitor.visit_bool(b),
            Self::I64(n) => visitor.visit_i64(n),
            Self::U64(n) => visitor.visit_u64(n),
            Self::Str(s) => visitor.visit_string(s),
            Self::Seq(items) => visitor.visit_seq(SeqDe(items.into_iter())),
            Self::Map(entries) => visitor.visit_map(MapDe {
                iter: entries.into_iter(),
                pending_value: None,
            }),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        match self {
            Self::Null => visitor.visit_none(),
            other => visitor.visit_some(other),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self {
            Self::Str(variant) => visitor.visit_enum(EnumDe {
                variant,
                value: None,
            }),
            Self::Map(mut entries) if entries.len() == 1 => {
                let (key, value) = entries.remove(0);
                let Self::Str(variant) = key else {
                    return Err(CodecError("enum variant key must be string".into()));
                };
                visitor.visit_enum(EnumDe {
                    variant,
                    value: Some(value),
                })
            }
            _ => Err(CodecError("expected enum value".into())),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf
        unit unit_struct seq tuple tuple_struct map struct identifier ignored_any
    }
}

struct SeqDe(vec::IntoIter<TestValue>);

impl<'de> SeqAccess<'de> for SeqDe {
    type Error = CodecError;
    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        match self.0.next() {
            Some(v) => seed.deserialize(v).map(Some),
            None => Ok(None),
        }
    }
}

struct MapDe {
    iter: vec::IntoIter<(TestValue, TestValue)>,
    pending_value: Option<TestValue>,
}

impl<'de> MapAccess<'de> for MapDe {
    type Error = CodecError;
    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        match self.iter.next() {
            Some((k, v)) => {
                self.pending_value = Some(v);
                seed.deserialize(k).map(Some)
            }
            None => Ok(None),
        }
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let value = self
            .pending_value
            .take()
            .ok_or_else(|| CodecError("missing map value".into()))?;
        seed.deserialize(value)
    }
}

struct EnumDe {
    variant: String,
    value: Option<TestValue>,
}

impl<'de> EnumAccess<'de> for EnumDe {
    type Error = CodecError;
    type Variant = VariantDe;
    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Self::Error> {
        let variant = seed.deserialize(TestValue::Str(self.variant))?;
        Ok((variant, VariantDe(self.value)))
    }
}

struct VariantDe(Option<TestValue>);

impl<'de> VariantAccess<'de> for VariantDe {
    type Error = CodecError;
    fn unit_variant(self) -> Result<(), Self::Error> {
        match self.0 {
            None => Ok(()),
            Some(_) => Err(CodecError("unexpected payload for unit variant".into())),
        }
    }
    fn newtype_variant_seed<T: DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> Result<T::Value, Self::Error> {
        let value = self
            .0
            .ok_or_else(|| CodecError("missing payload for newtype variant".into()))?;
        seed.deserialize(value)
    }
    fn tuple_variant<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let value = self
            .0
            .ok_or_else(|| CodecError("missing payload for tuple variant".into()))?;
        de::Deserializer::deserialize_seq(value, visitor)
    }
    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let value = self
            .0
            .ok_or_else(|| CodecError("missing payload for struct variant".into()))?;
        de::Deserializer::deserialize_map(value, visitor)
    }
}

fn roundtrip_serde<T>(value: &T) -> T
where
    T: Serialize + DeserializeOwned,
{
    let encoded = value
        .serialize(ValueSerializer)
        .expect("value should serialize cleanly");
    T::deserialize(encoded).expect("value should deserialize cleanly")
}

// -----------------------------------------------------------------------------
// Test schemas (Never extension, custom passthrough, validated custom DTO,
// and hostile non-Send/Sync/Clone/Debug/Serde schema marker)
// -----------------------------------------------------------------------------

type BasicSchema = Schema<String, String, u64, u64, String>;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
enum CustomFacet {
    Note(String),
    Progress(u32),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
enum CustomFacetKind {
    Note,
    Progress,
}

impl ExtensionFacet for CustomFacet {
    type Kind = CustomFacetKind;

    fn kind(&self) -> Self::Kind {
        match self {
            Self::Note(..) => CustomFacetKind::Note,
            Self::Progress(..) => CustomFacetKind::Progress,
        }
    }
}

crate::impl_wire_extension!(CustomFacet);

type CustomSchema = Schema<String, String, String, String, String, CustomFacet>;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct NonEmptyTag(String);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
struct NonEmptyTagKind;

impl ExtensionFacet for NonEmptyTag {
    type Kind = NonEmptyTagKind;
    fn kind(&self) -> Self::Kind {
        NonEmptyTagKind
    }
}

impl WireExtension for NonEmptyTag {
    type WireValue = String;
    type WireKind = NonEmptyTagKind;

    fn to_wire_value(&self) -> Self::WireValue {
        self.0.clone()
    }

    fn from_wire_value(wire: Self::WireValue) -> Result<Self, WireError> {
        if wire.is_empty() {
            return Err(WireError::InvalidExtension("tag must be non-empty".into()));
        }
        Ok(Self(wire))
    }

    fn to_wire_kind(kind: &Self::Kind) -> Self::WireKind {
        *kind
    }

    fn from_wire_kind(wire: Self::WireKind) -> Result<Self::Kind, WireError> {
        Ok(wire)
    }
}

type ValidatedSchema = Schema<String, String, String, String, String, NonEmptyTag>;

/// Intentionally implements none of `Send`, `Sync`, `Clone`, `Copy`, `Debug`,
/// `PartialEq`, `Eq`, `Hash`, `Serialize`, or `Deserialize`.
struct HostileSchema(PhantomData<Rc<()>>);

impl PresenceSchema for HostileSchema {
    type Subject = String;
    type Context = String;
    type Resource = u64;
    type Origin = u64;
    type Visibility = String;
    type Extension = Never;
}

fn assert_wire_traits<T>()
where
    T: Clone + Debug + Eq + Hash + Send + Sync + Serialize + DeserializeOwned,
{
}

#[test]
fn hostile_schema_marker_preserves_wire_and_serde_traits() {
    assert_wire_traits::<WireUpdate<HostileSchema>>();
    assert_wire_traits::<WireSnapshot<HostileSchema>>();
    assert_wire_traits::<WireSubjectSummary<HostileSchema>>();
    assert_wire_traits::<WireChange<HostileSchema>>();
    assert_wire_traits::<WireBaseline<HostileSchema>>();
    assert_wire_traits::<WireDeltaBatch<HostileSchema>>();
    assert_wire_traits::<WireWatchEvent<HostileSchema>>();
    assert_wire_traits::<WireWatchRequest<HostileSchema>>();
}

#[test]
fn never_extension_schema_roundtrips_through_serde_and_canonical_types() {
    let update = PresenceUpdate::<BasicSchema>::new(
        PresenceAddress::new("alice".into(), "room-1".into(), Some(7)),
        7,
        Visibility::Restricted("members".into()),
        Timestamp::new(100),
        Expiry::At(Timestamp::new(160)),
    )
    .set_availability(Availability::Available)
    .set_activity(Activity::Editing)
    .set_last_seen(Timestamp::new(100))
    .clear_activity();

    let wire = WireEnvelope::v1(WireUpdate::from_canonical(&update));
    let decoded_env = roundtrip_serde(&wire);
    let decoded_wire = decoded_env
        .into_v1()
        .expect("v1 envelope should unwrap cleanly");
    let canonical = decoded_wire
        .try_into_canonical(&WireLimits::default())
        .expect("wire update should validate into canonical form");

    assert_eq!(
        canonical, update,
        "canonical update must survive v1 wire + Serde round-trip identically"
    );
}

#[test]
fn wire_never_rejects_untrusted_extension_payloads() {
    let hostile_facet = TestValue::Map(vec![(
        TestValue::Str("Extension".into()),
        TestValue::Str("injected".into()),
    )]);
    let err = WireFacet::<Never>::deserialize(hostile_facet)
        .expect_err("Never schema must reject incoming Extension facet payload");
    assert!(
        err.0.contains("Never"),
        "error should report unexpected extension for Never schema: {err}"
    );

    let hostile_clear = TestValue::Map(vec![(
        TestValue::Str("Clear".into()),
        TestValue::Map(vec![(
            TestValue::Str("Extension".into()),
            TestValue::Str("injected".into()),
        )]),
    )]);
    assert!(
        WireFacetChange::<Never>::deserialize(hostile_clear).is_err(),
        "Never schema must reject incoming Clear(Extension) payload"
    );

    // Direct WireNever deserialization also rejects cleanly.
    assert!(
        WireNever::deserialize(TestValue::Null).is_err(),
        "WireNever must never deserialize"
    );
}

#[test]
fn custom_extension_facets_and_clears_roundtrip_via_serde() {
    let update = PresenceUpdate::<CustomSchema>::new(
        PresenceAddress::new("agent-1".into(), "repo".into(), Some("wt-1".into())),
        "supervisor".into(),
        Visibility::Public,
        Timestamp::new(50),
        Expiry::Never,
    )
    .set_activity(Activity::Acting)
    .set_extension(CustomFacet::Note("running tests".into()))
    .set_extension(CustomFacet::Progress(42))
    .clear_extension(CustomFacetKind::Note);

    let wire = WireUpdate::from_canonical(&update);
    let decoded = roundtrip_serde(&wire);
    let canonical = decoded
        .try_into_canonical(&WireLimits::default())
        .expect("custom extension update should convert cleanly");
    assert_eq!(
        canonical, update,
        "custom extension facets and clears must round-trip losslessly"
    );
}

#[test]
fn custom_wire_extension_validates_untrusted_payload_during_deserialization() {
    let valid_facet = WireFacet::Extension(NonEmptyTag("ok".into()));
    let roundtripped = roundtrip_serde(&valid_facet);
    assert_eq!(
        roundtripped, valid_facet,
        "valid custom extension must round-trip"
    );

    let empty_payload = TestValue::Map(vec![(
        TestValue::Str("Extension".into()),
        TestValue::Str(String::new()),
    )]);
    let err = WireFacet::<NonEmptyTag>::deserialize(empty_payload)
        .expect_err("empty tag should fail custom WireExtension validation");
    assert!(
        err.0.contains("tag must be non-empty"),
        "custom WireExtension error should surface through Serde: {err}"
    );
    let _type_check: Option<WireSnapshot<ValidatedSchema>> = None;
}

#[test]
fn envelope_rejects_unsupported_protocol_version() {
    let future_env = WireEnvelope {
        version: 2,
        payload: WireWatchRequest::<BasicSchema>::Subscribe {
            generation: 1,
            scope: WireWatchScope::All,
        },
    };
    let decoded = roundtrip_serde(&future_env);
    assert_eq!(
        decoded.into_v1(),
        Err(WireError::UnsupportedVersion {
            found: 2,
            supported: PROTOCOL_VERSION_V1,
        }),
        "envelope with unknown version must fail with UnsupportedVersion"
    );
}

#[test]
fn snapshot_validation_rejects_duplicate_facet_kinds_and_limit_overflow() {
    let address = WireAddress::new("alice".into(), "room-1".into(), Some(1));

    let duplicate_snapshot = WireSnapshot::<BasicSchema>::new(
        address.clone(),
        1,
        WireVisibility::Public,
        WireTimestamp::new(10),
        WireExpiry::Never,
        vec![
            WireFacet::Builtin(WireBuiltinFacet::Availability(WireAvailability::Available)),
            WireFacet::Builtin(WireBuiltinFacet::Availability(WireAvailability::Busy)),
        ],
    );
    assert_eq!(
        duplicate_snapshot.try_into_canonical(&WireLimits::default()),
        Err(WireError::DuplicateSnapshotFacet),
        "materialized wire snapshot with duplicate facet kinds must be rejected"
    );

    let oversized = WireSnapshot::<BasicSchema>::new(
        address,
        1,
        WireVisibility::Public,
        WireTimestamp::new(10),
        WireExpiry::Never,
        vec![
            WireFacet::Builtin(WireBuiltinFacet::Availability(WireAvailability::Available)),
            WireFacet::Builtin(WireBuiltinFacet::Activity(WireActivity::Editing)),
        ],
    );
    let tight_limits = WireLimits {
        max_facets_per_snapshot: 1,
        ..WireLimits::default()
    };
    assert_eq!(
        oversized.try_into_canonical(&tight_limits),
        Err(WireError::LimitExceeded {
            kind: WireLimitKind::FacetsPerSnapshot,
            actual: 2,
            max: 1,
        }),
        "snapshot exceeding max_facets_per_snapshot must be rejected"
    );
}

#[test]
fn all_store_change_variants_and_watch_events_roundtrip() {
    let addr = PresenceAddress::new("alice".into(), "room-1".into(), Some(10));
    let key = PresenceEntryKey::new(addr.clone(), 10);

    let update = PresenceUpdate::<BasicSchema>::new(
        addr.clone(),
        10,
        Visibility::Public,
        Timestamp::new(10),
        Expiry::At(Timestamp::new(70)),
    )
    .set_activity(Activity::Editing);

    let snapshot = PresenceSnapshot::<BasicSchema>::new(
        addr,
        10,
        Visibility::Public,
        Timestamp::new(20),
        Expiry::At(Timestamp::new(80)),
    )
    .with_facet(PresenceFacet::Builtin(BuiltinFacet::Activity(
        Activity::Presenting,
    )));

    let changes = vec![
        StoreChange {
            sequence: 1,
            kind: StoreChangeKind::Published(update),
        },
        StoreChange {
            sequence: 2,
            kind: StoreChangeKind::Hidden(StoreHidden::new(key.clone(), Visibility::Public)),
        },
        StoreChange {
            sequence: 3,
            kind: StoreChangeKind::Revealed(snapshot.clone()),
        },
        StoreChange {
            sequence: 4,
            kind: StoreChangeKind::Retracted(StoreRetracted::new(key.clone(), Visibility::Public)),
        },
        StoreChange {
            sequence: 5,
            kind: StoreChangeKind::Expired(StoreExpired::new(key, Visibility::Public)),
        },
    ];

    let view = ViewToken::new(77);
    let batch = WireDeltaBatch::from_canonical(
        3,
        WatchPosition::new(42, view, 0),
        WatchPosition::new(42, view, 6),
        &changes,
    );
    let event = WireWatchEvent::Delta(batch);
    assert_eq!(
        event.generation(),
        3,
        "Delta event should expose generation"
    );
    let decoded = roundtrip_serde(&event);

    let WireWatchEvent::Delta(decoded_batch) = decoded else {
        panic!("expected Delta variant");
    };
    assert_eq!(
        decoded_batch.validate(&WireLimits::default()),
        Ok(()),
        "valid delta batch should pass non-consuming validate()"
    );
    let (from, to, canonical_changes) = decoded_batch
        .try_into_canonical(&WireLimits::default())
        .expect("valid delta batch should validate");
    assert_eq!(
        from,
        WatchPosition::new(42, view, 0),
        "from position must match"
    );
    assert_eq!(
        to,
        WatchPosition::new(42, view, 6),
        "to position must match"
    );
    assert_eq!(
        canonical_changes, changes,
        "all 5 StoreChangeKind variants must round-trip losslessly"
    );

    let baseline = WireWatchEvent::Baseline(WireBaseline::from_canonical(
        3,
        WatchPosition::new(42, view, 6),
        ClockDomain::UnixMillis,
        core::slice::from_ref(&snapshot),
    ));
    assert_eq!(
        baseline.generation(),
        3,
        "Baseline event should expose generation"
    );
    let decoded_baseline = roundtrip_serde(&baseline);
    let WireWatchEvent::Baseline(decoded_baseline) = decoded_baseline else {
        panic!("expected Baseline variant");
    };
    assert_eq!(
        decoded_baseline.validate(&WireLimits::default()),
        Ok(()),
        "valid baseline should pass non-consuming validate()"
    );
    let (pos, clock, snapshots) = decoded_baseline
        .try_into_canonical(&WireLimits::default())
        .expect("baseline should validate");
    assert_eq!(
        pos,
        WatchPosition::new(42, view, 6),
        "baseline position must match"
    );
    assert_eq!(clock, ClockDomain::UnixMillis, "clock domain must match");
    assert_eq!(snapshots, vec![snapshot], "baseline snapshots must match");

    let resync = WireWatchEvent::<BasicSchema>::ResyncRequired {
        generation: 3,
        reason: ResyncReason::from(RetainedGap::new(2, 5, 9)),
        current_position: WatchPosition::new(42, view, 9),
    };
    assert_eq!(
        resync.generation(),
        3,
        "ResyncRequired event should expose generation"
    );
    assert_eq!(
        roundtrip_serde(&resync),
        resync,
        "ResyncRequired event must round-trip"
    );

    let discontinuity = WireWatchEvent::<BasicSchema>::ResyncRequired {
        generation: 3,
        reason: ResyncReason::SequenceDiscontinuity {
            expected_sequence: 0,
            received_from: 1,
            received_to: 2,
        },
        current_position: WatchPosition::new(42, view, 2),
    };
    assert_eq!(
        roundtrip_serde(&discontinuity),
        discontinuity,
        "SequenceDiscontinuity ResyncRequired event must round-trip"
    );

    let req = WireWatchRequest::<BasicSchema>::Resume {
        generation: 4,
        scope: WireWatchScope::from(WatchScope::SubjectInContext {
            subject: "alice".into(),
            context: "room-1".into(),
        }),
        position: WatchPosition::new(42, view, 6),
    };
    assert_eq!(
        req.generation(),
        4,
        "Resume request should expose generation"
    );
    assert_eq!(
        roundtrip_serde(&req),
        req,
        "WireWatchRequest::Resume must round-trip"
    );
}

#[test]
fn baseline_and_delta_validation_rejects_malformed_untrusted_input() {
    let addr = WireAddress::new("alice".into(), "room-1".into(), Some(1));
    let view = ViewToken::new(10);
    let snap = WireSnapshot::<BasicSchema>::new(
        addr.clone(),
        1,
        WireVisibility::Public,
        WireTimestamp::new(10),
        WireExpiry::Never,
        Vec::new(),
    );

    // Duplicate (address, origin) in baseline.
    let dup_baseline = WireBaseline::new(
        1,
        WatchPosition::new(1, view, 5),
        ClockDomain::Logical,
        vec![snap.clone(), snap],
    );
    assert_eq!(
        dup_baseline.validate(&WireLimits::default()),
        Err(WireError::DuplicateBaselineEntry),
        "non-consuming validate() must reject duplicate baseline entries"
    );
    assert_eq!(
        dup_baseline.try_into_canonical(&WireLimits::default()),
        Err(WireError::DuplicateBaselineEntry),
        "baseline with duplicate (address, origin) must be rejected"
    );

    // Mismatched epochs in delta batch.
    let bad_epoch = WireDeltaBatch::<BasicSchema>::new(
        1,
        WatchPosition::new(1, view, 0),
        WatchPosition::new(2, view, 1),
        Vec::new(),
    );
    assert!(
        matches!(
            bad_epoch.try_into_canonical(&WireLimits::default()),
            Err(WireError::InvalidBatchRange { .. })
        ),
        "delta batch spanning epochs must be rejected"
    );

    // Mismatched view tokens in delta batch.
    let bad_view = WireDeltaBatch::<BasicSchema>::new(
        1,
        WatchPosition::new(1, ViewToken::new(10), 0),
        WatchPosition::new(1, ViewToken::new(11), 1),
        Vec::new(),
    );
    assert!(
        matches!(
            bad_view.validate(&WireLimits::default()),
            Err(WireError::InvalidBatchRange { .. })
        ),
        "delta batch spanning view tokens must be rejected"
    );

    // Out-of-order sequences in delta batch.
    let key = WireEntryKey::new(addr.clone(), 1);
    let bad_order = WireDeltaBatch::<BasicSchema>::new(
        1,
        WatchPosition::new(1, view, 2),
        WatchPosition::new(1, view, 5),
        vec![
            WireChange {
                sequence: 4,
                kind: WireChangeKind::Expired(crate::v1::WireExpired::new(
                    key.clone(),
                    WireVisibility::Public,
                )),
            },
            WireChange {
                sequence: 4,
                kind: WireChangeKind::Retracted(crate::v1::WireRetracted::new(
                    key,
                    WireVisibility::Public,
                )),
            },
        ],
    );
    assert_eq!(
        bad_order.try_into_canonical(&WireLimits::default()),
        Err(WireError::InvalidChangeOrder {
            previous: 4,
            sequence: 4,
            max_sequence: 5,
        }),
        "non-increasing change sequences must be rejected"
    );

    // Nested ChangesPerUpdate violation detected by WireDeltaBatch::validate().
    let tight = WireLimits {
        max_changes_per_update: 1,
        max_facets_per_snapshot: 1,
        ..WireLimits::default()
    };
    let oversized_update = WireUpdate::<BasicSchema>::new(
        addr.clone(),
        1,
        WireVisibility::Public,
        WireTimestamp::new(10),
        WireExpiry::Never,
        vec![
            WireFacetChange::Set(WireFacet::Builtin(WireBuiltinFacet::Activity(
                WireActivity::Idle,
            ))),
            WireFacetChange::Set(WireFacet::Builtin(WireBuiltinFacet::Activity(
                WireActivity::Editing,
            ))),
        ],
    );
    let batch_with_oversized_update = WireDeltaBatch::new(
        1,
        WatchPosition::new(1, view, 0),
        WatchPosition::new(1, view, 1),
        vec![WireChange {
            sequence: 1,
            kind: WireChangeKind::Published(oversized_update),
        }],
    );
    assert_eq!(
        batch_with_oversized_update.validate(&tight),
        Err(WireError::LimitExceeded {
            kind: WireLimitKind::ChangesPerUpdate,
            actual: 2,
            max: 1,
        }),
        "delta batch validate() must enforce nested max_changes_per_update"
    );

    // Nested FacetsPerSnapshot violation detected by WireBaseline::validate().
    let oversized_snap = WireSnapshot::<BasicSchema>::new(
        addr,
        1,
        WireVisibility::Public,
        WireTimestamp::new(10),
        WireExpiry::Never,
        vec![
            WireFacet::Builtin(WireBuiltinFacet::Availability(WireAvailability::Available)),
            WireFacet::Builtin(WireBuiltinFacet::Activity(WireActivity::Editing)),
        ],
    );
    let baseline_with_oversized_snap = WireBaseline::new(
        1,
        WatchPosition::new(1, view, 1),
        ClockDomain::Logical,
        vec![oversized_snap],
    );
    assert_eq!(
        baseline_with_oversized_snap.validate(&tight),
        Err(WireError::LimitExceeded {
            kind: WireLimitKind::FacetsPerSnapshot,
            actual: 2,
            max: 1,
        }),
        "baseline validate() must enforce nested max_facets_per_snapshot"
    );
}

#[test]
fn subject_summary_roundtrips_and_rejects_inconsistent_wire_summaries() {
    let mut store = InMemoryStore::<BasicSchema>::new();
    let _ = store.publish(
        PresenceUpdate::new(
            PresenceAddress::new("alice".into(), "room-1".into(), Some(1)),
            1,
            Visibility::Restricted("members".into()),
            Timestamp::new(10),
            Expiry::Never,
        )
        .set_availability(Availability::Available)
        .set_activity(Activity::Editing)
        .set_last_seen(Timestamp::new(10)),
    );

    let policy = by_visibility_label(
        |vis: &Visibility<String>| matches!(vis, Visibility::Restricted(label) if label == "members"),
    );
    let summary = store
        .subject_summary_in_context_visible(&"alice".to_string(), &"room-1".to_string(), &policy)
        .expect("summary should exist");

    let wire = WireSubjectSummary::from_canonical(&summary);
    let decoded = roundtrip_serde(&wire);
    let canonical = decoded
        .try_into_canonical(&WireLimits::default())
        .expect("valid wire summary should convert cleanly");
    assert_eq!(
        canonical, summary,
        "server-projected SubjectPresenceSummary must survive wire round-trip"
    );

    // Tamper with dominant_origin so it no longer matches any contributing snapshot.
    let mut tampered = WireSubjectSummary::from_canonical(&summary);
    tampered.dominant_origin = 999;
    assert!(
        matches!(
            tampered.try_into_canonical(&WireLimits::default()),
            Err(WireError::InvalidSummary(..))
        ),
        "summary whose dominant origin is absent from resources must be rejected"
    );

    // Tamper with observed_at (900 != max 10).
    let mut bad_observed = WireSubjectSummary::from_canonical(&summary);
    bad_observed.observed_at = WireTimestamp::new(900);
    assert!(
        matches!(
            bad_observed.try_into_canonical(&WireLimits::default()),
            Err(WireError::InvalidSummary(..))
        ),
        "summary with impossible observed_at must be rejected"
    );

    // Tamper with last_seen (dropped despite resource asserting LastSeen(10)).
    let mut bad_last_seen = WireSubjectSummary::from_canonical(&summary);
    bad_last_seen.last_seen = None;
    assert!(
        matches!(
            bad_last_seen.try_into_canonical(&WireLimits::default()),
            Err(WireError::InvalidSummary(..))
        ),
        "summary with missing or wrong last_seen must be rejected"
    );

    // Tamper with activity contradicting dominant snapshot (Presenting != Editing).
    let mut bad_activity = WireSubjectSummary::from_canonical(&summary);
    bad_activity.activity = Some(WireActivity::Presenting);
    assert!(
        matches!(
            bad_activity.try_into_canonical(&WireLimits::default()),
            Err(WireError::InvalidSummary(..))
        ),
        "summary whose activity contradicts dominant snapshot must be rejected"
    );

    // Tamper with availability contradicting dominant snapshot (Busy != Available).
    let mut bad_availability = WireSubjectSummary::from_canonical(&summary);
    bad_availability.availability = Some(WireAvailability::Busy);
    assert!(
        matches!(
            bad_availability.try_into_canonical(&WireLimits::default()),
            Err(WireError::InvalidSummary(..))
        ),
        "summary whose availability contradicts dominant snapshot must be rejected"
    );

    // Multi-resource fallback: dominant omits availability, peer supplies Busy -> valid;
    // claiming Away (asserted by no resource) -> rejected.
    let mut fallback_store = InMemoryStore::<BasicSchema>::new();
    let _ = fallback_store.publish(
        PresenceUpdate::new(
            PresenceAddress::new("bob".into(), "room-1".into(), Some(1)),
            1,
            Visibility::Public,
            Timestamp::new(10),
            Expiry::Never,
        )
        .set_activity(Activity::Editing),
    );
    let _ = fallback_store.publish(
        PresenceUpdate::new(
            PresenceAddress::new("bob".into(), "room-1".into(), Some(2)),
            2,
            Visibility::Public,
            Timestamp::new(12),
            Expiry::Never,
        )
        .set_availability(Availability::Busy),
    );
    let fallback_summary = fallback_store
        .subject_summary_in_context(&"bob".to_string(), &"room-1".to_string())
        .expect("fallback summary should exist");
    let valid_fallback = WireSubjectSummary::from_canonical(&fallback_summary)
        .try_into_canonical(&WireLimits::default())
        .expect("valid multi-resource fallback summary must succeed");
    assert_eq!(valid_fallback, fallback_summary);

    let mut invalid_fallback = WireSubjectSummary::from_canonical(&fallback_summary);
    invalid_fallback.availability = Some(WireAvailability::Away);
    assert!(
        matches!(
            invalid_fallback.try_into_canonical(&WireLimits::default()),
            Err(WireError::InvalidSummary(..))
        ),
        "summary claiming fallback availability absent from all resources must be rejected"
    );

    // Empty resources must also be rejected.
    let mut empty = WireSubjectSummary::from_canonical(&summary);
    empty.resources.clear();
    assert!(
        matches!(
            empty.try_into_canonical(&WireLimits::default()),
            Err(WireError::InvalidSummary(..))
        ),
        "empty summary must be rejected"
    );

    // Exercise BuiltinFacetKind / FacetChange conversion helpers directly.
    let clear = FacetChange::<Never>::clear_builtin(BuiltinFacetKind::LastSeen);
    let wire_clear = WireFacetChange::from(clear.clone());
    assert_eq!(
        FacetChange::from(roundtrip_serde(&wire_clear)),
        clear,
        "builtin clear facet change must round-trip"
    );
}

#[test]
fn nullable_resource_types_never_collapse_in_null_based_formats() {
    type UnitResourceSchema = Schema<u64, u64, (), u64, u64>;
    type NestedOptionResourceSchema = Schema<u64, u64, Option<u64>, u64, u64>;

    // 1. Unit resource `()`: `None` vs `Some(())` must serialize to distinct values
    // and decode losslessly without collapsing into `None`.
    let addr_none = WireAddress::<u64, u64, ()>::new(1, 10, None);
    let addr_some_unit = WireAddress::<u64, u64, ()>::new(1, 10, Some(()));
    let enc_none = addr_none.serialize(ValueSerializer).unwrap();
    let enc_some = addr_some_unit.serialize(ValueSerializer).unwrap();
    assert_ne!(
        enc_none, enc_some,
        "None and Some(()) addresses must produce distinct wire representations in null-based formats"
    );
    assert_eq!(
        WireAddress::<u64, u64, ()>::deserialize(enc_none).unwrap(),
        addr_none
    );
    assert_eq!(
        WireAddress::<u64, u64, ()>::deserialize(enc_some).unwrap(),
        addr_some_unit
    );

    // 2. Two-entry baseline carrying both `None` and `Some(())` for the same
    // (subject, context, origin) must survive round-trip without triggering
    // DuplicateBaselineEntry.
    let mut store = InMemoryStore::<UnitResourceSchema>::new();
    let _ = store.publish(
        PresenceUpdate::new(
            PresenceAddress::new(1, 10, None),
            100,
            Visibility::Public,
            Timestamp::new(10),
            Expiry::Never,
        )
        .set_activity(Activity::Observing),
    );
    let _ = store.publish(
        PresenceUpdate::new(
            PresenceAddress::new(1, 10, Some(())),
            100,
            Visibility::Public,
            Timestamp::new(11),
            Expiry::Never,
        )
        .set_activity(Activity::Editing),
    );

    let snapshots = store.snapshots_in_context(&10);
    assert_eq!(
        snapshots.len(),
        2,
        "store holds both None and Some(()) entries"
    );

    let wire_baseline = WireBaseline::from_canonical(
        1,
        WatchPosition::new(1, ViewToken::new(1), 2),
        ClockDomain::Logical,
        &snapshots,
    );
    let decoded_baseline = roundtrip_serde(&wire_baseline);
    let (_, _, canonical_snapshots) = decoded_baseline
        .try_into_canonical(&WireLimits::default())
        .expect("baseline with both None and Some(()) resources must not collapse into duplicate");
    assert_eq!(canonical_snapshots, snapshots);

    // 3. WireSubjectSummary with `dominant_resource: Some(())` must round-trip
    // and pass validation cleanly.
    let summary = store
        .subject_summary_in_context(&1, &10)
        .expect("summary should exist");
    assert_eq!(summary.dominant_resource, Some(()));
    let wire_summary = WireSubjectSummary::from_canonical(&summary);
    let decoded_summary = roundtrip_serde(&wire_summary);
    let canonical_summary = decoded_summary
        .try_into_canonical(&WireLimits::default())
        .expect("WireSubjectSummary with dominant_resource = Some(()) must validate");
    assert_eq!(canonical_summary, summary);

    // 4. Nested Option<u64> resource: None, Some(None), and Some(Some(7)) all stay distinct.
    let n0 = WireAddress::<u64, u64, Option<u64>>::new(1, 10, None);
    let n1 = WireAddress::<u64, u64, Option<u64>>::new(1, 10, Some(None));
    let n2 = WireAddress::<u64, u64, Option<u64>>::new(1, 10, Some(Some(7)));
    assert_eq!(roundtrip_serde(&n0), n0);
    assert_eq!(roundtrip_serde(&n1), n1);
    assert_eq!(roundtrip_serde(&n2), n2);
    let _nested_snap_check: Option<WireSnapshot<NestedOptionResourceSchema>> = None;
}
