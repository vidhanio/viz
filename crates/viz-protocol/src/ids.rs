//! Prefixed `UUIDv7` identifiers for threads, turns, entries, questions, and
//! timers.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use uuid::Uuid;

/// Failure parsing a prefixed identifier.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    /// The string did not start with the required prefix.
    #[error("expected prefix {expected:?}, got {value:?}")]
    InvalidPrefix {
        /// Prefix required by the identifier type.
        expected: &'static str,
        /// Rejected input string.
        value: String,
    },
    /// The suffix after the prefix was not a canonical lowercase hyphenated
    /// UUID.
    #[error("invalid UUID in identifier {value:?}")]
    InvalidUuid {
        /// Rejected input string.
        value: String,
    },
}

fn parse_prefixed(prefix: &'static str, value: &str) -> Result<String, IdError> {
    let Some(raw) = value.strip_prefix(prefix) else {
        return Err(IdError::InvalidPrefix {
            expected: prefix,
            value: value.to_owned(),
        });
    };
    let uuid = Uuid::try_parse(raw).map_err(|_err| IdError::InvalidUuid {
        value: value.to_owned(),
    })?;
    let mut canonical = [0_u8; uuid::fmt::Hyphenated::LENGTH];
    let formatted = uuid.hyphenated().encode_lower(&mut canonical);
    if raw != formatted {
        return Err(IdError::InvalidUuid {
            value: value.to_owned(),
        });
    }
    Ok(value.to_owned())
}

fn format_prefixed(prefix: &'static str, uuid: Uuid) -> String {
    let mut canonical = [0_u8; uuid::fmt::Hyphenated::LENGTH];
    let formatted = uuid.hyphenated().encode_lower(&mut canonical);
    format!("{prefix}{formatted}")
}

macro_rules! define_id {
    (
        $(#[$meta:meta])*
        $name:ident, $prefix:literal
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// Prefix for this identifier type.
            pub const PREFIX: &'static str = $prefix;

            /// Mints a new time-ordered `UUIDv7` identifier.
            #[must_use]
            pub fn new() -> Self {
                Self::from_uuid(Uuid::now_v7())
            }

            /// Builds an identifier from an existing UUID.
            #[must_use]
            pub fn from_uuid(uuid: Uuid) -> Self {
                Self(format_prefixed(Self::PREFIX, uuid))
            }

            /// Parses and validates a prefixed canonical UUID string.
            ///
            /// # Errors
            ///
            /// Returns [`IdError`] if the prefix is missing or the UUID is not canonical.
            pub fn parse(value: &str) -> Result<Self, IdError> {
                parse_prefixed(Self::PREFIX, value).map(Self)
            }

            /// Returns the canonical prefixed string representation.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::parse(value)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = IdError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::parse(value)
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::parse(&value)
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::parse(&value).map_err(de::Error::custom)
            }
        }
    };
}

define_id!(
    /// Unique identifier for a conversation thread (`thr_<uuidv7>`).
    ThreadId,
    "thr_"
);

define_id!(
    /// Unique identifier for a single LLM turn (`trn_<uuidv7>`).
    TurnId,
    "trn_"
);

define_id!(
    /// Unique identifier for a transcript entry (`ent_<uuidv7>`).
    EntryId,
    "ent_"
);

define_id!(
    /// Unique identifier for a pending ACP question (`req_<uuidv7>`).
    RequestId,
    "req_"
);

define_id!(
    /// Unique identifier for a reminder or recurring bot timer
    /// (`tmr_<uuidv7>`).
    TimerId,
    "tmr_"
);

impl TimerId {
    /// Deterministic timer id for the configured schedule `name` of `bot`.
    ///
    /// Version 8 ids are reserved for config-managed schedules so
    /// reconciliation can tell them apart from dynamic reminders.
    #[must_use]
    pub fn for_schedule(bot: &str, name: &str) -> Self {
        use sha2::{Digest as _, Sha256};
        let digest = Sha256::digest(format!("viz:bot-schedule:{bot}\0{name}"));
        let mut bytes = [0_u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        Self::from_uuid(Uuid::new_v8(bytes))
    }

    /// Whether this id names a config-managed schedule timer.
    #[must_use]
    pub fn is_schedule(&self) -> bool {
        self.as_str()
            .strip_prefix(Self::PREFIX)
            .and_then(|raw| Uuid::parse_str(raw).ok())
            .is_some_and(|uuid| uuid.get_version_num() == 8)
    }
}
