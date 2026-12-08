//! Non-destructive remote Chrome attachment, CDP identity verification, and formatting for
//! `browser-health`. Attaches to a configured remote endpoint, verifies Chromium CDP identity
//! (not profile authentication), and inspects a temporary tab without closing the browser.
use crate::{
    browser_chrome::{AttachmentEndpoint, ChromeConnection},
    cdp::{self, Cdp},
    policy,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub(super) struct RemoteChromeUnreachable(pub(super) String);
impl std::fmt::Display for RemoteChromeUnreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Remote Chrome endpoint is unreachable: {}", self.0)
    }
}
impl std::error::Error for RemoteChromeUnreachable {}

pub(super) enum RemoteConnectOutcome {
    Verified(ChromeConnection),
    Unverified(Option<ChromeConnection>),
    Unreachable(ChromeConnection, String),
    Cancelled(ChromeConnection, String),
}

pub(super) enum IdentityCheck {
    Verified,
    Unverified,
    Unreachable(String),
    Cancelled(String),
}

fn is_chromium_product(product: &str) -> bool {
    ["Chrome/", "Chromium/", "HeadlessChrome/", "Edg/", "Brave/"]
        .iter()
        .any(|prefix| {
            product
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit))
        })
}

fn is_protocol_version(value: &str) -> bool {
    value.split_once('.').is_some_and(|(major, minor)| {
        !major.is_empty()
            && !minor.is_empty()
            && major.bytes().all(|b| b.is_ascii_digit())
            && minor.bytes().all(|b| b.is_ascii_digit())
    })
}

pub(super) fn classify_cdp_error(
    error: anyhow::Error,
    external_cancel: &CancellationToken,
) -> IdentityCheck {
    let text = format!("{error:#}");
    if external_cancel.is_cancelled() {
        return IdentityCheck::Cancelled(text);
    }
    if text.contains("was refused by the endpoint.") || text.contains("did not return a result") {
        IdentityCheck::Unverified
    } else {
        IdentityCheck::Unreachable(text)
    }
}

async fn verify_remote_identity(
    browser: &Cdp,
    expected_product: &str,
    expected_protocol: &str,
    deadline: Instant,
    cancel: &CancellationToken,
    external_cancel: &CancellationToken,
) -> IdentityCheck {
    let version = match browser
        .call(
            "Browser.getVersion",
            json!({}),
            deadline.saturating_duration_since(Instant::now()),
            cancel,
        )
        .await
    {
        Ok(value) => value,
        Err(error) => return classify_cdp_error(error, external_cancel),
    };
    let Some(product) = version["product"]
        .as_str()
        .filter(|s| is_chromium_product(s))
    else {
        return IdentityCheck::Unverified;
    };
    let Some(protocol) = version["protocolVersion"]
        .as_str()
        .filter(|s| is_protocol_version(s))
    else {
        return IdentityCheck::Unverified;
    };
    if expected_product != product || expected_protocol != protocol {
        return IdentityCheck::Unverified;
    }
    let info = match browser
        .call(
            "SystemInfo.getProcessInfo",
            json!({}),
            deadline.saturating_duration_since(Instant::now()),
            cancel,
        )
        .await
    {
        Ok(value) => value,
        Err(error) => return classify_cdp_error(error, external_cancel),
    };
    let Some(rows) = info["processInfo"].as_array() else {
        return IdentityCheck::Unverified;
    };
    if !rows.iter().all(|row| {
        row["type"].is_string()
            && row["id"]
                .as_u64()
                .is_some_and(|id| id > 0 && id <= u32::MAX as u64)
    }) {
        return IdentityCheck::Unverified;
    }
    let mut browsers = rows.iter().filter(|row| row["type"] == "browser");
    if matches!((browsers.next(), browsers.next()), (Some(_), None)) {
        IdentityCheck::Verified
    } else {
        IdentityCheck::Unverified
    }
}

