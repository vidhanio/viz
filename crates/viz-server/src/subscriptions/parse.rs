//! Provider response parsing for the subscription usage service.

use std::{collections::BTreeMap, str::FromStr as _};

use UsageWindowKind::{Monthly, Other, Session, Weekly};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use viz_protocol::{UsageWindow, UsageWindowKind};

use super::{Diagnostic, ProbedUsage};

/// Parses one Claude response into normalized usage windows.
pub(super) fn claude(body: &str) -> Result<ProbedUsage, Diagnostic> {
    let payload = parse_json::<ClaudePayload>(body)?;
    let mut out = Vec::new();
    payload.extend(&mut out);
    if let Some(nested) = &payload.rate_limits {
        nested.extend(&mut out);
    }
    if let Some(monthly) = payload.monthly() {
        out.push(monthly);
    }
    finish(out, None)
}

/// Parses one `OpenCode` response into normalized usage windows.
pub(super) fn opencode(body: &str) -> Result<ProbedUsage, Diagnostic> {
    let payload = parse_json::<OpenCodePayload>(body)?;
    let usage = match payload.usage {
        Some(usage) => usage,
        None => parse_json::<OpenCodeUsage>(body)?,
    };
    let mut out = Vec::new();
    for (window, kind, label, mins) in [
        (&usage.rolling, Session, "5h", Some(300)),
        (&usage.weekly, Weekly, "weekly", Some(10_080)),
        (&usage.monthly, Monthly, "monthly", None),
    ] {
        if let Some(window) = window
            .as_ref()
            .and_then(|window| window.usage(kind, label, mins))
        {
            out.push(window);
        }
    }
    finish(out, None)
}

/// Parses one `Antigravity` CLI response into normalized usage windows.
pub(super) fn antigravity(body: &str) -> Result<ProbedUsage, Diagnostic> {
    let payload = parse_loose_json::<AgyPayload>(body)?;
    if let Some(status) = payload.status.as_deref()
        && !status.eq_ignore_ascii_case("SUCCESS")
    {
        let upper = status.trim().to_ascii_uppercase();
        return if [
            "UNAUTHENTICATED",
            "UNAUTHORIZED",
            "AUTH_REQUIRED",
            "NOT_AUTHENTICATED",
            "LOGIN_REQUIRED",
        ]
        .iter()
        .any(|prefix| upper.starts_with(prefix))
        {
            Ok(ProbedUsage::Unsupported {
                message: "sign in with the CLI",
            })
        } else {
            Err(Diagnostic::Fixed("unrecognized response"))
        };
    }
    let groups = payload
        .command
        .and_then(|command| command.data)
        .and_then(|data| data.groups)
        .ok_or(Diagnostic::Fixed("unrecognized response"))?;
    let mut out = Vec::new();
    for group in groups {
        if let Some(buckets) = group.buckets {
            for bucket in buckets {
                if let Some(window) = bucket.usage(group.name.as_deref()) {
                    out.push(window);
                }
            }
        }
    }
    finish(out, None)
}

pub(super) fn claude_token(body: &str) -> Result<Option<String>, Diagnostic> {
    let credentials: ClaudeCredentials =
        serde_json::from_str(body).map_err(|_error| Diagnostic::Fixed("credentials unreadable"))?;
    let Some(oauth) = credentials.claude_ai_oauth else {
        return Ok(None);
    };
    Ok(oauth
        .access_token
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty()))
}

pub(super) fn opencode_key(body: &str) -> Result<Option<String>, Diagnostic> {
    let auth: OpenCodeAuth =
        serde_json::from_str(body).map_err(|_error| Diagnostic::Fixed("credentials unreadable"))?;
    Ok(auth
        .opencode_go
        .and_then(|entry| entry.key)
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty()))
}

fn finish(windows: Vec<UsageWindow>, plan: Option<String>) -> Result<ProbedUsage, Diagnostic> {
    if windows.is_empty() {
        return Err(Diagnostic::Fixed("unrecognized response"));
    }
    Ok(ProbedUsage::Available { plan, windows })
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "serde deserialize_with requires Result even though malformed optional fields are ignored"
)]
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(T::deserialize(deserializer).ok())
}

