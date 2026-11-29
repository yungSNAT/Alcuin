//! The answer wait's stop notices: connection, usage-limit and challenge notices end it at once.
use super::*;
use crate::cdp::fake::{Reply, peer};
use std::sync::{Arc, Mutex};

const SHORT: Duration = Duration::from_secs(1);

/// The stop `answer_stop` finds when the page shows `notices`, with the lines it logs.
async fn stop_for(notices: Value, blockers: bool) -> (Option<anyhow::Error>, Vec<String>) {
    let (cdp, _peer) = peer(SHORT, move |_| Reply::value(notices.clone())).await;
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    let log = move |line: &str| sink.lock().unwrap().push(line.to_owned());
    let stop = answer_stop(
        &cdp,
        "the assistant",
        blockers,
        SHORT,
        &CancellationToken::new(),
        &log,
    )
    .await;
    let lines = lines.lock().unwrap().clone();
    (stop, lines)
}

fn notice(text: &str) -> Value {
    json!([{"text":text,"source":"selector","role":"alert","ariaLive":null,"selector":"[role=\"alert\"]"}])
}

#[tokio::test]
async fn usage_limit_and_challenge_notices_stop_the_wait_with_their_own_error() {
    for (text, limit) in [
        ("usage_limit_reached", true),
        (
            "You've reached your usage limit for GPT-6 Pro. Try again later.",
            true,
        ),
        ("Too many requests. Please wait a few minutes.", true),
        ("captcha_required", false),
        ("Complete the CAPTCHA to continue.", false),
        ("Please verify you are human", false),
    ] {
        let (stop, lines) = stop_for(notice(text), true).await;
        let stop = stop.unwrap_or_else(|| panic!("no stop for {text}"));
        let blocked = stop
            .downcast_ref::<Blocked>()
            .unwrap_or_else(|| panic!("untyped stop for {text}: {stop:#}"));
        assert_eq!(matches!(blocked, Blocked::Limit(_)), limit, "{text}");
        let (kind, label, advice) = if limit {
            ("rate_limit", "rate-limit", "Retry once the limit resets.")
        } else {
            (
                "auth_or_challenge",
                "authentication/challenge",
                "Complete the check in the open browser, then rerun.",
            )
        };
        let message = stop.to_string();
        assert!(message.contains(advice), "{message}");
        assert!(
            message.ends_with(&format!(
                "ChatGPT displayed a {label} warning while waiting for the assistant: {text}"
            )),
            "{message}"
        );
        assert!(
            stop.downcast_ref::<crate::browser_provider::Failure>()
                .is_none()
        );
        assert_eq!(
            lines,
            [format!(
                "[browser] ChatGPT UI warning detected ({kind}): {text}"
            )]
        );
    }
}

#[tokio::test]
async fn a_challenge_message_says_alcuin_never_passes_it() {
    let (stop, _) = stop_for(notice("captcha_required"), true).await;
    assert!(
        stop.unwrap()
            .to_string()
            .starts_with("ChatGPT asked for a bot or sign-in check, which Alcuin never passes;")
    );
}

#[tokio::test]
async fn the_connection_notice_wins_and_keeps_its_typed_generation_failure() {
    let notices = json!([{"text":"Usage limit reached."},{"text":"No response from ChatGPT. Check your connection. Retry"}]);
    for blockers in [true, false] {
        let (stop, _) = stop_for(notices.clone(), blockers).await;
        let stop = stop.unwrap();
        assert!(matches!(
            stop.downcast_ref::<crate::browser_provider::Failure>(),
            Some(crate::browser_provider::Failure::GenerationFailed)
        ));
        assert_eq!(
            stop.to_string(),
            "ChatGPT displayed a temporary-unavailable warning while waiting for the assistant: No response from ChatGPT. Check your connection. Retry"
        );
    }
}

#[tokio::test]
async fn a_blocker_waits_for_the_deadline_when_a_fallback_may_take_the_turn() {
    let (stop, lines) = stop_for(notice("usage_limit_reached"), false).await;
    assert!(stop.is_none());
    assert!(lines.is_empty());
}

#[tokio::test]
async fn other_notices_and_no_notice_leave_the_wait_running() {
    for notices in [
        json!([]),
        notice("Something went wrong. Try again later."),
        notice("Saved to memory"),
    ] {
        let (stop, lines) = stop_for(notices.clone(), true).await;
        assert!(stop.is_none(), "{notices}");
        assert!(lines.is_empty(), "{notices}");
    }
}

#[tokio::test]
async fn a_later_blocker_behind_a_temporary_notice_still_stops() {
    let notices = json!([{"text":"Something went wrong."},{"text":"captcha_required"}]);
    let (stop, _) = stop_for(notices, true).await;
    assert!(matches!(
        stop.unwrap().downcast_ref::<Blocked>(),
        Some(Blocked::Challenge(_))
    ));
}

#[tokio::test]
async fn a_failed_page_read_finds_no_stop() {
    let (cdp, _peer) = peer(SHORT, |_| Reply::Error("PUBLIC read refused".into())).await;
    let stop = answer_stop(
        &cdp,
        "the assistant",
        true,
        SHORT,
        &CancellationToken::new(),
        &|_| {},
    )
    .await;
    assert!(stop.is_none());
}
