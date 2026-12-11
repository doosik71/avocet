//! Native JSON codecs driven by the compiler's concrete type layout.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::rc::Rc;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ValueKind;
use crate::alloc::{avocet_alloc, avocet_drop};
use crate::collections::{
    avocet_list_drop, avocet_list_get, avocet_list_len, avocet_str_bytes, avocet_str_drop,
    avocet_str_new, avocet_tagged_field, avocet_tagged_new1,
};
use crate::values::{avocet_map_drop, avocet_map_insert, avocet_map_new, string_map_entries};

/// Serialized by the compiler into a static layout descriptor at each concrete call site.
#[derive(Debug, Serialize, Deserialize)]
pub enum JsonType {
    Unit,
    Bool,
    Signed(u8),
    Unsigned(u8),
    F32,
    F64,
    String,
    List(Box<JsonType>),
    Optional(Box<JsonType>),
    Tuple(Vec<JsonType>),
    Record(Vec<(String, JsonType)>),
    Map(Box<JsonType>),
}

impl JsonType {
    pub fn descriptor(&self) -> String {
        serde_json::to_string(self).expect("serializable JSON layout")
    }

    fn map_kind(&self) -> ValueKind {
        match self {
            Self::String => ValueKind::String,
            Self::List(elem) if matches!(**elem, Self::String) => ValueKind::StringList,
            Self::List(_) => ValueKind::List,
            Self::Map(_) => ValueKind::Map,
            _ => ValueKind::Scalar,
        }
    }
}

thread_local! {
    static SCHEMAS: RefCell<HashMap<String, Rc<JsonType>>> = RefCell::default();
}

unsafe fn schema(raw: *const u8) -> Rc<JsonType> {
    let raw = unsafe { std::str::from_utf8_unchecked(avocet_str_bytes(raw)) };
    SCHEMAS.with_borrow_mut(|cache| {
        if let Some(schema) = cache.get(raw) {
            return Rc::clone(schema);
        }
        let schema = Rc::new(serde_json::from_str(raw).expect("valid compiler JSON layout"));
        cache.insert(raw.to_owned(), Rc::clone(&schema));
        schema
    })
}

fn text(s: &str) -> u64 {
    unsafe { avocet_str_new(s.as_ptr(), s.len()) as u64 }
}

fn record(words: impl ExactSizeIterator<Item = u64>) -> u64 {
    let ptr = avocet_alloc(words.len().max(1) * 8, 8).cast::<u64>();
    for (i, word) in words.enumerate() {
        unsafe { ptr.add(i).write(word) };
    }
    ptr as u64
}

/// Serializes a borrowed Avocet value whose layout matches `layout`.
///
/// # Safety
/// `layout` must point to a valid Avocet string containing a compiler-generated
/// JSON layout. `word` and all reachable values must match that layout and remain
/// valid until the call returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_json_encode(word: u64, layout: *const u8) -> *mut u8 {
    let layout = unsafe { schema(layout) };
    let encoded = serde_json::to_string(&Word(&layout, word)).expect("valid Avocet JSON value");
    text(&encoded) as *mut u8
}

/// Parses one Avocet string using a compiler layout descriptor. Returns an owned `Result`.
///
/// # Safety
/// `raw` and `layout` must point to valid Avocet strings for the duration of the
/// call. `layout` must contain a compiler-generated JSON layout for the result payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avocet_json_decode(raw: *const u8, layout: *const u8) -> *mut u8 {
    match unsafe { decode(avocet_str_bytes(raw), layout) } {
        Ok(value) => avocet_tagged_new1(0, value),
        Err(error) => {
            let payload = record(
                [
                    text(&error.to_string()),
                    error.line() as u64,
                    error.column() as u64,
                ]
                .into_iter(),
            );
            avocet_tagged_new1(1, payload as i64)
        }
    }
}

/// Parses bytes using a live, compiler-generated Avocet layout descriptor.
pub(crate) unsafe fn decode(raw: &[u8], layout: *const u8) -> serde_json::Result<i64> {
    let layout = unsafe { schema(layout) };
    let mut parser = serde_json::Deserializer::from_slice(raw);
    let value = Seed(&layout).deserialize(&mut parser)?;
    parser.end()?;
    Ok(value.take() as i64)
}

struct Word<'a>(&'a JsonType, u64);

