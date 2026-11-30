//! The answer wait's stop notices: the connection notice ends it at once; a usage-limit or
//! challenge notice ends it only once it has stayed up on an idle page with no answer.
use super::*;
use crate::cdp::fake::{Reply, peer};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

const SHORT: Duration = Duration::from_secs(1);
const SESSION: &str = "PUBLIC-session";

/// No answer yet, no stop button, no thinking: the page a refused turn leaves.
fn idle() -> Value {
    json!({"pending":true,"stopExists":false,"strongThinkingActive":false})
}

fn watch(window: Duration, headless: bool) -> BlockerWatch {
    BlockerWatch {
        session: SESSION.to_owned(),
        headless,
        recovery: false,
        window,
        since: None,
    }
}

struct Seen {
    stop: Option<anyhow::Error>,
    lines: Vec<String>,
    reads: usize,
}

/// The stop `answer_stop` finds when the page shows `notices` beside `observed`.
async fn stop_for(notices: Value, observed: &Value, watch: Option<&mut BlockerWatch>) -> Seen {
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let (cdp, _peer) = peer(SHORT, move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        Reply::value(notices.clone())
    })
    .await;
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    let log = move |line: &str| sink.lock().unwrap().push(line.to_owned());
    let stop = answer_stop(
        &cdp,
        observed,
        watch,
        SHORT,
        &CancellationToken::new(),
        &log,
    )
    .await;
    let lines = lines.lock().unwrap().clone();
    Seen {
        stop,
        lines,
        reads: reads.load(Ordering::SeqCst),
    }
}

fn notice(text: &str) -> Value {
    json!([{"text":text,"source":"selector","role":"alert","ariaLive":null,"selector":"[role=\"alert\"]"}])
}

#[tokio::test]
async fn usage_limit_and_challenge_notices_stop_an_idle_page_with_what_was_seen() {
    for (text, limit) in [
        ("usage_limit_reached", true),
        (
            "You've reached your usage limit for GPT-6 Pro. Try again later.",
            true,
        ),
        ("Too many requests. Please wait a few minutes.", true),
        // 'Try again later' classes these as temporary; their words still stop.
        (
            "You've reached your message limit. Please try again later.",
            true,
        ),
        ("You've hit the Plus plan limit for GPT-5.", true),
        ("Unusual activity detected. Try again later.", false),
        ("captcha_required", false),
        ("Complete the CAPTCHA to continue.", false),
        ("Please verify you are human", false),
    ] {
        let mut watch = watch(Duration::ZERO, false);
        let seen = stop_for(notice(text), &idle(), Some(&mut watch)).await;
        let stop = seen.stop.unwrap_or_else(|| panic!("no stop for {text}"));
        let (opening, kind, label, advice) = if limit {
            (
                "ChatGPT showed a usage or rate limit notice before any answer;",
                "rate_limit",
                "rate-limit",
                "Once the limit resets, read this turn with `alcuin session PUBLIC-session --live` before sending again.",
            )
        } else {
            (
                "ChatGPT showed a bot or sign-in check before any answer, which Alcuin never passes;",
                "auth_or_challenge",
                "authentication/challenge",
                "Complete the check in the browser this run used, then read this turn with `alcuin session PUBLIC-session --live`; rerun only if it shows no answer.",
            )
        };
        let message = stop.to_string();
        assert!(message.starts_with(opening), "{message}");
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
            seen.lines,
            [format!(
                "[browser] ChatGPT UI warning detected ({kind}): {text}"
            )]
        );
    }
}

#[tokio::test]
async fn a_recovery_read_stopped_by_a_limit_says_it_found_no_answer() {
    let mut watch = watch(Duration::ZERO, false);
    watch.recovery = true;
    let seen = stop_for(notice("usage_limit_reached"), &idle(), Some(&mut watch)).await;
    let message = seen.stop.unwrap().to_string();
    assert!(
        message.starts_with("ChatGPT showed a usage or rate limit notice before any answer; stopped without waiting for the answer deadline. This read found no answer; send again once the limit resets."),
        "{message}"
    );
    assert!(!message.contains("--live"), "{message}");
}

#[tokio::test]
async fn a_headless_challenge_reads_the_turn_before_any_rerun() {
    let mut watch = watch(Duration::ZERO, true);
    let seen = stop_for(notice("captcha_required"), &idle(), Some(&mut watch)).await;
    let message = seen.stop.unwrap().to_string();
    assert!(
        message.contains("A headless browser cannot show the check: read this turn with `alcuin session PUBLIC-session --live` first, and rerun without --browser-headless only if it shows no answer."),
        "{message}"
    );
    assert!(!message.contains("Complete the check"), "{message}");
}

#[tokio::test]
async fn a_notice_beside_a_page_still_working_never_stops_it() {
    for observed in [
        json!({"pending":true,"stopExists":true,"strongThinkingActive":true}),
        json!({"pending":true,"stopExists":true,"strongThinkingActive":false}),
        json!({"pending":true,"stopExists":false,"strongThinkingActive":true}),
        json!({"pending":true}),
    ] {
        let mut watch = watch(Duration::ZERO, false);
        watch.since = Some(Instant::now());
        let seen = stop_for(
            notice("Too many requests. Please wait a few minutes."),
            &observed,
            Some(&mut watch),
        )
        .await;
        assert!(seen.stop.is_none(), "{observed}");
        assert!(seen.lines.is_empty(), "{observed}");
        assert!(watch.since.is_none(), "{observed}");
    }
}

