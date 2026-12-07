use super::*;

fn matches(args: &[&str]) -> ArgMatches {
    let mut argv = vec!["alcuin"];
    argv.extend(args.iter().copied());
    parser().try_get_matches_from(argv).unwrap()
}

fn root(args: &[&str]) -> Result<Value> {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path().join(".oracle"));
    root_input(
        &store,
        &matches(args),
        &Environment::new(),
        home.path(),
        Some("PUBLIC root input".into()),
        vec![],
        false,
    )
    .map(|(input, _)| input)
}

#[test]
fn trace_path_values_are_not_routing_arguments() {
    let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
    assert!(no_routing_arguments(&args(&[
        "alcuin",
        "--perf-trace",
        "--perf-trace-path",
        "PUBLIC-trace.json",
        "--perf-trace-path=PUBLIC-other.json",
    ])));
    // The path value is skipped, so the argument after it still counts.
    assert!(!no_routing_arguments(&args(&[
        "alcuin",
        "--perf-trace-path",
        "PUBLIC-trace.json",
        "status",
    ])));
}

#[test]
fn root_input_reads_mode_azure_search_inline_and_zombie_flags() {
    assert_eq!(root(&["--mode", "browser"]).unwrap()["engine"], "browser");
    // An explicit engine wins over --mode.
    assert_eq!(
        root(&["--engine", "api", "--mode", "browser"]).unwrap()["engine"],
        "api"
    );
    let input = root(&["--no-azure"]).unwrap();
    assert_eq!(input["provider"], "openai");
    assert_eq!(input["engine"], "api");
    assert_eq!(
        root(&["--search", "PUBLIC-maybe"]).unwrap_err().to_string(),
        "Search mode must be \"on\" or \"off\"."
    );
    assert_eq!(
        root(&["--browser-inline-files"]).unwrap()["browserAttachments"],
        "never"
    );
    assert_eq!(
        root(&["--wait", "--no-wait"]).unwrap_err().to_string(),
        "Cannot combine --wait and --no-wait."
    );
    assert_eq!(
        root(&["--zombie-last-activity"]).unwrap()["zombieUseLastActivity"],
        true
    );
    assert!(root(&[]).unwrap().get("zombieUseLastActivity").is_none());
}

#[test]
fn more_than_eight_duplicate_files_keep_one_input() {
    let cwd = tempfile::tempdir().unwrap();
    let mut args = vec![];
    for _ in 0..10 {
        args.extend(["--file", "PUBLIC-notes.txt"]);
    }
    assert_eq!(
        file_inputs(&matches(&args), cwd.path()),
        vec!["PUBLIC-notes.txt".to_owned()]
    );
}

#[test]
fn browser_overrides_keep_out_of_range_durations_and_tab_counts_as_numbers() {
    let huge = "1000000000000000000000000";
    let overrides = browser_runtime_overrides(
        &matches(&[
            "--browser-timeout",
            huge,
            "--browser-max-concurrent-tabs",
            huge,
            "--browser-profile-lock-timeout",
            "PUBLIC invalid",
        ]),
        &json!({}),
        &Environment::new(),
    )
    .unwrap();
    assert_eq!(overrides["timeoutMs"].as_u64(), None);
    assert_eq!(overrides["timeoutMs"].as_f64(), Some(1e24));
    assert_eq!(overrides["maxConcurrentTabs"].as_u64(), None);
    assert_eq!(overrides["maxConcurrentTabs"].as_f64(), Some(1e24));
    // An invalid lock timeout falls back to 0ms.
    assert_eq!(overrides["profileLockTimeoutMs"], 0);
    let valid = browser_runtime_overrides(
        &matches(&["--browser-profile-lock-timeout", "2s"]),
        &json!({}),
        &Environment::new(),
    )
    .unwrap();
    assert_eq!(valid["profileLockTimeoutMs"], 2000);
}

#[test]
fn attach_running_refuses_a_configured_copy_profile_source() {
    let error = browser_runtime_overrides(
        &matches(&["--browser-attach-running"]),
        &json!({"copyProfileSource":"PUBLIC-source"}),
        &Environment::new(),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "--browser-attach-running cannot be combined with --copy-profile because attach mode reuses an already-running browser instead of launching and configuring its own Chrome instance."
    );
}

#[test]
fn a_custom_chrome_profile_needs_a_copy_or_cookie_sync() {
    let overrides = |args: &[&str], current: Value| {
        browser_runtime_overrides(&matches(args), &current, &Environment::new())
    };
    assert_eq!(
        overrides(&["--browser-chrome-profile", "PUBLIC"], json!({}))
            .unwrap_err()
            .to_string(),
        "Custom Chrome profile selection requires --copy-profile or Chrome cookie sync"
    );
    for (args, current) in [
        (vec!["--browser-chrome-profile", "Default"], json!({})),
        (
            vec![
                "--browser-chrome-profile",
                "PUBLIC",
                "--browser-cookie-sync",
            ],
            json!({}),
        ),
        (
            vec!["--browser-chrome-profile", "PUBLIC"],
            json!({"cookieSync":true}),
        ),
        (
            vec!["--browser-chrome-profile", "PUBLIC"],
            json!({"copyProfileSource":"PUBLIC-source"}),
        ),
        (
            vec![
                "--browser-chrome-profile",
                "PUBLIC",
                "--copy-profile",
                "PUBLIC-source",
            ],
            json!({}),
        ),
    ] {
        assert_eq!(
            overrides(&args, current).unwrap()["chromeProfile"],
            args[1],
            "{args:?}"
        );
    }
}

