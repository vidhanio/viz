//! Turns harness prompt errors into failures a caller can act on.
//!
//! Adapters put machine-readable failure data on the JSON-RPC error response:
//! `claude-agent-acp` sends `errorKind` and `rateLimit.resetsAt`, and
//! `codex-acp` sends `codexErrorInfo`. That data is authoritative; message
//! text is only a fallback because it changes between provider releases and
//! languages. Which part of the turn had already run comes from the turn loop,
//! never from the error alone.

use agent_client_protocol::ErrorCode;
use serde_json::Value;
use viz_protocol::{RunFailure, RunFailureCertainty, RunFailureReason};

use crate::Error;

/// How far a prompt got before its failure was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptProgress {
    /// The prompt frame was never queued for the harness.
    Unqueued,
    /// The prompt frame was queued, but no update proves it executed.
    Queued,
}

impl PromptProgress {
    const fn certainty(self) -> RunFailureCertainty {
        match self {
            Self::Unqueued => RunFailureCertainty::NotDelivered,
            Self::Queued => RunFailureCertainty::PossiblyExecuted,
        }
    }
}

/// A classified failure from an ACP prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnFailure {
    /// What went wrong, in terms presentation and admission can use.
    reason: RunFailureReason,
    /// How much of the turn may have happened.
    certainty: RunFailureCertainty,
    /// When the provider said the failure clears, in Unix milliseconds.
    retry_at: Option<i64>,
    /// The human-readable detail for the run's end entry.
    detail: String,
}

impl TurnFailure {
    /// The wire classification of this failure.
    #[must_use]
    pub(crate) const fn failure(&self) -> RunFailure {
        RunFailure {
            reason: self.reason,
            certainty: self.certainty,
            retry_at: self.retry_at,
        }
    }

    fn from_protocol(
        source: &agent_client_protocol::Error,
        prose: &str,
        certainty: RunFailureCertainty,
    ) -> Self {
        let detail = source
            .data
            .as_ref()
            .and_then(error_detail)
            .unwrap_or(&source.message);
        if let Some(failure) = source
            .data
            .as_ref()
            .and_then(|data| Self::from_provider(data, detail, certainty))
        {
            return failure;
        }
        if source.code == ErrorCode::AUTH_REQUIRED {
            return Self {
                reason: RunFailureReason::Auth,
                certainty,
                retry_at: None,
                detail: detail.to_owned(),
            };
        }
        if let Some(failure) = Self::from_text(source, prose, detail, certainty) {
            return failure;
        }
        let reason = match source.code {
            ErrorCode::INTERNAL_ERROR => RunFailureReason::Transient,
            ErrorCode::REQUEST_CANCELLED => RunFailureReason::Refused,
            _ => RunFailureReason::Invalid,
        };
        Self {
            reason,
            certainty,
            retry_at: None,
            detail: if detail.eq_ignore_ascii_case("internal error") {
                "the harness returned an internal error without further details".to_owned()
            } else {
                detail.to_owned()
            },
        }
    }

    /// Reads provider failure data, which is authoritative over message text.
    fn from_provider(data: &Value, detail: &str, certainty: RunFailureCertainty) -> Option<Self> {
        Self::from_claude(data, detail, certainty)
            .or_else(|| Self::from_codex(data, detail, certainty))
    }

    /// Reads `claude-agent-acp`'s `errorKind` data.
    fn from_claude(data: &Value, detail: &str, certainty: RunFailureCertainty) -> Option<Self> {
        let reason = claude_kind(data.get("errorKind")?.as_str()?)?;
        let retry_at = (reason == RunFailureReason::RateLimited)
            .then(|| {
                data.get("rateLimit")
                    .and_then(|limit| limit.get("resetsAt"))
                    .and_then(epoch_ms)
            })
            .flatten();
        Some(Self {
            reason,
            certainty,
            retry_at,
            detail: detail.to_owned(),
        })
    }

