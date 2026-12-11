use crate::{
    config::{self, Environment},
    execution, grounding,
    process::ProcessIdentity,
    project_sources, prompts,
    providers::{self, HttpProvider},
    sessions::{self, SessionStore},
};
use anyhow::{Context, Result, bail};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::*,
    service::{Peer, RequestContext},
    task_manager::{TaskContext, TaskExit, TaskManager, TaskOptions},
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU8, Ordering},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

tokio::task_local! {
    /// The calling request's MCP log channel (reference `context.mcpReq.log`).
    static LOG: tokio::sync::mpsc::UnboundedSender<String>;
}
/// The client's `logging/setLevel` as LoggingLevel order plus one; 0 until a client sets one.
static LOG_LEVEL: AtomicU8 = AtomicU8::new(0);
/// Sends one info-level log line to the calling MCP client, as the reference sendLog does.
fn notify(line: &str) {
    if LOG_LEVEL.load(Ordering::Relaxed) <= 2 {
        let _ = LOG.try_with(|log| log.send(line.to_owned()));
    }
}
/// Streams new session-log lines to the MCP client whilst `run` executes.
async fn follow_log<T>(store: &SessionStore, id: &str, run: impl Future<Output = T>) -> T {
    if LOG.try_with(|_| ()).is_err() {
        return run.await;
    }
    tokio::pin!(run);
    let mut forward = LogForward::default();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            output = &mut run => {
                forward.step(store, id, true);
                return output;
            }
            _ = tick.tick() => forward.step(store, id, false),
        }
    }
}
/// The most of one log line that a notification carries.
const MAX_FORWARDED_LINE_BYTES: usize = 8 * 1024;
/// The most one call forwards; the session keeps the whole log.
const MAX_FORWARDED_BYTES: usize = 64 * 1024;
#[derive(Default)]
struct LogForward {
    offset: usize,
    bytes: usize,
    stopped: bool,
}
impl LogForward {
    // shortcut: rereads the composed session log each tick until the budget ends forwarding,
    // which is linear in the log size; per-file offset readers are the upgrade path.
    fn step(&mut self, store: &SessionStore, id: &str, done: bool) {
        if self.stopped {
            return;
        }
        let Ok(log) = store.log(id) else { return };
        let Some(fresh) = log.get(self.offset..) else {
            return;
        };
        let end = if done {
            fresh.len()
        } else {
            fresh.rfind('\n').map_or(0, |index| index + 1)
        };
        for line in fresh[..end].lines() {
            let line = &line[..line.floor_char_boundary(MAX_FORWARDED_LINE_BYTES)];
            // The stripped newline counts too, so blank lines cannot escape the limit.
            let cost = line.len() + 1;
            if self.bytes + cost > MAX_FORWARDED_BYTES {
                notify("Log forwarding stopped at its limit; the session keeps the whole log.");
                self.stopped = true;
                return;
            }
            notify(line);
            self.bytes += cost;
        }
        self.offset += end;
    }
}

#[derive(Clone)]
pub struct AlcuinMcp {
    pub store: SessionStore,
    pub cwd: PathBuf,
    pub env: Environment,
}
/// SEP-2663 tasks: consults from clients that declare the tasks extension.
// shortcut: one store per process, which fits the one stdio server a process runs and keeps
// `AlcuinMcp` constructible as before; a field on the server is the upgrade path if a process
// ever serves several clients.
static TASKS: std::sync::LazyLock<TaskManager> = std::sync::LazyLock::new(TaskManager::new);
/// Cancelled when the stdio server stops, so a task consult is cancelled at EOF as a synchronous
/// one is, through rmcp's request token.
static SHUTDOWN: std::sync::LazyLock<CancellationToken> =
    std::sync::LazyLock::new(CancellationToken::new);
