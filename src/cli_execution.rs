//! Shared CLI wait policy, acknowledged worker attachment and inline execution.
use crate::{
    config::Environment,
    execution::{self, ResolvedRequest},
    process::ProcessIdentity,
    providers::{HttpProvider, Route, Secret},
    remote_session::{self, Connection},
    sessions::SessionStore,
};
use anyhow::{Result, bail};
use serde_json::Value;
use std::io::{IsTerminal, Write};
use tokio_util::sync::CancellationToken;
pub(crate) fn wait_preference(explicit: Option<bool>, metadata: &Value) -> bool {
    explicit
        .or_else(|| metadata["options"]["waitPreference"].as_bool())
        .unwrap_or_else(|| {
            let mode = metadata["mode"]
                .as_str()
                .or_else(|| metadata["options"]["mode"].as_str())
                .unwrap_or("api");
            mode == "browser"
                || !(metadata["options"]["reasoningMode"] == "pro"
                    || metadata["options"]["model"]
                        .as_str()
                        .is_some_and(|s| s.ends_with("-pro")))
        })
}
pub(crate) fn detach(request: &ResolvedRequest, wait: bool, env: &Environment) -> bool {
    if env.get("ORACLE_NO_DETACH").is_some_and(|s| s == "1") {
        return false;
    }
    if request.engine == "browser"
        && (request.options["model"]
            .as_str()
            .is_some_and(|s| s.ends_with("-pro"))
            || request.browser["thinkingTime"] == "pro")
    {
        return true;
    }
    !wait && request.engine == "api" && request.options["reasoningMode"] == "pro"
}
/// Reference runOracle preamble for a foreground API run, before dispatch.
pub(crate) fn api_header(
    request: &ResolvedRequest,
    route: &Route,
    key: &Secret,
    body: &Value,
    cwd: &std::path::Path,
) -> Result<Vec<String>> {
    let options = &request.options;
    let verbose = options["verbose"] == true;
    let mut lines = vec![];
    if verbose {
        lines.push(format!("[verbose] cwd: {}", cwd.display()));
        lines.push(match request.files.len() {
            0 => "[verbose] No files attached.".into(),
            count => format!(
                "[verbose] Attached files ({count}): {}{}",
                request
                    .files
                    .iter()
                    .take(10)
                    .map(|file| file.display_path.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                if count > 10 {
                    format!(" (+{} more)", count - 10)
                } else {
                    String::new()
                }
            ),
        });
        let total = if request.files.is_empty() {
            0
        } else {
            crate::cli::file_report(request)?.1
        };
        lines.push(format!(
            "[verbose] Attached files use {} tokens",
            crate::cli::grouped(total)
        ));
    }
    if let Some(previous) = options["previousResponseId"].as_str() {
        lines.push(format!("Continuing from response {previous}"));
    }
    let model = &route.model;
    let effective = body["model"].as_str().unwrap_or(model);
    let suffix = if effective != model {
        format!(" (API: {effective})")
    } else {
        String::new()
    };
    let files = match request.files.len() {
        0 => "no files".to_owned(),
        count => format!("{count} files"),
    };
    let estimated = crate::tokenizer::estimate_request(body)?;
    lines.push(format!(
        "Calling {model}{suffix} \u{2014} {} tokens, {files}.",
        token_count(estimated)
    ));
    lines.push(match &route.azure_deployment_name {
        Some(deployment) => format!(
            "Provider: Azure OpenAI | endpoint: {} | deployment: {deployment} | key: {}",
            crate::providers::route_target(options["azure"]["endpoint"].as_str().unwrap_or("")),
            route.key_source
        ),
        None => format!(
            "Provider: {} | base: {} | key: {}",
            route.provider_label,
            // Reference fallback host when no base URL is configured.
            if options["baseUrl"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
                || route.provider_label != "OpenAI"
            {
                crate::providers::route_target(&route.base_url)
            } else {
                "api.openai.com".into()
            },
            route.key_source
        ),
    });
    if verbose && let Some(masked) = crate::providers::mask_api_key(key.expose()) {
        lines.push(format!(
            "Using {}={masked} for model {model}{suffix}",
            route.key_source
        ));
    }
    if effective != model {
        lines.push(format!("Resolved model: {model} \u{2192} {effective}"));
    }
    if let Some(mode) = options["reasoningMode"].as_str() {
        lines.push(format!("Reasoning mode: {mode}"));
    }
    if let Some(effort) = options["reasoningEffort"].as_str() {
        lines.push(format!("Reasoning effort: {effort}"));
    }
    if request.files.is_empty() {
        lines.push("Tip: no files attached \u{2014} Alcuin works best with project context. Add files via --file path/to/code or docs.".into());
    }
    if crate::policy::trim(options["prompt"].as_str().unwrap_or(""))
        .chars()
        .count()
        < 80
    {
        lines.push("Tip: brief prompts often yield generic answers \u{2014} aim for 6\u{2013}30 sentences and attach key files.".into());
    }
    // Alcuin API runs always use Pro reasoning, the reference long-running class.
    lines.push("This model can take up to 60 minutes (usually replies much faster).".into());
    let overall = execution::api_timeout(options)?;
    let transport = execution::http_timeout(options)?;
    lines.push(format!(
        "Timeouts | overall: {} | transport: {}{}",
        execution::format_elapsed(overall),
        execution::format_elapsed(transport),
        if transport < overall {
            " | note: transport can fail before overall timeout"
        } else {
            ""
        }
    ));
    lines.push("Press Ctrl+C to cancel.".into());
    lines.extend(reported_files(request)?);
    if verbose {
        lines.push(format!(
            "[verbose] Estimated tokens (request body): {}",
            crate::cli::grouped(estimated)
        ));
        lines.push("[verbose] Dispatching request to API...".into());
        lines.push(String::new());
    }
    Ok(lines)
}
/// Reference runOracle finish line (finishLine.ts) for a published foreground API answer.
pub(crate) fn finish_lines(
    store: &SessionStore,
    id: &str,
    response: &Value,
) -> Result<Vec<String>> {
    let meta = store.require(id)?;
    finish_lines_for(
        id,
        &meta["options"],
        &execution::committed_request(store, id)?,
        &meta["usage"],
        meta["elapsedMs"].as_u64().unwrap_or(0),
        response,
    )
}
/// The finish lines from the run's own values, for a worker writing them before completion.
pub(crate) fn finish_lines_for(
    id: &str,
    options: &Value,
    committed: &execution::CommittedRequest,
    usage: &Value,
    elapsed_ms: u64,
    response: &Value,
) -> Result<Vec<String>> {
    let model = &committed.route.model;
    let raw = &response["usage"];
    // Reference formatTokenValue: "*" marks a count the provider did not report.
    let reported = [
        raw["input_tokens"].is_u64(),
        raw["output_tokens"].is_u64(),
        raw["reasoning_tokens"].is_u64()
            || raw["output_tokens_details"]["reasoning_tokens"].is_u64(),
        raw["total_tokens"].is_u64(),
    ];
    let tokens: Vec<_> = [
        "inputTokens",
        "outputTokens",
        "reasoningTokens",
        "totalTokens",
    ]
    .iter()
    .zip(reported)
    .map(|(key, reported)| {
        let text = token_count(usage[key].as_u64().unwrap_or(0) as usize);
        if reported { text } else { format!("{text}*") }
    })
    .collect();
    let effort = options["reasoningEffort"]
        .as_str()
        .map(str::to_owned)
        .or(crate::providers::model_settings(model, options)?.reasoning_effort);
    let reasoning = [options["reasoningMode"].as_str(), effort.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("/");
    let label = if reasoning.is_empty() {
        model.clone()
    } else {
        format!("{model}[{reasoning}]")
    };
    let line1 = [
        Some(elapsed_compact(elapsed_ms)),
        usage["cost"]
            .as_f64()
            .map(|cost| format!("${}", to_fixed(cost, 4))),
        (!id.to_lowercase().contains(&model.to_lowercase())).then_some(label),
        Some(format!(
            "\u{2191}{} \u{2193}{} \u{21bb}{} \u{394}{}",
            tokens[0], tokens[1], tokens[2], tokens[3]
        )),
        Some(format!("sid={id}")),
    ];
    let estimated = crate::tokenizer::estimate_request(&committed.body)?;
    let estimate = raw["input_tokens"]
        .as_u64()
        .filter(|_| options["verbose"] == true)
        .map(|actual| {
            let delta = actual as i128 - estimated as i128;
            let magnitude = crate::cli::grouped(delta.unsigned_abs() as usize);
            format!(
                "est\u{2192}actual={}\u{2192}{}{}",
                crate::cli::grouped(estimated),
                crate::cli::grouped(actual as usize),
                match delta {
                    0 => String::new(),
                    delta if delta > 0 => format!(" (+{magnitude})"),
                    _ => format!(" (-{magnitude})"),
                }
            )
        });
    let files = options["file"].as_array().map_or(0, Vec::len);
    let line2: Vec<_> = [
        estimate,
        (options["search"] == false).then(|| "search=off".to_owned()),
        (files > 0).then(|| format!("files={files}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut lines = vec![
        String::new(),
        line1
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" \u{b7} "),
    ];
    if !line2.is_empty() {
        lines.push(line2.join(" | "));
    }
    Ok(lines)
}
/// Reference formatElapsedCompact.
pub(crate) fn elapsed_compact(ms: u64) -> String {
    if ms < 60_000 {
        format!("{}s", to_fixed(ms as f64 / 1000.0, 1))
    } else if ms < 3_600_000 {
        format!("{}m{:02}s", ms / 60_000, ms % 60_000 / 1000)
    } else {
        format!("{}h{:02}m", ms / 3_600_000, ms % 3_600_000 / 60_000)
    }
}
/// JavaScript Number.prototype.toFixed for finite non-negative values: rounds the exact binary
/// value with ties going up, where Rust's formatter rounds exact ties to even.
pub(crate) fn to_fixed(value: f64, digits: usize) -> String {
    // 1100 places hold every f64's exact decimal expansion, so formatting itself never rounds.
    let exact = format!("{:.1100}", value.max(0.0));
    let (whole, fraction) = exact.split_once('.').unwrap_or((&exact, "0"));
    let mut kept = format!("{whole}{}", &fraction[..digits]).into_bytes();
    if fraction.as_bytes()[digits] >= b'5' {
        let mut index = kept.len();
        loop {
            if index == 0 {
                kept.insert(0, b'1');
                break;
            }
            index -= 1;
            if kept[index] == b'9' {
                kept[index] = b'0';
            } else {
                kept[index] += 1;
                break;
            }
        }
    }
    let point = kept.len() - digits;
    let text = String::from_utf8(kept).unwrap_or_default();
    if digits == 0 {
        text
    } else {
        format!("{}.{}", &text[..point], &text[point..])
    }
}
/// Reference formatTokenCount: thousands as "k" with up to two decimals.
pub(crate) fn token_count(value: usize) -> String {
    if value >= 1000 {
        let text = to_fixed(value as f64 / 1000.0, 2);
        let text = text.trim_end_matches('0').trim_end_matches('.');
        format!("{text}k")
    } else {
        value.to_string()
    }
}
/// Reference formatSessionLifecycleBlock (src/cli/sessionLifecycle.ts).
pub(crate) fn lifecycle_block(meta: &Value) -> Vec<String> {
    let lifecycle = &meta["lifecycle"];
    if !lifecycle.is_object() {
        return vec![];
    }
    // JavaScript template literals print a missing field as "undefined".
    let field = |value: &Value| value.as_str().unwrap_or("undefined").to_owned();
    let count = meta["models"].as_array().map_or(
        usize::from(meta["model"].as_str().is_some_and(|m| !m.is_empty())),
        Vec::len,
    );
    let detach = match (
        lifecycle["detached"] == true,
        lifecycle["execution"] == "background",
    ) {
        (true, true) => "yes, polling",
        (true, false) => "yes",
        _ => "no",
    };
    vec![
        format!("Session: {}", field(&meta["id"])),
        format!(
            "Mode: {} {}",
            field(&lifecycle["engine"]),
            field(&lifecycle["execution"])
        ),
        format!(
            "Models: {}",
            if count > 1 {
                format!("{count} parallel")
            } else {
                count.max(1).to_string()
            }
        ),
        format!("Detach: {detach}"),
        format!("Reattach: {}", field(&lifecycle["reattachCommand"])),
    ]
}
/// Reference shouldReportFiles: the file token report when requested or over the budget.
pub(crate) fn reported_files(request: &ResolvedRequest) -> Result<Vec<String>> {
    if request.files.is_empty() {
        return Ok(vec![]);
    }
    let options = &request.options;
    let (report, total) = crate::cli::file_report(request)?;
    let settings =
        crate::providers::model_settings(options["model"].as_str().unwrap_or_default(), options)?;
    let budget = options["maxInput"].as_u64().unwrap_or(settings.input_limit) as usize;
    Ok(if options["filesReport"] == true || total > budget {
        report
    } else {
        vec![]
    })
}
fn session_cwd(store: &SessionStore, id: &str) -> Result<std::path::PathBuf> {
    Ok(store.require(id)?["cwd"].as_str().unwrap_or("").into())
}
pub(crate) fn inline_after_launch_error(metadata: &Value, wait: bool) -> bool {
    wait && metadata["status"] == "pending"
        && metadata.get("lifecycle").is_none()
        && metadata.get("dispatch").is_none()
}

/// Runs a prepared session; a waited run with an output schema then has its answer checked,
/// which gives exit 3 on a mismatch, so a first run and a restart end the same way.
#[allow(clippy::too_many_arguments)] // Execution retains the prepared route, session and explicit wait contract.
pub(crate) async fn run(
    store: &SessionStore,
    id: &str,
    request: &ResolvedRequest,
    wait: bool,
    environment: &Environment,
    route: Option<(Route, Secret)>,
    connection: Option<Connection>,
    cancel: &CancellationToken,
) -> Result<i32> {
    let exit = run_session(
        store,
        id,
        request,
        wait,
        environment,
        route,
        connection,
        cancel,
    )
    .await?;
    if exit == 0 && request.options.get("outputSchema").is_some() {
        return crate::output_schema::finish(store, id);
    }
    Ok(exit)
}
#[allow(clippy::too_many_arguments)] // Execution retains the prepared route, session and explicit wait contract.
async fn run_session(
    store: &SessionStore,
    id: &str,
    request: &ResolvedRequest,
    wait: bool,
    environment: &Environment,
    route: Option<(Route, Secret)>,
    connection: Option<Connection>,
    cancel: &CancellationToken,
) -> Result<i32> {
    run_session_with_exe(
        store,
        id,
        request,
        wait,
        environment,
        route,
        connection,
        cancel,
        None,
    )
    .await
}
#[allow(clippy::too_many_arguments)] // Execution retains the prepared route, session and explicit wait contract.
async fn run_session_with_exe(
    store: &SessionStore,
    id: &str,
    request: &ResolvedRequest,
    wait: bool,
    environment: &Environment,
    route: Option<(Route, Secret)>,
    connection: Option<Connection>,
    cancel: &CancellationToken,
    executable: Option<&std::path::Path>,
) -> Result<i32> {
    anyhow::ensure!(
        connection.is_none() || request.cookie_bootstrap.is_none(),
        "Explicit cookie bootstrap cannot be sent to a remote browser service"
    );
    let detached = connection.is_none() && detach(request, wait, environment);
    if detached && let Some((route, key)) = &route {
        // Reference executeSession logs runOracle's header from the worker; only this process
        // holds the resolved files and key, so it writes the same lines before the launch.
        let header = session_api_header(store, id, request, route, key)?;
        store.append_log(id, Some(&route.model), &format!("{}\n", header.join("\n")))?;
    }
    if detached {
        let executable = match executable {
            Some(path) => path.to_path_buf(),
            None => std::env::current_exe()?,
        };
        match execution::launch_detached_with_bootstrap(
            store,
            id,
            &executable,
            environment,
            request.cookie_bootstrap.as_ref(),
            crate::perf::detached_value(
                environment.get("ORACLE_PERF_TRACE").map(String::as_str),
                id,
            ),
        )
        .await
        {
            Ok(launched) => {
                if !wait {
                    for line in lifecycle_block(&store.require(id)?) {
                        println!("{line}");
                    }
                    println!(
                        "Pro runs can take up to 60 minutes (usually 10-15). Add --wait to stay attached."
                    );
                    return Ok(0);
                }
                println!("Reattach via: alcuin session {id}");
                let exit = crate::session_attach::attach_launched(
                    store,
                    id,
                    &launched,
                    environment,
                    cancel,
                    &mut std::io::stdout(),
                )
                .await?;
                let failed = store.require(id)?;
                // The attachment has already printed a partial run's notice.
                return finish_attached_exit(id, exit, &failed);
            }
            Err(error) => {
                // launch_detached records native lifecycle authority before delivering its start gate.
                // start_owner rechecks pending/no-dispatch under the session transaction below.
                if !inline_after_launch_error(&store.require(id)?, wait) {
                    return Err(error.context("Unable to start in background; use --wait to run inline. Inspect the saved session before retrying."));
                }
                eprintln!("Unable to detach session runner ({error:#}). Running inline...");
            }
        }
    }
    if !wait {
        bail!("Unable to start in background; use --wait to run inline.");
    }
    let identity = ProcessIdentity::current()?;
    let started = execution::start_owner(store, id, &identity, false)?;
    // Reference runInteractiveSession prints and logs the lifecycle block before the run. Browser
    // and remote runs print their session log after the run, so they show it from there.
    log_lifecycle_block(store, id, &started, &request.engine)?;
    let stream = crate::cli::CliStream::default();
    let result = if let Some(connection) = &connection {
        remote_session::execute(store, id, connection, &identity, cancel).await
    } else if let Some((route, key)) = route {
        // Reference combinedLog: the header goes to stdout and the session log alike.
        let header = session_api_header(store, id, request, &route, &key)?;
        for line in &header {
            println!("{line}");
        }
        store.append_log(id, Some(&route.model), &format!("{}\n", header.join("\n")))?;
        let provider = HttpProvider::new(route, key, execution::http_timeout(&request.options)?)?;
        execution::execute_logged(store, id, &provider, &identity, cancel, Some(&stream)).await
    } else {
        // This inline run owns Chrome; a detached run installs these in its worker.
        crate::browser_signal::install();
        crate::browser_runner::run_native_authenticated(
            store,
            id,
            environment,
            &identity,
            cancel,
            request.cookie_bootstrap.as_ref(),
        )
        .await
    };
    let mut logged = None;
    if let Err(error) = &result
        && connection.is_none()
        && !cancel.is_cancelled()
    {
        logged = record_failure_log(store, id, error);
    }
    if request.engine == "api" {
        // The answer tail and finish line follow publication; failures keep the plain log.
        let response = match &result {
            Ok(_) => {
                let path = store.directory(id)?.join("provider-response.json");
                let bytes = std::fs::read(path)?; // NOSONAR: brief local file access
                Some(serde_json::from_slice::<Value>(&bytes)?)
            }
            Err(_) => None,
        };
        let answer = response.as_ref().map(crate::providers::text_output);
        stream.finish(answer.as_deref(), request.options["verbose"] == true)?;
        for line in logged.iter().flatten() {
            println!("{line}");
        }
        if let Some(response) = &response {
            for line in finish_lines(store, id, response)? {
                println!("{line}");
            }
            // The worker logged the same line after the finish lines.
            if let Some(line) = store.require(id)?["artifacts"]
                .as_array()
                .and_then(|artifacts| execution::saved_output_line(artifacts))
            {
                println!("{line}");
            }
        }
    } else {
        let mut stdout = std::io::stdout().lock();
        let terminal = stdout.is_terminal();
        print_browser_run(store, id, terminal, &mut stdout)?;
    }
    run_exit(
        &store.require(id)?,
        cancel.is_cancelled(),
        result,
        logged.is_some(),
    )
}
fn print_browser_run(
    store: &SessionStore,
    id: &str,
    terminal: bool,
    output: &mut impl Write,
) -> Result<()> {
    let log = store.log(id)?;
    let log = crate::cli_format::terminal_text(&log, terminal);
    output.write_all(log.as_bytes())?;
    output.flush()?;
    let current = store.require(id)?;
    if current["status"] == "completed"
        && (current["cleanupWarning"].is_string()
            || (current["recoveryRequired"] == true
                && current["browser"]["runtime"]["targetDispositionPending"] == true))
    {
        eprintln!("Answer saved. Owned browser tab cleanup is pending.");
    }
    if let Some(notice) = crate::session_display::incomplete_notice(&current) {
        writeln!(output, "\n{notice}")?;
    }
    Ok(())
}
/// A foreground run's exit: 1 when its saved answer may be cut, however the run ended.
fn run_exit<T>(saved: &Value, cancelled: bool, result: Result<T>, logged: bool) -> Result<i32> {
    let incomplete = i32::from(crate::session_display::incomplete_notice(saved).is_some());
    if cancelled {
        return Ok(if incomplete == 1 {
            1
        } else if crate::sessions::answered(&saved["status"]) {
            0
        } else {
            130
        });
    }
    match result {
        Err(error) if logged => Err(execution::LoggedFailure(error).into()),
        result => result.map(|_| incomplete),
    }
}
#[cfg(test)]
mod partial_run_tests {
    use super::{print_browser_run, run_exit};
    use crate::sessions::SessionStore;
    use serde_json::json;
    #[test]
    fn a_saved_partial_fails_the_run_unless_it_is_still_being_delivered() {
        let partial = json!({"status":"partial"});
        let delivering =
            json!({"status":"partial","browser":{"remoteDelivery":{"acknowledged":true}}});
        let completed = json!({"status":"completed"});
        let running = json!({"status":"running"});
        for (saved, cancelled, expected) in [
            (&partial, false, 1),
            (&partial, true, 1),
            (&delivering, false, 0),
            (&delivering, true, 0),
            (&completed, false, 0),
            (&completed, true, 0),
            (&running, true, 130),
        ] {
            assert_eq!(
                run_exit(saved, cancelled, Ok(()), false).unwrap(),
                expected,
                "{saved} cancelled={cancelled}"
            );
        }
        let error = run_exit::<()>(
            &partial,
            false,
            Err(anyhow::anyhow!("PUBLIC failure")),
            false,
        );
        assert_eq!(error.unwrap_err().to_string(), "PUBLIC failure");
    }
    #[test]
    fn a_direct_run_prints_the_partial_notice_after_the_saved_log() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let meta = store
            .create(
                json!({"prompt":"PUBLIC partial run","model":"gpt-6-pro"}),
                home.path(),
                None,
            )
            .unwrap();
        let id = meta["id"].as_str().unwrap();
        store.append_log(id, None, "PUBLIC cut answer\n").unwrap();
        store
            .update(id, |_| {
                Ok(Some(
                    json!({"status":"partial","response":{"incompleteReason":"answer-too-short"}}),
                ))
            })
            .unwrap();
        let mut output = vec![];
        print_browser_run(&store, id, false, &mut output).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "PUBLIC cut answer\n\nAnswer incomplete (answer-too-short): the saved text may be cut.\n"
        );
    }
}
#[cfg(test)]
mod header_tests {
    use super::api_header;
    use crate::{
        config::Environment,
        execution,
        providers::{self, ApiTransport, Route},
    };
    use serde_json::json;
    fn header(input: serde_json::Value, route: &Route) -> Vec<String> {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("PUBLIC-source.rs"), "fn public() {}\n").unwrap();
        let mut input = input;
        input["engine"] = json!("api");
        input["files"] = json!(["PUBLIC-source.rs"]);
        let request =
            execution::resolve(&input, &json!({}), &Environment::new(), home.path()).unwrap();
        let mut body = providers::build_request(
            &route.model,
            &request.options,
            &request.user_prompt,
            crate::prompts::DEFAULT_SYSTEM,
        )
        .unwrap();
        if let Some(deployment) = &route.azure_deployment_name {
            body["model"] = json!(deployment);
        }
        api_header(
            &request,
            route,
            &providers::Secret::new("PUBLIC-synthetic-key".into()),
            &body,
            home.path(),
        )
        .unwrap()
    }
    fn route(azure: Option<&str>) -> Route {
        Route {
            model: "gpt-6-astra".into(),
            provider_label: if azure.is_some() {
                "Azure OpenAI"
            } else {
                "OpenAI"
            }
            .into(),
            base_url: "https://api.openai.com/v1".into(),
            key_source: "OPENAI_API_KEY".into(),
            azure_deployment_name: azure.map(str::to_owned),
            transport: ApiTransport::Responses,
        }
    }
    #[test]
    fn foreground_header_follows_the_reference_preamble() {
        let lines = header(
            json!({"prompt":"PUBLIC short prompt","filesReport":true}),
            &route(None),
        );
        assert!(
            lines[0].starts_with("Calling gpt-6-astra \u{2014} "),
            "{lines:?}"
        );
        assert!(lines[0].ends_with(" tokens, 1 files."), "{lines:?}");
        assert_eq!(
            lines[1..8],
            [
                "Provider: OpenAI | base: api.openai.com | key: OPENAI_API_KEY",
                "Reasoning mode: pro",
                "Tip: brief prompts often yield generic answers \u{2014} aim for 6\u{2013}30 sentences and attach key files.",
                "This model can take up to 60 minutes (usually replies much faster).",
                "Timeouts | overall: 1h 0m | transport: 1h 0m",
                "Press Ctrl+C to cancel.",
                "File Token Usage",
            ]
        );
        assert!(lines[8].ends_with("  PUBLIC-source.rs"), "{lines:?}");
        assert!(lines[9].starts_with("Total: "), "{lines:?}");
        assert_eq!(lines.len(), 10);
    }
    #[test]
    fn azure_header_names_the_deployment_and_short_transport_timeouts() {
        let lines = header(
            json!({"prompt":"PUBLIC Azure prompt","httpTimeoutMs":1_200_000,"previousResponseId":"resp_PUBLIC","azure":{"endpoint":"https://public.openai.azure.com/"}}),
            &route(Some("PUBLIC-deployment")),
        );
        assert_eq!(lines[0], "Continuing from response resp_PUBLIC");
        assert!(lines[1].starts_with("Calling gpt-6-astra (API: PUBLIC-deployment) \u{2014} "));
        assert_eq!(
            lines[2],
            "Provider: Azure OpenAI | endpoint: public.openai.azure.com | deployment: PUBLIC-deployment | key: OPENAI_API_KEY"
        );
        assert_eq!(
            lines[3],
            "Resolved model: gpt-6-astra \u{2192} PUBLIC-deployment"
        );
        assert!(lines.contains(
            &"Timeouts | overall: 1h 0m | transport: 20m 0s | note: transport can fail before overall timeout".into()
        ));
        assert!(!lines.contains(&"File Token Usage".into()));
    }
    #[test]
    fn verbose_header_adds_the_masked_key_estimate_and_dispatch_lines() {
        let lines = header(
            json!({"prompt":"PUBLIC verbose prompt","verbose":true}),
            &route(None),
        );
        // Reference runOracle verbose preamble, before the header.
        assert!(lines[0].starts_with("[verbose] cwd: "), "{lines:?}");
        assert_eq!(lines[1], "[verbose] Attached files (1): PUBLIC-source.rs");
        assert!(
            lines[2].starts_with("[verbose] Attached files use ") && lines[2].ends_with(" tokens"),
            "{lines:?}"
        );
        assert_eq!(
            lines[5],
            "Using OPENAI_API_KEY=PUBL****-key for model gpt-6-astra"
        );
        let tail = &lines[lines.len() - 3..];
        assert!(
            tail[0].starts_with("[verbose] Estimated tokens (request body): "),
            "{lines:?}"
        );
        assert_eq!(tail[1..], ["[verbose] Dispatching request to API...", ""]);
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("PUBLIC-synthetic-key"))
        );
    }
    #[test]
    fn finish_formatting_follows_javascript_to_fixed() {
        use super::{elapsed_compact, to_fixed, token_count};
        // Exact binary ties round up as in JavaScript; 0.15 is below its tie.
        assert_eq!(to_fixed(1.25, 1), "1.3");
        assert_eq!(to_fixed(0.15, 1), "0.1");
        assert_eq!(to_fixed(9.96, 1), "10.0");
        assert_eq!(to_fixed(0.015_14, 4), "0.0151");
        assert_eq!(token_count(1125), "1.13k");
        assert_eq!(token_count(11_500), "11.5k");
        assert_eq!(token_count(999), "999");
        assert_eq!(elapsed_compact(1250), "1.3s");
        assert_eq!(elapsed_compact(61_999), "1m01s");
        assert_eq!(elapsed_compact(3_725_000), "1h02m");
    }
}
#[cfg(test)]
mod lifecycle_tests {
    use super::lifecycle_block;
    use serde_json::json;
    #[test]
    fn lifecycle_block_follows_the_reference_formatter() {
        let meta = json!({"id":"public-run","model":"gpt-6-astra","lifecycle":{"engine":"browser","execution":"foreground","detached":true,"reattachCommand":"alcuin session public-run"}});
        assert_eq!(
            lifecycle_block(&meta),
            [
                "Session: public-run",
                "Mode: browser foreground",
                "Models: 1",
                "Detach: yes",
                "Reattach: alcuin session public-run"
            ]
        );
        let parallel = json!({"id":"public-run","models":[{"model":"a"},{"model":"b"}],"lifecycle":{"engine":"api"}});
        let block = lifecycle_block(&parallel);
        assert_eq!(block[1], "Mode: api undefined");
        assert_eq!(block[2], "Models: 2 parallel");
        assert_eq!(block[3], "Detach: no");
        assert_eq!(block[4], "Reattach: undefined");
        assert_eq!(
            lifecycle_block(&json!({"id":"public-run","models":[],"lifecycle":{}}))[2],
            "Models: 1"
        );
        assert!(lifecycle_block(&json!({"id":"public-run","model":"gpt-6-astra"})).is_empty());
    }
}
fn session_api_header(
    store: &SessionStore,
    id: &str,
    request: &ResolvedRequest,
    route: &Route,
    key: &Secret,
) -> Result<Vec<String>> {
    let body = execution::committed_request(store, id)?.body;
    let cwd = session_cwd(store, id)?;
    api_header(request, route, key, &body, &cwd)
}
fn finish_attached_exit(id: &str, exit: i32, failed: &Value) -> Result<i32> {
    if exit == 1 && crate::session_display::incomplete_notice(failed).is_none() {
        bail!(
            "Session {id} failed: {}",
            failed["errorMessage"]
                .as_str()
                .unwrap_or("inspect its saved log for details")
        );
    }
    Ok(exit)
}
fn log_lifecycle_block(
    store: &SessionStore,
    id: &str,
    started: &Value,
    engine: &str,
) -> Result<()> {
    let block = lifecycle_block(started);
    if !block.is_empty()
        && let Some(model) = started["model"].as_str()
    {
        if engine == "api" {
            for line in &block {
                println!("{line}");
            }
        }
        store.append_log(id, Some(model), &format!("{}\n", block.join("\n")))?;
    }
    Ok(())
}
fn record_failure_log(
    store: &SessionStore,
    id: &str,
    error: &anyhow::Error,
) -> Option<Vec<String>> {
    match execution::log_failure(store, id, error) {
        Ok(lines) => Some(lines),
        Err(log_error) => {
            eprintln!("Unable to log the session failure: {log_error:#}");
            None
        }
    }
}
#[cfg(test)]
mod a4_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finish_lines_name_a_model_without_reasoning_and_an_exact_estimate() {
        let body = json!({"input":[{"content":[{"text":"PUBLIC finish prompt"}]}]});
        let estimated = crate::tokenizer::estimate_request(&body).unwrap();
        let committed = execution::CommittedRequest {
            version: 1,
            reservation_id: "PUBLIC-reservation".into(),
            session_id: "PUBLIC-session".into(),
            route: crate::providers::Route {
                model: "gpt-6-astra".into(),
                provider_label: "OpenAI".into(),
                base_url: "https://api.openai.com/v1".into(),
                key_source: "PUBLIC_API_KEY".into(),
                azure_deployment_name: None,
                transport: crate::providers::ApiTransport::Responses,
            },
            body,
            body_sha256: "PUBLIC-sha".into(),
        };
        let options = json!({"verbose":true,"modelOverrides":{"gpt-6-astra":{"reasoning":null}}});
        let response = json!({"usage":{"input_tokens":estimated}});
        let lines = finish_lines_for(
            "PUBLIC-session",
            &options,
            &committed,
            &json!({}),
            0,
            &response,
        )
        .unwrap();
        let grouped = crate::cli::grouped(estimated);
        assert_eq!(
            lines,
            [
                String::new(),
                format!(
                    "{} \u{b7} gpt-6-astra \u{b7} \u{2191}0 \u{2193}0* \u{21bb}0* \u{394}0* \u{b7} sid=PUBLIC-session",
                    elapsed_compact(0)
                ),
                format!("est\u{2192}actual={grouped}\u{2192}{grouped}"),
            ]
        );
    }
    #[tokio::test]
    async fn detached_fallback_and_exit_helpers_cover_error_paths() {
        assert_eq!(finish_attached_exit("s1", 0, &json!({})).unwrap(), 0);
        assert!(
            finish_attached_exit("s1", 1, &json!({"errorMessage": "boom"}))
                .unwrap_err()
                .to_string()
                .contains("boom")
        );
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        log_lifecycle_block(&store, "unused", &json!({}), "api").unwrap();
        assert!(record_failure_log(&store, "missing-id", &anyhow::anyhow!("boom")).is_none());

        let env = Environment::from([("OPENAI_API_KEY".into(), "PUBLIC-key".into())]);
        let request = execution::resolve(
            &json!({"prompt": "PUBLIC detach fallback", "engine": "api", "model": "gpt-6-astra"}),
            &json!({}),
            &env,
            home.path(),
        )
        .unwrap();
        let (route, _) =
            crate::providers::resolve_route("gpt-6-astra", &request.options, &env).unwrap();
        let missing_exe = home.path().join("missing-alcuin-exe");

        // wait=false refuses inline fallback after detach launch failure.
        let s1 = execution::prepare(&store, &request, home.path(), route.clone()).unwrap();
        let id1 = s1["id"].as_str().unwrap();
        let err = run_session_with_exe(
            &store,
            id1,
            &request,
            false,
            &env,
            Some((route.clone(), Secret::new("PUBLIC-key".into()))),
            None,
            &CancellationToken::new(),
            Some(&missing_exe),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Unable to start in background"),
            "{err:#}"
        );

        // wait=true falls back to inline execution after detach launch failure.
        let request2 = execution::resolve(
            &json!({"prompt": "PUBLIC detach fallback 2", "engine": "api", "model": "gpt-6-astra"}),
            &json!({}),
            &env,
            home.path(),
        )
        .unwrap();
        let s2 = execution::prepare(&store, &request2, home.path(), route.clone()).unwrap();
        let id2 = s2["id"].as_str().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let exit = run_session_with_exe(
            &store,
            id2,
            &request2,
            true,
            &env,
            Some((route, Secret::new("PUBLIC-key".into()))),
            None,
            &cancel,
            Some(&missing_exe),
        )
        .await
        .unwrap();
        assert_eq!(exit, 130);
    }
}
#[cfg(test)]
#[path = "cli_execution_coverage_tests.rs"]
mod coverage_tests;