/// Attaches non-destructively to a configured `remoteChrome` endpoint without launching a local
/// browser or invoking `remoteChromeLauncher`. Always fetches `/json/version` to cross-check
/// `Browser` and `Protocol-Version` against live CDP `Browser.getVersion`.
pub(super) async fn connect_remote(
    input: &Value,
    remote: &serde_json::Map<String, Value>,
    timeout: Duration,
    cancel: &CancellationToken,
    external_cancel: &CancellationToken,
) -> Result<RemoteConnectOutcome> {
    let deadline = Instant::now() + timeout;
    let host = remote
        .get("host")
        .and_then(Value::as_str)
        .map(policy::trim)
        .filter(|s| !s.is_empty())
        .context("Remote CDP host is required")?;
    ensure!(
        !host.contains(['/', '\\', '?', '#', '@', ' ']),
        "Remote CDP host is invalid"
    );
    let port = remote
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|n| u16::try_from(n).ok())
        .filter(|n| *n > 0)
        .context("Remote CDP port is required")?;
    let explicit_endpoint = if let Some(ws) = input["remoteChromeBrowserWSEndpoint"]
        .as_str()
        .map(policy::trim)
        .filter(|s| !s.is_empty())
    {
        let endpoint = AttachmentEndpoint {
            host: host.into(),
            port,
            browser_ws_endpoint: ws.into(),
        };
        endpoint.validate()?;
        Some(endpoint)
    } else {
        None
    };
    let base = if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    };
    let raw = cdp::endpoint_json(
        &base,
        "/json/version",
        deadline.saturating_duration_since(Instant::now()),
        cancel,
    )
    .await
    .map_err(|error| anyhow::Error::new(RemoteChromeUnreachable(format!("{error:#}"))))?;
    let (Some(expected_product), Some(expected_protocol)) = (
        raw["Browser"].as_str().filter(|s| is_chromium_product(s)),
        raw["Protocol-Version"]
            .as_str()
            .filter(|s| is_protocol_version(s)),
    ) else {
        return Ok(RemoteConnectOutcome::Unverified(None));
    };
    let endpoint = match explicit_endpoint {
        Some(endpoint) => endpoint,
        None => {
            let endpoint = AttachmentEndpoint {
                host: host.into(),
                port,
                browser_ws_endpoint: raw["webSocketDebuggerUrl"]
                    .as_str()
                    .context("Browser version has no browser WebSocket endpoint")?
                    .into(),
            };
            endpoint.validate()?;
            endpoint
        }
    };
    let chrome = ChromeConnection::attach(
        endpoint,
        deadline.saturating_duration_since(Instant::now()),
        cancel,
    )
    .await
    .map_err(|error| anyhow::Error::new(RemoteChromeUnreachable(format!("{error:#}"))))?;
    match verify_remote_identity(
        &chrome.browser,
        expected_product,
        expected_protocol,
        deadline,
        cancel,
        external_cancel,
    )
    .await
    {
        IdentityCheck::Verified => Ok(RemoteConnectOutcome::Verified(chrome)),
        IdentityCheck::Unverified => Ok(RemoteConnectOutcome::Unverified(Some(chrome))),
        IdentityCheck::Unreachable(detail) => Ok(RemoteConnectOutcome::Unreachable(chrome, detail)),
        IdentityCheck::Cancelled(detail) => Ok(RemoteConnectOutcome::Cancelled(chrome, detail)),
    }
}

pub(super) fn nonempty(value: &Value) -> Value {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .map_or(Value::Null, |s| json!(s))
}

pub(super) fn model(value: &Value) -> Value {
    let label = value["label"]
        .as_str()
        .map(policy::trim)
        .filter(|s| !s.is_empty())
        .map_or(Value::Null, |s| json!(s));
    let owner = nonempty(&value["ownerKey"]);
    let count = value["checkedCount"].as_f64().unwrap_or(0.0);
    let status = if matches!(value["status"].as_str(), Some("pending" | "button-missing")) {
        "pending"
    } else if value["status"] == "already-selected"
        && !label.is_null()
        && !owner.is_null()
        && count == 1.0
    {
        "observed"
    } else {
        "ambiguous"
    };
    json!({"status":status,"label":label,"ownerKey":owner,"checkedCount":count})
}

pub(super) fn version(value: &Value) -> Value {
    value
        .as_str()
        .filter(|s| is_protocol_version(s))
        .map_or(Value::Null, |s| json!(s))
}