#[derive(Deserialize)]
struct ClaudePayload {
    #[serde(default, deserialize_with = "lenient")]
    rate_limits: Option<Box<Self>>,
    #[serde(default, deserialize_with = "lenient")]
    extra_usage: Option<ClaudeExtra>,
    #[serde(default, deserialize_with = "lenient")]
    spend: Option<ClaudeExtra>,
    #[serde(default, deserialize_with = "lenient")]
    five_hour: Option<ClaudeWindow>,
    #[serde(default, deserialize_with = "lenient")]
    seven_day: Option<ClaudeWindow>,
    #[serde(default, deserialize_with = "lenient")]
    seven_day_sonnet: Option<ClaudeWindow>,
    #[serde(default, deserialize_with = "lenient")]
    model_scoped: Option<Vec<ClaudeModelWindow>>,
}

impl ClaudePayload {
    fn extend(&self, out: &mut Vec<UsageWindow>) {
        let windows = [
            (&self.five_hour, Session, "5h", Some(300)),
            (&self.seven_day, Weekly, "weekly", Some(10_080)),
            (
                &self.seven_day_sonnet,
                Weekly,
                "Sonnet weekly",
                Some(10_080),
            ),
        ];
        for (window, kind, label, mins) in windows {
            if let Some(window) = window
                .as_ref()
                .and_then(|window| window.usage(kind, label, mins))
            {
                out.push(window);
            }
        }
        for window in self.model_scoped.iter().flatten() {
            if let Some(used) = window.utilization {
                out.push(window_instance(
                    Weekly,
                    window.display_name.as_deref().unwrap_or("model"),
                    used,
                    Some(10_080),
                    window.resets_at.as_ref(),
                ));
            }
        }
    }

    fn monthly(&self) -> Option<UsageWindow> {
        self.extra_usage
            .as_ref()
            .and_then(ClaudeExtra::usage)
            .or_else(|| self.spend.as_ref().and_then(ClaudeExtra::usage))
    }
}

#[derive(Deserialize)]
struct ClaudeWindow {
    utilization: Option<f64>,
    used_percentage: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    resets_at: Option<ResetTime>,
}

impl ClaudeWindow {
    fn usage(&self, kind: UsageWindowKind, label: &str, mins: Option<u32>) -> Option<UsageWindow> {
        Some(window_instance(
            kind,
            label,
            self.utilization.or(self.used_percentage)?,
            mins,
            self.resets_at.as_ref(),
        ))
    }
}

#[derive(Deserialize)]
struct ClaudeModelWindow {
    display_name: Option<String>,
    utilization: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    resets_at: Option<ResetTime>,
}

#[derive(Deserialize)]
struct ClaudeExtra {
    is_enabled: Option<bool>,
    utilization: Option<f64>,
    monthly_limit: Option<f64>,
    used_credits: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    resets_at: Option<ResetTime>,
}