impl AlcuinMcp {
    pub fn tools() -> Vec<Tool> {
        serde_json::from_str::<ListToolsResult>(include_str!("../fixtures/mcp-tools.json"))
            .expect("immutable MCP tool fixture")
            .tools
    }
    pub async fn invoke(
        &self,
        name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<CallToolResult> {
        let tool = Self::tools()
            .into_iter()
            .find(|t| t.name == name)
            .context("Unknown MCP tool")?;
        let schema = Value::Object((*tool.input_schema).clone());
        validate_input(&arguments, &schema, "input")?;
        if let Some(id) = arguments["id"].as_str() {
            sessions::assert_id(id)?;
        }
        match name {
            "sessions" => self.sessions(&arguments),
            "wait" => self.wait(&arguments, cancel).await,
            "ground" => self.ground(&arguments),
            "consult" => self.consult(arguments, cancel).await,
            // The fixture lookup above admits only these 5 names, so this is project_sources.
            _ => {
                // Reference buildProjectSourcesBrowserConfig: the environment names apply here too.
                let overrides = project_sources_overrides(&self.env);
                self.project_sources(&arguments, &overrides, cancel).await
            }
        }
    }
    /// Runs a tool, forwarding its log lines to the client as logging notifications.
    async fn logged_invoke(
        &self,
        peer: Peer<RoleServer>,
        name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> CallToolResult {
        let (log, mut lines) = tokio::sync::mpsc::unbounded_channel::<String>();
        // The maintained 2025 MCP surface still carries logging notifications.
        #[allow(deprecated)]
        let forward = tokio::spawn(async move {
            while let Some(text) = lines.recv().await {
                let bytes = text.len();
                let _ = peer
                    .notify_logging_message(LoggingMessageNotificationParam::new(
                        LoggingLevel::Info,
                        json!({"text":text,"bytes":bytes}),
                    ))
                    .await;
            }
        });
        let result = match LOG.scope(log, self.invoke(name, arguments, cancel)).await {
            Ok(value) => value,
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error.to_string())]),
        };
        // Log lines precede the result, as the reference awaits each send in order.
        let _ = forward.await;
        result
    }
    /// Runs a consult as an SEP-2663 task. `tasks/cancel`, or the server stopping, cancels the
    /// run, which settles as `cancelled` with the run's error as its status message if it then
    /// fails, and as `completed` if its answer was already saved.
    async fn consult_task(
        self,
        peer: Peer<RoleServer>,
        arguments: Value,
        task: TaskContext,
    ) -> std::result::Result<CallToolResult, TaskExit> {
        let cancel = SHUTDOWN.child_token();
        let relay = tokio::spawn({
            let cancel = cancel.clone();
            let task = task.clone();
            async move {
                task.cancelled().await;
                cancel.cancel();
            }
        });
        let result = self
            .logged_invoke(peer, "consult", arguments, &cancel)
            .await;
        relay.abort();
        if cancel.is_cancelled() && result.is_error == Some(true) {
            // Keeps the session ID and any warning that the request may have been sent.
            let text = result
                .content
                .iter()
                .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            task.set_status_message(text);
            return Err(TaskExit::Cancelled);
        }
        Ok(result)
    }
    /// MCP callers see only sessions started in or below the server's working directory unless
    /// the user opts in; a session without a recorded directory counts as outside.
    fn in_project(&self, meta: &Value) -> bool {
        self.opted_in("ORACLE_MCP_ALL_SESSIONS")
            || meta["cwd"].as_str().is_some_and(|cwd| {
                prompts::within(
                    &prompts::absolute(std::path::Path::new(cwd), "."),
                    &prompts::absolute(&self.cwd, "."),
                )
            })
    }
    fn project_session(&self, id: &str) -> Result<Value> {
        let meta = self.store.require(id)?;
        anyhow::ensure!(
            self.in_project(&meta),
            "Session \"{id}\" was started outside this MCP server's working directory. Set ORACLE_MCP_ALL_SESSIONS=1 to read sessions from every project."
        );
        Ok(meta)
    }
    fn sessions(&self, input: &Value) -> Result<CallToolResult> {
        if let Some(id) = input["id"].as_str() {
            let meta = self.store.reported(id, self.project_session(id)?)?;
            if input["detail"] == true {
                let log = self.store.log(id)?;
                let mut session = json!({"metadata":meta,"log":log});
                if let Some(request) = self.store.request(id)? {
                    session["request"] = request;
                }
                return Ok(tool_result(log, json!({"session":session})));
            }
            return Ok(tool_result(
                session_line(&meta),
                json!({"entries":[session_entry(&meta)],"total":1,"truncated":false}),
            ));
        }
        let hours = input["hours"].as_f64().unwrap_or(24.0);
        let include_all = input["includeAll"] == true;
        let entries = self
            .store
            .list_created_since(true, (!include_all).then_some(hours))?
            .into_iter()
            .filter(|entry| !crate::browser_attempt::internal(entry) && self.in_project(entry))
            .map(|mut entry| {
                entry["status"] = self.store.listed_status(&entry);
                entry
            })
            .collect();
        let (entries, total, truncated) = sessions::filter_range(
            entries,
            hours,
            include_all,
            input["limit"].as_f64().unwrap_or(100.0).max(0.0) as usize,
        );
        let text = entries
            .iter()
            .map(session_line)
            .collect::<Vec<_>>()
            .join("\n");
        Ok(tool_result(
            text,
            json!({"entries":entries.iter().map(session_entry).collect::<Vec<_>>(),"total":total,"truncated":truncated}),
        ))
    }
    async fn wait(&self, input: &Value, cancel: &CancellationToken) -> Result<CallToolResult> {
        let id = input["id"].as_str().context("Session id is required.")?;
        self.project_session(id)?;
        let timeout = input["timeoutMs"]
            .as_f64()
            .map(|n| Duration::from_secs_f64(n / 1000.0));
        let (meta, timed_out) = self.store.wait(id, timeout, cancel).await?;
        // The answer a consult withheld for missing its schema is withheld here too.
        let schema_check = crate::output_schema::check_session(&self.store, id)?;
        if let Some(result) = schema_check
            .as_ref()
            .filter(|result| result["valid"] == false)
        {
            return schema_refusal(id, result);
        }
        let output = saved_answer(&self.store, id, &meta)?;
        let log = log_tail(&self.store.log(id)?, 4000);
        let wait_status = if timed_out { "timed_out" } else { "terminal" };
        let text = format!(
            "Session {} ({}; wait={wait_status})\n{}",
            meta["id"].as_str().unwrap_or(id),
            meta["status"].as_str().unwrap_or("unknown"),
            answer_or_log(&output, &log)
        );
        let mut structured = json!({"sessionId":meta["id"],"status":meta["status"],"waitStatus":wait_status,"timedOut":timed_out,"cancelled":meta["status"]=="cancelled","output":output,"log":log});
        add_summaries(&mut structured, &meta);
        if let Some(result) = schema_check {
            structured["outputSchema"] = result;
        }
        Ok(tool_result(text, structured))
    }
    /// Refuses a configuration file that failed to load: its warning would reach only the
    /// server's stderr, and the run would go ahead without the settings it holds.
    pub(crate) fn configured(&self) -> Result<Value> {
        let loaded = config::load(
            self.store.home(),
            &self.cwd,
            self.env
                .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(PathBuf::from)
                .as_deref(),
            true,
        );
        anyhow::ensure!(
            loaded.warnings.is_empty(),
            "{}. Fix or remove that file, then retry.",
            loaded.warnings.join("; ")
        );
        Ok(loaded.config)
    }
    fn opted_in(&self, name: &str) -> bool {
        self.env.get(name).is_some_and(|s| {
            matches!(
                s.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    }
    /// MCP callers read files only inside the server's working directory unless the user opts in.
    fn confine_files(&self, input: &Value) -> Result<()> {
        if self.opted_in("ORACLE_MCP_ALLOW_EXTERNAL_INPUT") {
            return Ok(());
        }
        let files = input["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        prompts::confine_inputs(&files, &self.cwd, &self.cwd)
    }
    fn ground(&self, input: &Value) -> Result<CallToolResult> {
        let id = input["id"].as_str().context("Session id is required.")?;
        let meta = self.project_session(id)?;
        // Applies only when the session kept no copy of what it sent and its files are read.
        let root = (!self.opted_in("ORACLE_MCP_ALLOW_EXTERNAL_INPUT")).then_some(&*self.cwd);
        let report = grounding::session_report(&self.store, id, root)?;
        let mut structured = serde_json::to_value(&report)?;
        structured["sessionId"] = meta["id"].clone();
        structured["flagged"] = json!(report.flagged());
        Ok(tool_result(grounding::format_report(&report), structured))
    }
    async fn consult(
        &self,
        mut input: Value,
        cancel: &CancellationToken,
    ) -> Result<CallToolResult> {
        if input["preset"] == "chatgpt-pro-heavy" {
            for (key, value) in [
                ("engine", "browser"),
                ("model", "gpt-6-pro"),
                ("browserThinkingTime", "pro"),
            ] {
                if input.get(key).is_none() {
                    input[key] = json!(value);
                }
            }
        }
        self.confine_files(&input)?;
        if let Some(text) = input["outputSchema"].as_str() {
            anyhow::ensure!(
                input["waitForCompletion"] != false,
                "outputSchema needs a run that waits for its answer: leave waitForCompletion unset."
            );
            input["outputSchema"] = crate::output_schema::parse(text)?;
        }
        let config = self.configured()?;
        input["waitPreference"] = json!(input["waitForCompletion"] != false);
        let request = execution::resolve_mcp(&input, &config, &self.env, &self.cwd)?;
        if input["dryRun"] == true {
            if request.engine == "api" {
                let (route, _) = providers::resolve_route(
                    request.options["model"].as_str().context("Missing model")?,
                    &request.options,
                    &self.env,
                )?;
                providers::require_responses(&route)?;
            }
            let resolved = execution::dry_run_resolved(&request);
            let mut lines = dry_run_summary(&request)?;
            lines.extend(execution::dry_run_lines(&resolved));
            for line in &lines {
                notify(line);
            }
            let output = lines.join("\n").trim().to_owned();
            return Ok(tool_result(
                output.clone(),
                json!({"status":"dry-run","output":output,"dryRun":true,"resolved":resolved}),
            ));
        }
        let remote = (request.engine == "browser")
            .then(|| crate::remote_session::Connection::resolve(&request.browser, &self.env))
            .flatten();
        if remote.is_some() && input["waitForCompletion"] == false {
            bail!(
                "Detached MCP consults are not supported with a remote browser service yet. Keep waitForCompletion:true for this run."
            );
        }
        if input["waitForCompletion"] == false
            && self
                .env
                .get("ORACLE_NO_DETACH")
                .is_some_and(|value| value == "1")
        {
            bail!(
                "Detached MCP consults are disabled by ORACLE_NO_DETACH=1. Remove it or keep waitForCompletion:true."
            );
        }
        // Reference ensureBrowserAvailable, before any session exists.
        let (eng, rem) = (&request.engine, remote.is_some());
        require_local_chrome(eng, rem, &self.env, crate::browser_detect::chrome)?;
        if let Some(connection) = &remote
            && connection.token.is_none()
        {
            bail!(
                "Remote host configured ({}) but remote token is missing. Run `alcuin bridge client --connect <...>` or set ORACLE_REMOTE_TOKEN.",
                connection.host
            );
        }
        let (session, provider) = if let Some(connection) = &remote {
            (
                crate::remote_session::prepare(&self.store, &request, &self.cwd, connection)?,
                None,
            )
        } else if request.engine == "browser" {
            (
                crate::browser_runner::prepare(&self.store, &request, &self.cwd)?,
                None,
            )
        } else {
            let (route, key) = providers::resolve_route(
                request.options["model"].as_str().context("Missing model")?,
                &request.options,
                &self.env,
            )?;
            let key = key.with_context(|| providers::missing_key_message(&route))?;
            let session = execution::prepare(&self.store, &request, &self.cwd, route.clone())?;
            let id = session["id"].as_str().context("Missing session ID")?;
            let body = execution::committed_request(&self.store, id)?.body;
            let api_header = crate::cli_execution::api_header;
            let header = api_header(&request, &route, &key, &body, &self.cwd)?;
            let provider =
                HttpProvider::new(route, key, execution::http_timeout(&request.options)?)?;
            (session, Some((provider, header)))
        };
        let id = session["id"].as_str().context("Missing session ID")?;
        if input["waitForCompletion"] == false {
            let executable = crate::process::cli_executable()?;
            let worker_env = remote
                .as_ref()
                .map(|connection| connection.worker_environment(&self.env));
            // The session stays for recovery rather than becoming an error: a worker that
            // started before the failure may already have dispatched.
            execution::launch_detached_with_bootstrap(
                &self.store,
                id,
                &executable,
                worker_env.as_ref().unwrap_or(&self.env),
                request.cookie_bootstrap.as_ref(),
                crate::perf::session_value(
                    self.env.get("ORACLE_PERF_TRACE").map(String::as_str),
                    id,
                ),
            )
            .await
            .map_err(|error| anyhow::anyhow!("Unable to start detached session {id}: {error}"))?;
            let current = self.store.require(id)?;
            let mut structured =
                json!({"sessionId":id,"status":current["status"],"output":"","detached":true});
            add_summaries(&mut structured, &current);
            return Ok(tool_result(
                format!(
                    "Session {id} ({}; detached)\nUse the wait tool with id={} to wait without polling.",
                    current["status"].as_str().unwrap_or("running"),
                    json!(id)
                ),
                structured,
            ));
        }
        let identity = ProcessIdentity::current()?;
        execution::start_owner(&self.store, id, &identity, false)?;
        // shortcut: the perf trace is process-global, so concurrent traced consults share one
        // trace; a per-run trace handle is the upgrade path.
        let traced =
            crate::perf::session_value(self.env.get("ORACLE_PERF_TRACE").map(String::as_str), id);
        let tracing = traced.is_some();
        if tracing {
            crate::perf::start(traced, &[], &self.cwd);
        }
        let run = async {
            if let Some(connection) = &remote {
                crate::remote_session::execute(&self.store, id, connection, &identity, cancel).await
            } else if request.engine == "browser" {
                crate::browser_runner::run_native_authenticated(
                    &self.store,
                    id,
                    &self.env,
                    &identity,
                    cancel,
                    request.cookie_bootstrap.as_ref(),
                )
                .await
            } else {
                let (provider, header) = provider.as_ref().context("Missing API provider")?;
                // Reference performSessionRun log: the preamble, answer and finish lines.
                let text = format!("{}\n", header.join("\n"));
                self.store
                    .append_log(id, Some(&provider.route().model), &text)?;
                execution::execute_logged(&self.store, id, provider, &identity, cancel, None).await
            }
        };
        let result = follow_log(&self.store, id, run).await;
        if tracing {
            crate::perf::flush(i32::from(result.is_err()));
        }
        let meta = self.store.require(id)?;
        if let Err(error) = result {
            let line = format!("Run failed: {error}");
            notify(&line);
            self.store
                .append_log(id, meta["model"].as_str(), &format!("{line}\n"))?;
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Session {id} failed: {error}"
            ))]));
        }
        let schema_check = crate::output_schema::check_session(&self.store, id)?;
        if let Some(result) = schema_check
            .as_ref()
            .filter(|result| result["valid"] == false)
        {
            return schema_refusal(id, result);
        }
        let output = saved_answer(&self.store, id, &meta)?;
        let log = log_tail(&self.store.log(id)?, 4000);
        let mut structured =
            json!({"sessionId":id,"status":meta["status"],"output":output,"log":log});
        add_summaries(&mut structured, &meta);
        if let Some(result) = schema_check {
            structured["outputSchema"] = result;
        }
        let mut response = tool_result(
            format!(
                "Session {id} ({})\n{}",
                meta["status"].as_str().unwrap_or("unknown"),
                answer_or_log(&output, &log)
            )
            .trim()
            .to_owned(),
            structured,
        );
        append_pending_cleanup_notice(&mut response, &meta);
        Ok(response)
    }
    pub(crate) async fn project_sources(
        &self,
        input: &Value,
        browser_overrides: &Value,
        cancel: &CancellationToken,
    ) -> Result<CallToolResult> {
        let started = Instant::now();
        let operation = input["operation"]
            .as_str()
            .context("Missing Project Sources operation")?;
        anyhow::ensure!(
            operation != "add" || input["dryRun"] == true,
            "Temporary Chat policy forbids persistent Project Sources uploads; use dryRun to preview locally."
        );
        let mut config = self.configured()?;
        if !config["browser"].is_object() {
            config["browser"] = json!({});
        }
        for (key, value) in browser_overrides.as_object().into_iter().flatten() {
            config["browser"][key] = value.clone();
        }
        if crate::remote_session::Connection::resolve(&config["browser"], &self.env).is_some() {
            bail!(
                "project_sources v1 must run on the signed-in browser host; remote alcuin serve support is not enabled yet."
            );
        }
        let url = project_sources::normalise_url(
            input["chatgptUrl"]
                .as_str()
                .or(config["browser"]["chatgptUrl"].as_str())
                .or(config["browser"]["url"].as_str())
                .unwrap_or(""),
        )?;
        let files = if operation == "add" {
            self.confine_files(input)?;
            let inputs = input["files"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| v.as_str().unwrap_or("").to_owned())
                .collect::<Vec<_>>();
            prompts::resolve_files(
                &inputs,
                &self.cwd,
                project_sources::maximum_file_bytes(input, &config, &self.env)?,
                false,
            )?
        } else {
            vec![]
        };
        anyhow::ensure!(
            operation != "add" || !files.is_empty(),
            "Project Sources add requires at least one file."
        );
        if input["dryRun"] != true {
            let mut browser =
                project_sources::browser_config(&config["browser"], input, &self.env)?;
            let bootstrap =
                crate::browser_auth::prepare_config(input, &mut browser, &self.env, &self.cwd)?;
            let result = project_sources::run(
                project_sources::Request {
                    operation,
                    project_url: &url,
                    files: &files,
                    config: browser,
                },
                &self.env,
                &self.cwd,
                cancel,
                bootstrap.as_ref(),
                // Node prints these on stdout; stderr keeps `--json` and MCP stdout parseable.
                &|line| eprintln!("{line}"),
            )
            .await?;
            return Ok(tool_result(
                format!(
                    "Project Sources {operation} completed: {} source(s).",
                    result["sourcesAfter"].as_array().map_or(0, Vec::len)
                ),
                result,
            ));
        }
        Ok(tool_result(
            format!(
                "Project Sources {operation} dry run: {} planned upload(s).",
                files.len()
            ),
            json!({"status":"dry-run","operation":operation,"projectUrl":url,"dryRun":true,"plannedUploads":project_sources::upload_plan(&files),"warnings":[],"tookMs":started.elapsed().as_millis() as u64}),
        ))
    }
    pub fn resource(&self, uri: &str) -> Result<Value> {
        let tail = uri
            .strip_prefix("oracle-session://")
            .context("Unsupported resource URI")?;
        let (id, kind) = tail.split_once('/').context("Missing id or kind")?;
        let id = decode_component(id)?;
        let kind = decode_component(kind)?;
        sessions::assert_id(&id)?;
        let text = match kind.as_str() {
            "metadata" => serde_json::to_string_pretty(&self.project_session(&id)?)?,
            "log" => {
                self.project_session(&id)?;
                self.store.log(&id)?
            }
            "request" => {
                self.project_session(&id)?;
                match self.store.request(&id)? {
                    Some(value) => serde_json::to_string_pretty(&value)?,
                    None => {
                        std::fs::read_to_string(self.store.directory(&id)?.join("request.json"))?
                    }
                }
            }
            _ => bail!("Unsupported resource kind: {kind}"),
        };
        Ok(json!({"contents":[{"uri":uri,"text":text}]}))
    }
}
/// The initialise fixture with the reference serverInfo.version: the package version.
fn initialize_info(fixture: &str) -> Value {
    let mut info: Value = serde_json::from_str(fixture).expect("immutable MCP initialise fixture");
    info["serverInfo"]["version"] = json!(env!("CARGO_PKG_VERSION"));
    info
}
impl ServerHandler for AlcuinMcp {
    fn get_info(&self) -> ServerConfig {
        serde_json::from_value(initialize_info(include_str!(
            "../fixtures/mcp-initialize.json"
        )))
        .expect("immutable MCP initialise fixture")
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        Ok(
            serde_json::from_str(include_str!("../fixtures/mcp-tools.json"))
                .expect("immutable tool fixture"),
        )
    }
    async fn list_resource_templates(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourceTemplatesResult, ErrorData> {
        Ok(
            serde_json::from_str(include_str!("../fixtures/mcp-resources.json"))
                .expect("immutable resource fixture"),
        )
    }
    async fn list_resources(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::default())
    }
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, ErrorData> {
        let value = self
            .resource(&request.uri)
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
        let result: ReadResourceResult = serde_json::from_value(value)
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        Ok(result.into())
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        if !Self::tools().iter().any(|t| t.name == request.name) {
            return Err(ErrorData::invalid_params("Unknown MCP tool", None));
        }
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        // A consult runs as a task only for a request that declares the tasks extension, so a
        // client that backgrounds tasks need not hold the call open; every other client keeps
        // the synchronous result.
        if request.name == "consult"
            && context
                .client_capabilities()
                .is_some_and(|capabilities| capabilities.supports_tasks())
        {
            let server = self.clone();
            let peer = context.peer.clone();
            // shortcut: no TTL, because rmcp fails a task when its TTL passes and a consult has
            // no upper bound, so finished tasks stay until the server exits; evicting them a
            // while after they finish is the upgrade path.
            let task = TASKS.spawn(TaskOptions::new().with_ttl_ms(None), move |task| {
                Box::pin(server.consult_task(peer, arguments, task))
            });
            return Ok(CreateTaskResult::new(task).into());
        }
        Ok(self
            .logged_invoke(context.peer.clone(), &request.name, arguments, &context.ct)
            .await
            .into())
    }
    async fn get_task(
        &self,
        request: GetTaskParams,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<GetTaskResult, ErrorData> {
        TASKS.get_task(&request.task_id).map(GetTaskResult::new)
    }
    async fn update_task(
        &self,
        request: UpdateTaskParams,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        // A consult asks for no input, so every response is to an unknown key and is ignored.
        TASKS.update_task(&request.task_id, request.input_responses)
    }
    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        TASKS.cancel_task(&request.task_id)
    }
    // The maintained 2025 MCP surface still advertises logging.
    #[allow(deprecated)]
    async fn set_level(
        &self,
        request: SetLevelRequestParams,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        LOG_LEVEL.store(request.level as u8 + 1, Ordering::Relaxed);
        Ok(())
    }
}
struct EofReader<T> {
    inner: T,
    closed: CancellationToken,
}