    /// Reads `codex-acp`'s `codexErrorInfo` data. It is either a category
    /// string or a single-key object describing a transport failure.
    fn from_codex(data: &Value, detail: &str, certainty: RunFailureCertainty) -> Option<Self> {
        let (reason, status) = match data.get("codexErrorInfo")? {
            Value::String(kind) => (codex_string_kind(kind)?, None),
            Value::Object(categories) => {
                let (kind, body) = categories.iter().next()?;
                let reason = codex_object_kind(kind)?;
                let status = body.get("httpStatusCode").and_then(Value::as_i64);
                (reason, status)
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) => return None,
        };
        let reason = match status {
            Some(429) => RunFailureReason::RateLimited,
            Some(401 | 403) => RunFailureReason::Auth,
            _ => reason,
        };
        Some(Self {
            reason,
            certainty,
            retry_at: None,
            detail: detail.to_owned(),
        })
    }

    /// Recognizes provider usage-limit prose when no structured kind was sent.
    fn from_text(
        source: &agent_client_protocol::Error,
        prose: &str,
        detail: &str,
        certainty: RunFailureCertainty,
    ) -> Option<Self> {
        let texts = [source.message.as_str(), detail, prose];
        if let Some(failure) = texts
            .into_iter()
            .find_map(|text| Self::usage_limit(text, certainty))
        {
            return Some(failure);
        }
        let message = texts.into_iter().find(|text| {
            let text = text.to_ascii_lowercase();
            [
                "authentication required",
                "authentication failed",
                "please log in",
                "invalid api key",
                "unauthorized",
            ]
            .iter()
            .any(|phrase| text.contains(phrase))
        })?;
        Some(Self {
            reason: RunFailureReason::Auth,
            certainty,
            retry_at: None,
            detail: message.trim().to_owned(),
        })
    }

    fn usage_limit(text: &str, certainty: RunFailureCertainty) -> Option<Self> {
        let message = text.lines().map(str::trim).find(|line| {
            let line = line.to_ascii_lowercase();
            let Some((_, limit)) = line
                .split_once("you've hit your ")
                .or_else(|| line.split_once("you’ve hit your "))
            else {
                return false;
            };
            limit.starts_with("usage limit")
                || limit.split_once("-hour limit").is_some_and(|(hours, _)| {
                    !hours.is_empty() && hours.bytes().all(|byte| byte.is_ascii_digit())
                })
        })?;
        let lower = text.to_ascii_lowercase();
        let reset = ["try again at ", "resets "]
            .iter()
            .find_map(|hint| lower.find(hint))
            .and_then(|index| text[index..].lines().next())
            .map(str::trim)
            .map(str::to_owned);
        let mut detail = message
            .strip_prefix("Internal error: ")
            .unwrap_or(message)
            .to_owned();
        if let Some(reset) = &reset
            && !detail.contains(reset.as_str())
        {
            detail.push(' ');
            detail.push_str(reset);
        }
        Some(Self {
            reason: RunFailureReason::RateLimited,
            certainty,
            retry_at: None,
            detail,
        })
    }
}

impl std::fmt::Display for TurnFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for TurnFailure {}

impl Error {
    /// Classifies a failed prompt.
    ///
    /// `progress` comes from the turn loop: only a prompt that was never queued
    /// proves `not_delivered`. Once queued, the harness may have received and
    /// run it. The current adapters provide no signal that a queued prompt was
    /// rejected before execution, so this never returns
    /// [`RunFailureCertainty::RejectedBeforeExecution`].
    #[must_use]
    pub fn classify(self, prose: &str, progress: PromptProgress) -> Self {
        let certainty = progress.certainty();
        match self {
            Self::Closed(message) => Self::Turn(TurnFailure {
                reason: RunFailureReason::HarnessLost,
                certainty,
                retry_at: None,
                detail: format!("ACP harness exited before completing the turn: {message}"),
            }),
            Self::Protocol { source, .. } => {
                Self::Turn(TurnFailure::from_protocol(&source, prose, certainty))
            }
            Self::CancelTimeout => Self::Turn(TurnFailure {
                reason: RunFailureReason::HarnessLost,
                certainty: RunFailureCertainty::PossiblyExecuted,
                retry_at: None,
                detail: "the ACP harness did not end the cancelled turn".to_owned(),
            }),
            Self::Publish(source) => Self::Turn(TurnFailure {
                reason: RunFailureReason::HarnessLost,
                certainty: RunFailureCertainty::PossiblyExecuted,
                retry_at: None,
                detail: format!("publishing ACP updates: {source}"),
            }),
            Self::Turn(failure) => Self::Turn(failure),
            other @ (Self::FrameTooLarge
            | Self::Json(_)
            | Self::Version(_)
            | Self::Unsupported(_)
            | Self::Cancelled
            | Self::Timeout(_)
            | Self::Spawn { .. }
            | Self::MissingPipe(_)
            | Self::Path(_)
            | Self::Io { .. }
            | Self::Environment(_)
            | Self::Unavailable(_)
            | Self::Selection(_)
            | Self::InvalidOption(_)) => {
                let detail = other.to_string();
                Self::Turn(TurnFailure {
                    reason: other.run_failure().reason,
                    certainty,
                    retry_at: None,
                    detail,
                })
            }
        }
    }

