//! Compatible on-disk records. JSON objects retain historical and producer-owned fields.
use crate::{
    execution::CommittedRequest,
    native_fs::{NativeEntry, no_follow, reject_link},
    process::{Liveness, ProcessIdentity},
    storage::{
        DirectoryLock, atomic_json, atomic_json_until, private_dir, private_file, same_directory,
    },
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

pub fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && !id.ends_with('.')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}
pub fn assert_id(id: &str) -> Result<()> {
    if !valid_id(id) {
        bail!("Session ID must be a directory leaf.");
    }
    Ok(())
}
pub fn create_id(prompt: &str, custom: Option<&str>) -> Result<String> {
    let input = custom
        .filter(|s| !s.is_empty())
        .unwrap_or(prompt)
        .to_lowercase();
    let words: Vec<String> = input
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .take(5)
        .map(|s| s.chars().take(10).collect())
        .collect();
    if custom.is_some_and(|s| !s.is_empty()) && words.len() < 3 {
        bail!("Custom slug must include between 3 and 5 words.");
    }
    Ok(if words.is_empty() {
        "session".into()
    } else {
        words.join("-")
    })
}
pub fn safe_model_slug(model: &str) -> String {
    model
        .chars()
        .map(|c| match c {
            '/' | '\\' => "__".to_owned(),
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => "_".to_owned(),
            _ => c.to_string(),
        })
        .collect()
}
pub fn terminal(status: &str) -> bool {
    matches!(status, "completed" | "partial" | "error" | "cancelled")
}
/// Whether a session finished with an answer that may be cut. A remote parent is also partial
/// between its capture and result, but that one is still being delivered.
pub(crate) fn saved_partial(meta: &Value) -> bool {
    meta["status"] == "partial" && meta["browser"]["remoteDelivery"].is_null()
}
/// Whether a session status means an answer is saved: whole, or partial when it may be cut.
pub(crate) fn answered(status: &Value) -> bool {
    matches!(status.as_str(), Some("completed" | "partial"))
}
/// The current UTC time in RFC 3339 with milliseconds, truncated, as `2026-10-26T01:02:03.456Z`.
pub fn timestamp() -> String {
    format!("{:.3}", jiff::Timestamp::now())
}

