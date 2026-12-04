//! Identifiers.
//!
//! Every managed entity carries a type-prefixed v7 UUID such as
//! `thr_0195a8c0-6b1e-7c42-9a3d-5f0e8b7c1d2a`. The prefix names the kind so an
//! id pasted anywhere resolves unambiguously, and v7 UUID's leading timestamp
//! makes ids sort by creation both as values and as strings. One process-wide
//! [`ContextV7`] counter keeps ids minted within the same millisecond strictly
//! increasing.

use std::{borrow::Cow, fmt, str::FromStr, sync::Mutex};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use uuid::{ContextV7, Timestamp, Uuid};

/// The process-wide v7 UUID clock sequence shared by every id kind.
static CONTEXT: Mutex<ContextV7> = Mutex::new(ContextV7::new());

/// Mints a v7 UUID strictly greater than every one minted before it in this
/// process.
fn mint() -> Uuid {
    Uuid::new_v7(Timestamp::now(&CONTEXT))
}

/// Length of a hyphenated UUID.
const UUID_LEN: usize = 36;

/// A string that is not a well-formed id of the expected kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdParseError {
    kind: &'static str,
    prefix: &'static str,
}

impl fmt::Display for IdParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid {} id: expected `{}` followed by a hyphenated lowercase UUID",
            self.kind, self.prefix
        )
    }
}

impl std::error::Error for IdParseError {}

/// Parses `<prefix><hyphenated lowercase uuid>`.
fn parse_prefixed(
    text: &str,
    prefix: &'static str,
    kind: &'static str,
) -> Result<Uuid, IdParseError> {
    let error = IdParseError { kind, prefix };
    let uuid = text.strip_prefix(prefix).ok_or_else(|| error.clone())?;
    if uuid.len() != UUID_LEN
        || uuid
            .bytes()
            .any(|byte| !matches!(byte, b'0'..=b'9' | b'a'..=b'f' | b'-'))
    {
        return Err(error);
    }
    Uuid::try_parse(uuid).map_err(|_| error)
}

macro_rules! ids {
    ($($(#[$meta:meta])* $name:ident => $prefix:literal, $kind:literal;)*) => {$(
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);

        impl $name {
            #[doc = concat!("Mints a new ", $kind, " id that sorts after every id minted before it.")]
            #[must_use]
            #[expect(clippy::new_without_default, reason = "minting is explicit")]
            pub fn new() -> Self {
                Self(mint())
            }

            /// Wraps an existing UUID.
            #[must_use]
            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// Wraps a UUID given as its 128-bit value, for fixed fixtures.
            #[must_use]
            pub const fn from_u128(value: u128) -> Self {
                Self(Uuid::from_u128(value))
            }

            /// The underlying UUID.
            #[must_use]
            pub const fn as_uuid(self) -> Uuid {
                self.0
            }

            #[doc = concat!("The `", $prefix, "` prefix every ", $kind, " id starts with.")]
            #[must_use]
            pub const fn prefix() -> &'static str {
                $prefix
            }

            /// The prefix and the UUID's first eight hex digits, for compact
            /// display.
            #[must_use]
            pub fn short(self) -> String {
                use std::fmt::Write as _;

                let bytes = self.0.as_bytes();
                let head = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let mut short = String::with_capacity($prefix.len() + 8);
                short.push_str($prefix);
                let _ = write!(short, "{head:08x}");
                short
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str($prefix)?;
                self.0.hyphenated().fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = IdParseError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                parse_prefixed(text, $prefix, $kind).map(Self)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = Cow::<'de, str>::deserialize(deserializer)?;
                text.parse().map_err(D::Error::custom)
            }
        }

        /// Stored as the UUID's 16 bytes.
        #[cfg(feature = "sqlite")]
        impl rusqlite::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                Ok(rusqlite::types::ToSqlOutput::Borrowed(
                    rusqlite::types::ValueRef::Blob(self.0.as_bytes()),
                ))
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::types::FromSql for $name {
            fn column_result(
                value: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                Uuid::from_slice(value.as_blob()?)
                    .map(Self)
                    .map_err(|error| rusqlite::types::FromSqlError::Other(Box::new(error)))
            }
        }

        impl JsonSchema for $name {
            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!({
                    "description": concat!("A ", $kind, " id: `", $prefix, "` followed by a hyphenated lowercase UUIDv7."),
                    "type": "string",
                    "pattern": concat!(
                        "^", $prefix,
                        "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
                    ),
                })
            }
        }
    )*};
}