impl Serialize for Word<'_> {
    fn serialize<S: Serializer>(&self, out: S) -> Result<S::Ok, S::Error> {
        let word = self.1;
        let slot = |i: usize| unsafe { *(word as *const u64).add(i) };
        match self.0 {
            JsonType::Unit => out.serialize_unit(),
            JsonType::Bool => out.serialize_bool(word != 0),
            JsonType::Signed(bits) => {
                let shift = 64 - bits;
                out.serialize_i64(((word << shift) as i64) >> shift)
            }
            JsonType::Unsigned(_) => out.serialize_u64(word),
            JsonType::F32 => out.serialize_f32(f32::from_bits(word as u32)),
            JsonType::F64 => out.serialize_f64(f64::from_bits(word)),
            JsonType::String => out.serialize_str(unsafe {
                std::str::from_utf8_unchecked(avocet_str_bytes(word as *const u8))
            }),
            JsonType::Optional(_) if word == 0 => out.serialize_none(),
            JsonType::Optional(elem) => {
                let value = unsafe { avocet_tagged_field(word as *const u8, 0) };
                out.serialize_some(&Word(elem, value as u64))
            }
            JsonType::List(elem) => {
                let list = word as *const u8;
                let len = unsafe { avocet_list_len(list) };
                let mut seq = out.serialize_seq(Some(len as usize))?;
                for i in 0..len {
                    seq.serialize_element(&Word(elem, unsafe { avocet_list_get(list, i) } as u64))?;
                }
                seq.end()
            }
            JsonType::Tuple(elems) => {
                let mut seq = out.serialize_seq(Some(elems.len()))?;
                for (i, elem) in elems.iter().enumerate() {
                    seq.serialize_element(&Word(elem, slot(i)))?;
                }
                seq.end()
            }
            JsonType::Record(fields) => {
                let mut map = out.serialize_map(Some(fields.len()))?;
                for (i, (name, ty)) in fields.iter().enumerate() {
                    map.serialize_entry(name, &Word(ty, slot(i)))?;
                }
                map.end()
            }
            JsonType::Map(elem) => {
                let mut entries: Vec<_> =
                    unsafe { string_map_entries(word as *const u8) }.collect();
                entries.sort_unstable_by_key(|&(key, _)| key);
                let mut map = out.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    let key = unsafe { std::str::from_utf8_unchecked(key) };
                    map.serialize_entry(key, &Word(elem, value))?;
                }
                map.end()
            }
        }
    }
}

// Holds freshly decoded, uniquely owned words until all surrounding JSON is valid.
struct Owned<'a>(Word<'a>);

impl Owned<'_> {
    fn take(self) -> u64 {
        let word = self.0.1;
        std::mem::forget(self);
        word
    }
}

impl Drop for Owned<'_> {
    fn drop(&mut self) {
        let Word(ty, word) = self.0;
        if word == 0 {
            return;
        }
        let ptr = word as *mut u8;
        unsafe {
            match ty {
                JsonType::String => {
                    avocet_str_drop(ptr);
                }
                JsonType::Map(_) => avocet_map_drop(ptr),
                JsonType::List(elem) => {
                    for i in 0..avocet_list_len(ptr) {
                        drop(Owned(Word(elem, avocet_list_get(ptr, i) as u64)));
                    }
                    avocet_list_drop(ptr);
                }
                JsonType::Record(fields) => drop_record(ptr, fields.iter().map(|(_, ty)| ty)),
                JsonType::Tuple(elems) => drop_record(ptr, elems.iter()),
                _ => {}
            }
        }
    }
}

unsafe fn drop_record<'a>(ptr: *mut u8, types: impl ExactSizeIterator<Item = &'a JsonType>) {
    let size = types.len().max(1) * 8;
    for (i, ty) in types.enumerate() {
        drop(Owned(Word(ty, unsafe { *ptr.cast::<u64>().add(i) })));
    }
    unsafe { avocet_drop(ptr, size, 8) };
}

#[derive(Clone, Copy)]
struct Seed<'a>(&'a JsonType);

impl<'a, 'de> DeserializeSeed<'de> for Seed<'a> {
    type Value = Owned<'a>;

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
        match self.0 {
            JsonType::Record(_) | JsonType::Map(_) => input.deserialize_map(self),
            JsonType::List(_) | JsonType::Tuple(_) => input.deserialize_seq(self),
            _ => input.deserialize_any(self),
        }
    }
}