    /// Classifies any error that ended a run, including errors outside a
    /// prompt.
    #[must_use]
    pub fn run_failure(&self) -> RunFailure {
        match self {
            Self::Turn(failure) => failure.failure(),
            Self::Protocol { source, .. } => {
                TurnFailure::from_protocol(source, "", RunFailureCertainty::PossiblyExecuted)
                    .failure()
            }
            Self::FrameTooLarge
            | Self::Json(_)
            | Self::Version(_)
            | Self::Unsupported(_)
            | Self::Spawn { .. }
            | Self::MissingPipe(_)
            | Self::Path(_)
            | Self::Io { .. }
            | Self::Environment(_)
            | Self::Unavailable(_)
            | Self::Selection(_)
            | Self::InvalidOption(_) => RunFailure {
                reason: RunFailureReason::Invalid,
                certainty: RunFailureCertainty::NotDelivered,
                retry_at: None,
            },
            Self::Cancelled => RunFailure {
                reason: RunFailureReason::Refused,
                certainty: RunFailureCertainty::NotDelivered,
                retry_at: None,
            },
            Self::Closed(_) | Self::CancelTimeout | Self::Publish(_) | Self::Timeout(_) => {
                RunFailure {
                    reason: RunFailureReason::HarnessLost,
                    certainty: RunFailureCertainty::PossiblyExecuted,
                    retry_at: None,
                }
            }
        }
    }

    /// Classifies an ACP error during session setup.
    ///
    /// A spawn failure with a permanent OS cause is an invalid option rather
    /// than a transient spawn failure.
    #[must_use]
    pub fn setup_failure_reason(&self) -> viz_protocol::SetupFailureReason {
        use std::io::ErrorKind;

        use viz_protocol::SetupFailureReason;

        match self {
            Self::Spawn { source, .. }
                if matches!(
                    source.kind(),
                    ErrorKind::NotFound | ErrorKind::PermissionDenied | ErrorKind::InvalidInput
                ) =>
            {
                SetupFailureReason::InvalidOption
            }
            Self::Spawn { .. } | Self::Closed(_) => SetupFailureReason::Spawn,
            Self::Timeout(_) => SetupFailureReason::Timeout,
            Self::Unsupported(_) | Self::Version(_) => SetupFailureReason::Unsupported,
            Self::InvalidOption(_) | Self::Selection(_) => SetupFailureReason::InvalidOption,
            other if other.run_failure().reason == RunFailureReason::Auth => {
                SetupFailureReason::Auth
            }
            Self::MissingPipe(_)
            | Self::Protocol { .. }
            | Self::FrameTooLarge
            | Self::Json(_)
            | Self::Path(_)
            | Self::Io { .. }
            | Self::Environment(_)
            | Self::Unavailable(_)
            | Self::Cancelled
            | Self::Turn(_)
            | Self::CancelTimeout
            | Self::Publish(_) => SetupFailureReason::Unknown,
        }
    }
}

/// Free-function form of [`Error::run_failure`].
#[must_use]
pub fn run_failure(error: &Error) -> RunFailure {
    error.run_failure()
}

