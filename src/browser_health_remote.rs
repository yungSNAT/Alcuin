//! Read-only remote Chrome attachment, identity verification, and formatting for `browser-health`.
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

fn is_chromium_product(product: &str) -> bool {
    ["Chrome/", "Chromium/", "HeadlessChrome/", "Edg/", "Brave/"]
        .iter()
        .any(|prefix| product.starts_with(prefix))
}

async fn verify_remote_identity(
    browser: &Cdp,
    expected_product: Option<&str>,
    expected_protocol: Option<&str>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<bool> {
    let version = browser
        .call("Browser.getVersion", json!({}), timeout, cancel)
        .await?;
    let Some(product) = version["product"]
        .as_str()
        .filter(|s| is_chromium_product(s))
    else {
        return Ok(false);
    };
    let Some(protocol) = version["protocolVersion"]
        .as_str()
        .filter(|s| !policy::trim(s).is_empty())
    else {
        return Ok(false);
    };
    if expected_product.is_some_and(|expected| expected != product)
        || expected_protocol.is_some_and(|expected| expected != protocol)
    {
        return Ok(false);
    }
    let info = browser
        .call("SystemInfo.getProcessInfo", json!({}), timeout, cancel)
        .await?;
    let Some(rows) = info["processInfo"].as_array() else {
        return Ok(false);
    };
    if !rows.iter().all(|row| {
        row["type"].is_string()
            && row["id"]
                .as_u64()
                .is_some_and(|id| id > 0 && id <= u32::MAX as u64)
    }) {
        return Ok(false);
    }
    let mut browsers = rows.iter().filter(|row| row["type"] == "browser");
    Ok(matches!(
        (browsers.next(), browsers.next()),
        (Some(_), None)
    ))
}

/// Connects read-only to a configured `remoteChrome` endpoint without launching a local browser
/// or invoking `remoteChromeLauncher`.
pub(super) async fn connect_remote(
    input: &Value,
    remote: &serde_json::Map<String, Value>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(ChromeConnection, bool)> {
    let started = Instant::now();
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
    let (endpoint, expected_product, expected_protocol) = if let Some(ws) =
        input["remoteChromeBrowserWSEndpoint"]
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
        (endpoint, None, None)
    } else {
        let base = if host.contains(':') && !host.starts_with('[') {
            format!("http://[{host}]:{port}")
        } else {
            format!("http://{host}:{port}")
        };
        let raw = cdp::endpoint_json(&base, "/json/version", timeout, cancel)
            .await
            .map_err(|error| anyhow::Error::new(RemoteChromeUnreachable(format!("{error:#}"))))?;
        let endpoint = AttachmentEndpoint {
            host: host.into(),
            port,
            browser_ws_endpoint: raw["webSocketDebuggerUrl"]
                .as_str()
                .context("Browser version has no browser WebSocket endpoint")?
                .into(),
        };
        endpoint.validate()?;
        (
            endpoint,
            raw["Browser"].as_str().map(str::to_owned),
            raw["Protocol-Version"].as_str().map(str::to_owned),
        )
    };
    let chrome =
        ChromeConnection::attach(endpoint, timeout.saturating_sub(started.elapsed()), cancel)
            .await
            .map_err(|error| anyhow::Error::new(RemoteChromeUnreachable(format!("{error:#}"))))?;
    let verified = verify_remote_identity(
        &chrome.browser,
        expected_product.as_deref(),
        expected_protocol.as_deref(),
        timeout.saturating_sub(started.elapsed()),
        cancel,
    )
    .await
    .unwrap_or(false);
    Ok((chrome, verified))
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
        .filter(|s| {
            s.split_once('.').is_some_and(|(left, right)| {
                !left.is_empty()
                    && !right.is_empty()
                    && left.bytes().all(|b| b.is_ascii_digit())
                    && right.bytes().all(|b| b.is_ascii_digit())
            })
        })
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