#[derive(Clone, Debug)]
pub struct SessionStore {
    home: PathBuf,
}
pub(crate) struct WorkerCancellation {
    path: PathBuf,
    entry: NativeEntry,
}
impl WorkerCancellation {
    pub(crate) fn clear(self) -> Result<()> {
        crate::native_fs::remove_owned_file(&self.path, &self.entry)
    }
}
struct WriteDirectory {
    root_path: PathBuf,
    root: NativeEntry,
    path: PathBuf,
    directory: NativeEntry,
}
impl WriteDirectory {
    fn check(&self) -> Result<()> {
        self.root.require_matches(&self.root_path)?;
        self.directory.require_matches(&self.path)
    }
    fn leaf(&self, path: &Path) -> Result<()> {
        self.check()?;
        match reject_link(path) {
            Ok(metadata) => anyhow::ensure!(
                metadata.is_file(),
                "Session write requires a native regular file"
            ),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }
    fn models(&self) -> Result<NativeEntry> {
        self.check()?;
        let path = self.path.join("models");
        private_dir(&path)?;
        NativeEntry::open(&path, true)
    }
}
impl SessionStore {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }
    pub fn home(&self) -> &Path {
        &self.home
    }
    pub(crate) fn cancel_launched_worker(
        &self,
        id: &str,
        worker: &ProcessIdentity,
    ) -> Result<Option<WorkerCancellation>> {
        let lock = self.transaction(id)?;
        let guard = self.write_directory(id)?;
        let current = self.stored_for_update(id)?;
        if terminal(current["status"].as_str().unwrap_or("")) {
            lock.release()?;
            return Ok(None);
        }
        anyhow::ensure!(
            current["lifecycle"]["detached"] == true
                && current["lifecycle"]["workerPid"] == worker.pid
                && current["lifecycle"]["workerProcessStartedAtMs"].as_f64()
                    == Some(worker.started_at_ms)
                && serde_json::from_value::<ProcessIdentity>(
                    current["lifecycle"]["processIdentity"].clone()
                )
                .is_ok_and(|identity| identity == *worker)
                && worker.liveness() == Liveness::Alive,
            "Launched worker ownership changed; cancellation was not requested"
        );
        let path = self
            .directory(id)?
            .join(format!(".cancel-requested-{}", worker.pid));
        guard.leaf(&path)?;
        let mut file = private_file(&path, true)?;
        // A JSON value always serialises, so its display form is the same bytes `to_vec` gives.
        let payload = json!({"sessionId": id, "processIdentity": worker}).to_string();
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
        let entry = NativeEntry::from_handle(file, false)?;
        entry.require_matches(&path)?;
        guard.check()?;
        lock.release()?;
        Ok(Some(WorkerCancellation { path, entry }))
    }
    pub fn root(&self) -> PathBuf {
        self.home.join("sessions")
    }
    pub fn directory(&self, id: &str) -> Result<PathBuf> {
        assert_id(id)?;
        Ok(self.root().join(id))
    }
    pub fn ensure_storage(&self) -> Result<()> {
        private_dir(&self.root())?;
        let _root = NativeEntry::open(&self.root(), true)?;
        #[cfg(unix)]
        harden_storage(&self.root(), _root)?;
        Ok(())
    }
    fn write_directory(&self, id: &str) -> Result<WriteDirectory> {
        let root_path = self.root();
        let path = self.directory(id)?;
        let root = NativeEntry::open(&root_path, true)?;
        let directory = NativeEntry::open(&path, true)?;
        Ok(WriteDirectory {
            root_path,
            root,
            path,
            directory,
        })
    }
    fn transaction(&self, id: &str) -> Result<DirectoryLock> {
        self.transaction_until(id, None)
    }
    fn transaction_until(&self, id: &str, deadline: Option<Instant>) -> Result<DirectoryLock> {
        assert_id(id)?;
        self.ensure_storage()?;
        let root = fs::canonicalize(self.root())?;
        let locks = root
            .parent()
            .context("Missing session parent")?
            .join(format!(
                "{}-write-locks",
                root.file_name()
                    .context("Missing session directory")?
                    .to_string_lossy()
            ));
        let path = locks.join(format!("{id}.lock"));
        match deadline {
            Some(deadline) => DirectoryLock::acquire_until(&path, deadline),
            None => DirectoryLock::acquire(&path, Duration::from_secs(10)),
        }
    }
    pub fn create(&self, options: Value, cwd: &Path, base_override: Option<&str>) -> Result<Value> {
        self.create_with_dispatch(options, cwd, base_override, |_| None)
    }
    pub(crate) fn create_with_dispatch(
        &self,
        mut options: Value,
        cwd: &Path,
        base_override: Option<&str>,
        dispatch: impl FnOnce(&str) -> Option<CommittedRequest>,
    ) -> Result<Value> {
        let prompt = options["prompt"].as_str().unwrap_or("session");
        let base = match base_override {
            Some(base) => base.to_owned(),
            None => create_id(prompt, options["slug"].as_str())?,
        };
        assert_id(&base)?;
        if !options.is_object() {
            bail!("Session options must be an object");
        }
        // Reference createSessionMetadata: the models given, else the model, else none; a
        // model record is still written for the default.
        let model_names = options["models"]
            .as_array()
            .filter(|a| !a.is_empty())
            .cloned()
            .or_else(|| {
                options["model"]
                    .as_str()
                    .filter(|model| !model.is_empty())
                    .map(|model| vec![json!(model)])
            })
            .unwrap_or_default();
        let primary = model_names.first().cloned().or_else(|| {
            options
                .get("model")
                .filter(|model| !model.is_null())
                .cloned()
        });
        let recorded = if model_names.is_empty() {
            vec![json!(
                primary
                    .as_ref()
                    .and_then(Value::as_str)
                    .unwrap_or(crate::policy::DEFAULT_API_MODEL)
            )]
        } else {
            model_names.clone()
        };
        let mode = options["mode"].as_str().unwrap_or("api").to_owned();
        let mut suffix = 1;
        loop {
            let id = if suffix == 1 {
                base.clone()
            } else {
                format!("{base}-{suffix}")
            };
            let lock = self.transaction(&id)?;
            let dir = self.directory(&id)?;
            #[cfg_attr(windows, allow(unused_mut))]
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    lock.release()?;
                    suffix += 1;
                    continue;
                }
                Err(error) => return Err(error.into()),
                Ok(()) => {}
            }
            let guard = self.write_directory(&id)?;
            options["slug"] = json!(id);
            options["mode"] = json!(mode);
            options["models"] = json!(model_names);
            if options.get("file").is_none() {
                options["file"] = json!([]);
            }
            // Reference slice(0, 160) counts UTF-16 units; a split surrogate pair is dropped.
            let mut units = 0;
            let preview = options["prompt"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take_while(|character| {
                    units += character.len_utf16();
                    units <= 160
                })
                .collect::<String>();
            let mut metadata = json!({"id":id,"createdAt":timestamp(),"status":"pending","promptPreview":preview,"model":primary,"models":model_names.iter().map(|model| json!({"model":model,"status":"pending"})).collect::<Vec<_>>(),"cwd":cwd,"mode":mode,"options":options});
            if primary.is_none() {
                metadata.as_object_mut().expect("object").remove("model");
            }
            // Reference metadata.notifications sits beside the options it was resolved from.
            if let Some(settings) = metadata["options"]
                .as_object_mut()
                .and_then(|options| options.remove("notifications"))
            {
                metadata["notifications"] = settings;
            }
            if mode == "browser" {
                metadata["browser"] = json!({"runtime":{"submittedPromptHash":null}});
                if let Some(config) = metadata["options"].get("browserConfig").cloned() {
                    metadata["browser"]["config"] = config;
                }
            } else if let Some(config) = metadata["options"].get("browserConfig").cloned() {
                metadata["browser"] = json!({"config":config});
            }
            private_dir(&dir.join("models"))?;
            for name in &recorded {
                let name = name.as_str().context("Model names must be strings")?;
                let slug = safe_model_slug(name);
                atomic_json(
                    &dir.join("models").join(format!("{slug}.json")),
                    &json!({"model":name,"status":"pending","log":{"path":format!("models/{slug}.log")}}),
                )?;
                private_file(&dir.join("models").join(format!("{slug}.log")), true)?;
            }
            private_file(&dir.join("output.log"), true)?;
            // Duplicate checks see this session once meta.json is published.
            if let Some(request) = dispatch(&id) {
                let path = dir.join("dispatch-request.json");
                guard.leaf(&path)?;
                atomic_json(&path, &request).context("Save committed dispatch request")?;
            }
            // A session the index failed to cover is read by every duplicate check.
            let _ = self.index_run(&id, &metadata["options"]);
            guard.leaf(&dir.join("meta.json"))?;
            atomic_json(&dir.join("meta.json"), &metadata)?;
            guard.check()?;
            lock.release()?;
            return Ok(metadata);
        }
    }
    fn read_raw(&self, id: &str, summary: bool) -> Result<Option<Value>> {
        #[cfg(test)]
        READ_SESSIONS.with_borrow_mut(|read| read.push(id.to_owned()));
        let dir = self.directory(id)?;
        for filename in ["meta.json", "session.json"] {
            let Some(mut value) = read_optional_json(&dir.join(filename)).ok().flatten() else {
                continue;
            };
            let Some(stored_id) = value["id"].as_str() else {
                continue;
            };
            if !valid_id(stored_id) || value["status"].as_str().is_none_or(|s| s.is_empty()) {
                continue;
            }
            if id != stored_id && !same_directory(&dir, &self.directory(stored_id)?) {
                continue;
            }
            if !summary || value["status"] == "running" {
                let runs = self.model_runs(id)?;
                if !runs.is_empty() {
                    value["models"] = json!(runs);
                }
            }
            return Ok(Some(value));
        }
        Ok(None)
    }
    pub fn read(&self, id: &str) -> Result<Option<Value>> {
        self.read_raw(id, false)
    }
    pub fn require(&self, id: &str) -> Result<Value> {
        self.read(id)?
            .with_context(|| format!("Session \"{id}\" not found."))
    }
    pub(crate) fn stored_for_update(&self, id: &str) -> Result<Value> {
        let dir = self.directory(id)?;
        let stored = match read_optional_json(&dir.join("meta.json"))? {
            Some(value) => Some(value),
            None => read_optional_json(&dir.join("session.json"))?,
        };
        // Only the synthesised placeholder for a missing record may lack a status.
        let Some(value) = stored else {
            return Ok(json!({"id":id}));
        };
        if value["id"] != id || !value["status"].is_string() {
            bail!("Invalid stored metadata for session {id}.");
        }
        Ok(value)
    }
    pub fn update(
        &self,
        id: &str,
        decide: impl FnOnce(&Value) -> Result<Option<Value>>,
    ) -> Result<Value> {
        self.update_with_deadline(id, None, decide)
    }
    pub(crate) fn update_until(
        &self,
        id: &str,
        deadline: Instant,
        decide: impl FnOnce(&Value) -> Result<Option<Value>>,
    ) -> Result<Value> {
        self.update_with_deadline(id, Some(deadline), decide)
    }
    fn update_with_deadline(
        &self,
        id: &str,
        deadline: Option<Instant>,
        decide: impl FnOnce(&Value) -> Result<Option<Value>>,
    ) -> Result<Value> {
        let lock = self.transaction_until(id, deadline)?;
        let dir = self.directory(id)?;
        let guard = self.write_directory(id)?;
        let mut current = self.stored_for_update(id)?;
        if let Some(patch) = decide(&current)? {
            let signature = run_key(&current["options"])?;
            apply_patch(&mut current, &patch)?;
            if current["id"] != id {
                bail!("Invalid stored metadata for session {id}.");
            }
            self.index_target(id, &current)?;
            self.reindex_run(id, &signature, &current["options"])?;
            guard.leaf(&dir.join("meta.json"))?;
            match deadline {
                Some(deadline) => atomic_json_until(&dir.join("meta.json"), &current, deadline)?,
                None => atomic_json(&dir.join("meta.json"), &current)?,
            }
            guard.check()?;
        }
        match deadline {
            Some(deadline) => lock.release_until(deadline)?,
            None => lock.release()?,
        }
        Ok(current)
    }
    pub fn update_model(&self, id: &str, model: &str, patch: &Value) -> Result<Value> {
        let lock = self.transaction(id)?;
        let dir = self.directory(id)?;
        let guard = self.write_directory(id)?;
        let mut current = self
            .model_for_update(id, model)?
            .unwrap_or_else(|| json!({"model":model,"status":"pending"}));
        apply_patch(&mut current, patch)?;
        current["model"] = json!(model);
        ensure_model_log(&mut current, model);
        let models = guard.models()?;
        let path = self.model_path(id, model)?;
        guard.leaf(&path)?;
        atomic_json(&path, &current)?;
        models.require_matches(&dir.join("models"))?;
        guard.check()?;
        lock.release()?;
        Ok(current)
    }
    pub fn update_session_and_model(
        &self,
        id: &str,
        model: &str,
        decide: impl FnOnce(&Value, Option<&Value>) -> Result<Option<(Value, Option<Value>)>>,
    ) -> Result<Value> {
        let lock = self.transaction(id)?;
        let dir = self.directory(id)?;
        let guard = self.write_directory(id)?;
        let mut current = self.stored_for_update(id)?;
        let mut run = self.model_for_update(id, model)?;
        if let Some((patch, model_patch)) = decide(&current, run.as_ref())? {
            if let Some(model_patch) = &model_patch {
                let next = run.get_or_insert_with(|| json!({"model":model,"status":"pending"}));
                apply_patch(next, model_patch)?;
                next["model"] = json!(model);
                ensure_model_log(next, model);
            }
            if terminal(patch["status"].as_str().unwrap_or(""))
                && patch.get("models").is_none()
                && current["models"].is_array()
            {
                let mut runs = vec![];
                for original in current["models"].as_array().context("Missing models")? {
                    let name = original["model"].as_str().context("Malformed model list")?;
                    let value = if name == model {
                        run.clone()
                    } else {
                        self.model_for_update(id, name)?
                    };
                    runs.push(value.unwrap_or_else(|| original.clone()));
                }
                current["models"] = json!(runs);
            }
            let signature = run_key(&current["options"])?;
            apply_patch(&mut current, &patch)?;
            if current["id"] != id {
                bail!("Invalid stored metadata for session {id}.");
            }
            self.index_target(id, &current)?;
            self.reindex_run(id, &signature, &current["options"])?;
            if model_patch.is_some() {
                let models = guard.models()?;
                let path = self.model_path(id, model)?;
                guard.leaf(&path)?;
                atomic_json(&path, &run)?;
                models.require_matches(&dir.join("models"))?;
            }
            guard.leaf(&dir.join("meta.json"))?;
            let written = atomic_json(&dir.join("meta.json"), &current);
            if model_patch.is_some() {
                written.with_context(|| format!("Model metadata for {model} was written, but session {id} metadata was not committed."))?;
            } else {
                written?;
            }
            guard.check()?;
        }
        lock.release()?;
        Ok(current)
    }
    fn model_path(&self, id: &str, model: &str) -> Result<PathBuf> {
        Ok(self
            .directory(id)?
            .join("models")
            .join(format!("{}.json", safe_model_slug(model))))
    }
    fn model_for_update(&self, id: &str, model: &str) -> Result<Option<Value>> {
        let Some(mut run) = read_optional_json(&self.model_path(id, model)?)? else {
            return Ok(None);
        };
        if run["model"] != model || run["status"].as_str().is_none_or(|s| s.is_empty()) {
            bail!("Invalid stored model metadata for {model} in session {id}.");
        }
        ensure_model_log(&mut run, model);
        Ok(Some(run))
    }
    pub fn model_runs(&self, id: &str) -> Result<Vec<Value>> {
        let dir = self.directory(id)?.join("models");
        let mut runs = vec![];
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.path().extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                if let Ok(Some(mut run)) = read_optional_json(&entry.path())
                    && let Some(model) = run["model"].as_str().map(str::to_owned)
                {
                    ensure_model_log(&mut run, &model);
                    runs.push(run);
                }
            }
        }
        runs.sort_by(|a, b| a["model"].as_str().cmp(&b["model"].as_str()));
        Ok(runs)
    }
    pub fn request(&self, id: &str) -> Result<Option<Value>> {
        if let Some(meta) = self.read_raw(id, false)?
            && let Some(options) = meta.get("options")
        {
            return Ok(Some(options.clone()));
        }
        let value = read_optional_json(&self.directory(id)?.join("request.json"))
            .ok()
            .flatten();
        Ok(value.and_then(|v| {
            if v["id"].is_string() && v["status"].is_string() {
                v.get("options").cloned()
            } else {
                Some(v)
            }
        }))
    }
    pub fn log(&self, id: &str) -> Result<String> {
        let dir = self.directory(id)?;
        let mut runs = self.model_runs(id)?;
        runs.sort_by(
            |a, b| match (a["startedAt"].as_str(), b["startedAt"].as_str()) {
                (Some(a), Some(b)) => a.cmp(b),
                _ => a["model"].as_str().cmp(&b["model"].as_str()),
            },
        );
        let mut sections = vec![];
        let mut has_content = false;
        for run in &runs {
            let model = run["model"].as_str().unwrap_or("unknown");
            let path = run["log"]["path"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(format!("models/{}.log", safe_model_slug(model))));
            // Historical log paths remain readable; no record path is used for publication.
            let body = fs::read_to_string(dir.join(path)).unwrap_or_default();
            has_content |= !body.is_empty();
            sections.push(format!("=== {model} ===\n{body}").trim_end().to_owned());
        }
        if !has_content && let Ok(log) = fs::read_to_string(dir.join("output.log")) {
            return Ok(log);
        }
        Ok(sections.join("\n\n"))
    }
    pub fn log_for_model(&self, id: &str, model: &str) -> Result<String> {
        let filter = crate::policy::trim(model).to_lowercase();
        if filter.is_empty() {
            return self.log(id);
        }
        let meta = self.require(id)?;
        let runs = meta["models"].as_array();
        let run = runs.and_then(|runs| {
            runs.iter().find(|run| {
                run["model"]
                    .as_str()
                    .is_some_and(|name| name.to_lowercase() == filter)
            })
        });
        let name = run
            .and_then(|run| run["model"].as_str())
            .or_else(|| {
                runs.is_none()
                    .then(|| meta["model"].as_str())
                    .flatten()
                    .filter(|name| name.to_lowercase() == filter)
            })
            .with_context(|| format!("Model \"{model}\" not found in session {id}."))?;
        let dir = self.directory(id)?;
        let path = run
            .and_then(|run| run["log"]["path"].as_str())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("models/{}.log", safe_model_slug(name))));
        let body = fs::read_to_string(dir.join(path)).unwrap_or_default();
        if crate::policy::trim(&body).is_empty() {
            return Ok(if runs.is_some_and(|runs| runs.len() > 1) {
                String::new()
            } else {
                fs::read_to_string(dir.join("output.log")).unwrap_or_default()
            });
        }
        Ok(if run.is_some() {
            format!("=== {name} ===\n{body}").trim_end().to_owned()
        } else {
            body
        })
    }
    pub fn append_log(&self, id: &str, model: Option<&str>, text: &str) -> Result<()> {
        let lock = self.transaction(id)?;
        self.write_log_unlocked(id, model, text)?;
        lock.release()?;
        Ok(())
    }
    pub fn append_log_guarded(
        &self,
        id: &str,
        model: Option<&str>,
        text: &str,
        check: impl FnOnce(&Value, Option<&Value>) -> Result<()>,
    ) -> Result<()> {
        let lock = self.transaction(id)?;
        let current = self.stored_for_update(id)?;
        let run = model
            .map(|model| self.model_for_update(id, model))
            .transpose()?
            .flatten();
        check(&current, run.as_ref())?;
        self.write_log_unlocked(id, model, text)?;
        lock.release()?;
        Ok(())
    }
    // Both callers hold the session transaction through the native write and flush.
    fn write_log_unlocked(&self, id: &str, model: Option<&str>, text: &str) -> Result<()> {
        let dir = self.directory(id)?;
        let guard = self.write_directory(id)?;
        let models = if model.is_some() {
            Some(guard.models()?)
        } else {
            None
        };
        let path = if let Some(model) = model {
            dir.join(format!("models/{}.log", safe_model_slug(model)))
        } else {
            dir.join("output.log")
        };
        let mut options = OpenOptions::new();
        guard.leaf(&path)?;
        options.create(true).append(true);
        no_follow(&mut options, false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        file.write_all(text.as_bytes())?;
        file.sync_data()?;
        guard.check()?;
        if let Some(models) = models {
            models.require_matches(&dir.join("models"))?;
        }
        Ok(())
    }
    pub fn list(&self, summary: bool) -> Result<Vec<Value>> {
        self.list_created_since(summary, None)
    }
    /// `list`, skipping unread the sessions created more than `hours` before now when `hours` is
    /// given. A session's folder is created with it and never replaced, and a copy or restore
    /// creates a new folder, so one whose folder was created before the cutoff was created before
    /// it, whatever its files' times. Some older sessions are still returned; `filter_range`
    /// applies the window. Where a folder's creation time cannot be read, the session is read.
    /// shortcut: trusts the folder's creation time to be no more than an hour before the
    /// session's `createdAt`, which holds unless the file system's clock trails Alcuin's by more
    /// than that or the creation time is set back by hand; such a session is missing from the
    /// window but `status --all` still reads every one. An index of creation times, like the run
    /// index, would lift this.
    pub fn list_created_since(&self, summary: bool, hours: Option<f64>) -> Result<Vec<Value>> {
        let mut output = vec![];
        let entries = match fs::read_dir(self.root()) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(output),
            Err(error) => return Err(error.into()),
            Ok(entries) => entries,
        };
        let cutoff = hours.map(|hours| {
            jiff::Timestamp::now().as_millisecond() as f64 - (hours + 1.0) * 3_600_000.0
        });
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if !valid_id(&id) || cutoff.is_some_and(|cutoff| self.created_before(&id, cutoff)) {
                continue;
            }
            if let Some(meta) = self.read_raw(&id, summary)? {
                output.push(meta);
            }
        }
        output.sort_by(|a, b| b["createdAt"].as_str().cmp(&a["createdAt"].as_str()));
        Ok(output)
    }
    /// Beside the store: `runs/<signature>/<session>` says the session was created with that
    /// run signature (its trimmed prompt and browser follow-ups, which no later write changes);
    /// `covered/<session>` says the session is indexed. Markers are only ever added.
    fn run_index(&self) -> PathBuf {
        self.home.join("sessions-run-index")
    }
    /// Written by `create` before the metadata, so a covered session is always indexed.
    fn index_run(&self, id: &str, options: &Value) -> Result<()> {
        let directory = self.run_index().join("runs").join(run_key(options)?);
        private_dir(&directory)?;
        marker(&directory.join(id))?;
        let covered = self.run_index().join("covered");
        private_dir(&covered)?;
        marker(&covered.join(id))
    }
    /// A metadata write that changes the run signature of a covered session marks the new one
    /// first, so the session stays under every signature it has had. A failure refuses the write.
    fn reindex_run(&self, id: &str, before: &str, options: &Value) -> Result<()> {
        if run_key(options)? != before && self.run_index().join("covered").join(id).exists() {
            self.index_run(id, options)?;
        }
        Ok(())
    }
    /// Every `list(true)` session that may share `options`'s run signature, newest first, as
    /// `list` orders them: the covered sessions the index names, and every uncovered one
    /// (created before the index or by another writer), which is indexed as it is read, for a
    /// bounded time per call. An index that cannot be read leaves every session uncovered.
    pub(crate) fn list_same_run(&self, options: &Value) -> Result<Vec<Value>> {
        let index = self.run_index();
        let (covered, named) = match (
            names(&index.join("covered")),
            names(&index.join("runs").join(run_key(options)?)),
        ) {
            (Ok(covered), Ok(named)) => (covered, named),
            _ => Default::default(),
        };
        let cover_until = Instant::now() + Duration::from_millis(250);
        let mut output = vec![];
        let entries = match fs::read_dir(self.root()) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(output),
            Err(error) => return Err(error.into()),
            Ok(entries) => entries,
        };
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if !valid_id(&id) || (covered.contains(&id) && !named.contains(&id)) {
                continue;
            }
            let Some(meta) = self.read_raw(&id, true)? else {
                continue;
            };
            if !covered.contains(&id) && Instant::now() < cover_until {
                // Left uncovered on failure, so later checks read it again.
                let _ = self.index_run(&id, &meta["options"]);
            }
            output.push(meta);
        }
        output.sort_by(|a, b| b["createdAt"].as_str().cmp(&a["createdAt"].as_str()));
        Ok(output)
    }
    /// Whether the session's folder was created before `cutoff` (Unix milliseconds). A folder
    /// whose creation time cannot be read counts as recent.
    fn created_before(&self, id: &str, cutoff: f64) -> bool {
        self.directory(id)
            .and_then(|dir| Ok(fs::metadata(dir)?.created()?))
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|since| (since.as_millis() as f64) < cutoff)
    }
    /// Beside the store: `targets/<target>/<session>` says the session's metadata has named
    /// that `browser.runtime.chromeTargetId`; `covered/<session>` says every target the
    /// session has named is indexed. Markers are only ever added, so the index is a superset.
    fn target_index(&self) -> PathBuf {
        self.home.join("sessions-target-index")
    }
    /// Written before the metadata that names the target, by both metadata writers, so a
    /// covered session can name only indexed targets. A failure refuses the write.
    fn index_target(&self, id: &str, meta: &Value) -> Result<()> {
        let Some(target) = meta["browser"]["runtime"]["chromeTargetId"]
            .as_str()
            .filter(|target| indexable(target))
        else {
            return Ok(());
        };
        let directory = self.target_index().join("targets").join(target);
        if directory.join(id).is_file() {
            return Ok(());
        }
        private_dir(&directory)?;
        marker(&directory.join(id))
    }
    /// Whether an uncovered session's metadata text mentions `target`; a file that exists but
    /// cannot be read is not evidence of absence. A field can equal an ASCII alphanumeric or
    /// '-' target only if its JSON text contains it: serde_json and the legacy JSON.stringify
    /// writers never escape those. With `cover`, the same bytes are parsed, every target they
    /// name indexed and the session covered, unless a file cannot be read or parsed.
    fn mentions_uncovered(&self, id: &str, target: &str, cover: bool) -> Result<bool> {
        let dir = self.directory(id)?;
        let (mut mentions, mut clean, mut parsed) = (false, true, vec![]);
        for name in ["meta.json", "session.json"] {
            match fs::read(dir.join(name)) {
                Ok(raw) => {
                    mentions |= String::from_utf8_lossy(&raw).contains(target);
                    if cover {
                        match serde_json::from_slice::<Value>(&raw) {
                            Ok(meta) => parsed.push(meta),
                            Err(_) => clean = false,
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => (mentions, clean) = (true, false),
            }
        }
        if cover && clean {
            for meta in &parsed {
                self.index_target(id, meta)?;
            }
            let covered = self.target_index().join("covered");
            private_dir(&covered)?;
            marker(&covered.join(id))?;
        }
        Ok(mentions)
    }
    /// The sessions the index names for `target`, without reading the store: every session
    /// whose metadata named it through this store's writers. A legacy session that was never
    /// indexed is missing; `list_naming_target` finds those.
    pub(crate) fn indexed_for_target(&self, target: &str) -> Result<Vec<String>> {
        if !indexable(target) {
            return Ok(vec![]);
        }
        Ok(names(&self.target_index().join("targets").join(target))?
            .into_iter()
            .filter(|id| valid_id(id))
            .collect())
    }
    /// Every `list(true)` session whose metadata can name `target` as its
    /// `browser.runtime.chromeTargetId`, unsorted. A covered session is read only when the
    /// index names it; an uncovered one (new, legacy or unreadable) when its text mentions the
    /// target. Covering parses each session once, so a bounded share is covered per call.
    /// shortcut: a writer that bypasses this store (a legacy Node build) after a session is
    /// covered is not indexed; Alcuin's own metadata writers all index first.
    pub(crate) fn list_naming_target(&self, target: &str) -> Result<Vec<Value>> {
        if !indexable(target) {
            return self.list(true);
        }
        let index = self.target_index();
        let covered = names(&index.join("covered"))?;
        let named = names(&index.join("targets").join(target))?;
        let cover_until = Instant::now() + Duration::from_millis(250);
        let mut output = vec![];
        for id in names(&self.root())? {
            if !valid_id(&id) {
                continue;
            }
            let candidate = if covered.contains(&id) {
                named.contains(&id)
            } else {
                self.mentions_uncovered(&id, target, Instant::now() < cover_until)?
            };
            if candidate && let Some(meta) = self.read_raw(&id, true)? {
                output.push(meta);
            }
        }
        #[cfg(test)]
        AFTER_TARGET_SCAN.with_borrow_mut(|hook| hook.take().map(|hook| hook()));
        // Writers index before they publish, so one that named the target during the scan is
        // read here: no session is missed that a full read-once scan would have found.
        let listed: std::collections::BTreeSet<_> = output
            .iter()
            .filter_map(|meta| meta["id"].as_str().map(str::to_owned))
            .collect();
        for id in names(&index.join("targets").join(target))? {
            if valid_id(&id)
                && !named.contains(&id)
                && !listed.contains(&id)
                && let Some(meta) = self.read_raw(&id, true)?
            {
                output.push(meta);
            }
        }
        Ok(output)
    }
    pub async fn wait(
        &self,
        id: &str,
        timeout: Option<Duration>,
        cancel: &CancellationToken,
    ) -> Result<(Value, bool)> {
        assert_id(id)?;
        let started = Instant::now();
        let mut meta = self.reported(id, self.require(id)?)?;
        loop {
            if cancel.is_cancelled() {
                bail!("Alcuin session wait was cancelled.");
            }
            if terminal(meta["status"].as_str().unwrap_or("")) {
                return Ok((meta, false));
            }
            if timeout.is_some_and(|limit| started.elapsed() >= limit) {
                return Ok((meta, true));
            }
            let delay = Duration::from_millis(1000).min(
                timeout
                    .map(|limit| limit.saturating_sub(started.elapsed()))
                    .unwrap_or(Duration::from_secs(1)),
            );
            tokio::select! { _ = cancel.cancelled() => bail!("Alcuin session wait was cancelled."), _ = tokio::time::sleep(delay) => {} }
            if let Some(updated) = self.read(id)? {
                meta = self.reported(id, updated)?;
            }
        }
    }
    /// Report-only read reconciliation (reference reconcileSessionForRead without persistence):
    /// a running session whose verified worker is dead reads as failed with the reference
    /// detached-worker wording, and an unverified stale worker as a zombie. Nothing is written,
    /// so dispatch and target evidence stay with recovery.
    pub fn reported(&self, id: &str, mut meta: Value) -> Result<Value> {
        if meta["status"] != "running" {
            return Ok(meta);
        }
        let patch = match self.dead_worker_patch(id, &meta)? {
            Some(patch) => Some(patch),
            None => self.zombie_patch(id, &meta)?,
        };
        if let Some(patch) = patch {
            apply_patch(&mut meta, &patch)?;
        }
        Ok(meta)
    }
    /// Listing status: the unverified zombie rule is persisted, as `alcuin status` always did,
    /// then a verified dead worker is reported without a write. Listing never fails on
    /// reconciliation; the saved status is shown instead.
    pub fn listed_status(&self, entry: &Value) -> Value {
        let Some(id) = entry["id"]
            .as_str()
            .filter(|_| entry["status"] == "running")
        else {
            return entry["status"].clone();
        };
        self.reconcile_unverified_zombie(id)
            .and_then(|current| self.reported(id, current))
            .map_or_else(|_| entry["status"].clone(), |meta| meta["status"].clone())
    }
    /// Whether a running session's worker is verifiably dead and its browser controller, when
    /// recorded, positively gone. Read-only; a failed check is not evidence of death.
    pub fn verified_dead_run(&self, meta: &Value) -> bool {
        meta["status"] == "running"
            && meta["id"]
                .as_str()
                .is_some_and(|id| matches!(self.dead_worker_patch(id, meta), Ok(Some(_))))
    }
    /// The detached-worker settlement patch for a worker whose exact saved identity is dead and
    /// whose browser controller, when recorded, is positively gone.
    fn dead_worker_patch(&self, id: &str, meta: &Value) -> Result<Option<Value>> {
        let lifecycle = &meta["lifecycle"];
        let Ok(identity) =
            serde_json::from_value::<ProcessIdentity>(lifecycle["processIdentity"].clone())
        else {
            return Ok(None);
        };
        if identity.liveness() != Liveness::Dead
            || lifecycle["workerPid"].as_u64() != Some(u64::from(identity.pid))
            || lifecycle["workerProcessStartedAtMs"].as_f64() != Some(identity.started_at_ms)
            || controller_may_live(&meta["browser"]["runtime"])
            || lone_terminal_run(meta, &self.model_runs(id)?)
        {
            return Ok(None);
        }
        let message = "Detached worker exited before the session reached a terminal state.";
        let incomplete = json!({"status":"incomplete","incompleteReason":"incomplete-capture"});
        Ok(Some(json!({
            "status": "error",
            "completedAt": timestamp(),
            "errorMessage": message,
            "error": {"category":"internal","message":message},
            "response": merge_object(&meta["response"], &incomplete),
            "recoveryRequired": meta["recoveryRequired"] == true
                || meta.get("dispatch").is_some()
                || meta["browser"]["runtime"].get("ownedRecoveryTarget").is_some(),
        })))
    }
    /// Reference zombie rule, applied only where Rust cannot verify the worker: a running
    /// session whose saved process identity is unknown (or absent) and whose bare worker PID is
    /// not running is marked failed once it is staler than its zombie timeout. A verified live
    /// or dead worker is left to the identity-based paths, and browser sessions holding
    /// recovery evidence are left to browser recovery. Dispatch evidence is kept and still
    /// requires recovery.
    pub fn reconcile_unverified_zombie(&self, id: &str) -> Result<Value> {
        // Lock-free precheck: listing never contends with a verifiable worker's transactions.
        let saved = self.require(id)?;
        if saved["status"] != "running" || !unverified_worker(&saved) {
            return Ok(saved);
        }
        self.update(id, |current| self.zombie_patch(id, current))
    }
    fn zombie_patch(&self, id: &str, current: &Value) -> Result<Option<Value>> {
        if current["status"] != "running" || !unverified_worker(current) {
            return Ok(None);
        }
        // Model runs live beside meta.json; a lone terminal run may precede the session commit.
        let runs = self.model_runs(id)?;
        if lone_terminal_run(current, &runs) {
            return Ok(None);
        }
        let runtime = &current["browser"]["runtime"];
        if current["mode"] == "browser"
            && (current.get("dispatch").is_some()
                || [
                    "chromePid",
                    "chromePort",
                    "chromeTargetId",
                    "ownedRecoveryTarget",
                    "conversationId",
                    "tabUrl",
                    "chromeBrowserWSEndpoint",
                    "chromeProfileRoot",
                ]
                .iter()
                .any(|key| !runtime[*key].is_null()))
        {
            return Ok(None);
        }
        let Some(started) = current["startedAt"]
            .as_str()
            .or(current["createdAt"].as_str())
            .and_then(|s| s.parse::<jiff::Timestamp>().ok())
        else {
            return Ok(None);
        };
        let mut anchor = started;
        if current["options"]["zombieUseLastActivity"] == true
            && let Some(activity) = self.last_activity(id, &current["model"], &runs)?
        {
            anchor = activity;
        }
        let max_age = zombie_max_age(current);
        let stale = jiff::Timestamp::now().duration_since(anchor);
        if Duration::try_from(stale).is_ok_and(|stale| stale > max_age) {
            Ok(Some(json!({
                "status": "error",
                "errorMessage": format!(
                    "Session marked as zombie (> {} stale)",
                    crate::execution::format_elapsed(max_age)
                ),
                "completedAt": timestamp(),
                "recoveryRequired": current["recoveryRequired"] == true || current.get("dispatch").is_some(),
            })))
        } else {
            Ok(None)
        }
    }
    /// Latest modification of the session log or a model log (reference getLastActivityMs).
    fn last_activity(
        &self,
        id: &str,
        model: &Value,
        runs: &[Value],
    ) -> Result<Option<jiff::Timestamp>> {
        let dir = self.directory(id)?;
        let mut paths = vec![dir.join("output.log")];
        for model in std::iter::once(model).chain(runs.iter().map(|run| &run["model"])) {
            if let Some(model) = model.as_str().filter(|s| !s.is_empty()) {
                paths.push(dir.join(format!("models/{}.log", safe_model_slug(model))));
            }
        }
        Ok(latest(paths.iter().filter_map(|path| {
            fs::symlink_metadata(path).ok()?.modified().ok()
        })))
    }
    /// Capacity release records worker death without deleting dispatch or target evidence.
    pub fn release_dead_worker_capacity(&self, id: &str) -> Result<Value> {
        self.update(id,|current| {
            let Some(identity) = current["lifecycle"].get("processIdentity") else { return Ok(None) };
            let identity: ProcessIdentity = serde_json::from_value(identity.clone())?;
            if identity.liveness() != Liveness::Dead { return Ok(None); }
            Ok(Some(json!({"lifecycle":merge_object(&current["lifecycle"], &json!({"capacityReleased":true,"workerDeathObservedAt":timestamp()})),"recoveryRequired":current["recoveryRequired"]==true||(current["status"]!="completed"&&(current.get("dispatch").is_some()||current["browser"]["runtime"].get("ownedRecoveryTarget").is_some()))})))
        })
    }
}

/// Reference ensureSessionStorage: an existing tree becomes owner-only (0700 directories,
/// 0600 files) once per process and root identity. Every change goes through a descriptor
/// opened beneath its parent without following links, so a link and its target are never
/// changed; entries that vanish or turn into links meanwhile are skipped.
#[cfg(unix)]
fn harden_storage(path: &Path, root: NativeEntry) -> Result<()> {
    use std::sync::{Mutex, OnceLock};
    static HARDENED: OnceLock<Mutex<Vec<(PathBuf, crate::native_fs::NativeIdentity)>>> =
        OnceLock::new();
    let mut hardened = HARDENED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (path.to_path_buf(), root.identity.clone());
    if !hardened.contains(&key) {
        harden_entry(&root, path, true)?;
        hardened.push(key);
    }
    Ok(())
}
#[cfg(unix)]
fn harden_entry(entry: &NativeEntry, path: &Path, directory: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    entry
        .handle
        .set_permissions(fs::Permissions::from_mode(if directory {
            0o700
        } else {
            0o600
        }))?;
    if !directory {
        return Ok(());
    }
    let children = match fs::read_dir(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        children => children?,
    };
    for child in children {
        let child = child?;
        let kind = child.file_type()?;
        if !kind.is_dir() && !kind.is_file() {
            continue;
        }
        let opened = entry.open_child(path, &child.file_name(), kind.is_dir());
        handle_harden_child_open(opened, &child.path(), kind.is_dir())?;
    }
    Ok(())
}
#[cfg(unix)]
fn ignorable_harden_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some_and(|error| {
        error.kind() == std::io::ErrorKind::NotFound
            || matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
    })
}
#[cfg(unix)]
fn handle_harden_child_open(
    opened: Result<crate::native_fs::NativeEntry>,
    child_path: &Path,
    is_dir: bool,
) -> Result<()> {
    match opened {
        Ok(opened) => harden_entry(&opened, child_path, is_dir),
        Err(error) if ignorable_harden_error(&error) => Ok(()),
        Err(error) => Err(error),
    }
}
#[cfg(test)]
thread_local! {
    /// Runs once on this thread between a target scan and its index recheck.
    static AFTER_TARGET_SCAN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// The sessions this thread has read whole, so a test can check what a scan reads.
    pub(crate) static READ_SESSIONS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}
/// The index key of `options`'s run signature: its trimmed prompt and browser follow-ups.
fn run_key(options: &Value) -> Result<String> {
    let signature = crate::execution::run_signature(options);
    Ok(crate::artifacts::sha256(&serde_json::to_vec(&signature)?))
}
/// The entry names in a directory, none if it does not exist.
fn names(path: &Path) -> Result<std::collections::BTreeSet<String>> {
    match fs::read_dir(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(error) => Err(error.into()),
        Ok(entries) => entries
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect(),
    }
}
/// A target the index can name as one path component; others fall back to a full read.
fn indexable(target: &str) -> bool {
    crate::browser_target::valid_id(target) && target.len() <= 128
}
fn marker(path: &Path) -> Result<()> {
    match private_file(path, true) {
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists) =>
        {
            Ok(())
        }
        created => created.map(drop),
    }
}
fn lone_terminal_run(meta: &Value, runs: &[Value]) -> bool {
    runs.len() == 1
        && runs[0]["model"] == meta["model"]
        && terminal(runs[0]["status"].as_str().unwrap_or(""))
}
/// A recorded browser controller counts as gone only without a process at its PID or with
/// positive evidence that the process there is a different incarnation.
fn controller_may_live(runtime: &Value) -> bool {
    controller_may_live_with(runtime, ProcessIdentity::read)
}
fn controller_may_live_with(
    runtime: &Value,
    read_identity: impl FnOnce(u32) -> Result<Option<ProcessIdentity>>,
) -> bool {
    let Some(pid) = runtime.get("controllerPid") else {
        return false;
    };
    let Some(pid) = pid.as_u64().and_then(|pid| u32::try_from(pid).ok()) else {
        return true;
    };
    match read_identity(pid) {
        Ok(None) => false,
        Ok(Some(actual)) => !runtime["controllerProcessStartedAtMs"]
            .as_f64()
            .is_some_and(|start| start.is_finite() && start > 0.0 && start != actual.started_at_ms),
        Err(_) => true,
    }
}
/// True when neither the saved native identity nor the bare worker PID shows the worker state.
fn unverified_worker(meta: &Value) -> bool {
    let lifecycle = &meta["lifecycle"];
    if serde_json::from_value::<ProcessIdentity>(lifecycle["processIdentity"].clone())
        .is_ok_and(|identity| identity.liveness() != Liveness::Unknown)
    {
        return false;
    }
    // The reference's own signal: a running process with the saved worker PID.
    !lifecycle["workerPid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .is_some_and(|pid| matches!(ProcessIdentity::read(pid), Ok(Some(_))))
}
/// Reference resolveZombieMaxAgeMs: the explicit zombie timeout, else 60 minutes or the
/// overall timeout when that is longer.
fn zombie_max_age(meta: &Value) -> std::time::Duration {
    let ms = |value: &Value| value.as_f64().filter(|n| n.is_finite() && *n > 0.0);
    let explicit = ms(&meta["options"]["zombieTimeoutMs"]);
    let timeout = ms(&meta["options"]["timeoutSeconds"]).map(|seconds| seconds * 1000.0);
    let max_age = explicit.unwrap_or_else(|| timeout.unwrap_or(0.0).max(3_600_000.0));
    std::time::Duration::from_millis(max_age as u64)
}
pub fn filter_range(
    mut entries: Vec<Value>,
    hours: f64,
    include_all: bool,
    limit: usize,
) -> (Vec<Value>, usize, bool) {
    if !include_all {
        let cutoff = jiff::Timestamp::now().as_millisecond() as f64 - hours * 3600000.0;
        entries.retain(|meta| {
            meta["createdAt"]
                .as_str()
                .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                .is_some_and(|time| time.as_millisecond() as f64 >= cutoff)
        });
    }
    let total = entries.len();
    entries.truncate(limit.min(1000));
    let truncated = entries.len() < total;
    (entries, total, truncated)
}
fn read_optional_json(path: &Path) -> Result<Option<Value>> {
    match fs::read(path) {
        Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
fn ensure_model_log(value: &mut Value, model: &str) {
    if !value["log"].is_object() {
        value["log"] = json!({});
    }
    if value["log"].get("path").is_none() {
        value["log"]["path"] = json!(format!("models/{}.log", safe_model_slug(model)));
    }
}
pub fn apply_patch(value: &mut Value, patch: &Value) -> Result<()> {
    let target = value
        .as_object_mut()
        .context("Metadata must be an object")?;
    for (key, value) in patch
        .as_object()
        .context("Metadata patch must be an object")?
    {
        target.insert(key.clone(), value.clone());
    }
    Ok(())
}
pub fn merge_object(current: &Value, patch: &Value) -> Value {
    let mut output = if current.is_object() {
        current.clone()
    } else {
        json!({})
    };
    if let Some(patch) = patch.as_object() {
        for (key, value) in patch {
            output[key] = value.clone();
        }
    }
    output
}

fn changed_fields(next: &Value, basis: &Value) -> Value {
    let mut output = json!({});
    if let Some(next) = next.as_object() {
        for (key, value) in next {
            if basis.get(key) != Some(value) {
                output[key] = value.clone();
            }
        }
    }
    output
}
pub fn merge_browser(current: &Value, next: &Value, basis: &Value) -> Value {
    if !next.is_object() {
        return current.clone();
    }
    let mut patch = changed_fields(next, basis);
    for key in ["config", "runtime", "warnings"] {
        patch.as_object_mut().expect("object").remove(key);
    }
    let mut merged = merge_object(current, &patch);
    for key in ["config", "runtime"] {
        if let Some(next) = next.get(key).filter(|next| next.is_object()) {
            merged[key] = merge_object(&current[key], &changed_fields(next, &basis[key]));
        }
    }
    if let Some(warnings) = next["warnings"].as_array() {
        // Reference Map by code: the first position keeps the latest warning.
        let mut retained = keyed(&current["warnings"], |v| v["code"].clone());
        for warning in warnings {
            let previous = basis["warnings"]
                .as_array()
                .and_then(|a| a.iter().find(|v| v["code"] == warning["code"]));
            if previous == Some(warning) {
                continue;
            }
            if let Some(index) = retained.iter().position(|v| v["code"] == warning["code"]) {
                retained[index] = warning.clone();
            } else {
                retained.push(warning.clone());
            }
        }
        if retained.is_empty() {
            merged.as_object_mut().expect("object").remove("warnings");
        } else {
            merged["warnings"] = json!(retained);
        }
    }
    merged
}
/// Deduplicates `values` by `key`, keeping the first position and the last value.
fn keyed(values: &Value, key: impl Fn(&Value) -> Value) -> Vec<Value> {
    let mut output: Vec<Value> = vec![];
    for value in values.as_array().into_iter().flatten() {
        match output
            .iter()
            .position(|existing| key(existing) == key(value))
        {
            Some(index) => output[index] = value.clone(),
            None => output.push(value.clone()),
        }
    }
    output
}
pub fn merge_artifacts(current: &Value, additions: &Value, basis: &Value) -> Value {
    let mut retained = keyed(current, |v| json!([v["kind"], v["path"]]));
    for artifact in additions.as_array().into_iter().flatten() {
        let same = |v: &&Value| v["kind"] == artifact["kind"] && v["path"] == artifact["path"];
        let old = basis
            .as_array()
            .and_then(|a| a.iter().find(same))
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(index) = retained.iter().position(|v| same(&v)) {
            retained[index] = merge_object(&retained[index], &changed_fields(artifact, &old));
        } else {
            retained.push(artifact.clone());
        }
    }
    if retained.is_empty() {
        Value::Null
    } else {
        json!(retained)
    }
}

/// The latest of `times` that jiff can hold.
fn latest(times: impl Iterator<Item = std::time::SystemTime>) -> Option<jiff::Timestamp> {
    times
        .filter_map(|modified| jiff::Timestamp::try_from(modified).ok())
        .max()
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    #[test]
    fn last_activity_skips_a_file_time_jiff_cannot_hold() {
        let recent = std::time::SystemTime::now();
        // About the year 11,500, past jiff's last instant in 9999.
        let beyond = std::time::UNIX_EPOCH + Duration::from_secs(300_000_000_000);
        assert_eq!(
            latest([recent, beyond].into_iter()),
            jiff::Timestamp::try_from(recent).ok()
        );
    }
    #[test]
    fn timestamps_are_utc_with_milliseconds() {
        let shape = regex::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$").unwrap();
        let text = timestamp();
        assert!(shape.is_match(&text), "{text}");
        // `timestamp` truncates to the millisecond, as chrono's `SecondsFormat::Millis` did.
        let last = jiff::Timestamp::new(1_792_976_523, 999_999_999).unwrap();
        assert_eq!(format!("{last:.3}"), "2026-10-26T01:02:03.999Z");
    }
    #[test]
    fn a_contended_cleanup_update_respects_its_remaining_deadline_without_mutation() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let meta = store
            .create(json!({"prompt":"PUBLIC deadline"}), home.path(), None)
            .unwrap();
        let id = meta["id"].as_str().unwrap();
        let before = fs::read(store.directory(id).unwrap().join("meta.json")).unwrap();
        let lock = store.transaction(id).unwrap();
        let start = Instant::now();
        // A decision run without the lock would succeed without writing.
        let result = store.update_until(id, start + Duration::from_millis(40), |_| Ok(None));
        assert!(result.is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(
            fs::read(store.directory(id).unwrap().join("meta.json")).unwrap(),
            before
        );
        lock.release().unwrap();
        let saved = store
            .update_until(id, Instant::now() + Duration::from_secs(2), |_| {
                Ok(Some(json!({"marker":"PUBLIC settled"})))
            })
            .unwrap();
        assert_eq!(saved["marker"], "PUBLIC settled");
    }
    #[test]
    fn target_index_reads_named_and_uncovered_sessions_only() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let name = |prompt: &str, target: &str| {
            let meta = store
                .create(json!({"prompt":prompt}), home.path(), None)
                .unwrap();
            let id = meta["id"].as_str().unwrap().to_owned();
            store
                .update(&id, |_| {
                    Ok(Some(
                        json!({"browser":{"runtime":{"chromeTargetId":target}}}),
                    ))
                })
                .unwrap();
            id
        };
        let found = |target: &str| {
            store
                .list_naming_target(target)
                .unwrap()
                .into_iter()
                .map(|meta| meta["id"].as_str().unwrap().to_owned())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let named = name("PUBLIC named", "PUBLIC-TARGET");
        // A session that later names the target stays found under both of its targets.
        let moved = name("PUBLIC moved", "PUBLIC-OTHER");
        store
            .update(&moved, |_| {
                Ok(Some(
                    json!({"browser":{"runtime":{"chromeTargetId":"PUBLIC-TARGET"}}}),
                ))
            })
            .unwrap();
        // A metadata file that exists but cannot be read is not evidence of absence.
        let unreadable = name("PUBLIC unreadable", "PUBLIC-OTHER");
        let dir = store.directory(&unreadable).unwrap();
        std::fs::rename(dir.join("meta.json"), dir.join("session.json")).unwrap();
        std::fs::create_dir(dir.join("meta.json")).unwrap();
        // A legacy writer named the target without the index; it is read, then covered.
        let legacy = name("PUBLIC legacy", "PUBLIC-OTHER");
        let mut raw = store.stored_for_update(&legacy).unwrap();
        raw["browser"]["runtime"]["chromeTargetId"] = json!("PUBLIC-TARGET");
        atomic_json(&store.directory(&legacy).unwrap().join("meta.json"), &raw).unwrap();
        let unrelated = name("PUBLIC unrelated", "PUBLIC-OTHER");
        // The first search reads uncovered sessions as text and covers them; the second
        // uses the index.
        assert_eq!(
            found("PUBLIC-TARGET"),
            [&named, &moved, &unreadable, &legacy]
                .map(String::to_owned)
                .into()
        );
        assert!(
            store
                .target_index()
                .join("covered")
                .join(&unrelated)
                .is_file()
        );
        assert_eq!(
            found("PUBLIC-TARGET"),
            [&named, &moved, &unreadable, &legacy]
                .map(String::to_owned)
                .into()
        );
        assert_eq!(
            found("PUBLIC-OTHER"),
            [&moved, &unreadable, &legacy, &unrelated]
                .map(String::to_owned)
                .into()
        );
        // Once covered, only the index decides: a session it does not name for the target
        // is not read, so even a later write that bypassed the store is not seen.
        let mut raw = store.stored_for_update(&unrelated).unwrap();
        raw["browser"]["runtime"]["chromeTargetId"] = json!("PUBLIC-TARGET");
        atomic_json(
            &store.directory(&unrelated).unwrap().join("meta.json"),
            &raw,
        )
        .unwrap();
        assert!(!found("PUBLIC-TARGET").contains(&unrelated));
        // A covered session that names the target while the scan runs is still found.
        let late = name("PUBLIC late", "PUBLIC-OTHER");
        assert!(!found("PUBLIC-TARGET").contains(&late));
        let writer = store.clone();
        let renamed = late.clone();
        AFTER_TARGET_SCAN.set(Some(Box::new(move || {
            writer
                .update(&renamed, |_| {
                    Ok(Some(
                        json!({"browser":{"runtime":{"chromeTargetId":"PUBLIC-TARGET"}}}),
                    ))
                })
                .unwrap();
        })));
        assert!(found("PUBLIC-TARGET").contains(&late));
    }
}
#[cfg(test)]
mod run_index_tests {
    use super::*;
    #[test]
    fn a_duplicate_check_reads_only_sessions_of_the_same_run_once_they_are_indexed() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let create = |prompt: &str, slug: &str| {
            store
                .create(json!({"prompt":prompt}), home.path(), Some(slug))
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let older = create("PUBLIC same run", "public-older-same-run");
        let other = create("PUBLIC other run", "public-older-other-run");
        // Sessions written before the index existed are read, and indexed, by the first scan.
        fs::remove_dir_all(home.path().join("sessions-run-index")).unwrap();
        let newer = create("PUBLIC same run", "public-newer-same-run");
        let scan = |options: &Value| {
            READ_SESSIONS.take();
            let mut listed: Vec<String> = store
                .list_same_run(options)
                .unwrap()
                .iter()
                .map(|meta| meta["id"].as_str().unwrap().to_owned())
                .collect();
            listed.sort();
            let mut read = READ_SESSIONS.take();
            read.sort();
            (listed, read)
        };
        let query = json!({"prompt":"  PUBLIC same run\n"});
        let mut every = vec![older.clone(), other, newer.clone()];
        every.sort();
        assert_eq!(scan(&query), (every.clone(), every));
        let mut same = vec![older, newer];
        same.sort();
        assert_eq!(scan(&query), (same.clone(), same));
    }
    fn ids(sessions: Vec<Value>) -> Vec<String> {
        sessions
            .iter()
            .map(|meta| meta["id"].as_str().unwrap().to_owned())
            .collect()
    }
    #[test]
    fn a_duplicate_check_lists_the_newest_matching_session_first() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let mut created = vec![];
        for (slug, at) in [
            ("public-z-newest", "2026-11-18T02:00:00.000Z"),
            ("public-a-oldest", "2026-11-18T01:00:00.000Z"),
        ] {
            let id = store
                .create(json!({"prompt":"PUBLIC order"}), home.path(), Some(slug))
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned();
            store
                .update(&id, |_| Ok(Some(json!({"createdAt":at}))))
                .unwrap();
            created.push(id);
        }
        assert_eq!(
            ids(store
                .list_same_run(&json!({"prompt":"PUBLIC order"}))
                .unwrap()),
            created
        );
    }
    #[test]
    fn a_broken_run_index_falls_back_to_reading_every_session() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let create = |slug: &str| {
            store
                .create(
                    json!({"prompt":"PUBLIC broken index"}),
                    home.path(),
                    Some(slug),
                )
                .map(|meta| meta["id"].as_str().unwrap().to_owned())
        };
        let first = create("public-before-break").unwrap();
        let index = home.path().join("sessions-run-index");
        fs::remove_dir_all(&index).unwrap();
        fs::write(&index, "PUBLIC not a directory").unwrap();
        let second = create("public-after-break").expect("an index failure refused a session");
        let mut listed = ids(store
            .list_same_run(&json!({"prompt":"PUBLIC broken index"}))
            .expect("an index failure refused the duplicate check"));
        listed.sort();
        let mut expected = vec![first, second];
        expected.sort();
        assert_eq!(listed, expected);
    }
    #[test]
    fn a_session_whose_prompt_changes_is_found_under_its_new_run() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let id = store
            .create(
                json!({"prompt":"PUBLIC before"}),
                home.path(),
                Some("public-changed"),
            )
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        store
            .update(&id, |current| {
                let mut options = current["options"].clone();
                options["prompt"] = json!("PUBLIC after");
                Ok(Some(json!({"options":options})))
            })
            .unwrap();
        assert_eq!(
            ids(store
                .list_same_run(&json!({"prompt":"PUBLIC after"}))
                .unwrap()),
            [id]
        );
    }
}
#[cfg(test)]
mod window_tests {
    use super::*;
    #[test]
    fn a_status_window_skips_unread_the_sessions_whose_folders_predate_it() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let id = store
            .create(
                json!({"prompt":"PUBLIC window"}),
                home.path(),
                Some("public-window"),
            )
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let created = fs::metadata(store.directory(&id).unwrap())
            .unwrap()
            .created();
        READ_SESSIONS.take();
        // A window that ends 2 hours from now starts after the folder was created.
        let listed = store.list_created_since(true, Some(-3.0)).unwrap();
        assert!(created.is_err() || listed.is_empty());
        // Without folder creation times every session is read.
        let read: Vec<String> = created.is_err().then(|| id.clone()).into_iter().collect();
        assert_eq!(READ_SESSIONS.take(), read);
        let all = store.list_created_since(true, None).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0]["id"], id);
    }
    #[test]
    fn a_session_created_inside_the_window_is_listed_whatever_its_file_times() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let id = store
            .create(
                json!({"prompt":"PUBLIC restored"}),
                home.path(),
                Some("public-restored"),
            )
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        // A restore that keeps old file times, or a time set back by hand.
        let days_ago = jiff::Timestamp::now()
            .checked_sub(jiff::SignedDuration::from_hours(72))
            .unwrap();
        fs::File::options()
            .write(true)
            .open(store.directory(&id).unwrap().join("meta.json"))
            .unwrap()
            .set_modified(std::time::SystemTime::try_from(days_ago).unwrap())
            .unwrap();
        let listed = store.list_created_since(true, Some(24.0)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], id);
    }
    #[tokio::test]
    async fn wait_handles_session_removed_during_poll() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let id = store
            .create(
                json!({"prompt": "PUBLIC wait"}),
                home.path(),
                Some("wait-del"),
            )
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let dir = store.directory(&id).unwrap();
        let remove = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let _ = fs::remove_file(dir.join("meta.json"));
        });
        let (_, timed_out) = store
            .wait(
                &id,
                Some(Duration::from_millis(30)),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        remove.await.unwrap();
        assert!(timed_out);
    }
    #[test]
    fn controller_may_live_treats_probe_error_as_live() {
        assert!(controller_may_live_with(
            &json!({"controllerPid": 42}),
            |_| Err(anyhow::anyhow!("probe failed")),
        ));
    }
    #[cfg(unix)]
    #[test]
    fn harden_child_open_ignores_race_errors_and_propagates_others() {
        let dir = tempfile::tempdir().unwrap();
        for err in [
            std::io::Error::from(std::io::ErrorKind::NotFound),
            std::io::Error::from_raw_os_error(libc::ELOOP),
            std::io::Error::from_raw_os_error(libc::ENOTDIR),
        ] {
            handle_harden_child_open(Err(err.into()), dir.path(), false).unwrap();
        }
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(handle_harden_child_open(Err(denied.into()), dir.path(), false).is_err());
    }
}
#[cfg(test)]
#[path = "sessions_coverage_tests.rs"]
mod coverage_tests;