pub(super) fn effort(value: &Value) -> Value {
    let mut status = value["status"]
        .as_str()
        .filter(|status| {
            matches!(
                *status,
                "ready"
                    | "pending"
                    | "capability_unavailable"
                    | "selection_unknown"
                    | "controls_broken"
            )
        })
        .unwrap_or("selection_unknown");
    let selected = value["selectedLevel"]
        .as_str()
        .filter(|s| {
            matches!(
                *s,
                "light" | "standard" | "extended" | "extra-high" | "pro" | "heavy"
            )
        })
        .map_or(Value::Null, |s| json!(s));
    let owner = nonempty(&value["ownerKey"]);
    let capability = nonempty(&value["capabilityKey"]);
    let basis = value["basis"].as_str().map_or(Value::Null, |s| json!(s));
    if status == "ready"
        && (owner.is_null()
            || selected.is_null()
            || !match basis.as_str() {
                Some("slider-label-and-index") => true,
                // Only the direct Power slider proves Pro.
                Some("checked-tier-row") => selected != "pro",
                _ => false,
            })
        || status == "capability_unavailable"
            && (owner.is_null()
                || capability.is_null()
                || !matches!(
                    basis.as_str(),
                    Some("slider-range" | "disabled-slider" | "disabled-tier-row")
                ))
    {
        status = "selection_unknown";
    }
    let variant = version(&value["variantCanonicalVersion"]);
    let kind = if !variant.is_null() {
        value["observedModelKind"]
            .as_str()
            .filter(|s| matches!(*s, "thinking" | "instant"))
            .map_or(Value::Null, |s| json!(s))
    } else {
        Value::Null
    };
    json!({"status":status,"selectedLevel":selected,"ownerKey":owner,"canonicalVersion":version(&value["canonicalVersion"]),"variantCanonicalVersion":variant,"observedModelKind":kind,"basis":basis,"capabilityKey":capability})
}

/// GPT-6's top Power step also checks the Pro model radio, so Pro counts only for level pro.
pub(super) fn latest(value: &Value, level: &str) -> bool {
    value["status"] == "observed"
        && match value["label"].as_str() {
            Some("GPT-6" | "Latest" | "最新" | "최신") => true,
            Some("Pro") => level == "pro",
            _ => false,
        }
}

pub fn format(result: &Value) -> String {
    let status = result["status"].as_str().unwrap_or("controls_broken");
    let reason = result["reason"].as_str();
    let summary = format!(
        "Browser health: {status}{}. Advisory snapshot; cleanup {}.",
        reason.map_or(String::new(), |s| format!(" ({s})")),
        if result["cleanupComplete"] == true {
            "confirmed"
        } else {
            "unconfirmed"
        }
    );
    let recovery = match (reason, status) {
        (Some("challenge_detected"), _) => {
            "A security challenge was detected while checking access. Inspect the dedicated browser profile, complete any visible verification manually, then rerun browser-health."
        }
        (Some("admission_deadline_exceeded"), _) => {
            "Health did not obtain browser admission before its deadline. Allow active work or cleanup to finish and retry. If this persists, inspect profile admission; contention is unconfirmed."
        }
        (Some("browser_identity_unverified"), _) => {
            "Browser identity or profile ownership could not be verified. Allow active work and cleanup to finish, then inspect the dedicated profile manually. Restart that profile only when safe, or use a new dedicated profile with manual sign-in. Rerun browser-health."
        }
        (Some("remote_chrome_unreachable"), _) => {
            "The configured remote Chrome endpoint could not be reached. Start or inspect the remote browser, then rerun browser-health."
        }
        (_, "sign_in_required") => {
            "Sign in manually in the dedicated browser profile, then rerun browser-health."
        }
        (_, "browser_missing") => {
            "Set --browser-chrome-path to an installed supported Chromium browser, then rerun browser-health."
        }
        (_, "throttled") => {
            "Allow the account limit to clear before retrying, and reduce concurrent consultations."
        }
        (_, "controls_broken") => {
            "Health could not verify the browser state. Inspect the local browser setup before retrying."
        }
        _ => "",
    };
    if recovery.is_empty() {
        summary
    } else {
        format!("{summary}\n{recovery}")
    }
}
