//! Provider response parsing for the subscription usage service.

use std::str::FromStr as _;

use UsageWindowKind::{Monthly, Other, Session, Weekly};
use serde_json::{Map, Value};
use viz_protocol::{SubscriptionProvider, UsageWindow, UsageWindowKind};

use super::{Diagnostic, ProbedUsage};

/// Parses one provider response into normalized usage windows.
pub(super) fn parse(provider: SubscriptionProvider, body: &str) -> Result<ProbedUsage, Diagnostic> {
    match provider {
        SubscriptionProvider::Claude => claude(&json(body)?),
        SubscriptionProvider::OpenAi => codex(&json(body)?),
        SubscriptionProvider::OpenCode => opencode(&json(body)?),
        SubscriptionProvider::Antigravity => antigravity(body),
    }
}

fn claude(value: &Value) -> Result<ProbedUsage, Diagnostic> {
    let root = object(value)?;
    let mut out = Vec::new();
    let nested = root.get("rate_limits").and_then(Value::as_object);
    for limits in std::iter::once(root).chain(nested) {
        for (key, kind, label, mins) in [
            ("five_hour", Session, "5h", Some(300)),
            ("seven_day", Weekly, "weekly", Some(10_080)),
            ("seven_day_sonnet", Weekly, "Sonnet weekly", Some(10_080)),
        ] {
            if let Some(window) = obj(limits, key).and_then(|win| {
                let used = number(win, "utilization").or_else(|| number(win, "used_percentage"))?;
                Some(window(kind, label, used, mins, reset(win, "resets_at")))
            }) {
                out.push(window);
            }
        }
        for item in limits
            .get("model_scoped")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
        {
            let label = text(item, "display_name").unwrap_or("model");
            if let Some(used) = number(item, "utilization") {
                out.push(window(
                    Weekly,
                    label,
                    used,
                    Some(10_080),
                    reset(item, "resets_at"),
                ));
            }
        }
    }
    out.extend(monthly_limit(root.get("extra_usage")).or_else(|| monthly_limit(root.get("spend"))));
    finish(out, None)
}

fn monthly_limit(value: Option<&Value>) -> Option<UsageWindow> {
    let item = value?.as_object()?;
    if item.get("is_enabled").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let used = number(item, "utilization").or_else(|| {
        let limit = number(item, "monthly_limit")?;
        (limit > 0.0).then_some(number(item, "used_credits")? / limit * 100.0)
    })?;
    Some(window(
        Monthly,
        "monthly spend",
        used,
        None,
        reset(item, "resets_at"),
    ))
}

fn codex(value: &Value) -> Result<ProbedUsage, Diagnostic> {
    let root = object(value)?;
    if let Some(error) = root.get("error").filter(|error| !error.is_null()) {
        return Err(Diagnostic::Rpc(
            error.pointer("/code").and_then(Value::as_i64),
        ));
    }
    codex_bucket(
        root.get("result")
            .and_then(Value::as_object)
            .unwrap_or(root),
    )
}

/// Parses an `account/rateLimits/read` result from the Codex app-server.
pub fn codex_result(value: &Value) -> Result<ProbedUsage, Diagnostic> {
    codex_bucket(object(value)?)
}

#[derive(Clone, Copy)]
enum Slot {
    Primary,
    Secondary,
}

fn codex_bucket(response: &Map<String, Value>) -> Result<ProbedUsage, Diagnostic> {
    let bucket = obj(response, "rateLimitsByLimitId")
        .and_then(|limits| obj(limits, "codex"))
        .or_else(|| obj(response, "rateLimits"))
        .ok_or(Diagnostic::Fixed("unrecognized response"))?;
    let plan = text(bucket, "planType").map(str::to_owned);
    let free = matches!(plan.as_deref(), Some("free" | "go"));
    let mut out = Vec::new();
    out.extend(codex_slot(bucket.get("primary"), Slot::Primary, free));
    out.extend(codex_slot(bucket.get("secondary"), Slot::Secondary, free));
    if let Some(limit) = bucket.get("individualLimit").and_then(Value::as_object)
        && let Some(remaining) = number(limit, "remainingPercent")
    {
        out.push(window(
            Monthly,
            "monthly credit limit",
            100.0 - remaining,
            None,
            reset(limit, "resetsAt"),
        ));
    }
    finish(out, plan)
}

fn codex_slot(value: Option<&Value>, slot: Slot, free: bool) -> Option<UsageWindow> {
    let item = value?.as_object()?;
    let used = number(item, "usedPercent")?;
    let mins = item
        .get("windowDurationMins")
        .and_then(Value::as_u64)
        .and_then(|mins| u32::try_from(mins).ok());
    let (kind, label, window_mins) = match mins {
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
        used,
        window_mins,
        reset(item, "resetsAt"),
    ))
}