/// The categories `claude-agent-acp` reports. Codex-only categories are
/// deliberately absent, so another adapter's field cannot be read as Claude's.
fn claude_kind(kind: &str) -> Option<RunFailureReason> {
    Some(match kind {
        "rate_limit" => RunFailureReason::RateLimited,
        "billing_error" => RunFailureReason::QuotaExhausted,
        "authentication_failed"
        | "oauth_org_not_allowed"
        | "verification_required"
        | "cloud_credential_error" => RunFailureReason::Auth,
        "account_on_hold" => RunFailureReason::Policy,
        "max_output_tokens" => RunFailureReason::ContextExhausted,
        "invalid_request" | "model_not_found" => RunFailureReason::Invalid,
        "overloaded" | "server_error" | "unknown" => RunFailureReason::Transient,
        _ => return None,
    })
}

/// The string categories `codex-acp` reports.
fn codex_string_kind(kind: &str) -> Option<RunFailureReason> {
    Some(match kind {
        "contextWindowExceeded" => RunFailureReason::ContextExhausted,
        "sessionBudgetExceeded" | "usageLimitExceeded" => RunFailureReason::QuotaExhausted,
        "rateLimitExceeded" => RunFailureReason::RateLimited,
        "flexUnavailable"
        | "serverOverloaded"
        | "internalServerError"
        | "httpConnectionFailed"
        | "responseStreamConnectionFailed"
        | "responseStreamDisconnected"
        | "responseTooManyFailedAttempts"
        | "other" => RunFailureReason::Transient,
        "cyberPolicy" | "misalignmentPolicyViolation" | "tooManyDenials" | "sandboxError" => {
            RunFailureReason::Policy
        }
        "unauthorized" => RunFailureReason::Auth,
        "activeTurnNotSteerable" | "badRequest" | "threadRollbackFailed" => {
            RunFailureReason::Invalid
        }
        _ => return None,
    })
}

/// The object categories `codex-acp` reports with an HTTP status. Validate the
/// category before the status, so an unknown key with `429` falls through.
fn codex_object_kind(kind: &str) -> Option<RunFailureReason> {
    Some(match kind {
        "httpConnectionFailed"
        | "responseStreamConnectionFailed"
        | "responseStreamDisconnected"
        | "responseTooManyFailedAttempts" => RunFailureReason::Transient,
        "activeTurnNotSteerable" => RunFailureReason::Invalid,
        _ => return None,
    })
}

