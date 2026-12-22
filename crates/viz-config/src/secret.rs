//! Secrets read from a file or an environment variable.

use std::{
    env, fmt,
    fs::OpenOptions,
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use secrecy::{ExposeSecret as _, ExposeSecretMut as _, SecretBox, SecretString};
use serde::{
    Deserialize,
    de::{self, MapAccess, Visitor},
};

/// Maximum byte size accepted when reading a secret from disk.
pub const MAX_SECRET_BYTES: usize = 64 * 1024;

/// A secret read from a file or an environment variable.
///
/// ```toml
/// token = { file = "/run/secrets/viz" } # sops-nix, agenix, systemd credentials
/// token = { env = "VIZ_TOKEN" }
/// ```
///
/// Inline string values are rejected so secrets never end up in a Nix store or
/// a committed config file. `Debug` never shows a secret's value.
#[derive(Clone)]
pub enum Secret {
    /// A file whose contents (trailing newline trimmed) are the secret.
    File {
        /// Path to the file. `$CREDENTIALS_DIRECTORY`-relative paths are not
        /// expanded.
        file: PathBuf,
    },
    /// An environment variable holding the secret.
    Env {
        /// Name of the variable.
        env: String,
    },
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(SecretVisitor)
    }
}

struct SecretVisitor;

impl<'de> Visitor<'de> for SecretVisitor {
    type Value = Secret;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a secret source: { file = \"...\" } or { env = \"...\" }")
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(
            "inline secrets are not supported; use { file = \"...\" } or { env = \"...\" }",
        ))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut file: Option<PathBuf> = None;
        let mut env: Option<String> = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "file" if file.is_some() => {
                    return Err(de::Error::duplicate_field("file"));
                }
                "file" => file = Some(map.next_value()?),
                "env" if env.is_some() => {
                    return Err(de::Error::duplicate_field("env"));
                }
                "env" => env = Some(map.next_value()?),
                other => {
                    return Err(de::Error::unknown_field(other, &["file", "env"]));
                }
            }
        }
        match (file, env) {
            (Some(file), None) => Ok(Secret::File { file }),
            (None, Some(env)) => Ok(Secret::Env { env }),
            (Some(_), Some(_)) => Err(de::Error::custom(
                "a secret takes either `file` or `env`, not both",
            )),
            (None, None) => Err(de::Error::custom(
                "a secret needs `file = \"...\"` or `env = \"...\"`",
            )),
        }
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File { file } => f.debug_struct("Secret").field("file", file).finish(),
            Self::Env { env } => f.debug_struct("Secret").field("env", env).finish(),
        }
    }
}

impl Secret {
    /// Resolves the secret's value.
    ///
    /// # Errors
    ///
    /// Returns a [`ResolveSecretError`] if the file or variable can't be read,
    /// the file is not a regular file or exceeds [`MAX_SECRET_BYTES`], or the
    /// value is empty.
    pub fn resolve(&self) -> Result<SecretString, ResolveSecretError> {
        let value = match self {
            Self::File { file } => Self::read_file(file)?,
            Self::Env { env } => env::var(env)
                .map_err(|error| ResolveSecretError::Env {
                    name: env.clone(),
                    reason: match error {
                        env::VarError::NotPresent => "variable is unset",
                        env::VarError::NotUnicode(_) => "variable is not valid UTF-8",
                    },
                })?
                .into(),
        };
        if value.expose_secret().is_empty() {
            return Err(ResolveSecretError::Empty {
                secret: self.clone(),
            });
        }
        Ok(value)
    }

    /// Reads a secret file through a nonblocking descriptor, enforcing the
    /// regular-file and size limits before decoding it.
    fn read_file(path: &Path) -> Result<SecretString, ResolveSecretError> {
        let mut options = OpenOptions::new();
        options.read(true);
        apply_nonblock(&mut options);
        let file = options
            .open(path)
            .map_err(|source| ResolveSecretError::File {
                path: path.to_path_buf(),
                source,
            })?;
        let meta = file.metadata().map_err(|source| ResolveSecretError::File {
            path: path.to_path_buf(),
            source,
        })?;
        if !meta.is_file() {
            return Err(ResolveSecretError::File {
                path: path.to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "secret path is not a regular file",
                ),
            });
        }
        if meta.len() > MAX_SECRET_BYTES as u64 {
            return Err(ResolveSecretError::TooLarge {
                path: path.to_path_buf(),
                limit: MAX_SECRET_BYTES,
            });
        }
        let mut bytes = SecretBox::new(Box::new(Vec::with_capacity(MAX_SECRET_BYTES + 2)));
        file.take(MAX_SECRET_BYTES as u64 + 1)
            .read_to_end(bytes.expose_secret_mut())
            .map_err(|source| ResolveSecretError::File {
                path: path.to_path_buf(),
                source,
            })?;
        let raw = bytes.expose_secret();
        if raw.len() > MAX_SECRET_BYTES {
            return Err(ResolveSecretError::TooLarge {
                path: path.to_path_buf(),
                limit: MAX_SECRET_BYTES,
            });
        }
        let raw = raw
            .strip_suffix(b"\r\n")
            .or_else(|| raw.strip_suffix(b"\n"))
            .unwrap_or(raw);
        let text = std::str::from_utf8(raw).map_err(|error| ResolveSecretError::File {
            path: path.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                format!("secret file is not valid UTF-8: {error}"),
            ),
        })?;
        Ok(SecretString::new(text.into()))
    }
}

#[cfg(unix)]
fn apply_nonblock(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt as _;

    let flags = (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOCTTY)
        .bits()
        .cast_signed();
    options.custom_flags(flags);
}

#[cfg(not(unix))]
fn apply_nonblock(_options: &mut OpenOptions) {}

/// Why a [`Secret`] didn't resolve.
#[derive(Debug, thiserror::Error)]
pub enum ResolveSecretError {
    /// The secret's file could not be read.
    #[error("resolving secret {path}: {source}")]
    File {
        /// The file.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },
    /// The secret's file exceeded [`MAX_SECRET_BYTES`].
    #[error("resolving secret: {path} exceeds {limit}-byte limit")]
    TooLarge {
        /// The file.
        path: PathBuf,
        /// Maximum permitted byte length.
        limit: usize,
    },
    /// The secret's environment variable is unset or not Unicode.
    #[error("resolving secret: ${name}: {reason}")]
    Env {
        /// The variable's name.
        name: String,
        /// Why it couldn't be read, without including the value.
        reason: &'static str,
    },
    /// The secret resolved to an empty value.
    #[error("resolving secret: {secret:?} is empty")]
    Empty {
        /// The secret; being empty, it reveals nothing.
        secret: Secret,
    },
}
