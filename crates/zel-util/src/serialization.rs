//! Wire primitives for Skyframe value serialization.
//!
//! Mirrors the roles of Bazel's `SerializationContext` / `DeserializationContext`
//! (`lib/skyframe/serialization`): a deterministic byte writer with reference memoization (so
//! shared `Arc` subgraphs are written once and back-referenced) and a matching reader.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;

/// Version of the serialized wire layout. Bump whenever any codec's field list changes: it is
/// folded into the frontier fingerprint so old cache entries become unreachable.
pub const FORMAT_VERSION: u32 = 3;

/// Maximum nesting of memoized (`Arc`) values. Deeper structures, including cyclic ones, fail with
/// [`SerializationError::NoCodec`] instead of overflowing the stack.
pub const MAX_NESTING: usize = 2048;

/// Failure to serialize or deserialize a value (`SerializationException`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SerializationError {
    /// No codec exists for a type or node (`SerializationException.NoCodecException`). Values that
    /// hit this are skipped by upload and treated as cache misses on download.
    NoCodec(String),
    /// The byte stream is truncated, corrupt, or from an incompatible format version.
    Malformed(String),
}

impl SerializationError {
    pub fn no_codec(what: impl Into<String>) -> Self {
        Self::NoCodec(what.into())
    }

    pub fn malformed(what: impl Into<String>) -> Self {
        Self::Malformed(what.into())
    }
}

impl fmt::Display for SerializationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCodec(what) => write!(f, "no codec for {what}"),
            Self::Malformed(what) => write!(f, "malformed serialized data: {what}"),
        }
    }
}

impl std::error::Error for SerializationError {}

pub type Result<T> = std::result::Result<T, SerializationError>;

/// Serializes a value into a [`Writer`].
pub trait Encode {
    fn encode(&self, w: &mut Writer) -> Result<()>;
}

/// Reconstructs a value from a [`Reader`].
pub trait Decode: Sized {
    fn decode(r: &mut Reader<'_>) -> Result<Self>;
}

/// Deterministic serializer (`MemoizingSerializationContext`).
#[derive(Default)]
pub struct Writer {
    buf: Vec<u8>,
    /// Pointer identity of already written `Arc` payloads to their memo index.
    memo: HashMap<usize, u64>,
    /// Keeps memoized allocations alive so their addresses cannot be reused mid-serialization.
    keep_alive: Vec<Arc<dyn Any + Send + Sync>>,
    depth: usize,
    /// Values memoized by an explicit name rather than allocation identity (e.g. process-local
    /// handles, which are identified by `(kind, id)`).
    named: HashMap<String, u64>,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn write_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    /// LEB128 unsigned varint.
    pub fn write_u64(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    pub fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }

    /// Zigzag signed varint.
    pub fn write_i64(&mut self, v: i64) {
        self.write_u64(((v << 1) ^ (v >> 63)) as u64);
    }

    pub fn write_f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_bits().to_le_bytes());
    }

    pub fn write_bytes(&mut self, v: &[u8]) {
        self.write_usize(v.len());
        self.buf.extend_from_slice(v);
    }

    pub fn write_str(&mut self, v: &str) {
        self.write_bytes(v.as_bytes());
    }

    /// Index previously assigned to `name` by [`define_named`](Self::define_named).
    pub fn lookup_named(&self, name: &str) -> Option<u64> {
        self.named.get(name).copied()
    }

    /// Assigns the next named-memo index to `name`. Call it after the value's payload has been
    /// written so nested definitions get lower indices, mirroring [`Reader::define_named`].
    pub fn define_named(&mut self, name: String) {
        let index = self.named.len() as u64;
        self.named.insert(name, index);
    }

    /// Writes an `Arc` through the memo table: the first occurrence is written inline, later
    /// occurrences of the same allocation become back-references.
    pub fn write_arc<T>(
        &mut self,
        value: &Arc<T>,
        encode: impl FnOnce(&T, &mut Self) -> Result<()>,
    ) -> Result<()>
    where
        T: Any + Send + Sync,
    {
        let ptr = Arc::as_ptr(value) as usize;
        if let Some(&index) = self.memo.get(&ptr) {
            self.write_u8(1);
            self.write_u64(index);
            return Ok(());
        }
        if self.depth >= MAX_NESTING {
            return Err(SerializationError::no_codec(
                "value nested too deeply (or cyclic)",
            ));
        }
        self.write_u8(0);
        self.depth += 1;
        let encoded = encode(value, self);
        self.depth -= 1;
        encoded?;
        let index = self.memo.len() as u64;
        self.memo.insert(ptr, index);
        self.keep_alive.push(value.clone());
        Ok(())
    }
}