impl<'a, 'de> Visitor<'de> for Seed<'a> {
    type Value = Owned<'a>;

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self.0 {
            JsonType::Unit => "null",
            JsonType::Bool => "a boolean",
            JsonType::Signed(_) | JsonType::Unsigned(_) => "an integer in range",
            JsonType::F32 | JsonType::F64 => "a finite number in range",
            JsonType::String => "a string",
            JsonType::List(_) | JsonType::Tuple(_) => "an array",
            JsonType::Record(_) | JsonType::Map(_) => "an object",
            JsonType::Optional(_) => "null or a value",
        })
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        if !matches!(self.0, JsonType::Bool) {
            return Err(E::invalid_type(de::Unexpected::Bool(value), &self));
        }
        Ok(Owned(Word(self.0, u64::from(value))))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        match self.0 {
            JsonType::Signed(bits)
                if *bits == 64 || (value << (64 - bits)) >> (64 - bits) == value =>
            {
                Ok(Owned(Word(self.0, value as u64)))
            }
            JsonType::Unsigned(_) if value >= 0 => self.visit_u64(value as u64),
            JsonType::F32 | JsonType::F64 => self.visit_f64(value as f64),
            _ => Err(E::invalid_value(de::Unexpected::Signed(value), &self)),
        }
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        match self.0 {
            JsonType::Unsigned(bits) if *bits == 64 || value >> bits == 0 => {
                Ok(Owned(Word(self.0, value)))
            }
            JsonType::Signed(_) if value <= i64::MAX as u64 => self.visit_i64(value as i64),
            JsonType::F32 | JsonType::F64 => self.visit_f64(value as f64),
            _ => Err(E::invalid_value(de::Unexpected::Unsigned(value), &self)),
        }
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
        let bits = match self.0 {
            JsonType::F32 if (value as f32).is_finite() => u64::from((value as f32).to_bits()),
            JsonType::F64 if value.is_finite() => value.to_bits(),
            _ => return Err(E::invalid_value(de::Unexpected::Float(value), &self)),
        };
        Ok(Owned(Word(self.0, bits)))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        if !matches!(self.0, JsonType::String) {
            return Err(E::invalid_type(de::Unexpected::Str(value), &self));
        }
        Ok(Owned(Word(self.0, text(value))))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        if !matches!(self.0, JsonType::Unit) {
            return Err(E::invalid_type(de::Unexpected::Unit, &self));
        }
        Ok(Owned(Word(self.0, 0)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
        let word = match self.0 {
            JsonType::List(elem) => {
                let mut items = Vec::new();
                while let Some(item) = input.next_element_seed(Seed(elem))? {
                    items.push(item);
                }
                let list = crate::collections::avocet_list_new(items.len());
                for item in items {
                    unsafe { crate::collections::avocet_list_push(list, item.take() as i64) };
                }
                list as u64
            }
            JsonType::Tuple(elems) => {
                let mut items = Vec::with_capacity(elems.len());
                for elem in elems {
                    items.push(
                        input
                            .next_element_seed(Seed(elem))?
                            .ok_or_else(|| de::Error::invalid_length(items.len(), &self))?,
                    );
                }
                if input.next_element::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::invalid_length(elems.len() + 1, &self));
                }
                record(items.into_iter().map(Owned::take))
            }
            _ => return Err(de::Error::invalid_type(de::Unexpected::Seq, &self)),
        };
        Ok(Owned(Word(self.0, word)))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
        let word = match self.0 {
            JsonType::Record(fields) => {
                let mut items: Vec<_> =
                    std::iter::repeat_with(|| None).take(fields.len()).collect();
                while let Some(name) = input.next_key::<String>()? {
                    let (idx, (_, ty)) = fields
                        .iter()
                        .enumerate()
                        .find(|(_, (key, _))| key == &name)
                        .ok_or_else(|| de::Error::custom(format_args!("unknown field `{name}`")))?;
                    if items[idx].is_some() {
                        return Err(de::Error::custom(format_args!("duplicate field `{name}`")));
                    }
                    items[idx] = Some(input.next_value_seed(Seed(ty))?);
                }
                for ((name, _), item) in fields.iter().zip(&items) {
                    if item.is_none() {
                        return Err(de::Error::custom(format_args!("missing field `{name}`")));
                    }
                }
                record(
                    items
                        .into_iter()
                        .map(|item| item.expect("checked field").take()),
                )
            }
            JsonType::Map(elem) => {
                let map = avocet_map_new(ValueKind::String, elem.map_kind());
                let owner = Owned(Word(self.0, map as u64));
                let mut seen = HashSet::new();
                while let Some(key) = input.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom(format_args!("duplicate key `{key}`")));
                    }
                    let value = input.next_value_seed(Seed(elem))?;
                    unsafe { avocet_map_insert(map, text(&key), value.take()) };
                }
                owner.take()
            }
            _ => return Err(de::Error::invalid_type(de::Unexpected::Map, &self)),
        };
        Ok(Owned(Word(self.0, word)))
    }
}