impl<T: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for EofReader<T> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        let has_room = buffer.remaining() > 0;
        let result = std::pin::Pin::new(&mut this.inner).poll_read(context, buffer);
        if has_room
            && matches!(&result, std::task::Poll::Ready(Ok(())))
            && buffer.filled().len() == before
        {
            this.closed.cancel();
        }
        result
    }
}

/// Serves MCP over stdio for `alcuin-mcp` and the `alcuin oracle-mcp` alias.
pub async fn serve_stdio() -> Result<()> {
    let env = crate::config::runtime_environment();
    let home = crate::config::oracle_home(&env)?;
    serve(AlcuinMcp {
        store: SessionStore::new(home),
        cwd: std::env::current_dir()?,
        env,
    })
    .await
}
pub async fn serve(server: AlcuinMcp) -> Result<()> {
    // Inline browser consultations and Project Sources own Chrome in this process.
    crate::browser_signal::install();
    crate::browser_signal::exit_on_ctrl_c();
    let closed = CancellationToken::new();
    let reader = EofReader {
        inner: tokio::io::stdin(),
        closed: closed.clone(),
    };
    let running = server.serve((reader, tokio::io::stdout())).await?;
    let cancellation = running.cancellation_token();
    let watcher = tokio::spawn(async move {
        closed.cancelled().await;
        SHUTDOWN.cancel();
        cancellation.cancel();
    });
    let result = running.waiting().await;
    watcher.abort();
    let _ = watcher.await;
    // Task consults get the drain rmcp gives synchronous requests at EOF to settle as cancelled.
    SHUTDOWN.cancel();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while TASKS.running_task_count() > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    result?;
    Ok(())
}
/// Reference runDryRunSummary lines, before the resolved-request lines.
fn dry_run_summary(request: &execution::ResolvedRequest) -> Result<Vec<String>> {
    if request.engine != "browser" {
        return crate::cli::api_preview_lines(request);
    }
    let (opts, tmp) = (&request.options, std::env::temp_dir());
    let (text, sys) = (
        opts["prompt"].as_str().unwrap_or(""),
        opts["system"].as_str(),
    );
    let assemble = crate::browser_prompt::BrowserPrompt::assemble;
    let mut prompt = assemble(&request.files, text, sys, opts, &tmp)?;
    let lines = prompt.preview_lines(
        &request.browser_preview,
        request.options["model"].as_str().unwrap_or("gpt-6-pro"),
        "dry-run",
        request.options["browserFollowUps"]
            .as_array()
            .map_or(&[], Vec::as_slice),
    );
    prompt.cleanup()?;
    lines
}
fn project_sources_overrides(env: &Environment) -> Value {
    let mut overrides = json!({});
    if let Some(names) = project_sources::cookie_names(None, env) {
        overrides["cookieNames"] = names;
    }
    overrides
}
fn require_local_chrome(
    engine: &str,
    has_remote: bool,
    env: &Environment,
    detected: impl FnOnce(&Environment) -> Option<PathBuf>,
) -> Result<()> {
    if engine == "browser"
        && !has_remote
        && env.get("CHROME_PATH").is_none_or(String::is_empty)
        && detected(env).is_none()
    {
        bail!("Browser engine unavailable: no Chrome installation found and CHROME_PATH is unset.");
    }
    Ok(())
}
fn append_pending_cleanup_notice(response: &mut CallToolResult, meta: &Value) {
    if meta["status"] == "completed"
        && (meta["cleanupWarning"].is_string()
            || (meta["recoveryRequired"] == true
                && meta["browser"]["runtime"]["targetDispositionPending"] == true))
    {
        response.content.push(ContentBlock::text(
            "Answer saved. Owned browser tab cleanup is pending.",
        ));
    }
}
fn tool_result(text: impl Into<String>, structured: Value) -> CallToolResult {
    // Parsing the source wire shape avoids constructor-only fields on older MCP peers. One
    // text block with any structured value and no resultType always parses.
    serde_json::from_value(
        json!({"content":[{"type":"text","text":text.into()}],"structuredContent":structured}),
    )
    .expect("a text block with structured content is a valid tool result")
}
/// The error for an answer that missed its schema: the reasons and the check result, not the answer.
fn schema_refusal(id: &str, result: &Value) -> Result<CallToolResult> {
    let text = format!("Session {id}: {}", crate::output_schema::mismatch(result));
    let structured = json!({"sessionId":id,"outputSchema":result});
    let mut refusal = tool_result(text, structured);
    refusal.is_error = Some(true);
    Ok(refusal)
}
fn session_entry(meta: &Value) -> Value {
    select(meta, &["id", "createdAt", "status", "model", "mode"])
}
fn session_line(meta: &Value) -> String {
    format!(
        "{} | {} | {} | {}",
        meta["createdAt"].as_str().unwrap_or(""),
        meta["status"].as_str().unwrap_or("unknown"),
        meta["model"].as_str().unwrap_or("n/a"),
        meta["id"].as_str().unwrap_or("")
    )
}
/// The whole saved answer, or nothing whilst the session has saved none.
pub(crate) fn saved_answer(store: &SessionStore, id: &str, meta: &Value) -> Result<String> {
    if !(meta["browser"]["capturedAnswer"].is_object() || meta["capturedAnswer"].is_object()) {
        return Ok(String::new());
    }
    String::from_utf8(crate::browser_runner::captured(store, id)?)
        .context("Saved answer is not UTF-8")
}
fn answer_or_log<'a>(answer: &'a str, log: &'a str) -> &'a str {
    match (answer.is_empty(), log.is_empty()) {
        (false, _) => answer,
        (true, false) => log,
        (true, true) => "(log empty)",
    }
}
/// The last `max` UTF-16 units, as the reference `log.slice(-max)`; a split pair is dropped.
pub fn log_tail(log: &str, max: usize) -> String {
    let mut units = 0;
    let start = log
        .char_indices()
        .rev()
        .take_while(|(_, character)| {
            units += character.len_utf16();
            units <= max
        })
        .last()
        .map_or(log.len(), |(index, _)| index);
    log[start..].to_owned()
}
fn select(value: &Value, keys: &[&str]) -> Value {
    let mut out = json!({});
    for key in keys {
        if let Some(v) = value.get(*key).filter(|v| !v.is_null()) {
            out[*key] = v.clone();
        }
    }
    out
}
/// The picker evidence that crosses this public boundary: these fields only.
const SELECTION_EVIDENCE: [(&str, &[&str]); 2] = [
    (
        "modelSelection",
        &[
            "requestedModel",
            "resolvedLabel",
            "observedLabel",
            "status",
            "strategy",
            "verified",
            "source",
            "capturedAt",
        ],
    ),
    (
        "thinkingSelection",
        &[
            "requestedLevel",
            "resolvedLabel",
            "observedModelLabel",
            "status",
            "verified",
            "strictFailClosed",
            "source",
            "capturedAt",
        ],
    ),
];
pub fn add_summaries(out: &mut Value, meta: &Value) {
    if meta["status"] == "completed"
        && (meta["cleanupWarning"].is_string()
            || (meta["recoveryRequired"] == true
                && meta["browser"]["runtime"]["targetDispositionPending"] == true))
    {
        out["browserCleanup"] = json!({"state":"pending","recoveryRequired":true});
    }
    if let Some(runs) = meta["models"].as_array().filter(|a| !a.is_empty()) {
        out["models"] = json!(
            runs.iter()
                .map(|run| {
                    let mut summary = select(
                        run,
                        &[
                            "model",
                            "effectiveModel",
                            "status",
                            "startedAt",
                            "completedAt",
                            "usage",
                        ],
                    );
                    if run["response"].is_object() {
                        summary["response"] = select(
                            &run["response"],
                            &["id", "requestId", "status", "incompleteReason"],
                        );
                    }
                    if run["error"].is_object() {
                        summary["error"] = select(&run["error"], &["category", "message"]);
                    }
                    if let Some(path) = run["log"]["path"].as_str() {
                        summary["logPath"] = json!(path);
                    }
                    summary
                })
                .collect::<Vec<_>>()
        );
    }
    for (key, fields) in SELECTION_EVIDENCE {
        let browser = &meta["browser"];
        if let Some(evidence) = [&browser[key], &browser["runtime"][key]]
            .into_iter()
            .find(|evidence| evidence.is_object())
        {
            let mut summary = select(evidence, fields);
            if key == "thinkingSelection"
                && let Some(level) =
                    crate::policy::nonempty(evidence["observation"]["selectedLevel"].as_str())
            {
                summary["observedLevel"] = json!(level);
            }
            out[key] = summary;
        }
    }
    if let Some(artifacts) = meta["artifacts"].as_array().filter(|a| !a.is_empty()) {
        out["artifacts"] = json!(
            artifacts
                .iter()
                .map(|a| select(a, &["kind", "path", "label", "mimeType", "sizeBytes"]))
                .collect::<Vec<_>>()
        );
        let images = artifacts
            .iter()
            .filter(|a| a["kind"] == "image")
            .map(|a| {
                select(
                    a,
                    &[
                        "kind",
                        "path",
                        "label",
                        "mimeType",
                        "sizeBytes",
                        "alt",
                        "width",
                        "height",
                        "fileId",
                    ],
                )
            })
            .collect::<Vec<_>>();
        if !images.is_empty() {
            out["images"] = json!(images);
        }
    }
    // Arbitrary warning strings can contain credentials and private paths. Only the
    // maintained bounded cleanup warning and the fixed Pro-unavailable warning (once) are
    // allowed across this public boundary.
    let saved = meta["browser"]["warnings"].as_array().into_iter().flatten();
    let fell_back = saved
        .clone()
        .any(|w| w["code"] == "browser-pro-unavailable-fallback" && w["severity"] == "warning");
    let mut warnings=saved.filter_map(|w|{
        if w["code"]!="artifact-staging-cleanup-failed"||w["severity"]!="warning"||!matches!(w["details"]["artifactKind"].as_str(),Some("file"|"image"))||!matches!(w["details"]["origin"].as_str(),Some("local"|"host"|"receiver")){return None;}
        let filename=crate::browser_output::filename(w["details"]["filename"].as_str().filter(|file|!file.is_empty())?);
        Some(json!({"code":"artifact-staging-cleanup-failed","severity":"warning","message":"Artifact publication succeeded and was verified, but staging cleanup failed; residual staging data may remain.","details":{"artifactKind":w["details"]["artifactKind"],"origin":w["details"]["origin"],"filename":filename}}))
    }).collect::<Vec<_>>();
    if fell_back {
        warnings.push(crate::browser_log::pro_fallback_warning());
    }
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
}
/// Checks MCP tool input against its schema; keys the schema does not declare are refused.
pub fn validate_input(value: &Value, schema: &Value, path: &str) -> Result<()> {
    let kind = schema["type"].as_str().unwrap_or("");
    let valid = match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.as_f64().is_some_and(f64::is_finite),
        "integer" => value
            .as_f64()
            .is_some_and(|n| n.fract() == 0.0 && n.abs() <= 9007199254740991.0),
        "boolean" => value.is_boolean(),
        _ => true,
    };
    anyhow::ensure!(valid, "{path}: expected {kind}");
    if let Some(allowed) = schema["enum"].as_array() {
        anyhow::ensure!(allowed.contains(value), "{path}: invalid enum value");
    }
    if let Some(min) = schema["minLength"].as_u64() {
        anyhow::ensure!(
            value
                .as_str()
                .is_some_and(|s| s.encode_utf16().count() as u64 >= min),
            "{}",
            match path {
                "input.prompt" => "Prompt is required.".to_owned(),
                "input.id" => "Session id is required.".to_owned(),
                _ => format!("{path}: must contain at least {min} character(s)"),
            }
        );
    }
    if let Some(min) = schema["minimum"].as_f64() {
        anyhow::ensure!(
            value.as_f64().is_some_and(|n| n >= min),
            "{path}: must be at least {min}"
        );
    }
    if kind == "object" {
        let object = value.as_object().context("Object required")?;
        let properties = schema["properties"]
            .as_object()
            .context("Missing schema properties")?;
        for key in schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            anyhow::ensure!(
                object.contains_key(key),
                "{path}.{key}: required field is missing"
            );
        }
        for (key, value) in object {
            if let Some(child) = properties.get(key) {
                validate_input(value, child, &format!("{path}.{key}"))?;
            } else {
                bail!("Unrecognized key(s) in object: '{key}'");
            }
        }
    }
    if kind == "array" {
        for (index, item) in value
            .as_array()
            .context("Array required")?
            .iter()
            .enumerate()
        {
            validate_input(item, &schema["items"], &format!("{path}[{index}]"))?;
        }
    }
    Ok(())
}
fn decode_component(raw: &str) -> Result<String> {
    let mut bytes = vec![];
    let mut i = 0;
    while i < raw.len() {
        if raw.as_bytes()[i] == b'%' {
            let code = raw.get(i + 1..i + 3).context("Invalid URI escape")?;
            bytes.push(u8::from_str_radix(code, 16)?);
            i += 3;
        } else {
            bytes.push(raw.as_bytes()[i]);
            i += 1;
        }
    }
    Ok(String::from_utf8(bytes)?)
}
#[cfg(test)]
mod log_forwarding_tests {
    use super::*;

