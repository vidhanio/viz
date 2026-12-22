//! Subscription usage limits for configured providers.

use serde::{Deserialize, Serialize};

/// Subscription provider whose usage limits are tracked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SubscriptionProvider {
    /// Anthropic Claude (`Claude Code` subscription).
    #[serde(rename = "claude")]
    Claude,
    /// `OpenAI Codex` (`ChatGPT` subscription).
    #[serde(rename = "openai")]
    OpenAi,
    /// `OpenCode` Go subscription.
    #[serde(rename = "opencode")]
    OpenCode,
    /// Google Antigravity subscription.
    #[serde(rename = "antigravity")]
    Antigravity,
}

impl SubscriptionProvider {
    /// Every provider in fixed display order.
    pub const ALL: [Self; 4] = [
        Self::Claude,
        Self::OpenAi,
        Self::OpenCode,
        Self::Antigravity,
    ];

    /// Stable provider identifier matching
    /// `viz_app::brand::Brand::for_provider`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::OpenAi => "openai",
            Self::OpenCode => "opencode",
            Self::Antigravity => "antigravity",
        }
    }

    /// Human-readable provider name.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::OpenAi => "OpenAI",
            Self::OpenCode => "OpenCode",
            Self::Antigravity => "Antigravity",
        }
    }
}

/// Latest usage snapshot for one subscription provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionUsage {
    /// Subscription provider.
    pub provider: SubscriptionProvider,
    /// Plan name reported by the provider, when known.
    pub plan: Option<String>,
    /// Availability or failure state of the latest probe.
    pub status: UsageStatus,
    /// Usage windows in provider order, clamped to 0–100%.
    pub windows: Vec<UsageWindow>,
    /// Unix timestamp in milliseconds of the last successful probe.
    pub checked_at: Option<i64>,
}

/// Availability or failure state of one provider's usage snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UsageStatus {
    /// Fresh usage windows are available.
    Available,
    /// Last good usage windows are retained; the latest probe failed.
    Stale {
        /// Why the latest probe failed.
        message: String,
    },
    /// Signed out, API-key login, pay-as-you-go, or no subscription.
    Unsupported {
        /// Optional explanation shown to the user.
        message: Option<String>,
    },
    /// No usage windows have been obtained yet.
    Unavailable {
        /// Why usage could not be obtained.
        message: String,
    },
}

/// Semantic category of one usage window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageWindowKind {
    /// Rolling session window, typically five hours.
    Session,
    /// Weekly window.
    Weekly,
    /// Monthly or billing-cycle window.
    Monthly,
    /// Any other provider-specific window.
    Other,
}

/// One normalized subscription usage window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// Semantic window category.
    pub kind: UsageWindowKind,
    /// Display label such as `5h`, `weekly`, or a model/group name.
    pub label: String,
    /// Percentage of the window used, clamped to 0–100.
    #[serde(with = "percent")]
    pub used_percent: f32,
    /// Window duration in minutes, when known.
    pub window_mins: Option<u32>,
    /// Unix timestamp in milliseconds when the window resets, when known.
    pub resets_at: Option<i64>,
}

const fn sanitize_percent(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    }
}

mod percent {
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer};

    use super::sanitize_percent;

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde with-module serialize functions receive &f32"
    )]
    pub fn serialize<S>(value: &f32, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        sanitize_percent(*value).serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<f32, D::Error>
    where
        D: Deserializer<'de>,
    {
        f32::deserialize(deserializer).map(sanitize_percent)
    }
}

#[cfg(test)]
mod tests {
    use super::{UsageWindow, UsageWindowKind, sanitize_percent};

    #[test]
    fn usage_percent_is_finite_and_clamped_when_serialized() {
        assert_eq!(sanitize_percent(f32::NAN), 0.0);
        assert_eq!(sanitize_percent(f32::INFINITY), 0.0);
        assert_eq!(sanitize_percent(f32::NEG_INFINITY), 0.0);
        assert_eq!(sanitize_percent(-10.0), 0.0);
        assert_eq!(sanitize_percent(150.0), 100.0);
        let window = UsageWindow {
            kind: UsageWindowKind::Session,
            label: "5h".into(),
            used_percent: f32::NAN,
            window_mins: None,
            resets_at: None,
        };
        let json = serde_json::to_string(&window).expect("finite JSON");
        assert!(json.contains("\"used_percent\":0.0"), "{json}");
        let decoded: UsageWindow = serde_json::from_str(&json).expect("round-trip");
        assert_eq!(decoded.used_percent, 0.0);
    }
}