fn opencode(value: &Value) -> Result<ProbedUsage, Diagnostic> {
    let root = object(value)?;
    let usage = obj(root, "usage").unwrap_or(root);
    let mut out = Vec::new();
    for (key, kind, label, mins) in [
        ("rolling", Session, "5h", Some(300)),
        ("weekly", Weekly, "weekly", Some(10_080)),
        ("monthly", Monthly, "monthly", None),
    ] {
        let Some(item) = obj(usage, key) else {
            continue;
        };
        let limited = text(item, "status") == Some("rate-limited")
            || item.get("limited").and_then(Value::as_bool) == Some(true);
        let Some(used) = (if limited {
            Some(100.0)
        } else {
            number(item, "percent")
        }) else {
            continue;
        };
        out.push(window(kind, label, used, mins, reset(item, "resetsAt")));
    }
    finish(out, None)
}

fn antigravity(body: &str) -> Result<ProbedUsage, Diagnostic> {
    let trimmed = body.trim();
    let value = json(trimmed).or_else(|_| {
        let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) else {
            return Err(Diagnostic::Fixed("invalid response"));
        };
        (start < end)
            .then(|| serde_json::from_str::<Value>(&trimmed[start..=end]).ok())
            .flatten()
            .ok_or(Diagnostic::Fixed("invalid response"))
    })?;
    let root = object(&value)?;
    if let Some(status) = text(root, "status")
        && !status.eq_ignore_ascii_case("SUCCESS")
    {
        let lower = status.to_ascii_lowercase();
        return if ["auth", "sign", "login"]
            .iter()
            .any(|word| lower.contains(word))
        {
            Ok(ProbedUsage::Unsupported {
                message: "sign in with the CLI",
            })
        } else {
            Err(Diagnostic::Fixed("unrecognized response"))
        };
    }
    let groups = root
        .get("command")
        .and_then(Value::as_object)
        .and_then(|command| command.get("data"))
        .and_then(Value::as_object)
        .and_then(|data| data.get("groups"))
        .and_then(Value::as_array)
        .ok_or(Diagnostic::Fixed("unrecognized response"))?;
    let mut out = Vec::new();
    agy_windows(groups, &mut out);
    finish(out, None)
}

fn agy_windows(groups: &[Value], out: &mut Vec<UsageWindow>) {
    for group in groups.iter().filter_map(Value::as_object) {
        let group_name = text(group, "name");
        for item in group
            .get("buckets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
        {
            let name = text(item, "window").unwrap_or("limit");
            let (kind, mins) = match name {
                "5h" => (Session, Some(300)),
                "weekly" => (Weekly, Some(10_080)),
                _ => (Other, None),
            };
            let Some(remaining) = number(item, "remaining_fraction") else {
                continue;
            };
            let label =
                group_name.map_or_else(|| name.to_owned(), |group| format!("{group} {name}"));
            out.push(window(
                kind,
                &label,
                (1.0 - remaining) * 100.0,
                mins,
                reset(item, "reset_time"),
            ));
        }
    }
}

fn finish(windows: Vec<UsageWindow>, plan: Option<String>) -> Result<ProbedUsage, Diagnostic> {
    if windows.is_empty() {
        return Err(Diagnostic::Fixed("unrecognized response"));
    }
    Ok(ProbedUsage::Available { plan, windows })
}

fn json(body: &str) -> Result<Value, Diagnostic> {
    serde_json::from_str(body).map_err(|_error| Diagnostic::Fixed("invalid response"))
}
fn object(value: &Value) -> Result<&Map<String, Value>, Diagnostic> {
    value
        .as_object()
        .ok_or(Diagnostic::Fixed("unrecognized response"))
}
fn obj<'a>(value: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    value.get(key)?.as_object()
}
fn number(value: &Map<String, Value>, key: &str) -> Option<f64> {
    value.get(key)?.as_f64()
}
fn text<'a>(value: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}
fn reset(value: &Map<String, Value>, key: &str) -> Option<i64> {
    match value.get(key)? {
        Value::Number(value) => numeric_timestamp(value.as_i64()?),
        Value::String(value) => {
            let text = value.trim();
            if let Ok(value) = text.parse::<i64>() {
                numeric_timestamp(value)
            } else {
                let millis = jiff::Timestamp::from_str(text).ok()?.as_millisecond();
                (millis > 0).then_some(millis)
            }
        }
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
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
    reset: Option<i64>,
) -> UsageWindow {
    UsageWindow {
        kind,
        label: label.to_owned(),
        used_percent: percent(used),
        window_mins: mins,
        resets_at: reset,
    }
}
