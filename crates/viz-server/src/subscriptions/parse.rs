//! Provider response parsing for the subscription usage service.

use std::{collections::BTreeMap, str::FromStr as _};

use UsageWindowKind::{Monthly, Other, Session, Weekly};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};
use viz_protocol::{SubscriptionProvider, UsageWindow, UsageWindowKind};

use super::{ProbeDiagnostic, ProbedUsage, RpcMessage, UnsupportedReason, unsupported};

/// Parser for the documented JSON payloads of each subscription provider.
#[derive(Debug, Clone, Copy)]
pub struct UsageParser(SubscriptionProvider);
impl UsageParser {
    /// Creates a parser for `provider`.
    #[must_use]
    pub const fn new(provider: SubscriptionProvider) -> Self {
        Self(provider)
    }

    /// Parses a provider response into normalized usage windows.
    ///
    /// # Errors
    /// Returns a fixed diagnostic when the payload is invalid or unrecognized.
    pub fn parse(self, body: &str) -> Result<ProbedUsage, ProbeDiagnostic> {
        match self.0 {
            SubscriptionProvider::Claude => Self::claude(body),
            SubscriptionProvider::OpenAi => Self::codex(body),
            SubscriptionProvider::OpenCode => Self::opencode(body),
            SubscriptionProvider::Antigravity => Self::antigravity(body),
        }
    }

    /// Parameters for the Codex app-server `account/read` request.
    #[must_use]
    pub fn codex_account_params() -> Value {
        json!({})
    }

    fn claude(body: &str) -> Result<ProbedUsage, ProbeDiagnostic> {
        let payload = parse_json::<ClaudePayload>(body)?;
        let mut out = Vec::new();
        payload.extend(&mut out);
        if let Some(nested) = &payload.rate_limits {
            nested.extend(&mut out);
        }
        out.extend(
            payload
                .extra_usage
                .as_ref()
                .and_then(ClaudeMonthly::usage)
                .or_else(|| payload.spend.as_ref().and_then(ClaudeMonthly::usage)),
        );
        finish(out, None)
    }

    fn codex(body: &str) -> Result<ProbedUsage, ProbeDiagnostic> {
        let message = parse_json::<RpcMessage>(body)?;
        if let Some(error) = message.error {
            return Err(ProbeDiagnostic::Rpc(error.code));
        }
        let result = match message.result {
            Some(value) => parse_value::<CodexResult>(value)?,
            None => parse_json::<CodexResult>(body)?,
        };
        result.into_probed()
    }

    fn opencode(body: &str) -> Result<ProbedUsage, ProbeDiagnostic> {
        let payload = parse_json::<OpenCodePayload>(body)?;
        let usage = match payload.usage {
            Some(usage) => usage,
            None => parse_json::<OpenCodeUsage>(body)?,
        };
        let mut out = Vec::new();
        out.extend(
            usage
                .rolling
                .as_ref()
                .and_then(|win| win.usage(Session, "5h", Some(300))),
        );
        out.extend(
            usage
                .weekly
                .as_ref()
                .and_then(|win| win.usage(Weekly, "weekly", Some(10_080))),
        );
        out.extend(
            usage
                .monthly
                .as_ref()
                .and_then(|win| win.usage(Monthly, "monthly", None)),
        );
        finish(out, None)
    }