#[tokio::test]
async fn a_notice_stops_only_once_it_has_stayed_up_for_the_window() {
    let window = Duration::from_secs(3600);
    let limit = notice("usage_limit_reached");
    let mut watch = watch(window, false);
    let seen = stop_for(limit.clone(), &idle(), Some(&mut watch)).await;
    assert!(seen.stop.is_none() && seen.lines.is_empty());
    let first = watch.since.expect("the first sighting starts the window");
    let seen = stop_for(limit.clone(), &idle(), Some(&mut watch)).await;
    assert!(seen.stop.is_none());
    assert_eq!(
        watch.since,
        Some(first),
        "a second sighting keeps the start"
    );
    // Any poll without the notice on an idle page restarts the window.
    for (notices, observed) in [
        (json!([]), idle()),
        (notice("Saved to memory"), idle()),
        (
            limit.clone(),
            json!({"pending":true,"stopExists":true,"strongThinkingActive":false}),
        ),
    ] {
        watch.since = Some(first);
        let seen = stop_for(notices, &observed, Some(&mut watch)).await;
        assert!(seen.stop.is_none());
        assert!(watch.since.is_none(), "{observed}");
    }
    // The same notice once the window has passed stops the wait.
    watch.window = Duration::from_millis(10);
    watch.since = Some(Instant::now());
    tokio::time::sleep(Duration::from_millis(20)).await;
    let seen = stop_for(limit, &idle(), Some(&mut watch)).await;
    assert!(
        seen.stop
            .unwrap()
            .to_string()
            .starts_with("ChatGPT showed a usage or rate limit notice")
    );
}

#[tokio::test]
async fn an_answered_turn_reads_no_notice_and_restarts_the_window() {
    let mut watch = watch(Duration::ZERO, false);
    watch.since = Some(Instant::now());
    let answered = json!({"pending":false,"stopExists":false,"strongThinkingActive":false,"text":"PUBLIC answer"});
    let seen = stop_for(notice("usage_limit_reached"), &answered, Some(&mut watch)).await;
    assert!(seen.stop.is_none());
    assert_eq!(seen.reads, 0);
    assert!(watch.since.is_none());
    let seen = stop_for(
        notice("No response from ChatGPT. Check your connection."),
        &answered,
        None,
    )
    .await;
    assert!(seen.stop.is_none());
    assert_eq!(seen.reads, 0);
}

#[tokio::test]
async fn the_connection_notice_stops_at_once_and_keeps_its_typed_generation_failure() {
    let notices = json!([{"text":"Usage limit reached."},{"text":"No response from ChatGPT. Check your connection. Retry"}]);
    let working = json!({"pending":true,"stopExists":true,"strongThinkingActive":true});
    for observed in [idle(), working] {
        let mut long = watch(Duration::from_secs(3600), false);
        for watch in [Some(&mut long), None] {
            let seen = stop_for(notices.clone(), &observed, watch).await;
            let stop = seen.stop.unwrap();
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
}

#[tokio::test]
async fn a_blocker_waits_for_the_deadline_without_a_watch() {
    let seen = stop_for(notice("usage_limit_reached"), &idle(), None).await;
    assert!(seen.stop.is_none());
    assert!(seen.lines.is_empty());
}

#[tokio::test]
async fn other_notices_and_no_notice_leave_the_wait_running() {
    for notices in [
        json!([]),
        notice("Something went wrong. Try again later."),
        notice("Saved to memory"),
        notice("Get unlimited access with a Plus plan"),
        // The turn is still answered (by another model), or no limit is reached yet.
        notice(
            "You've hit the Plus plan limit for GPT-5. Responses will use another model until your limit resets after 7:46 PM.",
        ),
        notice("You are nearing your usage limit"),
        notice("You're approaching your message limit for GPT-6 Pro."),
    ] {
        let mut watch = watch(Duration::ZERO, false);
        let seen = stop_for(notices.clone(), &idle(), Some(&mut watch)).await;
        assert!(seen.stop.is_none(), "{notices}");
        assert!(seen.lines.is_empty(), "{notices}");
    }
}

#[tokio::test]
async fn a_later_blocker_behind_a_temporary_notice_still_stops() {
    let notices = json!([{"text":"Something went wrong."},{"text":"captcha_required"}]);
    let mut watch = watch(Duration::ZERO, false);
    let seen = stop_for(notices, &idle(), Some(&mut watch)).await;
    assert!(
        seen.stop
            .unwrap()
            .to_string()
            .starts_with("ChatGPT showed a bot or sign-in check")
    );
}

#[tokio::test]
async fn a_failed_page_read_finds_no_stop_and_restarts_the_window() {
    let (cdp, _peer) = peer(SHORT, |_| Reply::Error("PUBLIC read refused".into())).await;
    let mut watch = watch(Duration::ZERO, false);
    watch.since = Some(Instant::now());
    let stop = answer_stop(
        &cdp,
        &idle(),
        Some(&mut watch),
        SHORT,
        &CancellationToken::new(),
        &|_| {},
    )
    .await;
    assert!(stop.is_none());
    assert!(watch.since.is_none());
}