#[test]
fn an_out_of_range_attachment_timeout_reaches_the_browser_config_as_a_number() {
    let cwd = tempfile::tempdir().unwrap();
    let loaded = config::LoadedConfig {
        config: json!({}),
        paths: vec![],
        warnings: vec![],
    };
    let request = resolve_request(
        &json!({"prompt":"PUBLIC attachment timeout","engine":"browser"}),
        &loaded,
        &matches(&["--browser-attachment-timeout", "1000000000000000000000000"]),
        &Environment::new(),
        cwd.path(),
        None,
        false,
    )
    .unwrap();
    for config in [&request.browser, &request.browser_preview] {
        assert_eq!(config["attachmentTimeoutMs"].as_u64(), None);
        assert_eq!(config["attachmentTimeoutMs"].as_f64(), Some(1e24));
    }
}

#[test]
fn project_source_cookie_flags_set_sync_path_wait_and_error_overrides() {
    let run = |args: &[&str]| {
        let mut argv = args.to_vec();
        argv.extend(["project-sources", "list"]);
        let matches = matches(&argv);
        let mut input = json!({});
        let mut overrides = json!({});
        sources_cookie_options(
            &matches,
            &[],
            &mut input,
            &mut overrides,
            &Environment::new(),
        );
        (input, overrides)
    };
    let (input, overrides) = run(&["--browser-no-cookie-sync", "--browser-cookie-sync"]);
    // The opt-out wins over --browser-cookie-sync.
    assert_eq!(input, json!({"browserNoCookieSync":true}));
    assert_eq!(
        overrides,
        json!({"cookieSync":false,"manualLoginCookieSync":false})
    );
    let (input, overrides) = run(&[
        "--browser-cookie-sync",
        "--browser-cookie-path",
        "PUBLIC-cookies",
        "--browser-cookie-wait",
        "2s",
        "--browser-allow-cookie-errors",
    ]);
    assert_eq!(input, json!({"browserCookieSync":true}));
    assert_eq!(
        overrides,
        json!({"cookieSync":true,"chromeCookiePath":"PUBLIC-cookies","cookieSyncWaitMs":2000,"allowCookieErrors":true})
    );
    let (_, overrides) = run(&["--browser-cookie-wait", "PUBLIC invalid"]);
    assert_eq!(overrides, json!({"cookieSyncWaitMs":0}));
}

#[test]
fn previews_refuse_an_unroutable_provider_and_an_unknown_attachment_policy() {
    let cwd = tempfile::tempdir().unwrap();
    let env = Environment::new();
    let mut api = execution::resolve(
        &json!({"prompt":"PUBLIC preview","engine":"api","model":"gpt-6-astra"}),
        &json!({}),
        &env,
        cwd.path(),
    )
    .unwrap();
    api.options["provider"] = json!("azure");
    assert_eq!(
        print_preview(&api, "summary", &env)
            .unwrap_err()
            .to_string(),
        "--provider azure requires --azure-endpoint or AZURE_OPENAI_ENDPOINT."
    );
    let mut browser = execution::resolve(
        &json!({"prompt":"PUBLIC preview","engine":"browser"}),
        &json!({}),
        &env,
        cwd.path(),
    )
    .unwrap();
    browser.options["browserAttachments"] = json!("PUBLIC-policy");
    assert_eq!(
        print_preview(&browser, "summary", &env)
            .unwrap_err()
            .to_string(),
        "Unknown browser attachment policy"
    );
}

#[test]
fn file_reports_refuse_a_disallowed_api_model_override() {
    let cwd = tempfile::tempdir().unwrap();
    let mut request = execution::resolve(
        &json!({"prompt":"PUBLIC report","engine":"api","model":"gpt-6-astra"}),
        &json!({}),
        &Environment::new(),
        cwd.path(),
    )
    .unwrap();
    assert!(file_report(&request).is_ok());
    request.options["modelOverrides"] = json!({"gpt-6-astra":{"apiModel":"PUBLIC-model"}});
    assert!(
        file_report(&request)
            .unwrap_err()
            .to_string()
            .starts_with("Alcuin only permits Latest (GPT-6) for new dispatch.")
    );
}

#[test]
fn a_route_without_models_plans_the_default_api_model() {
    assert_eq!(route(&json!({}), &Environment::new(), false).unwrap(), 1);
    let keyed = Environment::from([("OPENAI_API_KEY".into(), "sk-PUBLIC-synthetic-1234".into())]);
    assert_eq!(route(&json!({}), &keyed, true).unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn a_clipboard_command_that_closes_its_input_still_decides_by_its_status() {
    // `true` exits without reading, so writing more than a pipe buffer fails.
    let text = "PUBLIC".repeat(1 << 20);
    copy_with(&[("true", &[])], &text).unwrap();
    assert_eq!(
        copy_with(&[("false", &[])], &text).unwrap_err().to_string(),
        "no usable native clipboard command"
    );
}