/// Deserializer matching [`Writer`] (`MemoizingDeserializationContext`).
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    memo: Vec<Arc<dyn Any + Send + Sync>>,
    depth: usize,
    named: Vec<Arc<dyn Any + Send + Sync>>,
    dependencies: HashMap<std::any::TypeId, Arc<dyn Any + Send + Sync>>,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            memo: Vec::new(),
            depth: 0,
            named: Vec::new(),
            dependencies: HashMap::new(),
        }
    }

    /// Makes `dependency` available to codecs (`DeserializationContext.getDependency`), e.g. the
    /// lookup used to resolve references to other restored nodes.
    pub fn with_dependency<T: Any + Send + Sync>(mut self, dependency: Arc<T>) -> Self {
        self.dependencies
            .insert(std::any::TypeId::of::<T>(), dependency);
        self
    }

    pub fn dependency<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.dependencies
            .get(&std::any::TypeId::of::<T>())
            .and_then(|d| d.clone().downcast::<T>().ok())
    }

    /// Registers the next named-memo value (see [`Writer::define_named`]).
    pub fn define_named(&mut self, value: Arc<dyn Any + Send + Sync>) {
        self.named.push(value);
    }

    pub fn named(&self, index: usize) -> Result<Arc<dyn Any + Send + Sync>> {
        self.named
            .get(index)
            .cloned()
            .ok_or_else(|| SerializationError::malformed("dangling named reference"))
    }

    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub fn finish(&self) -> Result<()> {
        if self.remaining() == 0 {
            Ok(())
        } else {
            Err(SerializationError::malformed(format!(
                "{} trailing bytes",
                self.remaining()
            )))
        }
    }

    pub fn read_u8(&mut self) -> Result<u8> {
        let b = *self
            .data
            .get(self.pos)
            .ok_or_else(|| SerializationError::malformed("unexpected end of input"))?;
        self.pos += 1;
        Ok(b)
    }

    pub fn read_bool(&mut self) -> Result<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(SerializationError::malformed(format!("bool tag {other}"))),
        }
    }

    pub fn read_u64(&mut self) -> Result<u64> {
        let mut result = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            if shift >= 64 || (shift == 63 && (b & 0x7f) > 1) {
                return Err(SerializationError::malformed("varint overflow"));
            }
            result |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
    }

    /// A length prefix, bounded by the remaining input so corrupt data cannot trigger huge
    /// allocations.
    pub fn read_len(&mut self) -> Result<usize> {
        let len = self.read_u64()?;
        usize::try_from(len)
            .ok()
            .filter(|len| *len <= self.remaining())
            .ok_or_else(|| SerializationError::malformed(format!("implausible length {len}")))
    }

    pub fn read_usize(&mut self) -> Result<usize> {
        usize::try_from(self.read_u64()?)
            .map_err(|_| SerializationError::malformed("usize overflow"))
    }

    pub fn read_i64(&mut self) -> Result<i64> {
        let v = self.read_u64()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }

    pub fn read_f64(&mut self) -> Result<f64> {
        let bytes = self.take(8)?;
        Ok(f64::from_bits(u64::from_le_bytes(
            bytes.try_into().unwrap(),
        )))
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|end| *end <= self.data.len())
            .ok_or_else(|| SerializationError::malformed("unexpected end of input"))?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn read_bytes(&mut self) -> Result<Vec<u8>> {
        let len = self.read_usize()?;
        Ok(self.take(len)?.to_vec())
    }

    pub fn read_string(&mut self) -> Result<String> {
        String::from_utf8(self.read_bytes()?)
            .map_err(|_| SerializationError::malformed("invalid utf-8"))
    }

    /// Reads an `Arc` written by [`Writer::write_arc`].
    pub fn read_arc<T>(&mut self, decode: impl FnOnce(&mut Self) -> Result<T>) -> Result<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        match self.read_u8()? {
            0 => {
                if self.depth >= MAX_NESTING {
                    return Err(SerializationError::malformed("nesting too deep"));
                }
                self.depth += 1;
                let decoded = decode(self);
                self.depth -= 1;
                let value = Arc::new(decoded?);
                self.memo.push(value.clone());
                Ok(value)
            }
            1 => {
                let index = self.read_usize()?;
                let entry = self
                    .memo
                    .get(index)
                    .ok_or_else(|| SerializationError::malformed("dangling back-reference"))?;
                entry
                    .clone()
                    .downcast::<T>()
                    .map_err(|_| SerializationError::malformed("back-reference type mismatch"))
            }
            other => Err(SerializationError::malformed(format!("arc tag {other}"))),
        }
    }
}

