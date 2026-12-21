//! Rich error messages for remote execution failures (`Utils.grpcAwareErrorMessage` /
//! `executionStatusExceptionErrorMessage`): the status name, the localized message, and every
//! `google.rpc` error detail attached to the `ExecuteResponse` status.

use std::fmt::Write as _;
use zel_proto::reapi::{
    AnyMsg, BadRequest, DebugInfo, Duration, Help, LocalizedMessage, Message, PreconditionFailure,
    QuotaFailure, RequestInfo, ResourceInfo, RetryInfo, RpcStatus,
};

/// `Code.forNumber(code)` name in Title Case words (`FAILED_PRECONDITION` -> `Failed Precondition`).
fn status_name(code: i32) -> String {
    let name = match code {
        0 => "OK",
        1 => "CANCELLED",
        2 => "UNKNOWN",
        3 => "INVALID_ARGUMENT",
        4 => "DEADLINE_EXCEEDED",
        5 => "NOT_FOUND",
        6 => "ALREADY_EXISTS",
        7 => "PERMISSION_DENIED",
        8 => "RESOURCE_EXHAUSTED",
        9 => "FAILED_PRECONDITION",
        10 => "ABORTED",
        11 => "OUT_OF_RANGE",
        12 => "UNIMPLEMENTED",
        13 => "INTERNAL",
        14 => "UNAVAILABLE",
        15 => "DATA_LOSS",
        16 => "UNAUTHENTICATED",
        _ => "UNRECOGNIZED",
    };
    name.split('_')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `Durations.toString`: seconds with 0, 3, 6 or 9 fractional digits and an `s` suffix.
fn duration_message(d: &Duration) -> String {
    let (secs, nanos) = (d.seconds, d.nanos);
    let neg = secs < 0 || nanos < 0;
    let (secs, nanos) = (secs.unsigned_abs(), nanos.unsigned_abs());
    let sign = if neg { "-" } else { "" };
    if nanos == 0 {
        format!("{sign}{secs}s")
    } else if nanos % 1_000_000 == 0 {
        format!("{sign}{secs}.{:03}s", nanos / 1_000_000)
    } else if nanos % 1_000 == 0 {
        format!("{sign}{secs}.{:06}s", nanos / 1_000)
    } else {
        format!("{sign}{secs}.{nanos:09}s")
    }
}

fn is(any: &AnyMsg, name: &str) -> bool {
    any.type_url == name || any.type_url.ends_with(&format!("/{name}"))
}

fn detail_message(any: &AnyMsg) -> Result<String, String> {
    let bad = |e: zel_proto::DecodeError| e.to_string();
    if is(any, "google.rpc.RetryInfo") {
        let r = RetryInfo::decode(&any.value[..]).map_err(bad)?;
        return Ok(format!(
            "Retry delay recommendation of {}",
            duration_message(&r.retry_delay.unwrap_or_default())
        ));
    }
    if is(any, "google.rpc.DebugInfo") {
        let d = DebugInfo::decode(&any.value[..]).map_err(bad)?;
        let mut m = String::new();
        if !d.stack_entries.is_empty() {
            let _ = write!(
                m,
                "Debug Stack Information:\n  {}",
                d.stack_entries.join("\n  ")
            );
        }
        if !d.detail.is_empty() {
            if !d.stack_entries.is_empty() {
                m.push('\n');
            }
            let _ = write!(m, "Debug Details: {}", d.detail);
        }
        return Ok(m);
    }
    if is(any, "google.rpc.QuotaFailure") {
        let q = QuotaFailure::decode(&any.value[..]).map_err(bad)?;
        let mut m = String::from("Quota Failure");
        if !q.violations.is_empty() {
            m.push(':');
        }
        for v in &q.violations {
            let _ = write!(m, "\n    {}: {}", v.subject, v.description);
        }
        return Ok(m);
    }
    if is(any, "google.rpc.PreconditionFailure") {
        let p = PreconditionFailure::decode(&any.value[..]).map_err(bad)?;
        let mut m = String::from("Precondition Failure");
        if !p.violations.is_empty() {
            m.push(':');
        }
        for v in &p.violations {
            let _ = write!(m, "\n    ({}) {}: {}", v.r#type, v.subject, v.description);
        }
        return Ok(m);
    }
    if is(any, "google.rpc.BadRequest") {
        let b = BadRequest::decode(&any.value[..]).map_err(bad)?;
        let mut m = String::from("Bad Request");
        if !b.field_violations.is_empty() {
            m.push(':');
        }
        for v in &b.field_violations {
            let _ = write!(m, "\n    {}: {}", v.field, v.description);
        }
        return Ok(m);
    }
    if is(any, "google.rpc.RequestInfo") {
        let r = RequestInfo::decode(&any.value[..]).map_err(bad)?;
        return Ok(format!(
            "Request Info: {} => {}",
            r.request_id, r.serving_data
        ));
    }
    if is(any, "google.rpc.ResourceInfo") {
        let r = ResourceInfo::decode(&any.value[..]).map_err(bad)?;
        let mut m = format!(
            "Resource Info: {}: name='{}', owner='{}'",
            r.resource_type, r.resource_name, r.owner
        );
        if !r.description.is_empty() {
            let _ = write!(m, ", description: {}", r.description);
        }
        return Ok(m);
    }
    if is(any, "google.rpc.Help") {
        let h = Help::decode(&any.value[..]).map_err(bad)?;
        let mut m = String::from("Help");
        if !h.links.is_empty() {
            m.push(':');
        }
        for l in &h.links {
            let _ = write!(m, "\n    {}: {}", l.description, l.url);
        }
        return Ok(m);
    }
    Ok(format!("Unrecognized error detail: {}", any.type_url))
}

/// The JVM default locale as a language tag (`en_US.UTF-8` -> `en-US`), from the environment:
/// the first non-empty of `LC_ALL`, `LC_MESSAGES`, `LANG` decides, and the `C`/`POSIX` locales
/// (like an unset environment) map to `en-US`.
fn default_language_tag() -> String {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(v) = std::env::var(var) {
            if v.is_empty() {
                continue;
            }
            let base = v.split(['.', '@']).next().unwrap_or("");
            if base.is_empty() || base == "C" || base == "POSIX" {
                break;
            }
            return base.replace('_', "-");
        }
    }
    "en-US".to_string()
}

fn localized_status_message(status: &RpcStatus, language_tag: &str) -> String {
    for any in &status.details {
        if is(any, "google.rpc.LocalizedMessage") {
            if let Ok(m) = LocalizedMessage::decode(&any.value[..]) {
                if m.locale == language_tag {
                    return m.message;
                }
            }
        }
    }
    status.message.clone()
}

/// Formats a failed `ExecuteResponse.status` like Bazel's `executionStatusExceptionErrorMessage`,
/// prefixed with `Remote Execution Failure:`.
pub fn format_execution_status(status: &RpcStatus) -> String {
    format_execution_status_for_locale(status, &default_language_tag())
}

pub(crate) fn format_execution_status_for_locale(status: &RpcStatus, language_tag: &str) -> String {
    let mut out = format!(
        "Remote Execution Failure:\n{}: {}\n",
        status_name(status.code),
        localized_status_message(status, language_tag)
    );
    for any in &status.details {
        match detail_message(any) {
            Ok(m) => {
                let _ = writeln!(out, "  {m}");
            }
            Err(e) => {
                return format!(
                    "Error occurred attempting to format an error message for {}: {e}",
                    status_name(status.code)
                )
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_proto::reapi::{FieldViolation, HelpLink, PreconditionViolation, QuotaViolation};

    fn any<M: Message>(name: &str, m: &M) -> AnyMsg {
        AnyMsg {
            type_url: format!("type.googleapis.com/{name}"),
            value: m.encode_to_vec(),
        }
    }

    #[test]
    fn formats_status_name_localized_message_and_all_detail_types() {
        let status = RpcStatus {
            code: 9,
            message: "plain".into(),
            details: vec![
                any(
                    "google.rpc.LocalizedMessage",
                    &LocalizedMessage {
                        locale: "de".into(),
                        message: "deutsch".into(),
                    },
                ),
                any(
                    "google.rpc.PreconditionFailure",
                    &PreconditionFailure {
                        violations: vec![PreconditionViolation {
                            r#type: "MISSING".into(),
                            subject: "blobs/ab/1".into(),
                            description: "gone".into(),
                        }],
                    },
                ),
                any(
                    "google.rpc.QuotaFailure",
                    &QuotaFailure {
                        violations: vec![QuotaViolation {
                            subject: "user:x".into(),
                            description: "too many".into(),
                        }],
                    },
                ),
                any(
                    "google.rpc.BadRequest",
                    &BadRequest {
                        field_violations: vec![FieldViolation {
                            field: "f".into(),
                            description: "bad".into(),
                        }],
                    },
                ),
                any(
                    "google.rpc.Help",
                    &Help {
                        links: vec![HelpLink {
                            description: "docs".into(),
                            url: "https://x".into(),
                        }],
                    },
                ),
                any(
                    "google.rpc.RetryInfo",
                    &RetryInfo {
                        retry_delay: Some(Duration {
                            seconds: 1,
                            nanos: 500_000_000,
                        }),
                    },
                ),
                AnyMsg {
                    type_url: "type.googleapis.com/foo.Bar".into(),
                    value: vec![],
                },
            ],
        };
        let en = format_execution_status_for_locale(&status, "en");
        assert_eq!(
            en,
            "Remote Execution Failure:\nFailed Precondition: plain\n  \
             Unrecognized error detail: type.googleapis.com/google.rpc.LocalizedMessage\n  \
             Precondition Failure:\n    (MISSING) blobs/ab/1: gone\n  \
             Quota Failure:\n    user:x: too many\n  \
             Bad Request:\n    f: bad\n  \
             Help:\n    docs: https://x\n  \
             Retry delay recommendation of 1.500s\n  \
             Unrecognized error detail: type.googleapis.com/foo.Bar\n"
        );
        assert!(format_execution_status_for_locale(&status, "de")
            .contains("Failed Precondition: deutsch\n"));
    }
}