fn error_detail(data: &Value) -> Option<&str> {
    data.as_str()
        .or_else(|| data.get("message").and_then(Value::as_str))
        .or_else(|| data.get("additionalDetails").and_then(Value::as_str))
        .or_else(|| data.get("details").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
}

/// Converts the adapter's Unix-seconds reset timestamp to Unix milliseconds.
fn epoch_ms(value: &Value) -> Option<i64> {
    value.as_i64()?.checked_mul(1_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(code: i32, message: &str, data: Value) -> agent_client_protocol::Error {
        let mut error = agent_client_protocol::Error::new(ErrorCode::new(code), message);
        error.data = Some(data);
        error
    }

    fn failure(
        code: i32,
        message: &str,
        data: Value,
        certainty: RunFailureCertainty,
    ) -> TurnFailure {
        TurnFailure::from_protocol(&source(code, message, data), "", certainty)
    }

    #[test]
    fn classifies_claude_rate_limit_with_reset() {
        let failure = failure(
            -32603,
            "Internal error: turn failed: 429 rate limit",
            serde_json::json!({
                "errorKind": "rate_limit",
                "rateLimit": { "resetsAt": 1_700_000_000 },
            }),
            RunFailureCertainty::PossiblyExecuted,
        );
        assert_eq!(failure.reason, RunFailureReason::RateLimited);
        assert_eq!(failure.certainty, RunFailureCertainty::PossiblyExecuted);
        assert_eq!(failure.retry_at, Some(1_700_000_000_000));
        assert!(failure.detail.contains("429"));
    }

    #[test]
    fn classifies_claude_auth_before_text_heuristics() {
        let failure = failure(
            -32000,
            "Authentication required",
            serde_json::json!({ "errorKind": "authentication_failed" }),
            RunFailureCertainty::PossiblyExecuted,
        );
        assert_eq!(failure.reason, RunFailureReason::Auth);
        assert_eq!(failure.certainty, RunFailureCertainty::PossiblyExecuted);
    }

    #[test]
    fn classifies_codex_string_categories() {
        for (kind, reason) in [
            ("contextWindowExceeded", RunFailureReason::ContextExhausted),
            ("sessionBudgetExceeded", RunFailureReason::QuotaExhausted),
            ("usageLimitExceeded", RunFailureReason::QuotaExhausted),
            ("rateLimitExceeded", RunFailureReason::RateLimited),
            ("serverOverloaded", RunFailureReason::Transient),
            ("cyberPolicy", RunFailureReason::Policy),
            ("unauthorized", RunFailureReason::Auth),
            ("badRequest", RunFailureReason::Invalid),
        ] {
            let classified = failure(
                -32603,
                "turn failed",
                serde_json::json!({ "codexErrorInfo": kind, "message": "provider detail" }),
                RunFailureCertainty::PossiblyExecuted,
            );
            assert_eq!(classified.reason, reason, "{kind}");
            assert!(classified.detail.contains("provider detail"), "{kind}");
        }
    }

    #[test]
    fn classifies_codex_structured_transport_failures() {
        let classified = failure(
            -32603,
            "turn failed",
            serde_json::json!({
                "codexErrorInfo": { "httpConnectionFailed": { "httpStatusCode": 429 } },
            }),
            RunFailureCertainty::PossiblyExecuted,
        );
        assert_eq!(classified.reason, RunFailureReason::RateLimited);

        let classified = failure(
            -32603,
            "turn failed",
            serde_json::json!({
                "codexErrorInfo": { "responseStreamDisconnected": {} },
            }),
            RunFailureCertainty::PossiblyExecuted,
        );
        assert_eq!(classified.reason, RunFailureReason::Transient);
    }

    #[test]
    fn unknown_codex_object_category_does_not_use_http_status() {
        assert!(
            TurnFailure::from_provider(
                &serde_json::json!({
                    "codexErrorInfo": { "unknownCategory": { "httpStatusCode": 429 } },
                }),
                "",
                RunFailureCertainty::PossiblyExecuted,
            )
            .is_none()
        );
    }

    #[test]
    fn provider_categories_do_not_cross_match() {
        for data in [
            serde_json::json!({ "errorKind": "badRequest" }),
            serde_json::json!({ "errorKind": "rateLimitExceeded" }),
            serde_json::json!({ "codexErrorInfo": "rate_limit" }),
            serde_json::json!({ "codexErrorInfo": "invalid_request" }),
        ] {
            assert!(
                TurnFailure::from_provider(&data, "", RunFailureCertainty::PossiblyExecuted)
                    .is_none(),
                "{data}"
            );
        }
    }

    #[test]
    fn falls_back_to_usage_limit_text() {
        let failure = failure(
            -32603,
            "Internal error: You've hit your 5-hour limit · try again at 3pm",
            Value::Null,
            RunFailureCertainty::PossiblyExecuted,
        );
        assert_eq!(failure.reason, RunFailureReason::RateLimited);
        assert!(failure.detail.contains("try again at 3pm"));
    }

    #[test]
    fn queued_protocol_failure_is_possibly_executed() {
        let error = Error::protocol(
            "session/prompt",
            source(-32603, "Internal error", Value::Null),
        );
        let Error::Turn(failure) = error.classify("", PromptProgress::Queued) else {
            panic!("a protocol failure must become a turn failure");
        };
        assert_eq!(failure.reason, RunFailureReason::Transient);
        assert_eq!(failure.certainty, RunFailureCertainty::PossiblyExecuted);
        assert!(failure.detail.contains("without further details"));
    }

    #[test]
    fn unqueued_protocol_failure_is_not_delivered() {
        let error = Error::protocol(
            "session/prompt",
            source(-32603, "Internal error", Value::Null),
        );
        let Error::Turn(failure) = error.classify("", PromptProgress::Unqueued) else {
            panic!("a protocol failure must become a turn failure");
        };
        assert_eq!(failure.reason, RunFailureReason::Transient);
        assert_eq!(failure.certainty, RunFailureCertainty::NotDelivered);
    }
}