ids! {
    /// A thread id.
    ThreadId => "thr_", "thread";
    /// A run id.
    RunId => "run_", "run";
    /// A transcript entry id.
    EntryId => "ent_", "entry";
    /// A harness request's id.
    HarnessRequestId => "req_", "request";
    /// A retired delegation ID, retained for transcripts and saved links.
    LegacyTaskId => "tsk_", "task";
    /// A project id.
    ProjectId => "prj_", "project";
    /// An unsent draft's id.
    DraftId => "drf_", "draft";
    /// Identity of the daemon epoch that issued a journal cursor.
    JournalEpoch => "epc_", "journal epoch";
}

/// An application-specific fingerprint of a machine containing 1–256
/// non-control Unicode characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct HostId(String);

/// Canonical lowercase hexadecimal SHA-256 digest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct BlobDigest(String);

/// Client-supplied idempotency key containing 1–256 non-control Unicode
/// characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct IdempotencyKey(String);

/// A string failed the invariants of its wire identifier type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidKey {
    #[error("blob digest must contain 64 lowercase hexadecimal characters")]
    BlobDigest,
    #[error("requestId must contain 1 to 256 non-control characters")]
    IdempotencyKey,
    #[error("host id must contain 1 to 256 non-control characters")]
    HostId,
}

fn valid_bounded_key(value: &str) -> bool {
    !value.is_empty() && value.chars().nth(256).is_none() && !value.chars().any(char::is_control)
}

impl BlobDigest {
    /// Checks whether a string is in canonical SHA-256 form.
    #[must_use]
    pub fn is_valid(value: &str) -> bool {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }
}

impl IdempotencyKey {
    /// A new unique key.
    #[must_use]
    pub fn generate() -> Self {
        Uuid::now_v7().into()
    }

    fn is_valid(value: &str) -> bool {
        valid_bounded_key(value)
    }
}

impl HostId {
    fn is_valid(value: &str) -> bool {
        valid_bounded_key(value)
    }
}

impl From<Uuid> for IdempotencyKey {
    fn from(value: Uuid) -> Self {
        Self(value.to_string())
    }
}

impl From<Uuid> for HostId {
    fn from(value: Uuid) -> Self {
        Self(value.to_string())
    }
}

macro_rules! string_key {
    ($name:ident, $schema:tt) => {
        impl $name {
            /// Borrows the validated wire value.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidKey;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if Self::is_valid(&value) {
                    Ok(Self(value))
                } else {
                    Err(InvalidKey::$name)
                }
            }
        }

        impl FromStr for $name {
            type Err = InvalidKey;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::try_from(value.to_owned())
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                self.0.to_sql()
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::types::FromSql for $name {
            fn column_result(
                value: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                Self::try_from(String::column_result(value)?)
                    .map_err(|error| rusqlite::types::FromSqlError::Other(Box::new(error)))
            }
        }

        impl JsonSchema for $name {
            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!($schema)
            }
        }
    };
}

string_key!(BlobDigest, { "type": "string", "pattern": "^[0-9a-f]{64}$" });
string_key!(IdempotencyKey, { "type": "string", "minLength": 1, "maxLength": 256, "not": { "pattern": r"[\x00-\x1f\x7f-\x9f]" } });
string_key!(HostId, { "type": "string", "minLength": 1, "maxLength": 256, "not": { "pattern": r"[\x00-\x1f\x7f-\x9f]" } });