    fn antigravity(body: &str) -> Result<ProbedUsage, ProbeDiagnostic> {
        let payload = parse_loose_json::<AgyPayload>(body)?;
        if let Some(status) = payload.status.as_deref()
            && !status.eq_ignore_ascii_case("SUCCESS")
        {
            let lower = status.to_ascii_lowercase();
            if ["auth", "sign", "login"]
                .iter()
                .any(|word| lower.contains(word))
            {
                return Ok(unsupported(UnsupportedReason::SIGN_IN_REQUIRED));
            }
            return Err(ProbeDiagnostic::UNKNOWN_SHAPE);
        }
        let groups = payload
            .command
            .and_then(|command| command.data)
            .and_then(|data| data.groups)
            .ok_or(ProbeDiagnostic::UNKNOWN_SHAPE)?;
        let mut out = Vec::new();
        for group in groups {
            if let Some(buckets) = group.buckets {
                out.extend(
                    buckets
                        .into_iter()
                        .filter_map(|bucket| bucket.usage(group.name.as_deref())),
                );
            }
        }
        finish(out, None)
    }
}
fn finish(windows: Vec<UsageWindow>, plan: Option<String>) -> Result<ProbedUsage, ProbeDiagnostic> {
    if windows.is_empty() {
        return Err(ProbeDiagnostic::UNKNOWN_SHAPE);
    }
    Ok(ProbedUsage::Available { plan, windows })
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "serde deserialize_with requires Result"
)]
fn lenient<'de, De, Item>(deserializer: De) -> Result<Option<Item>, De::Error>
where
    De: Deserializer<'de>,
    Item: Deserialize<'de>,
{
    Ok(Item::deserialize(deserializer).ok())
}
#[derive(Deserialize)]
struct ClaudePayload {
    #[serde(default, deserialize_with = "lenient")]
    rate_limits: Option<Box<Self>>,
    #[serde(default, deserialize_with = "lenient")]
    five_hour: Option<ClaudeWindow>,
    #[serde(default, deserialize_with = "lenient")]
    seven_day: Option<ClaudeWindow>,
    #[serde(default, deserialize_with = "lenient")]
    seven_day_sonnet: Option<ClaudeWindow>,
    #[serde(default, deserialize_with = "lenient")]
    model_scoped: Option<Vec<ClaudeWindow>>,
    #[serde(default, deserialize_with = "lenient")]
    extra_usage: Option<ClaudeMonthly>,
    #[serde(default, deserialize_with = "lenient")]
    spend: Option<ClaudeMonthly>,
}
impl ClaudePayload {
    fn extend(&self, out: &mut Vec<UsageWindow>) {
        out.extend(
            self.five_hour
                .as_ref()
                .and_then(|win| win.usage(Session, "5h", Some(300))),
        );
        out.extend(
            self.seven_day
                .as_ref()
                .and_then(|win| win.usage(Weekly, "weekly", Some(10_080))),
        );
        out.extend(
            self.seven_day_sonnet
                .as_ref()
                .and_then(|win| win.usage(Weekly, "Sonnet weekly", Some(10_080))),
        );
        if let Some(scoped) = &self.model_scoped {
            for item in scoped {
                let label = item.display_name.as_deref().unwrap_or("model");
                out.extend(item.usage(Weekly, label, Some(10_080)));
            }
        }
    }
}
#[derive(Deserialize)]
struct ClaudeMonthly {
    is_enabled: Option<bool>,
    utilization: Option<f64>,
    used_credits: Option<f64>,
    monthly_limit: Option<f64>,
    resets_at: Option<ResetTime>,
}
impl ClaudeMonthly {
    fn usage(&self) -> Option<UsageWindow> {
        if self.is_enabled == Some(false) {
            return None;
        }
        let used = self.utilization.or_else(|| {
            let limit = self.monthly_limit?;
            (limit > 0.0).then_some(self.used_credits? / limit * 100.0)
        })?;
        Some(window(
            Monthly,
            "monthly spend",
            used,
            None,
            self.resets_at.as_ref(),
        ))
    }
}
#[derive(Deserialize)]
struct ClaudeWindow {
    display_name: Option<String>,
    utilization: Option<f64>,
    used_percentage: Option<f64>,
    resets_at: Option<ResetTime>,
}
impl ClaudeWindow {
    fn usage(&self, kind: UsageWindowKind, label: &str, mins: Option<u32>) -> Option<UsageWindow> {
        Some(window(
            kind,
            label,
            self.utilization.or(self.used_percentage)?,
            mins,
            self.resets_at.as_ref(),
        ))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CodexResult {
    #[serde(default, deserialize_with = "lenient")]
    rate_limits_by_limit_id: Option<BTreeMap<String, CodexBucket>>,
    #[serde(default, deserialize_with = "lenient")]
    rate_limits: Option<CodexBucket>,
}
impl CodexResult {
    pub(super) fn into_probed(self) -> Result<ProbedUsage, ProbeDiagnostic> {
        let bucket = self
            .rate_limits_by_limit_id
            .as_ref()
            .and_then(|limits| limits.get("codex"))
            .or(self.rate_limits.as_ref())
            .ok_or(ProbeDiagnostic::UNKNOWN_SHAPE)?;
        let plan = bucket.plan_type.clone();
        let free = matches!(plan.as_deref(), Some("free" | "go"));
        let mut out = Vec::new();
        out.extend(
            bucket
                .primary
                .as_ref()
                .and_then(|win| win.usage(Slot::Primary, free)),
        );
        out.extend(
            bucket
                .secondary
                .as_ref()
                .and_then(|win| win.usage(Slot::Secondary, free)),
        );
        out.extend(
            bucket
                .individual_limit
                .as_ref()
                .and_then(CodexIndividual::usage),
        );
        finish(out, plan)
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexBucket {
    plan_type: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    primary: Option<CodexWindow>,
    #[serde(default, deserialize_with = "lenient")]
    secondary: Option<CodexWindow>,
    #[serde(default, deserialize_with = "lenient")]
    individual_limit: Option<CodexIndividual>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexIndividual {
    remaining_percent: Option<f64>,
    resets_at: Option<ResetTime>,
}
impl CodexIndividual {
    fn usage(&self) -> Option<UsageWindow> {
        Some(window(
            Monthly,
            "monthly credit limit",
            100.0 - self.remaining_percent?,
            None,
            self.resets_at.as_ref(),
        ))
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexWindow {
    used_percent: Option<f64>,
    window_duration_mins: Option<u32>,
    resets_at: Option<ResetTime>,
}
impl CodexWindow {
    fn usage(&self, slot: Slot, free: bool) -> Option<UsageWindow> {
        let (kind, label, mins) = match self.window_duration_mins {
            Some(mins) if mins >= 43_200 => (Monthly, "monthly", Some(mins)),
            Some(mins) if mins >= 10_080 => (Weekly, "weekly", Some(mins)),
            Some(mins) if mins > 0 => (Session, "5h", Some(mins)),
            _ if free => (Monthly, "monthly", None),
            _ if matches!(slot, Slot::Secondary) => (Weekly, "weekly", Some(10_080)),
            _ => (Session, "5h", Some(300)),
        };
        Some(window(
            kind,
            label,
            self.used_percent?,
            mins,
            self.resets_at.as_ref(),
        ))
    }
}
#[derive(Deserialize)]
pub(super) struct CodexAccountReply {
    pub(super) account: Option<CodexAccount>,
}
#[derive(Deserialize)]
pub(super) struct CodexAccount {
    #[serde(rename = "type")]
    pub(super) kind: Option<String>,
}
#[derive(Deserialize)]
struct OpenCodePayload {
    usage: Option<OpenCodeUsage>,
}
#[derive(Deserialize)]
struct OpenCodeUsage {
    #[serde(default, deserialize_with = "lenient")]
    rolling: Option<OpenCodeWindow>,
    #[serde(default, deserialize_with = "lenient")]
    weekly: Option<OpenCodeWindow>,
    #[serde(default, deserialize_with = "lenient")]
    monthly: Option<OpenCodeWindow>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenCodeWindow {
    status: Option<String>,
    limited: Option<bool>,
    percent: Option<f64>,
    resets_at: Option<ResetTime>,
}
impl OpenCodeWindow {
    fn usage(&self, kind: UsageWindowKind, label: &str, mins: Option<u32>) -> Option<UsageWindow> {
        let limited = self.status.as_deref() == Some("rate-limited") || self.limited == Some(true);
        let used = if limited { 100.0 } else { self.percent? };
        Some(window(kind, label, used, mins, self.resets_at.as_ref()))
    }
}
#[derive(Deserialize)]
pub(super) struct OpenCodeAuthEntry {
    pub(super) key: Option<String>,
}
#[derive(Deserialize)]
struct AgyPayload {
    status: Option<String>,
    command: Option<AgyCommand>,
}
#[derive(Deserialize)]
struct AgyCommand {
    data: Option<AgyData>,
}
#[derive(Deserialize)]
struct AgyData {
    groups: Option<Vec<AgyGroup>>,
}
#[derive(Deserialize)]
struct AgyGroup {
    name: Option<String>,
    buckets: Option<Vec<AgyBucket>>,
}
#[derive(Deserialize)]
struct AgyBucket {
    remaining_fraction: Option<f64>,
    window: Option<String>,
    reset_time: Option<ResetTime>,
}
impl AgyBucket {
    fn usage(&self, group: Option<&str>) -> Option<UsageWindow> {
        let name = self.window.as_deref().unwrap_or("limit");
        let (kind, mins) = match name {
            "5h" => (Session, Some(300)),
            "weekly" => (Weekly, Some(10_080)),
            _ => (Other, None),
        };
        let label = group.map_or_else(|| name.to_owned(), |group| format!("{group} {name}"));
        let used = (1.0 - self.remaining_fraction?) * 100.0;
        Some(window(kind, &label, used, mins, self.reset_time.as_ref()))
    }
}
#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum ResetTime {
    Number(i64),
    Text(String),
}
impl ResetTime {
    fn millis(&self) -> Option<i64> {
        match self {
            Self::Number(value) => numeric_timestamp(*value),
            Self::Text(text) => {
                if let Ok(value) = text.trim().parse::<i64>() {
                    return numeric_timestamp(value);
                }
                let ms = jiff::Timestamp::from_str(text.trim())
                    .ok()?
                    .as_millisecond();
                (ms > 0).then_some(ms)
            }
        }
    }
}
#[derive(Deserialize)]
pub(super) struct ClaudeCredentials {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: Option<ClaudeOauth>,
}
#[derive(Deserialize)]
struct ClaudeOauth {
    access_token: Option<String>,
}
impl ClaudeCredentials {
    pub(super) fn token(self) -> Option<String> {
        self.claude_ai_oauth
            .and_then(|oauth| oauth.access_token)
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
    }
}
#[derive(Clone, Copy)]
enum Slot {
    Primary,
    Secondary,
}

pub(super) fn parse_json<T: DeserializeOwned>(body: &str) -> Result<T, ProbeDiagnostic> {
    serde_json::from_str(body).map_err(|_error| ProbeDiagnostic::INVALID_RESPONSE)
}
fn parse_loose_json<T: DeserializeOwned>(body: &str) -> Result<T, ProbeDiagnostic> {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str(trimmed) {
        return Ok(value);
    }
    let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) else {
        return Err(ProbeDiagnostic::INVALID_RESPONSE);
    };
    if start >= end {
        return Err(ProbeDiagnostic::INVALID_RESPONSE);
    }
    serde_json::from_str(&trimmed[start..=end]).map_err(|_error| ProbeDiagnostic::INVALID_RESPONSE)
}
pub(super) fn parse_value<T: DeserializeOwned>(value: Value) -> Result<T, ProbeDiagnostic> {
    serde_json::from_value(value).map_err(|_error| ProbeDiagnostic::UNKNOWN_SHAPE)
}
const fn numeric_timestamp(value: i64) -> Option<i64> {
    match value {
        ..=0 => None,
        1_000_000_000_000.. => Some(value),
        _ => value.checked_mul(1000),
    }
}
#[expect(clippy::cast_possible_truncation, reason = "percent is 0..=100 as f32")]
const fn percent(value: f64) -> f32 {
    value.clamp(0.0, 100.0) as f32
}
fn window(
    kind: UsageWindowKind,
    label: &str,
    used: f64,
    mins: Option<u32>,
    reset: Option<&ResetTime>,
) -> UsageWindow {
    UsageWindow {
        kind,
        label: label.to_owned(),
        used_percent: percent(used),
        window_mins: mins,
        resets_at: reset.and_then(ResetTime::millis),
    }
}
