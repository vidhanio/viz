//! Identifiers.
//!
//! Every managed entity carries a type-prefixed v7 UUID such as
//! `thr_0195a8c0-6b1e-7c42-9a3d-5f0e8b7c1d2a`. The prefix names the kind so an
//! id pasted anywhere resolves unambiguously, and v7 UUID's leading timestamp
//! makes ids sort by creation both as values and as strings. One process-wide
//! [`ContextV7`] counter keeps ids minted within the same millisecond strictly
//! increasing.

use std::{fmt, str::FromStr, sync::Mutex};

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
    #[expect(
        clippy::map_err_ignore,
        reason = "a parse failure after the format check is the same id error"
    )]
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
                let bytes = self.0.as_bytes();
                let head = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let mut short = String::with_capacity($prefix.len() + 8);
                short.push_str($prefix);
                short.push_str(&format!("{head:08x}"));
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

        impl schemars::JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({
                    "type": "string",
                    "pattern": concat!("^", $prefix),
                    "description": concat!("A ", $kind, " id: `", $prefix, "` and a UUID."),
                })
            }
        }

        /// The prefixed string in JSON; the UUID's 16 bytes in postcard.
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if serializer.is_human_readable() {
                    serializer.collect_str(self)
                } else {
                    self.0.as_bytes().serialize(serializer)
                }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                if deserializer.is_human_readable() {
                    let text = String::deserialize(deserializer)?;
                    text.parse().map_err(D::Error::custom)
                } else {
                    <[u8; 16]>::deserialize(deserializer).map(|bytes| Self(Uuid::from_bytes(bytes)))
                }
            }
        }
    )*};
}

ids! {
    /// An environment's id.
    EnvironmentId => "env_", "environment";
    /// A thread id.
    ThreadId => "thr_", "thread";
    /// A run id.
    RunId => "run_", "run";
    /// A thread segment's id: one native harness session the thread
    /// continued in.
    SegmentId => "seg_", "segment";
    /// A transcript entry id.
    EntryId => "ent_", "entry";
    /// A harness request's id.
    HarnessRequestId => "req_", "request";
    /// A project id.
    ProjectId => "prj_", "project";
    /// An unsent draft's id.
    DraftId => "drf_", "draft";
    /// A bot's reminder's id.
    ReminderId => "rem_", "reminder";
    /// A bot's dream's id.
    DreamId => "drm_", "dream";
}

impl DraftId {
    /// The id of `thread`'s composer draft. A thread has at most one draft,
    /// and every client and the server address it by the thread's UUID.
    #[must_use]
    pub const fn for_thread(thread: ThreadId) -> Self {
        Self(thread.as_uuid())
    }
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
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(try_from = "String")]
pub struct IdempotencyKey(String);

/// A bot's name in viz: 1–32 lowercase ASCII letters, digits, `-` and `_`,
/// starting with a letter or digit. It names the bot's directory too.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(try_from = "String")]
pub struct BotHandle(String);

/// A string failed the invariants of its wire identifier type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidKey {
    #[error("blob digest must contain 64 lowercase hexadecimal characters")]
    BlobDigest,
    #[error("request_id must contain 1 to 256 non-control characters")]
    IdempotencyKey,
    #[error("host id must contain 1 to 256 non-control characters")]
    HostId,
    #[error(
        "a bot handle is 1 to 32 lowercase letters, digits, `-` and `_`, starting with a letter or digit"
    )]
    BotHandle,
}

fn valid_bounded_key(value: &str) -> bool {
    !value.is_empty() && value.chars().nth(256).is_none() && !value.chars().any(char::is_control)
}

impl BlobDigest {
    /// Computes the canonical digest of these bytes.
    #[must_use]
    pub fn of_bytes(bytes: &[u8]) -> Self {
        use sha2::{Digest as _, Sha256};

        Self(hex::encode(Sha256::digest(bytes)))
    }

    /// The first byte of the digest in hexadecimal, used as its shard.
    #[must_use]
    pub fn shard(&self) -> &str {
        &self.0[..2]
    }

    fn is_valid(value: &str) -> bool {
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

impl BotHandle {
    fn is_valid(value: &str) -> bool {
        let lowercase = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
        value.len() <= 32
            && value.as_bytes().first().is_some_and(lowercase)
            && value
                .as_bytes()
                .iter()
                .all(|byte| lowercase(byte) || matches!(byte, b'-' | b'_'))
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
    ($name:ident) => {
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
    };
}

string_key!(BlobDigest);
string_key!(IdempotencyKey);
string_key!(HostId);
string_key!(BotHandle);
