use super::*;
use crate::cdp::fake::{Reply, peer};
use std::{collections::VecDeque, sync::Mutex};

const IO_TIMEOUT: Duration = Duration::from_secs(1);
const WINDOW: Duration = Duration::from_millis(300);

/// Runs `ensure_chat_mode` against a peer whose chat-mode probe returns `probes` in turn (the
/// last one repeating) and returns the result, the log lines and every command sent.
async fn chat_mode(
    probes: Vec<Value>,
    input_fails: bool,
    deadline: Duration,
) -> (Result<()>, Vec<String>, Vec<Value>) {
    let cancel = CancellationToken::new();
    let mut probes = VecDeque::from(probes);
    let (page, scripted_peer) = peer(IO_TIMEOUT, move |request| match request.method.as_str() {
        "Runtime.evaluate" if request.dom() == Some("chat-mode") => {
            let probe = if probes.len() > 1 {
                probes.pop_front().unwrap()
            } else {
                probes[0].clone()
            };
            Reply::value(probe)
        }
        "Runtime.evaluate" => Reply::value(json!(true)),
        "Input.dispatchMouseEvent" if input_fails => Reply::Error("PUBLIC-input-lost".into()),
        _ => Reply::ok(),
    })
    .await;
    let mut reservation =
        RendererReservation::acquire(page, "PUBLIC-chat-mode-claim".into(), IO_TIMEOUT, &cancel)
            .await
            .unwrap();
    let lines = Mutex::new(Vec::<String>::new());
    let log = |line: &str| lines.lock().unwrap().push(line.to_owned());
    let result = ensure_chat_mode(
        &mut reservation,
        Instant::now() + deadline,
        WINDOW,
        &cancel,
        &log,
    )
    .await;
    reservation
        .page()
        .disconnect_and_wait(IO_TIMEOUT)
        .await
        .unwrap();
    let trace = tokio::time::timeout(IO_TIMEOUT, scripted_peer)
        .await
        .expect("scripted peer did not disconnect")
        .unwrap();
    (result, lines.into_inner().unwrap(), trace)
}

fn probes_sent(trace: &[Value]) -> usize {
    trace
        .iter()
        .filter_map(|message| message["params"]["expression"].as_str())
        .filter(|expression| {
            expression.contains("alcuin-dom:chat-mode")
                && !expression.contains("alcuin-dom:chat-mode-target")
        })
        .count()
}

fn inputs_sent(trace: &[Value]) -> usize {
    trace
        .iter()
        .filter(|message| message["method"] == "Input.dispatchMouseEvent")
        .count()
}

fn error_text(result: Result<()>) -> String {
    result
        .expect_err("chat mode check unexpectedly passed")
        .to_string()
}

#[tokio::test]
async fn chat_mode_check_is_left_to_the_composer_check_once_the_deadline_has_passed() {
    let (result, lines, trace) = chat_mode(
        vec![json!({"status": "work-conversation"})],
        false,
        Duration::ZERO,
    )
    .await;
    result.unwrap();
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(
        probes_sent(&trace),
        0,
        "the mode was probed after the deadline"
    );
}

#[tokio::test]
async fn chat_mode_waits_out_a_pending_prompt_then_accepts_chat() {
    let (result, lines, trace) = chat_mode(
        vec![
            json!({"status": "prompt-pending"}),
            json!({"status": "chat-selected"}),
        ],
        false,
        Duration::from_secs(5),
    )
    .await;
    result.unwrap();
    assert_eq!(lines, ["ChatGPT mode: Chat"]);
    assert_eq!(inputs_sent(&trace), 0);
    assert_eq!(probes_sent(&trace), 2);
}

#[tokio::test]
async fn an_unresolved_conversation_mode_is_refused_when_nothing_was_switched() {
    let (result, lines, trace) = chat_mode(
        vec![json!({"status": "conversation-unresolved"})],
        false,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        error_text(result),
        "Alcuin could not verify whether the selected ChatGPT conversation uses Chat or Work mode, so it cannot safely resume that conversation."
    );
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(inputs_sent(&trace), 0);
}

#[tokio::test]
async fn an_existing_work_conversation_is_refused_without_switching() {
    let (result, lines, trace) = chat_mode(
        vec![json!({"status": "work-conversation"})],
        false,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        error_text(result),
        "The selected ChatGPT tab is an existing Work conversation and cannot be resumed as an ordinary Chat conversation. Start a new Chat conversation instead."
    );
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(inputs_sent(&trace), 0);
}

#[tokio::test]
async fn a_conversation_left_unresolved_after_the_switch_fails_verification() {
    let (result, lines, trace) = chat_mode(
        vec![
            json!({"status": "work-selected", "chatPoint": {"x": 12.5, "y": 34.0}}),
            json!({"status": "conversation-unresolved"}),
        ],
        false,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        error_text(result),
        "Alcuin could not verify Chat mode after leaving Work."
    );
    assert_eq!(lines, ["ChatGPT mode: Work; switching to Chat"]);
    assert_eq!(inputs_sent(&trace), 3);
}

#[tokio::test]
async fn work_mode_without_a_chat_point_is_never_pressed_and_fails_verification() {
    let (result, lines, trace) = chat_mode(
        vec![json!({"status": "work-selected"})],
        false,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        error_text(result),
        "ChatGPT exposed Chat/Work controls but Alcuin could not verify the active mode."
    );
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(inputs_sent(&trace), 0);
}

#[tokio::test]
async fn a_failed_chat_press_marks_delivery_uncertain_and_stops() {
    let (result, lines, trace) = chat_mode(
        vec![json!({"status": "work-selected", "chatPoint": {"x": 1.0, "y": 2.0}})],
        true,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        error_text(result),
        "ChatGPT Chat mode switch delivery is uncertain; nothing was sent"
    );
    assert_eq!(lines, ["ChatGPT mode: Work; switching to Chat"]);
    assert_eq!(inputs_sent(&trace), 1);
}
