//! The two encodings of every wire type, and the values that need more than a
//! derive to fit both.
//!
//! RPC frames carry `postcard`; the CLI prints the same types as JSON with
//! `--json`. A type that must read differently in each picks its form through
//! [`Serializer::is_human_readable`], which is false for postcard and true for
//! JSON.

use std::{
    fmt,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::Arc,
};

use base64::Engine as _;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, DeserializeOwned, SeqAccess, Visitor},
    ser::{self, SerializeTuple as _},
};

/// Encodes `value` as postcard.
///
/// # Errors
///
/// Returns an error when a [`Json`] value cannot be written as JSON text.
pub fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, postcard::Error> {
    postcard::to_allocvec(value)
}

/// Decodes one postcard `T` that fills `bytes` exactly.
///
/// # Errors
///
/// Returns an error when `bytes` is not one `T`, including when bytes are left
/// over after it.
pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, postcard::Error> {
    match postcard::take_from_bytes(bytes)? {
        (value, []) => Ok(value),
        (_, _trailing) => Err(postcard::Error::DeserializeBadEncoding),
    }
}

/// The length of `value`'s postcard encoding, without allocating it.
///
/// # Errors
///
/// As [`encode`].
pub fn encoded_len<T: Serialize + ?Sized>(value: &T) -> Result<usize, postcard::Error> {
    postcard::experimental::serialized_size(value)
}

/// Bytes on the wire: raw in postcard, standard base64 text in JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WireBytes(pub Vec<u8>);

impl Serialize for WireBytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&base64::prelude::BASE64_STANDARD.encode(&self.0))
        } else {
            serializer.serialize_bytes(&self.0)
        }
    }
}

impl<'de> Deserialize<'de> for WireBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let encoded = String::deserialize(deserializer)?;
            base64::prelude::BASE64_STANDARD
                .decode(encoded)
                .map(Self)
                .map_err(de::Error::custom)
        } else {
            deserializer.deserialize_byte_buf(BytesVisitor)
        }
    }
}

/// Reads a byte string, as a format spells it.
struct BytesVisitor;

impl<'de> Visitor<'de> for BytesVisitor {
    type Value = WireBytes;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("bytes")
    }

    fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
        Ok(WireBytes(v.to_vec()))
    }

    fn visit_byte_buf<E: de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
        Ok(WireBytes(v))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or_default().min(4096));
        while let Some(byte) = seq.next_element()? {
            bytes.push(byte);
        }
        Ok(WireBytes(bytes))
    }
}

/// A value a harness sent as arbitrary JSON, kept as JSON: postcard carries
/// its JSON text, and JSON output embeds it as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Json<T>(pub T);

/// Described as the JSON it carries.
impl<T: schemars::JsonSchema> schemars::JsonSchema for Json<T> {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        T::schema_name()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        T::json_schema(generator)
    }
}

/// Any JSON value.
pub type JsonValue = Json<serde_json::Value>;
/// A JSON object.
pub type JsonObject = Json<serde_json::Map<String, serde_json::Value>>;
/// A JSON number, exactly as reported.
pub type JsonNumber = Json<serde_json::Number>;

impl<T> Deref for Json<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for Json<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: fmt::Display> fmt::Display for Json<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<T> From<T> for Json<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T: Serialize> Serialize for Json<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            self.0.serialize(serializer)
        } else {
            let text = serde_json::to_string(&self.0).map_err(ser::Error::custom)?;
            serializer.serialize_str(&text)
        }
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Json<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            T::deserialize(deserializer).map(Self)
        } else {
            let text = String::deserialize(deserializer)?;
            serde_json::from_str(&text)
                .map(Self)
                .map_err(de::Error::custom)
        }
    }
}

/// A `T` encoded once and written verbatim wherever a frame holds a `T`, so a
/// change committed once reaches every subscriber without encoding it again.
pub struct Encoded<T> {
    bytes: Arc<[u8]>,
    value: PhantomData<fn() -> T>,
}

impl<T: Serialize> Encoded<T> {
    /// Encodes `value`.
    ///
    /// # Errors
    ///
    /// As [`encode`].
    pub fn new(value: &T) -> Result<Self, postcard::Error> {
        Ok(Self {
            bytes: encode(value)?.into(),
            value: PhantomData,
        })
    }
}

impl<T> Encoded<T> {
    /// The length of the encoding.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        self.bytes.len()
    }
}

impl<T> Clone for Encoded<T> {
    fn clone(&self) -> Self {
        Self {
            bytes: Arc::clone(&self.bytes),
            value: PhantomData,
        }
    }
}

impl<T> fmt::Debug for Encoded<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoded")
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

impl<T> Serialize for Encoded<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            return Err(ser::Error::custom(
                "an encoded value is only written into postcard frames",
            ));
        }
        // Postcard writes a tuple as its elements back to back and a `u8` as
        // that byte, so this writes exactly the encoding of the `T`.
        let mut tuple = serializer.serialize_tuple(self.bytes.len())?;
        for byte in self.bytes.iter() {
            tuple.serialize_element(byte)?;
        }
        tuple.end()
    }
}
