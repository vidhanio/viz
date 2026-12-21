//! Validated environment identifiers.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::paths::reserved_state_name;

/// Failure parsing an environment identifier.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvIdError {
    /// The identifier was empty.
    #[error("environment name must not be empty")]
    Empty,
    /// The identifier contained whitespace or control characters.
    #[error("environment name must not contain whitespace or control characters")]
    Invalid,
    /// The identifier could escape or alias a state directory path.
    #[error("environment name must not contain path separators or be '.' or '..'")]
    Unsafe,
    /// The identifier collides with a reserved state directory sibling.
    #[error("environment name {0:?} is reserved")]
    Reserved(&'static str),
}

/// Validated non-empty identifier for one configured environment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EnvId(String);

impl EnvId {
    /// The built-in local environment.
    #[must_use]
    pub fn local() -> Self {
        Self("local".to_owned())
    }

    /// Parses and validates an environment identifier.
    ///
    /// # Errors
    /// Returns [`EnvIdError::Empty`] for an empty string and
    /// [`EnvIdError::Invalid`] for whitespace or control characters,
    /// [`EnvIdError::Unsafe`] for path separators or dot components, and
    /// [`EnvIdError::Reserved`] for reserved [`crate::StateRoot`] sibling
    /// names.
    pub fn parse(value: &str) -> Result<Self, EnvIdError> {
        if value.is_empty() {
            return Err(EnvIdError::Empty);
        }
        if value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err(EnvIdError::Invalid);
        }
        if value == "." || value == ".." || value.contains(['/', '\\', '\0']) {
            return Err(EnvIdError::Unsafe);
        }
        if let Some(reserved) = reserved_state_name(value) {
            return Err(EnvIdError::Reserved(reserved));
        }
        Ok(Self(value.to_owned()))
    }

    /// The identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for EnvId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for EnvId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EnvId {
    type Err = EnvIdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl TryFrom<String> for EnvId {
    type Error = EnvIdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl TryFrom<&str> for EnvId {
    type Error = EnvIdError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<EnvId> for String {
    fn from(id: EnvId) -> Self {
        id.0
    }
}

#[cfg(test)]
mod tests {
    use super::{EnvId, EnvIdError};

    #[test]
    fn parses_and_validates_environment_ids() {
        assert_eq!(EnvId::local().as_str(), "local");
        assert_eq!(
            EnvId::parse("peer").expect("peer is valid").as_str(),
            "peer"
        );
        assert_eq!(
            "workstation"
                .parse::<EnvId>()
                .expect("display round-trip")
                .to_string(),
            "workstation"
        );
        assert_eq!(EnvId::parse(""), Err(EnvIdError::Empty));
        assert_eq!(EnvId::parse("bad name"), Err(EnvIdError::Invalid));
        assert_eq!(EnvId::parse("bad\nname"), Err(EnvIdError::Invalid));
        for unsafe_name in ["/", "\\", ".", "..", "../escape", "a/b", "a\\b"] {
            assert_eq!(
                EnvId::parse(unsafe_name),
                Err(EnvIdError::Unsafe),
                "{unsafe_name:?}"
            );
        }
        assert_eq!(EnvId::parse("bad\0name"), Err(EnvIdError::Invalid));
        for reserved in ["worktrees", "bots", "probe", "client", "logs"] {
            assert_eq!(
                EnvId::parse(reserved),
                Err(EnvIdError::Reserved(reserved)),
                "{reserved:?}"
            );
        }
    }

    #[test]
    fn serde_rejects_empty_environment_ids() {
        #[derive(serde::Deserialize, serde::Serialize)]
        struct Holder {
            env: EnvId,
        }
        let holder: Holder = toml::from_str("env = \"peer\"").expect("valid serialized id");
        assert_eq!(holder.env.as_str(), "peer");
        assert_eq!(
            toml::to_string(&holder).expect("serialize"),
            "env = \"peer\"\n"
        );
        assert!(toml::from_str::<Holder>("env = \"\"").is_err());
    }
}