macro_rules! varint_codec {
    ($($t:ty => $write:ident / $read:ident as $wide:ty),* $(,)?) => {$(
        impl Encode for $t {
            fn encode(&self, w: &mut Writer) -> Result<()> {
                w.$write(*self as $wide);
                Ok(())
            }
        }
        impl Decode for $t {
            fn decode(r: &mut Reader<'_>) -> Result<Self> {
                <$t>::try_from(r.$read()?)
                    .map_err(|_| SerializationError::malformed(concat!(stringify!($t), " out of range")))
            }
        }
    )*};
}

varint_codec! {
    u16 => write_u64 / read_u64 as u64,
    u32 => write_u64 / read_u64 as u64,
    u64 => write_u64 / read_u64 as u64,
    usize => write_u64 / read_u64 as u64,
    i32 => write_i64 / read_i64 as i64,
    i64 => write_i64 / read_i64 as i64,
}

impl Encode for u8 {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u8(*self);
        Ok(())
    }
}

impl Decode for u8 {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        r.read_u8()
    }
}

impl Encode for bool {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_bool(*self);
        Ok(())
    }
}

impl Decode for bool {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        r.read_bool()
    }
}

impl Encode for f64 {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_f64(*self);
        Ok(())
    }
}

impl Decode for f64 {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        r.read_f64()
    }
}

impl Encode for String {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_str(self);
        Ok(())
    }
}

impl Encode for str {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_str(self);
        Ok(())
    }
}

impl Decode for String {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        r.read_string()
    }
}

impl Encode for crate::field_key::FieldKey {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_str(self.as_str());
        Ok(())
    }
}

impl Decode for crate::field_key::FieldKey {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self::new(&r.read_string()?))
    }
}

impl<V: Encode> Encode for crate::compact_map::CompactMap<V> {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_usize(self.len());
        self.iter().try_for_each(|(k, v)| {
            k.encode(w)?;
            v.encode(w)
        })
    }
}

impl<V: Decode> Decode for crate::compact_map::CompactMap<V> {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let len = r.read_len()?;
        (0..len)
            .map(|_| Ok((crate::field_key::FieldKey::decode(r)?, V::decode(r)?)))
            .collect::<Result<Vec<_>>>()
            .map(|entries| entries.into_iter().collect())
    }
}

impl<T: Encode> Encode for Option<T> {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        match self {
            None => w.write_u8(0),
            Some(v) => {
                w.write_u8(1);
                v.encode(w)?;
            }
        }
        Ok(())
    }
}

impl<T: Decode> Decode for Option<T> {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        match r.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(T::decode(r)?)),
            other => Err(SerializationError::malformed(format!("option tag {other}"))),
        }
    }
}

impl<T: Encode> Encode for Box<T> {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        (**self).encode(w)
    }
}

impl<T: Decode> Decode for Box<T> {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Box::new(T::decode(r)?))
    }
}

impl<T: Encode> Encode for [T] {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_usize(self.len());
        self.iter().try_for_each(|v| v.encode(w))
    }
}

impl<T: Encode> Encode for Vec<T> {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        self.as_slice().encode(w)
    }
}

impl<T: Decode> Decode for crate::shared_vec::SharedVec<T> {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Vec::<T>::decode(r)?.into())
    }
}

impl<T: Decode> Decode for Vec<T> {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let len = r.read_len()?;
        (0..len).map(|_| T::decode(r)).collect()
    }
}

impl<T: Encode + Ord> Encode for BTreeSet<T> {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_usize(self.len());
        self.iter().try_for_each(|v| v.encode(w))
    }
}

impl<T: Decode + Ord> Decode for BTreeSet<T> {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let len = r.read_len()?;
        (0..len).map(|_| T::decode(r)).collect()
    }
}

impl<K: Encode + Ord, V: Encode> Encode for BTreeMap<K, V> {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_usize(self.len());
        self.iter().try_for_each(|(k, v)| {
            k.encode(w)?;
            v.encode(w)
        })
    }
}

impl<K: Decode + Ord, V: Decode> Decode for BTreeMap<K, V> {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let len = r.read_len()?;
        (0..len)
            .map(|_| Ok((K::decode(r)?, V::decode(r)?)))
            .collect()
    }
}

impl<K: Encode + Ord, V: Encode> Encode for crate::shared_map::SharedMap<K, V> {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        (**self).encode(w)
    }
}

