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
                let mut short = String::with_capacity($prefix.len() + 8);
                short.push_str($prefix);
                short.push_str(&self.0.simple().to_string()[..8]);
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
    /// A delegated task's id, allocated by the environment that owns the
    /// parent thread.
    TaskId => "tsk_", "task";
    /// A project id.
    ProjectId => "prj_", "project";
}

/// An application-specific fingerprint of a machine.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct HostId(pub String);

impl HostId {
    /// Reads the platform machine identifier and hashes it for the wire.
    /// A missing identifier cannot establish that two processes share a host.
    #[must_use]
    pub fn local() -> Option<Self> {
        use std::fmt::Write as _;

        use sha2::{Digest as _, Sha256};

        let id = local_machine_id()?;
        let id = id.trim();
        if id.is_empty() {
            return None;
        }
        let mut digest = Sha256::new();
        digest.update(b"viz host identity\0");
        digest.update(std::env::consts::OS);
        digest.update(id);
        let mut encoded = String::with_capacity(64);
        for byte in digest.finalize() {
            write!(encoded, "{byte:02x}").ok()?;
        }
        Some(Self(encoded))
    }
}

#[cfg(target_os = "linux")]
fn local_machine_id() -> Option<String> {
    std::fs::read_to_string("/etc/machine-id")
        .or_else(|_| std::fs::read_to_string("/var/lib/dbus/machine-id"))
        .ok()
}

#[cfg(target_os = "macos")]
fn local_machine_id() -> Option<String> {
    let output = std::process::Command::new("/usr/sbin/ioreg")
        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
        .output()
        .ok()?;
    let properties = std::str::from_utf8(&output.stdout).ok()?;
    let (_, value) = properties.split_once("\"IOPlatformUUID\" = \"")?;
    Some(value.split_once('"')?.0.to_owned())
}

#[cfg(target_os = "windows")]
fn local_machine_id() -> Option<String> {
    let output = std::process::Command::new("reg.exe")
        .args([
            "query",
            r"HKLM\SOFTWARE\Microsoft\Cryptography",
            "/v",
            "MachineGuid",
            "/reg:64",
        ])
        .output()
        .ok()?;
    let properties = String::from_utf8_lossy(&output.stdout);
    let (_, value) = properties.split_once("REG_SZ")?;
    Some(value.trim().to_owned())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn local_machine_id() -> Option<String> {
    None
}
