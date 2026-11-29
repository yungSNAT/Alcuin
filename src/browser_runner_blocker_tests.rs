//! Which consultations a usage-limit or challenge notice may stop before the answer deadline.
use super::*;

fn consultation(config: Value) -> Value {
    json!({"browser":{"config":config}})
}

#[test]
fn a_consultation_with_a_fallback_provider_keeps_waiting_for_the_deadline() {
    for provider in ["grok", "gemini"] {
        let parent = consultation(json!({"fallbackProvider":provider}));
        assert!(
            blocker_watch(&parent, "PUBLIC-parent", &RunnerLimits::default(), false).is_none(),
            "{provider}"
        );
    }
}

#[test]
fn a_consultation_without_a_fallback_watches_for_blockers() {
    let limits = RunnerLimits {
        stable_ms: 1_000,
        ..RunnerLimits::default()
    };
    for (config, headless, recovery) in [
        (json!({"fallbackProvider":"none"}), false, false),
        (json!({}), false, true),
        (
            json!({"fallbackProvider":"none","headless":true}),
            true,
            false,
        ),
    ] {
        let watch = blocker_watch(
            &consultation(config.clone()),
            "PUBLIC-parent",
            &limits,
            recovery,
        )
        .unwrap_or_else(|| panic!("no watch for {config}"));
        assert_eq!(watch.session, "PUBLIC-parent");
        assert_eq!(watch.headless, headless, "{config}");
        assert_eq!(watch.recovery, recovery, "{config}");
        // 25 windows: 30 s at the default 1.2 s, still short of the answer deadline.
        assert_eq!(watch.window, Duration::from_secs(25));
        assert!(watch.since.is_none());
    }
}