    async fn forwarded(log: &str) -> Vec<String> {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let meta = store
            .create(json!({"prompt":"PUBLIC forwarding"}), home.path(), None)
            .unwrap();
        let id = meta["id"].as_str().unwrap();
        store.append_log(id, None, log).unwrap();
        let (sender, mut lines) = tokio::sync::mpsc::unbounded_channel();
        LOG.scope(sender, follow_log(&store, id, async {})).await;
        let mut forwarded = vec![];
        while let Ok(line) = lines.try_recv() {
            forwarded.push(line);
        }
        forwarded
    }

    #[tokio::test]
    async fn forwarding_stops_at_its_budget_and_says_so() {
        let long = "z".repeat(100_000);
        let forwarded = forwarded(&format!("{long}\n{}", "PUBLIC line\n".repeat(50_000))).await;
        assert!(forwarded[0].len() < 9 * 1024, "{}", forwarded[0].len());
        assert!(forwarded.iter().map(String::len).sum::<usize>() < 66 * 1024);
        assert!(
            forwarded.last().unwrap().contains("Log forwarding stopped"),
            "{:?}",
            forwarded.last()
        );
    }

    #[tokio::test]
    async fn blank_lines_count_towards_the_forwarding_budget() {
        let forwarded = forwarded(&"\n".repeat(70_000)).await;
        let count = forwarded.len();
        assert!(count <= MAX_FORWARDED_BYTES + 1, "{count}");
        assert!(
            forwarded.last().unwrap().contains("Log forwarding stopped"),
            "{:?}",
            forwarded.last()
        );
    }
}
#[cfg(test)]
mod initialize_tests {
    #[test]
    fn server_info_reports_the_package_version() {
        let info = super::initialize_info(
            r#"{"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"alcuin-mcp","version":"0.0.0-PUBLIC"}}"#,
        );
        assert_eq!(info["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(info["serverInfo"]["name"], "alcuin-mcp");
    }
}
#[cfg(test)]
mod a4_tests {
    use super::*;

    #[test]
    fn a_request_resource_without_saved_options_serves_the_raw_request_file() {
        let home = tempfile::tempdir().unwrap();
        let server = AlcuinMcp {
            store: SessionStore::new(home.path()),
            cwd: home.path().to_path_buf(),
            env: Environment::default(),
        };
        let id = server
            .store
            .create(json!({"prompt":"PUBLIC-raw-request"}), &server.cwd, None)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let directory = server.store.directory(&id).unwrap();
        let meta_path = directory.join("meta.json");
        let mut meta: Value = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        meta.as_object_mut().unwrap().remove("options");
        std::fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
        // Not JSON, so the stored request has no options to project.
        std::fs::write(directory.join("request.json"), "PUBLIC raw request\n").unwrap();
        assert_eq!(server.store.request(&id).unwrap(), None);
        let resource = server
            .resource(&format!("oracle-session://{id}/request"))
            .unwrap();
        assert_eq!(resource["contents"][0]["text"], "PUBLIC raw request\n");
    }

    #[test]
    fn mcp_helper_branches_cover_cookie_names_missing_chrome_and_cleanup_notice() {
        let env = Environment::from([("ORACLE_BROWSER_COOKIE_NAMES".into(), "a, b".into())]);
        assert_eq!(
            project_sources_overrides(&env)["cookieNames"],
            json!(["a", "b"])
        );
        assert_eq!(project_sources_overrides(&Environment::new()), json!({}));

        assert!(
            require_local_chrome("browser", false, &Environment::new(), |_| None)
                .unwrap_err()
                .to_string()
                .contains("Browser engine unavailable")
        );
        require_local_chrome("api", false, &Environment::new(), |_| None).unwrap();

        let mut res = tool_result("ok", json!({}));
        append_pending_cleanup_notice(&mut res, &json!({"status": "completed"}));
        assert_eq!(res.content.len(), 1);
        append_pending_cleanup_notice(
            &mut res,
            &json!({
                "status": "completed",
                "recoveryRequired": true,
                "browser": { "runtime": { "targetDispositionPending": true } }
            }),
        );
        assert_eq!(res.content.len(), 2);
    }

    #[test]
    fn add_summaries_propagates_observed_picker_fields_only_when_present() {
        let meta = json!({
            "status": "completed",
            "browser": {
                "modelSelection": {
                    "requestedModel": "GPT-6",
                    "resolvedLabel": "GPT-6",
                    "observedLabel": "GPT-6 Pro",
                    "verified": true
                },
                "thinkingSelection": {
                    "requestedLevel": "extra-high",
                    "resolvedLabel": "Extra High",
                    "observedModelLabel": "GPT-6 Pro",
                    "verified": true,
                    "observation": {"selectedLevel": "extra-high"}
                }
            }
        });
        let mut out = json!({});
        add_summaries(&mut out, &meta);
        assert_eq!(out["modelSelection"]["observedLabel"], "GPT-6 Pro");
        assert_eq!(out["thinkingSelection"]["observedModelLabel"], "GPT-6 Pro");
        assert_eq!(out["thinkingSelection"]["observedLevel"], "extra-high");

        let minimal = json!({
            "status": "completed",
            "browser": {
                "modelSelection": {"resolvedLabel": "GPT-6", "verified": true},
                "thinkingSelection": {"resolvedLabel": "Pro", "verified": true}
            }
        });
        let mut out_min = json!({});
        add_summaries(&mut out_min, &minimal);
        assert!(out_min["modelSelection"].get("observedLabel").is_none());
        assert!(out_min["thinkingSelection"].get("observedLevel").is_none());
    }
}
#[cfg(test)]
#[path = "mcp_coverage_tests.rs"]
mod coverage_tests;
#[cfg(test)]
#[path = "mcp_w5a4_tests.rs"]
mod w5a4_tests;