impl<K: Decode + Ord, V: Decode> Decode for crate::shared_map::SharedMap<K, V> {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(BTreeMap::decode(r)?.into())
    }
}

impl<T: Encode> Encode for crate::shared_map::Shared<T> {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        (**self).encode(w)
    }
}

impl<T: Decode> Decode for crate::shared_map::Shared<T> {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(T::decode(r)?.into())
    }
}

impl<A: Encode, B: Encode> Encode for (A, B) {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        self.0.encode(w)?;
        self.1.encode(w)
    }
}

impl<A: Decode, B: Decode> Decode for (A, B) {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok((A::decode(r)?, B::decode(r)?))
    }
}

impl<A: Encode, B: Encode, C: Encode> Encode for (A, B, C) {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        self.0.encode(w)?;
        self.1.encode(w)?;
        self.2.encode(w)
    }
}

impl<A: Decode, B: Decode, C: Decode> Decode for (A, B, C) {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok((A::decode(r)?, B::decode(r)?, C::decode(r)?))
    }
}

/// Encodes a list-of-fields struct in declaration order (the analogue of Bazel's `@AutoCodec`
/// field-order layout).
///
/// ```ignore
/// auto_codec!(Foo { a, b, c });
/// ```
/// Every field type must implement [`Encode`] and [`Decode`]. Evolving the field list changes the
/// wire format, so bump [`FORMAT_VERSION`] when doing so.
#[macro_export]
macro_rules! auto_codec {
    ($ty:path { $($field:ident),* $(,)? }) => {
        impl $crate::serialization::Encode for $ty {
            fn encode(&self, w: &mut $crate::serialization::Writer) -> $crate::serialization::Result<()> {
                $( $crate::serialization::Encode::encode(&self.$field, w)?; )*
                Ok(())
            }
        }
        impl $crate::serialization::Decode for $ty {
            fn decode(r: &mut $crate::serialization::Reader<'_>) -> $crate::serialization::Result<Self> {
                Ok(Self { $( $field: $crate::serialization::Decode::decode(r)?, )* })
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip<T: Encode + Decode + PartialEq + fmt::Debug>(value: T) {
        let mut w = Writer::new();
        value.encode(&mut w).unwrap();
        let bytes = w.into_bytes();
        let mut r = Reader::new(&bytes);
        assert_eq!(T::decode(&mut r).unwrap(), value);
        r.finish().unwrap();
    }

    #[test]
    fn primitives_roundtrip() {
        roundtrip(0u64);
        roundtrip(u64::MAX);
        roundtrip(-1i64);
        roundtrip(i64::MIN);
        roundtrip(i64::MAX);
        roundtrip(1.5f64);
        roundtrip("héllo".to_string());
        roundtrip(Some(vec![1u32, 2, 300_000]));
        roundtrip(BTreeMap::from([("a".to_string(), (1u8, true))]));
        roundtrip(None::<String>);
    }

    #[test]
    fn arc_memoization_writes_shared_allocations_once() {
        let shared = Arc::new("shared-payload".to_string());
        let mut w = Writer::new();
        for _ in 0..3 {
            w.write_arc(&shared, super::Encode::encode).unwrap();
        }
        let bytes = w.into_bytes();
        assert!(bytes.len() < 2 * "shared-payload".len(), "{}", bytes.len());
        let mut r = Reader::new(&bytes);
        let a = r.read_arc(|r| String::decode(r)).unwrap();
        let b = r.read_arc(|r| String::decode(r)).unwrap();
        let c = r.read_arc(|r| String::decode(r)).unwrap();
        assert!(Arc::ptr_eq(&a, &b) && Arc::ptr_eq(&b, &c));
        assert_eq!(*a, "shared-payload");
    }

    #[test]
    fn serialization_is_deterministic() {
        let value = BTreeMap::from([("b".to_string(), 2u32), ("a".to_string(), 1)]);
        let encode = || {
            let mut w = Writer::new();
            value.encode(&mut w).unwrap();
            w.into_bytes()
        };
        assert_eq!(encode(), encode());
    }

    #[test]
    fn corrupt_input_is_rejected_without_panicking() {
        assert!(Vec::<String>::decode(&mut Reader::new(&[0xff, 0xff, 0xff])).is_err());
        assert!(String::decode(&mut Reader::new(&[5, b'a'])).is_err());
        assert!(bool::decode(&mut Reader::new(&[7])).is_err());
        assert!(Vec::<u8>::decode(&mut Reader::new(&[0xff; 12])).is_err());
        let mut r = Reader::new(&[1, 9]);
        assert!(r.read_arc(|r| String::decode(r)).is_err());
    }
}