impl ClaudeExtra {
    fn usage(&self) -> Option<UsageWindow> {
        if self.is_enabled == Some(false) {
            return None;
        }
        let used = self.utilization.or_else(|| {
            let limit = self.monthly_limit?;
            (limit > 0.0).then_some(self.used_credits? / limit * 100.0)
        })?;
        Some(window_instance(
            Monthly,
            "monthly spend",
            used,
            None,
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
    pub(super) fn into_probed(self) -> Result<ProbedUsage, Diagnostic> {
        let bucket = self
            .rate_limits_by_limit_id
            .as_ref()
            .and_then(|limits| limits.get("codex"))
            .or(self.rate_limits.as_ref())
            .ok_or(Diagnostic::Fixed("unrecognized response"))?;
        let plan = bucket.plan_type.clone();
        let free = matches!(plan.as_deref(), Some("free" | "go"));
        let mut out = Vec::new();
        for (slot, window) in [
            (Slot::Primary, bucket.primary.as_ref()),
            (Slot::Secondary, bucket.secondary.as_ref()),
        ] {
            if let Some(window) = window.and_then(|window| window.usage(slot, free)) {
                out.push(window);
            }
        }
        if let Some(limit) = bucket.individual_limit.as_ref()
            && let Some(remaining) = limit.remaining_percent
        {
            out.push(window_instance(
                Monthly,
                "monthly credit limit",
                100.0 - remaining,
                None,
                limit.resets_at.as_ref(),
            ));
        }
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
    individual_limit: Option<CodexLimit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexWindow {
    used_percent: Option<f64>,
    window_duration_mins: Option<i64>,
    #[serde(default, deserialize_with = "lenient")]
    resets_at: Option<ResetTime>,
}

impl CodexWindow {
    fn usage(&self, slot: Slot, free: bool) -> Option<UsageWindow> {
        let mins = self
            .window_duration_mins
            .and_then(|mins| u32::try_from(mins).ok());
        let (kind, label, window_mins) = match mins {
            Some(mins) if mins >= 43_200 => (Monthly, "monthly", Some(mins)),
            Some(mins) if mins >= 10_080 => (Weekly, "weekly", Some(mins)),
            Some(mins) if mins > 0 => (Session, "5h", Some(mins)),
            _ if free => (Monthly, "monthly", None),
            _ if matches!(slot, Slot::Secondary) => (Weekly, "weekly", Some(10_080)),
            _ => (Session, "5h", Some(300)),
        };
        Some(window_instance(
            kind,
            label,
            self.used_percent?,
            window_mins,
            self.resets_at.as_ref(),
        ))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexLimit {
    remaining_percent: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    resets_at: Option<ResetTime>,
}

#[derive(Default)]
pub(super) enum CodexAccountField {
    #[default]
    Missing,
    Null,
    Account(CodexAccount),
}

#[derive(Deserialize)]
pub(super) struct CodexAccountReply {
    #[serde(default, deserialize_with = "present_account")]
    pub(super) account: CodexAccountField,
}

fn present_account<'de, D>(deserializer: D) -> Result<CodexAccountField, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<CodexAccount>::deserialize(deserializer)?
        .map_or(CodexAccountField::Null, CodexAccountField::Account))
}

#[derive(Deserialize)]
pub(super) struct CodexAccount {
    #[serde(rename = "type")]
    pub(super) kind: Option<String>,
}

#[derive(Deserialize)]
struct OpenCodePayload {
    #[serde(default, deserialize_with = "lenient")]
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
    #[serde(default, deserialize_with = "lenient")]
    resets_at: Option<ResetTime>,
}

impl OpenCodeWindow {
    fn usage(&self, kind: UsageWindowKind, label: &str, mins: Option<u32>) -> Option<UsageWindow> {
        let limited = self.status.as_deref() == Some("rate-limited") || self.limited == Some(true);
        let used = if limited { 100.0 } else { self.percent? };
        Some(window_instance(
            kind,
            label,
            used,
            mins,
            self.resets_at.as_ref(),
        ))
    }
}

#[derive(Deserialize)]
struct OpenCodeAuth {
    #[serde(rename = "opencode-go")]
    opencode_go: Option<OpenCodeAuthEntry>,
}

#[derive(Deserialize)]
struct OpenCodeAuthEntry {
    key: Option<String>,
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
    #[serde(default, deserialize_with = "lenient")]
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
        Some(window_instance(
            kind,
            &label,
            (1.0 - self.remaining_fraction?) * 100.0,
            mins,
            self.reset_time.as_ref(),
        ))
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
        let text = match self {
            Self::Number(value) => return numeric_timestamp(*value),
            Self::Text(text) => text.trim(),
        };
        if let Ok(value) = text.parse::<i64>() {
            return numeric_timestamp(value);
        }
        let millis = jiff::Timestamp::from_str(text).ok()?.as_millisecond();
        (millis > 0).then_some(millis)
    }
}

#[derive(Deserialize)]
struct ClaudeCredentials {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: Option<ClaudeOauth>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeOauth {
    access_token: Option<String>,
}

#[derive(Clone, Copy)]
enum Slot {
    Primary,
    Secondary,
}

fn parse_json<T: DeserializeOwned>(body: &str) -> Result<T, Diagnostic> {
    serde_json::from_str(body).map_err(|_error| Diagnostic::Fixed("invalid response"))
}

fn parse_loose_json<T: DeserializeOwned>(body: &str) -> Result<T, Diagnostic> {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str(trimmed) {
        return Ok(value);
    }
    let start = trimmed
        .find('{')
        .ok_or(Diagnostic::Fixed("invalid response"))?;
    let end = trimmed
        .rfind('}')
        .ok_or(Diagnostic::Fixed("invalid response"))?;
    if start >= end {
        return Err(Diagnostic::Fixed("invalid response"));
    }
    serde_json::from_str(&trimmed[start..=end])
        .map_err(|_error| Diagnostic::Fixed("invalid response"))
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
    if value.is_finite() {
        value.clamp(0.0, 100.0) as f32
    } else {
        0.0
    }
}

fn window_instance(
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
