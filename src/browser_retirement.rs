//! Reconcile durable target creators without allocating a consultation or adopting a lease.
use crate::{
    artifacts::sha256,
    browser,
    browser_chrome::AttachmentEndpoint,
    browser_disposition::{TargetJournal, remaining},
    browser_profile::ProfileRegistry,
    browser_runner::result_expression,
    cdp::Cdp,
    process::{Liveness, ProcessIdentity},
    sessions::SessionStore,
    storage::DirectoryLock,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(crate) async fn reconcile(
    store: &SessionStore,
    browser: &Cdp,
    endpoint: &AttachmentEndpoint,
) -> Result<()> {
    reconcile_with_disposal(store, browser, endpoint, false).await
}
/// Called after a successful run has released admission and will use no more targets.
pub(crate) async fn reconcile_after_run(
    store: &SessionStore,
    browser: &Cdp,
    endpoint: &AttachmentEndpoint,
) -> Result<()> {
    reconcile_with_disposal(store, browser, endpoint, true).await
}
fn endpoint_cursor_key(endpoint: &AttachmentEndpoint) -> String {
    sha256(
        format!(
            "{}\n{}\n{}",
            browser::normalise_host(&endpoint.host),
            endpoint.port,
            endpoint.browser_ws_endpoint
        )
        .as_bytes(),
    )
}
fn release_reconciled(
    store: &SessionStore,
    journal: &TargetJournal,
    creator: &Value,
    disposed: &Value,
    deadline: Instant,
) -> Result<()> {
    if !creator["lease"].is_object()
        || disposed["decision"] != "retired"
        || disposed["absence"] != "confirmed-absent"
    {
        return Ok(());
    }
    let path = creator["lease"]["profileDir"]
        .as_str()
        .context("Creator profile is missing")?;
    let own = journal.is_current_completed_owner(&journal.read(&creator["allocationId"])?);
    let registry = ProfileRegistry::open_existing(Path::new(path))?;
    registry.release_disposed(journal, creator, disposed, deadline, own)?;
    settle_unused_authentication(store, journal, creator, disposed, deadline)?;
    crate::browser_runner::settle_completed_retirement(store, journal, creator, disposed, deadline)
}
async fn settle_disposed_browsers(
    store: &SessionStore,
    journal: &TargetJournal,
    endpoint: &AttachmentEndpoint,
    disposed: &[Value],
    dispose_current_endpoint: bool,
) {
    for result in disposed {
        let Ok(record) = journal.read(&result["allocationId"]) else {
            continue;
        };
        let Some(id) = record["creator"]["sessionId"].as_str() else {
            continue;
        };
        let Ok(saved) = store.stored_for_update(id) else {
            continue;
        };
        // This connection is about to request admission. Do not retire its browser
        // underneath that new run; a completed recovery settles the same endpoint.
        let current = |owner: &str| {
            saved["browser"]["runtime"][owner]["endpoint"]["browserWsEndpoint"]
                == endpoint.browser_ws_endpoint
        };
        if dispose_current_endpoint || !current("freshProfileOwner") {
            crate::browser_runner::settle_saved_fresh(store, id).await;
        }
        // A persistent owner whose first idle attempt missed is retried here too,
        // once and without the exit grace: a run may be waiting on this reconcile.
        if dispose_current_endpoint || !current("persistentBrowserOwner") {
            crate::browser_runner::settle_saved_idle_now(store, id).await;
        }
    }
}
async fn reconcile_with_disposal(
    store: &SessionStore,
    browser: &Cdp,
    endpoint: &AttachmentEndpoint,
    dispose_current_endpoint: bool,
) -> Result<()> {
    let journal = TargetJournal::open(store)?;
    let cancel = CancellationToken::new();
    // First the finished runs whose tabs this browser still shows: the scan would reach their
    // records only after many runs. A failed listing leaves them to that scan.
    let pending_deadline = Instant::now() + PENDING_SWEEP_BUDGET;
    let pending = match open_completed_allocations(store, browser, endpoint, pending_deadline).await
    {
        Ok(pending) => pending,
        Err(error) => {
            eprintln!("Finished runs' open tabs were not listed: {error:#}");
            vec![]
        }
    };
    let cursor_key = endpoint_cursor_key(endpoint);
    let disposed = journal
        .reconcile_named_first(
            &pending,
            pending_deadline,
            &cursor_key,
            |record, deadline| {
                let own_completed = journal.is_current_completed_owner(&record);
                Box::pin(retire(
                    store,
                    &journal,
                    browser,
                    endpoint,
                    record,
                    deadline,
                    own_completed,
                    None,
                    &cancel,
                ))
            },
            |creator, disposed, deadline| {
                release_reconciled(store, &journal, creator, disposed, deadline)
            },
        )
        .await?;
    settle_disposed_browsers(
        store,
        &journal,
        endpoint,
        &disposed,
        dispose_current_endpoint,
    )
    .await;
    // Backstop for failed workers that exited before closing their own tabs.
    let mut errors = vec![];
    let failed_sweep = close_failed_targets(
        store,
        browser,
        endpoint,
        None,
        Instant::now() + FAILED_SWEEP_BUDGET,
        &mut errors,
    )
    .await;
    record_failed_sweep_error(&mut errors, failed_sweep);
    for error in errors {
        eprintln!("{error}");
    }
    Ok(())
}

const PENDING_SWEEP_BUDGET: Duration = Duration::from_secs(5);
/// Allocations a pass names at most, checked before each open tab; a browser holds 3 run
/// tabs at a time.
const PENDING_SWEEP_TABS: usize = 8;

/// Journal allocations of finished runs whose tabs this browser still shows: an answered
/// session whose own close failed and left its target disposition pending (2 of 3 finished
/// runs checked on 22 November 2026, when 7 ran at once). They are found from the open page
/// targets through the session index, so the cost follows the tabs open, not the journal's
/// size. Naming a record grants nothing: `reconcile_named` applies the scan's own checks.
async fn open_completed_allocations(
    store: &SessionStore,
    browser: &Cdp,
    endpoint: &AttachmentEndpoint,
    deadline: Instant,
) -> Result<Vec<String>> {
    let mut allocations = vec![];
    if Instant::now() >= deadline {
        return Ok(allocations);
    }
    'targets: for row in targets(browser, deadline).await? {
        if allocations.len() >= PENDING_SWEEP_TABS || Instant::now() >= deadline {
            break 'targets;
        }
        let Some(target) = row["targetId"].as_str().filter(|_| row["type"] == "page") else {
            continue;
        };
        // One unreadable index entry leaves that tab to the scan, not every tab.
        let sessions = match store.indexed_for_target(target) {
            Ok(sessions) => sessions,
            Err(error) => {
                eprintln!(
                    "Skipping unreadable target index entry for {target}; pending tab stays queued: {error:#}"
                );
                continue;
            }
        };
        for id in sessions {
            if allocations.len() >= PENDING_SWEEP_TABS || Instant::now() >= deadline {
                break 'targets;
            }
            let session = match store.stored_for_update(&id) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!(
                        "Skipping unreadable indexed session {id} for {target}; pending tab stays queued: {error:#}"
                    );
                    continue;
                }
            };
            let runtime = &session["browser"]["runtime"];
            let creator = &runtime["ownedRecoveryTarget"]["creator"];
            if crate::sessions::answered(&session["status"])
                && runtime["targetDispositionPending"] == true
                && creator["sessionId"] == session["id"]
                && creator["target"]["targetId"] == target
                && on_endpoint(&creator["target"], endpoint)
                && let Some(allocation) = creator["allocationId"].as_str()
            {
                allocations.push(allocation.to_owned());
            }
        }
    }
    Ok(allocations)
}

/// Recovery reads this when a failed run's original tab was closed.
pub(crate) const FAILED_RUN_TARGET_CLOSED: &str = "failed-run-target-closed";
// One sent run took 38 minutes to finish (30 October 2026).
const SENT_TAB_RETENTION: jiff::SignedDuration = jiff::SignedDuration::from_mins(60);
const FAILED_SWEEP_BUDGET: Duration = Duration::from_secs(5);
const FAILED_TARGET_BUDGET: Duration = Duration::from_secs(2);
const FAILED_ENDPOINT_BUDGET: Duration = Duration::from_secs(2);
const FAILED_TARGET_MINIMUM: Duration = Duration::from_millis(250);

/// Refuses tab-based recovery once the run's original tab was closed after failure. The
/// journal is checked too: the session receipt is written after the close and can be missing.
pub(crate) fn require_target_open(store: &SessionStore, meta: &Value) -> Result<()> {
    let id = meta["id"].as_str().unwrap_or("(unknown)");
    let refusal = || {
        anyhow::anyhow!(
            "Session {id}'s original tab was closed after the run failed, so its Temporary Chat cannot be read again; run the consultation again"
        )
    };
    if meta["browser"]["runtime"]["recoveryUnavailable"] == FAILED_RUN_TARGET_CLOSED {
        return Err(refusal());
    }
    let creator = &meta["browser"]["runtime"]["ownedRecoveryTarget"]["creator"];
    if !creator.is_object() || creator["sessionId"] != meta["id"] {
        return Ok(());
    }
    // A record that cannot be read or no longer names this creator does not show the tab open.
    let record = TargetJournal::open(store)?
        .read(&creator["allocationId"])
        .ok()
        .filter(|record| record["creator"] == *creator)
        .with_context(|| {
            format!("Session {id}'s original tab record cannot be verified, so its tab is not read again; run the consultation again")
        })?;
    if record["disposition"]["decision"] == "retired"
        && record["disposition"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("failed-run-"))
    {
        return Err(refusal());
    }
    Ok(())
}

/// Cleanup error text for session metadata, bounded. Cleanup errors name targets,
/// endpoints, sessions and states, never prompt or answer content.
pub(crate) fn cleanup_error(text: &str) -> String {
    const LIMIT: usize = 600;
    match text.char_indices().nth(LIMIT) {
        Some(_) => {
            let end = text.char_indices().nth(LIMIT - 3).map_or(0, |(end, _)| end);
            format!("{}...", &text[..end])
        }
        None => text.to_owned(),
    }
}

/// Whether two browser WebSocket endpoints name different browser instances. Only the
/// browser id counts: one browser can be reached under several host spellings.
fn other_browser(saved: &str, current: &str) -> bool {
    let id = |ws: &str| {
        ws.rsplit_once("/devtools/browser/")
            .map(|(_, id)| id.to_owned())
    };
    id(saved).is_some_and(|saved| id(current).is_some_and(|current| saved != current))
}

/// The record's browser restarted on the endpoint this connection still holds: the same
/// host and port answer with another browser id, so the old instance has exited.
fn restarted(target: &Value, endpoint: &AttachmentEndpoint, browser: &Cdp) -> bool {
    browser.is_open()
        && target["browserWSEndpoint"]
            .as_str()
            .is_some_and(|ws| other_browser(ws, &endpoint.browser_ws_endpoint))
        && target["host"].as_str().is_some_and(|host| {
            browser::normalise_host(host) == browser::normalise_host(&endpoint.host)
        })
        && target["port"] == endpoint.port
}

/// Releases a browser's last-page lock with a fresh 5 s grace even when cancelled or dropped.
pub(crate) struct LastPageLock(Option<DirectoryLock>);

impl Drop for LastPageLock {
    fn drop(&mut self) {
        if let Some(lock) = self.0.take()
            && let Err(error) = lock.release_until(Instant::now() + Duration::from_secs(5))
        {
            eprintln!("Last-page lock release remains pending: {error:#}");
        }
    }
}

/// Serialises one browser's surviving-page check and close across processes: two closes
/// that each counted the other's tab as the survivor would leave the browser no page.
/// A port serves one browser at a time, so the host and port name the browser.
pub(crate) fn last_page_lock_for_home(
    home: &Path,
    host: &str,
    port: u16,
    deadline: Instant,
) -> Result<LastPageLock> {
    let key = sha256(format!("{}\n{port}", browser::normalise_host(host)).as_bytes());
    let lock = DirectoryLock::acquire_until(
        &home
            .join("target-dispositions")
            .join(format!("last-page-{key}.lock")),
        deadline,
    )
    .context("Another tab close on this browser is still checking its last page")?;
    Ok(LastPageLock(Some(lock)))
}

fn last_page_lock(
    store: &SessionStore,
    host: &str,
    port: u16,
    deadline: Instant,
) -> Result<LastPageLock> {
    last_page_lock_for_home(store.home(), host, port, deadline)
}

fn on_endpoint(target: &Value, endpoint: &AttachmentEndpoint) -> bool {
    target["host"].as_str().is_some_and(|host| {
        browser::normalise_host(host) == browser::normalise_host(&endpoint.host)
    }) && target["port"] == endpoint.port
        // A target ID is meaningful only within the exact browser instance that created it.
        && target["browserWSEndpoint"].as_str() == Some(endpoint.browser_ws_endpoint.as_str())
}

/// The creator's run failed and no parent consultation can still need its tab. A parent
/// that completed (for example through the Grok fallback) no longer needs it either.
fn failed_owner(store: &SessionStore, record: &Value, consultation: Option<&str>) -> Result<bool> {
    let Some(id) = record["creator"]["sessionId"].as_str() else {
        return Ok(false);
    };
    let session = store.stored_for_update(id)?;
    if !matches!(session["status"].as_str(), Some("error" | "cancelled")) {
        return Ok(false);
    }
    let parent = session["browser"]["attempt"]["parentId"].as_str();
    let child =
        crate::browser_attempt::internal(&session) || !session["browser"]["attempt"].is_null();
    let mut answered = false;
    if child {
        let Some(parent) = parent else {
            return Ok(false);
        };
        let parent = store.stored_for_update(parent)?;
        answered = crate::sessions::answered(&parent["status"]);
        if !answered && !matches!(parent["status"].as_str(), Some("error" | "cancelled")) {
            return Ok(false);
        }
    }
    if !answered && kept_for_recovery(&session, jiff::Timestamp::now()) {
        return Ok(false);
    }
    Ok(consultation.is_none_or(|scope| scope == id || child && parent == Some(scope)))
}

/// A prompt that may have been sent can only be recovered from its live tab, since a closed
/// Temporary Chat cannot be reopened. So the tab outlasts the failure for a while, and a later
/// run's sweep closes it. An unreadable or future date keeps nothing open, and neither does a
/// run whose answer a harvest has since saved.
fn kept_for_recovery(session: &Value, now: jiff::Timestamp) -> bool {
    matches!(
        session["dispatch"]["state"].as_str(),
        Some("uncertain" | "acknowledged")
    ) && session["browser"]["runtime"]["answerHarvestedAt"].is_null()
        && session["completedAt"]
            .as_str()
            .and_then(|at| at.parse::<jiff::Timestamp>().ok())
            .is_some_and(|failed| {
                let age = now.duration_since(failed);
                age >= jiff::SignedDuration::ZERO && age < SENT_TAB_RETENTION
            })
}

/// The consultation's own uncommitted records, found through each session's saved creator
/// rather than a journal scan. A record its session no longer names is left to the backstop.
fn consultation_records(
    store: &SessionStore,
    journal: &TargetJournal,
    id: &str,
) -> Result<Vec<Value>> {
    let parent = store.stored_for_update(id)?;
    let mut sessions = vec![id.to_owned()];
    for link in parent["browser"]["consultation"]["attempts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(child) = link["childId"].as_str() {
            sessions.push(child.to_owned());
        }
    }
    let mut records = vec![];
    for session in sessions {
        let Ok(meta) = store.stored_for_update(&session) else {
            continue;
        };
        let creator = &meta["browser"]["runtime"]["ownedRecoveryTarget"]["creator"];
        if !creator.is_object() {
            continue;
        }
        if let Ok(record) = journal.read(&creator["allocationId"])
            && record["creator"] == *creator
            && record["commit"].is_null()
            && record["disposition"]["decision"] != "retired"
        {
            records.push(record);
        }
    }
    Ok(records)
}

fn failed_records(
    store: &SessionStore,
    journal: &TargetJournal,
    consultation: Option<&str>,
    deadline: Instant,
) -> Result<Vec<Value>> {
    match consultation {
        Some(id) => consultation_records(store, journal, id),
        None => journal.uncommitted_records(deadline),
    }
}

fn failed_candidates(
    store: &SessionStore,
    records: &[Value],
    endpoint: Option<&AttachmentEndpoint>,
    consultation: Option<&str>,
    deadline: Instant,
) -> Vec<Value> {
    let mut candidates = records
        .iter()
        .filter(|record| {
            let target = &record["creator"]["target"];
            Instant::now() < deadline
                && target["browserWSEndpoint"].is_string()
                && endpoint.is_none_or(|endpoint| on_endpoint(target, endpoint))
                && (crate::browser_disposition::creator_dead(record)
                    || crate::browser_disposition::creator_is_current(record))
                && failed_owner(store, record, consultation).is_ok_and(|failed| failed)
        })
        .cloned()
        .collect::<Vec<_>>();
    candidates.sort_by(|a, b| {
        a["creator"]["allocationId"]
            .as_str()
            .cmp(&b["creator"]["allocationId"].as_str())
    });
    candidates
}

/// Marks a dead creator's uncommitted record absent once its browser has restarted on this
/// endpoint, so later sweeps stop rechecking it. A record whose own browser socket still
/// connects is left for a sweep of that browser.
async fn retire_restarted(
    journal: &TargetJournal,
    browser: &Cdp,
    endpoint: &AttachmentEndpoint,
    records: &[Value],
    deadline: Instant,
) {
    for record in records {
        if deadline.saturating_duration_since(Instant::now()) < FAILED_TARGET_MINIMUM {
            break;
        }
        if !restarted(&record["creator"]["target"], endpoint, browser)
            || !crate::browser_disposition::creator_dead(record)
        {
            continue;
        }
        let budget = deadline.min(Instant::now() + FAILED_TARGET_BUDGET);
        let retired = journal
            .retire_uncommitted(&record["creator"], budget, |record| async move {
                let original = record_endpoint(&record)?;
                // Half the budget: an earlier socket that never answers must still leave
                // time to save the retirement before the operation deadline.
                let connected = original
                    .connect(remaining(budget)? / 2, &CancellationToken::new())
                    .await;
                if let Ok(original) = connected {
                    original.disconnect();
                    anyhow::bail!("Its original browser socket still connects; retaining it");
                }
                Ok("browser-restarted".to_owned())
            })
            .await;
        if let Err(error) = retired {
            eprintln!(
                "Restarted browser's target record {} remains retained: {error:#}",
                record["creator"]["allocationId"]
            );
        }
    }
}

/// Closes tabs that failed runs created on this exact browser, within `deadline`. Only a
/// target named by an uncommitted journal record is closed, and only when its run and any
/// parent consultation are terminal and its controller is dead or this process. The
/// backstop resumes after the record it tried last, so a slow record cannot starve others,
/// and then retires records of this endpoint's earlier browser. Each tab left open adds its
/// error to `errors`.
pub(crate) async fn close_failed_targets(
    store: &SessionStore,
    browser: &Cdp,
    endpoint: &AttachmentEndpoint,
    consultation: Option<&str>,
    deadline: Instant,
    errors: &mut Vec<String>,
) -> Result<Vec<Value>> {
    let journal = TargetJournal::open(store)?;
    let records = failed_records(store, &journal, consultation, deadline)?;
    let mut candidates = failed_candidates(store, &records, Some(endpoint), consultation, deadline);
    // The backstop sweeps one browser at a time, so each browser keeps its own progress.
    let cursor_key = endpoint_cursor_key(endpoint);
    if consultation.is_none() {
        let cursor = journal.failed_sweep_cursor(&cursor_key);
        let start = candidates
            .iter()
            .position(|record| {
                record["creator"]["allocationId"]
                    .as_str()
                    .is_some_and(|id| id > cursor.as_str())
            })
            .unwrap_or(0);
        candidates.rotate_left(start);
    }
    let mut closed = vec![];
    for record in candidates {
        // A record started without time to finish would only move the cursor past it.
        if deadline.saturating_duration_since(Instant::now()) < FAILED_TARGET_MINIMUM {
            break;
        }
        if consultation.is_none()
            && let Some(id) = record["creator"]["allocationId"].as_str()
            && let Err(error) = journal.set_failed_sweep_cursor(&cursor_key, id, deadline)
        {
            eprintln!("Failed-run sweep cursor was not saved: {error:#}");
        }
        let budget = deadline.min(Instant::now() + FAILED_TARGET_BUDGET);
        match close_failed(store, &journal, browser, endpoint, &record, budget).await {
            Ok(Some(disposed)) => closed.push(disposed),
            Ok(None) => {}
            Err(error) => errors.push(format!(
                "Failed run's tab {} remains open: {error:#}",
                record["creator"]["target"]["targetId"]
            )),
        }
    }
    if consultation.is_none() {
        retire_restarted(&journal, browser, endpoint, &records, deadline).await;
    }
    Ok(closed)
}

fn record_endpoint(record: &Value) -> Result<AttachmentEndpoint> {
    let target = &record["creator"]["target"];
    let endpoint = AttachmentEndpoint {
        host: target["host"]
            .as_str()
            .context("Creator endpoint is missing")?
            .into(),
        port: u16::try_from(target["port"].as_u64().context("Creator port is missing")?)?,
        browser_ws_endpoint: target["browserWSEndpoint"]
            .as_str()
            .context("Creator browser socket is missing")?
            .into(),
    };
    endpoint.validate()?;
    Ok(endpoint)
}

/// Called once a failed consultation has recorded its terminal status in this process.
/// Each browser is handled on its own: one unreachable browser does not keep another's
/// tabs open. Never changes the run's own result; a tab left open is logged and its error
/// recorded as the consultation's `failedTabCleanupWarning`.
pub(crate) async fn close_failed_consultation(store: &SessionStore, id: &str) {
    let mut errors = vec![];
    close_failed_consultation_tabs(store, id, &mut errors).await;
    if errors.is_empty() {
        return;
    }
    for error in &errors {
        eprintln!("{error}");
    }
    let warning =
        json!({"checkedAt":crate::sessions::timestamp(),"error":cleanup_error(&errors.join("; "))});
    if let Err(error) = store.update_until(id, Instant::now() + Duration::from_secs(1), |current| {
        ensure!(
            crate::sessions::terminal(current["status"].as_str().unwrap_or("")),
            "Consultation changed before its tab cleanup warning"
        );
        Ok(Some(json!({"failedTabCleanupWarning":warning})))
    }) {
        eprintln!("Failed run's tab cleanup warning was not recorded: {error:#}");
    }
}
/// Called once a harvest has saved the complete answer it read from `target`. A failed run's
/// tab outlasts the failure only so that answer can still be read (`kept_for_recovery`); it
/// is saved now, so the run that owns the tab is marked and its tab closed, with every check
/// `close_failed_consultation` makes, including keeping the browser's last page. A tab that
/// stays open is logged, and the mark lets the next run's sweep close it without waiting out
/// the hour. Any other tab, and a run that has not failed, is left alone.
pub(crate) async fn close_harvested(store: &SessionStore, id: &str, target: &str) {
    let marked = (|| {
        let journal = TargetJournal::open(store)?;
        let Some(owner) = consultation_records(store, &journal, id)?
            .into_iter()
            .find(|record| record["creator"]["target"]["targetId"] == target)
            .and_then(|record| record["creator"]["sessionId"].as_str().map(str::to_owned))
        else {
            return Ok(false);
        };
        let mut failed = false;
        store.update_until(&owner, Instant::now() + Duration::from_secs(1), |session| {
            failed = matches!(session["status"].as_str(), Some("error" | "cancelled"));
            Ok(failed.then(|| json!({"browser":crate::sessions::merge_object(&session["browser"],&json!({"runtime":crate::sessions::merge_object(&session["browser"]["runtime"],&json!({
                "answerHarvestedAt":crate::sessions::timestamp()}))}))})))
        })?;
        Ok::<_, anyhow::Error>(failed)
    })();
    match marked {
        Ok(true) => close_failed_consultation(store, id).await,
        Ok(false) => {}
        Err(error) => eprintln!("Harvested answer is saved; its tab stays open: {error:#}"),
    }
}
async fn close_failed_consultation_tabs(store: &SessionStore, id: &str, errors: &mut Vec<String>) {
    let deadline = Instant::now() + FAILED_SWEEP_BUDGET;
    let candidates = TargetJournal::open(store)
        .and_then(|journal| failed_records(store, &journal, Some(id), deadline))
        .map(|records| failed_candidates(store, &records, None, Some(id), deadline));
    let candidates = match candidates {
        Ok(candidates) => candidates,
        Err(error) => {
            errors.push(format!("Failed run's tabs remain open: {error:#}"));
            return;
        }
    };
    let mut endpoints = vec![];
    for record in &candidates {
        match record_endpoint(record) {
            Ok(endpoint) if !endpoints.contains(&endpoint) => endpoints.push(endpoint),
            Ok(_) => {}
            Err(error) => errors.push(format!(
                "Failed run's tab {} remains open: {error:#}",
                record["creator"]["target"]["targetId"]
            )),
        }
    }
    for endpoint in endpoints {
        // Each browser gets its own slice, so one that never completes its handshake
        // cannot use up the time of the others.
        let slice = deadline.min(Instant::now() + FAILED_ENDPOINT_BUDGET);
        let result = async {
            let browser = endpoint
                .connect(remaining(slice)?, &CancellationToken::new())
                .await?;
            let mut failures = vec![];
            let closed =
                close_failed_targets(store, &browser, &endpoint, Some(id), slice, &mut failures)
                    .await;
            // The close wait stays inside this browser's slice; a spent slice only disconnects.
            finish_failed_sweep_connection(&browser, remaining(slice)).await;
            closed.map(|_| failures)
        }
        .await;
        match result {
            Ok(failures) => errors.extend(failures),
            Err(error) => errors.push(format!(
                "Failed run's tabs on {} remain open: {error:#}",
                endpoint.browser_ws_endpoint
            )),
        }
    }
}

async fn close_failed(
    store: &SessionStore,
    journal: &TargetJournal,
    browser: &Cdp,
    endpoint: &AttachmentEndpoint,
    record: &Value,
    deadline: Instant,
) -> Result<Option<Value>> {
    let creator = &record["creator"];
    let id = creator["sessionId"]
        .as_str()
        .context("Failed run's tab has no session")?;
    let session = store.stored_for_update(id)?;
    let parent = session["browser"]["attempt"]["parentId"]
        .as_str()
        .map(str::to_owned);
    let provider = failed_provider(&session, creator)?;
    let expected_conversation = expected_conversation_id(&session, creator, provider);
    // Recovery holds these locks (parent first) while it reads a tab; never close under it.
    let wait = deadline.min(Instant::now() + Duration::from_millis(250));
    let parent_lock = parent
        .as_deref()
        .map(|parent| {
            DirectoryLock::acquire_with_wait_until(
                &store
                    .directory(parent)?
                    .join("native-browser-recovery.lock"),
                wait,
                deadline,
            )
        })
        .transpose()
        .context("Failed run's consultation is being recovered")?;
    let lock = DirectoryLock::acquire_with_wait_until(
        &store.directory(id)?.join("native-browser-recovery.lock"),
        wait,
        deadline,
    )
    .context("Failed run is being recovered")?;
    let expected = expected_conversation.as_deref();
    let closed = async {
        ensure!(
            failed_owner(store, record, None)?,
            "Failed run's session changed; retaining its tab"
        );
        let current = crate::browser_disposition::creator_is_current(record);
        ensure!(
            current || crate::browser_disposition::creator_dead(record),
            "Failed run's controller is still live; retaining its tab"
        );
        let disposed = journal
            .retire_uncommitted(creator, deadline, |record| async move {
                close_exact(
                    store,
                    browser,
                    endpoint,
                    &record,
                    provider,
                    expected,
                    deadline,
                    current,
                )
                .await
            })
            .await?;
        let Some(disposed) = disposed else {
            return Ok(None);
        };
        // The tab is gone; these receipts only record that. Their failures are logged.
        let receipts = Instant::now() + Duration::from_secs(1);
        let receipt_update = store.update_until(id, receipts, |session| {
            ensure!(
                matches!(session["status"].as_str(), Some("error" | "cancelled")),
                "Failed run's session changed before its closed-tab receipt"
            );
            Ok(Some(json!({"browser":crate::sessions::merge_object(&session["browser"],&json!({"runtime":crate::sessions::merge_object(&session["browser"]["runtime"],&json!({
                "recoveryUnavailable":FAILED_RUN_TARGET_CLOSED,"targetDispositionPending":false,"targetRetiredAt":crate::sessions::timestamp()}))}))})))
        });
        log_failed_run_receipt_error(receipt_update);
        release_failed_run_slot(
            creator["lease"]["profileDir"].as_str(),
            journal,
            creator,
            &disposed,
            receipts,
            current,
        );
        Ok(Some(disposed))
    }
    .await;
    for lock in [Some(lock), parent_lock].into_iter().flatten() {
        log_failed_run_lock_release(lock.release_until(Instant::now() + Duration::from_secs(5)));
    }
    closed
}

// Same visible stop controls as browser-scripts/result-prelude.js.
const VISIBLE_STOP_SELECTOR: &str = r#"[data-testid="stop-button"], [data-testid="composer-stop-button"], form button[aria-label*="stop" i]:not([aria-label*="dictat" i]):not([aria-label*="voice" i]):not([aria-label*="read" i])"#;

fn parse_provider(value: &Value) -> Result<Option<crate::browser_attempt::Provider>> {
    if value.is_null() {
        return Ok(None);
    }
    match value.as_str() {
        Some("chatgpt") => Ok(Some(crate::browser_attempt::Provider::Chatgpt)),
        Some("grok") => Ok(Some(crate::browser_attempt::Provider::Grok)),
        Some("gemini") => Ok(Some(crate::browser_attempt::Provider::Gemini)),
        _ => anyhow::bail!("Failed run has an unknown browser provider"),
    }
}

fn failed_provider(session: &Value, creator: &Value) -> Result<crate::browser_attempt::Provider> {
    let mut found = None;
    for candidate in [
        &creator["provider"],
        &creator["target"]["provider"],
        &session["browser"]["runtime"]["provider"],
        &session["browser"]["provider"],
        &session["browser"]["attempt"]["provider"],
    ] {
        let Some(provider) = parse_provider(candidate)? else {
            continue;
        };
        if let Some(previous) = found {
            ensure!(
                previous == provider,
                "Failed run browser provider differs across saved evidence"
            );
        } else {
            found = Some(provider);
        }
    }
    Ok(found.unwrap_or(crate::browser_attempt::Provider::Chatgpt))
}

fn gemini_app_path(path: &str) -> bool {
    let path = path.strip_suffix('/').unwrap_or(path);
    if path == "/app" {
        return true;
    }
    path.strip_prefix("/u/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(account, suffix)| {
            !account.is_empty()
                && account.bytes().all(|byte| byte.is_ascii_digit())
                && suffix == "app"
        })
}

fn grok_conversation_id(value: &str) -> Option<String> {
    let url = browser::https_provider_url(value, &["grok.com"])?;
    let segments: Vec<_> = url
        .path()
        .trim_end_matches('/')
        .split('/')
        .skip(1)
        .collect();
    match segments.as_slice() {
        ["c", id] if browser::stable_conversation_id(id) => Some((*id).into()),
        _ => None,
    }
}

fn expected_conversation_id(
    session: &Value,
    creator: &Value,
    provider: crate::browser_attempt::Provider,
) -> Option<String> {
    let url_id = match provider {
        crate::browser_attempt::Provider::Chatgpt => browser::conversation_id,
        crate::browser_attempt::Provider::Grok => grok_conversation_id,
        crate::browser_attempt::Provider::Gemini => return None,
    };
    let runtime = &session["browser"]["runtime"];
    [
        &session["browser"]["archive"]["conversationUrl"],
        &runtime["tabUrl"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find_map(url_id)
    .or_else(|| {
        [
            &runtime["conversationId"],
            &creator["target"]["conversationId"],
        ]
        .into_iter()
        .filter_map(Value::as_str)
        .map(crate::policy::trim)
        .find(|id| browser::stable_conversation_id(id))
        .map(str::to_owned)
    })
}

fn matching_failed_url(
    url: &Value,
    expected: Option<&str>,
    provider: crate::browser_attempt::Provider,
) -> bool {
    let Some(url) = url.as_str() else {
        return false;
    };
    match provider {
        crate::browser_attempt::Provider::Chatgpt => {
            let actual = browser::conversation_id(url);
            match expected {
                Some(expected) => actual.as_deref() == Some(expected),
                None => {
                    actual.is_none()
                        && (url == "about:blank" || browser::provider_url(url).is_some())
                }
            }
        }
        crate::browser_attempt::Provider::Grok => match expected {
            Some(expected) => grok_conversation_id(url).as_deref() == Some(expected),
            None => {
                url == "about:blank"
                    || browser::https_provider_url(url, &["grok.com"])
                        .is_some_and(|parsed| parsed.path() == "/")
            }
        },
        crate::browser_attempt::Provider::Gemini => {
            expected.is_none()
                && (url == "about:blank"
                    || browser::https_provider_url(url, &["gemini.google.com"])
                        .is_some_and(|parsed| gemini_app_path(parsed.path())))
        }
    }
}

/// The tab's claim facts, never page content; `null` in a frame or on any error.
fn failed_claim_expression(provider: crate::browser_attempt::Provider) -> String {
    let extra_stop = match provider {
        crate::browser_attempt::Provider::Chatgpt => "false",
        crate::browser_attempt::Provider::Grok => {
            "Array.from(document.querySelectorAll('button[aria-label*=\"Stop\" i], [role=\"progressbar\"]')).some(node=>node.getAttribute('aria-hidden')!=='true'&&visible(node))"
        }
        crate::browser_attempt::Provider::Gemini => {
            "Array.from(document.querySelectorAll('button,[role=\"button\"]')).some(node=>node.getAttribute('aria-hidden')!=='true'&&visible(node)&&/^Stop(?: response| generation| generating)?$/i.test((node.getAttribute('aria-label')||node.getAttribute('title')||(node.innerText??node.textContent)||'').trim()))"
        }
    };
    format!(
        "(cfg)=>{{ /* alcuin-dom:failed-run-claim */ {} try {{if(window!==window.top)return null;const claim=readOracleTargetClaim();if(!claim)return {{claimed:false}};const s=claim.submission,i=claim.inspection;const visible=node=>{{const r=node.getBoundingClientRect();const style=window.getComputedStyle(node);return r&&r.width>0&&r.height>0&&style.display!=='none'&&style.visibility!=='hidden'&&(style.opacity===''||Number(style.opacity)!==0);}};const stopExists=Array.from(document.querySelectorAll({})).some(visible)||{extra_stop};return {{claimed:true,own:claim.id===cfg.claimId,url:location.href,stopExists,submission:s?{{state:s.state??null,dispatch:s.dispatch??null}}:null,inspection:i?{{state:i.state??null}}:null}};}}catch{{return null;}}}}",
        include_str!("../browser-scripts/ownership-prelude.js"),
        json!(VISIBLE_STOP_SELECTOR)
    )
}
/// "owned" only when the tab carries the run's exact claim and nothing may still be using
/// it: no inspection that has not settled, no Send in flight, no active generation and
/// no navigation away from the run's expected conversation state.
fn failed_claim(
    observed: &Value,
    provider: crate::browser_attempt::Provider,
    expected_conversation: Option<&str>,
) -> &'static str {
    let inspecting = !observed["inspection"].is_null()
        && !matches!(
            observed["inspection"]["state"].as_str(),
            Some("quarantined" | "clean")
        );
    let sending = observed["submission"]["state"] == "active"
        && observed["submission"]["dispatch"] == "started";
    if observed["claimed"] == false {
        "unclaimed"
    } else if observed["own"] != true {
        "foreign"
    } else if inspecting || sending {
        "in use"
    } else if observed["stopExists"] != false {
        "generating"
    } else if !matching_failed_url(&observed["url"], expected_conversation, provider) {
        "navigated"
    } else {
        "owned"
    }
}
async fn require_failed_claim(
    page: &Cdp,
    claim_id: &Value,
    provider: crate::browser_attempt::Provider,
    expected_conversation: Option<&str>,
    deadline: Instant,
) -> Result<()> {
    let observed = page
        .evaluate_with_arguments(
            &failed_claim_expression(provider),
            &json!([{"claimId":claim_id}]),
            remaining(deadline)?,
            &CancellationToken::new(),
        )
        .await?;
    let claim = failed_claim(&observed, provider, expected_conversation);
    ensure!(
        claim == "owned",
        "Failed run's tab does not carry its original idle claim ({claim}); retaining it"
    );
    Ok(())
}
async fn ensure_surviving_page(
    browser: &Cdp,
    rows: &[Value],
    closing_id: &str,
    deadline: Instant,
) -> Result<()> {
    if rows
        .iter()
        .any(|row| row["type"] == "page" && row["targetId"] != closing_id)
    {
        return Ok(());
    }
    let replacement = browser
        .call(
            "Target.createTarget",
            json!({"url":"about:blank"}),
            remaining(deadline)?,
            &CancellationToken::new(),
        )
        .await?;
    ensure!(
        replacement["targetId"]
            .as_str()
            .is_some_and(crate::browser_target::valid_id)
            && replacement["targetId"] != closing_id,
        "Unable to preserve the browser's final page"
    );
    Ok(())
}
async fn close_and_await_absence(browser: &Cdp, id: &str, deadline: Instant) -> Result<String> {
    let _ = browser
        .close_owned_target(id, remaining(deadline)?, &CancellationToken::new())
        .await;
    loop {
        if targets(browser, deadline)
            .await?
            .iter()
            .all(|row| row["targetId"] != id)
        {
            return Ok("failed-run-closed".into());
        }
        tokio::time::sleep(Duration::from_millis(25).min(remaining(deadline)?)).await;
    }
}
async fn attach_owned_failed_page(
    store: &SessionStore,
    browser: &Cdp,
    creator: &Value,
    provider: crate::browser_attempt::Provider,
    expected_conversation: Option<&str>,
    operation_deadline: Instant,
    allow_current_owner: bool,
) -> Result<Option<(String, Cdp)>> {
    let id = creator["target"]["targetId"]
        .as_str()
        .context("Creator target is missing")?;
    let rows = targets(browser, operation_deadline).await?;
    require_controllers(store, creator, operation_deadline, allow_current_owner)?;
    let Some(row) = rows.iter().find(|row| row["targetId"] == id) else {
        return Ok(None);
    };
    // Live ownership witness: the exact page still carries the run's own claim. A tab
    // that never received one (the run failed before the provider loaded) is kept, because
    // nothing then shows that the user or another tool has not taken it over.
    ensure!(
        row["type"] == "page",
        "Failed run's target is not a page; retaining it"
    );
    let page = browser
        .attach_target(
            id,
            remaining(operation_deadline)?,
            &CancellationToken::new(),
        )
        .await?;
    require_failed_claim(
        &page,
        &creator["target"]["claimId"],
        provider,
        expected_conversation,
        operation_deadline,
    )
    .await?;
    Ok(Some((id.to_owned(), page)))
}
/// Closes exactly the record's target, preserving the browser's final page.
#[allow(clippy::too_many_arguments)]
async fn close_exact(
    store: &SessionStore,
    browser: &Cdp,
    endpoint: &AttachmentEndpoint,
    record: &Value,
    provider: crate::browser_attempt::Provider,
    expected_conversation: Option<&str>,
    deadline: Instant,
    allow_current_owner: bool,
) -> Result<String> {
    let operation_deadline = deadline
        .checked_sub(Duration::from_millis(100))
        .context("Target disposition deadline reached")?;
    let creator = &record["creator"];
    let Some((id, page)) = attach_owned_failed_page(
        store,
        browser,
        creator,
        provider,
        expected_conversation,
        operation_deadline,
        allow_current_owner,
    )
    .await?
    else {
        return Ok("failed-run-already-absent".into());
    };
    // The candidate filter proved the creator's target is on `endpoint`.
    let _last_page = last_page_lock(store, &endpoint.host, endpoint.port, operation_deadline)?;
    let rows = targets(browser, operation_deadline).await?;
    if rows.iter().all(|row| row["targetId"] != id) {
        return Ok("failed-run-already-absent".into());
    }
    ensure_surviving_page(browser, &rows, &id, operation_deadline).await?;
    require_controllers(store, creator, operation_deadline, allow_current_owner)?;
    require_failed_claim(
        &page,
        &creator["target"]["claimId"],
        provider,
        expected_conversation,
        operation_deadline,
    )
    .await?;
    close_and_await_absence(browser, &id, operation_deadline).await
}
fn settle_unused_authentication(
    store: &SessionStore,
    journal: &TargetJournal,
    creator: &Value,
    disposed: &Value,
    deadline: Instant,
) -> Result<()> {
    let Some(id) = creator["sessionId"].as_str() else {
        return Ok(());
    };
    let record = journal.read(&creator["allocationId"])?;
    if !record["commit"].is_null() {
        return Ok(());
    }
    ensure!(
        record["creator"] == *creator
            && record["disposition"] == *disposed
            && disposed["decision"] == "retired"
            && disposed["absence"] == "confirmed-absent",
        "Unused authentication target has no exact durable absence receipt"
    );
    let model = store.require(id)?["model"]
        .as_str()
        .context("Unused session has no model")?
        .to_owned();
    store.update_session_and_model(id, &model, |session, run| {
        remaining(deadline)?;
        let runtime = &session["browser"]["runtime"];
        if runtime["preNavigationCleanupPending"] != true {return Ok(None)}
        let undispatched = if let Some(dispatch) = session.get("dispatch") {
            let request = crate::browser_runner::request(store, id)?;
            *dispatch == json!({"state":"not-started","reservationId":request.reservation_id})
                && Uuid::parse_str(&request.reservation_id).is_ok()
        } else {true};
        ensure!(matches!(session["status"].as_str(),Some("running"|"error"|"cancelled"))
            && undispatched
            && runtime["userCommitReceipt"].is_null()
            && runtime["submittedPromptHash"].is_null()
            && runtime["ownedRecoveryTarget"]["creator"] == *creator
            && runtime["chromeTargetId"] == creator["target"]["targetId"]
            && runtime["chromePort"] == creator["target"]["port"]
            && runtime["browserWSEndpoint"] == creator["target"]["browserWSEndpoint"]
            && runtime["targetClaimId"] == creator["target"]["claimId"]
            && runtime["tabLeaseId"] == creator["lease"]["id"]
            && runtime["chromeHost"].as_str().zip(creator["target"]["host"].as_str())
                .is_some_and(|(actual,expected)| browser::normalise_host(actual)==browser::normalise_host(expected)),
            "Unused authentication session changed; retaining recovery");
        require_session_controller(session, None)?;
        let mut browser = session["browser"].clone();
        browser["runtime"]["preNavigationCleanupPending"] = json!(false);
        browser["runtime"]["targetDispositionPending"] = json!(false);
        browser["runtime"]["targetRetiredAt"] = json!(crate::sessions::timestamp());
        let mut changes = json!({"browser":browser,"recoveryRequired":false});
        let model_patch = if session["status"] == "running" {
            changes["status"] = json!("error");
            changes["errorMessage"] = json!("Browser worker stopped before dispatch; unused target absence confirmed");
            changes["completedAt"] = json!(crate::sessions::timestamp());
            run.is_none_or(|run| !crate::sessions::terminal(run["status"].as_str().unwrap_or("")))
                .then(|| json!({"status":"error","errorMessage":changes["errorMessage"],"completedAt":changes["completedAt"]}))
        } else {None};
        Ok(Some((changes, model_patch)))
    })?;
    Ok(())
}

pub(crate) async fn retire_committed(
    store: &SessionStore,
    journal: &TargetJournal,
    browser: &Cdp,
    endpoint: &AttachmentEndpoint,
    creator: &Value,
) -> Result<Value> {
    retire_committed_guarded(
        store,
        journal,
        browser,
        endpoint,
        creator,
        None,
        &CancellationToken::new(),
    )
    .await
}
pub(crate) async fn retire_committed_guarded(
    store: &SessionStore,
    journal: &TargetJournal,
    browser: &Cdp,
    endpoint: &AttachmentEndpoint,
    creator: &Value,
    check: Option<&(dyn Fn() -> Result<()> + Send + Sync)>,
    cancel: &CancellationToken,
) -> Result<Value> {
    if let Some(check) = check {
        check()?;
    }
    let record = journal.read(&creator["allocationId"])?;
    ensure!(
        record["creator"] == *creator,
        "Target creator changed before remote retirement"
    );
    journal.verify(&record)?;
    let current = ProcessIdentity::current()?;
    let allow_current = creator["controllerPid"] == current.pid
        && creator["controllerStartedAtMs"].as_f64() == Some(current.started_at_ms)
        && record.get("nativeOwnerIdentity").is_none_or(|identity| {
            serde_json::from_value::<ProcessIdentity>(identity.clone())
                .is_ok_and(|identity| identity == current)
        });
    let deadline = Instant::now() + Duration::from_secs(5);
    let disposed = journal
        .retire_finalised(creator, |commit| {
            let commit = commit.clone();
            async move {
                // retire_finalised persists its commit-bound attempt before
                // invoking us. Use that locked snapshot, including the attempt.
                let record = journal.read(&creator["allocationId"])?;
                ensure!(
                    record["creator"] == *creator && record["commit"] == commit,
                    "Target commitment changed before remote retirement"
                );
                Box::pin(retire(
                    store,
                    journal,
                    browser,
                    endpoint,
                    record,
                    deadline,
                    allow_current,
                    check,
                    cancel,
                ))
                .await
            }
        })
        .await?;
    if disposed["decision"] == "retired"
        && disposed["absence"] == "confirmed-absent"
        && let Some(path) = creator["lease"]["profileDir"].as_str()
    {
        ProfileRegistry::open_existing(Path::new(path))?.release_disposed(
            journal,
            creator,
            &disposed,
            Instant::now() + Duration::from_secs(5),
            true,
        )?;
    }
    Ok(disposed)
}

pub(crate) fn claimed_expression(action: &str) -> String {
    let stop = VISIBLE_STOP_SELECTOR;
    format!(
        r#"(cfg)=>{{ /* alcuin-dom:claimed-{action} */ {ownership}
        try {{
            const claim=readOracleTargetClaim();
            if(cfg.action==='rollback') {{if(claim?.id===cfg.claimId&&claim.retirementId===cfg.retirementId){{claim.retiring=false;delete claim.retirementId;writeOracleTargetClaim(claim);}}return true;}}
            const url=new URL(location.href);
            const generating=Array.from(document.querySelectorAll({stop})).some(node=>{{const r=node.getBoundingClientRect();return r.width>0&&r.height>0;}});
            if(window!==window.top||!claim||claim.id!==cfg.claimId||claim.submission||claim.inspection||generating||url.origin!=='https://chatgpt.com'||url.pathname.match(/(?:^|\/)c\/([a-zA-Z0-9-]+)(?=[/]|$)/)?.[1]!==cfg.conversationId)return false;
            if(cfg.action==='inspect')return claim.retiring===true&&claim.retirementId===cfg.retirementId;
            if(claim.retiring)return claim.retirementId===cfg.retirementId;
            claim.retiring=true;claim.retirementId=cfg.retirementId;writeOracleTargetClaim(claim);return true;
        }}catch{{return false;}}
    }}"#,
        ownership = include_str!("../browser-scripts/ownership-prelude.js"),
        stop = json!(stop)
    )
}
pub(crate) fn authorise_claimed(
    store: &SessionStore,
    id: &str,
    saved: &Value,
    capture: &crate::browser_historical::HistoricalTarget,
    deadline: Instant,
) -> Result<()> {
    let current = store.stored_for_update(id)?;
    ensure!(
        current == *saved
            && current["status"] == "completed"
            && current["browser"]["runtime"]["ownedRecoveryTarget"]["creator"].is_null()
            && capture.matches(&current),
        "Creatorless completed target authority changed"
    );
    ensure!(
        store
            .model_runs(id)?
            .iter()
            .any(|run| run["model"] == current["model"] && run["status"] == "completed"),
        "Creatorless completed model evidence changed"
    );
    let receipt: crate::artifacts::CaptureReceipt =
        serde_json::from_value(current["browser"]["capturedAnswer"].clone())?;
    ensure!(
        receipt.session_id == id,
        "Creatorless answer belongs to another session"
    );
    let answer = crate::artifacts::verify_capture(store, &receipt)?;
    crate::browser_historical::verify_completed_outputs(
        &current,
        &answer,
        &CancellationToken::new(),
    )?;
    require_target_controllers(
        store,
        Some(id),
        &serde_json::to_value(capture)?,
        None,
        deadline,
        false,
    )
}
pub(crate) async fn retire_claimed_completed(
    store: &SessionStore,
    id: &str,
    saved: &Value,
    capture: &crate::browser_historical::HistoricalTarget,
    browser: &Cdp,
) -> Result<Value> {
    let claim = capture
        .claim_id
        .as_deref()
        .context("Creatorless target claim is unavailable")?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let operation_deadline = deadline - Duration::from_millis(100);
    authorise_claimed(store, id, saved, capture, operation_deadline)?;
    let binding = json!({"target":capture,"capture":saved["browser"]["capturedAnswer"],"completedAt":saved["completedAt"]});
    let saved = store.update_until(id, operation_deadline, |current| {
        ensure!(current == saved, "Creatorless completion changed before retirement intent");
        let previous = &current["browser"]["runtime"]["creatorlessRetirement"];
        if !previous.is_null() {
            ensure!(previous["version"] == 1 && previous["binding"] == binding
                && previous["id"].as_str().is_some_and(|id| Uuid::parse_str(id).is_ok()),
                "Creatorless retirement intent no longer matches its completed target");
            return Ok(None);
        }
        Ok(Some(json!({"browser":crate::sessions::merge_object(&current["browser"], &json!({"runtime":crate::sessions::merge_object(&current["browser"]["runtime"],
            &json!({"creatorlessRetirement":{"version":1,"id":Uuid::new_v4().to_string(),"binding":binding}}))}))})))
    })?;
    let saved = &saved;
    let _last_page = last_page_lock(store, &capture.host, capture.port, operation_deadline)?;
    let rows = targets(browser, operation_deadline).await?;
    if rows.iter().all(|row| row["targetId"] != capture.target_id) {
        authorise_claimed(store, id, saved, capture, operation_deadline)?;
        return Ok(
            json!({"decision":"retired","absence":"confirmed-absent","reason":"already-absent",
                "retirement":saved["browser"]["runtime"]["creatorlessRetirement"]}),
        );
    }
    let page = browser
        .attach_target(
            &capture.target_id,
            remaining(operation_deadline)?,
            &CancellationToken::new(),
        )
        .await?;
    ensure_surviving_page(browser, &rows, &capture.target_id, operation_deadline).await?;
    authorise_claimed(store, id, saved, capture, operation_deadline)?;
    let marker = saved["browser"]["runtime"]["creatorlessRetirement"]["id"]
        .as_str()
        .context("Creatorless retirement identity is missing")?;
    let arguments = |action: &str| json!([{"action":action,"claimId":claim,"conversationId":capture.conversation_id,"retirementId":marker}]);
    let checked = async {
        let locked = page
            .evaluate_with_arguments(
                &claimed_expression("mark"),
                &arguments("mark"),
                remaining(operation_deadline)?,
                &CancellationToken::new(),
            )
            .await?;
        ensure!(
            locked == true,
            "Creatorless exact retirement marker was not confirmed"
        );
        authorise_claimed(store, id, saved, capture, operation_deadline)?;
        ensure!(
            page.evaluate_with_arguments(
                &claimed_expression("inspect"),
                &arguments("inspect"),
                remaining(operation_deadline)?,
                &CancellationToken::new()
            )
            .await?
                == true,
            "Creatorless retirement marker or conversation changed"
        );
        authorise_claimed(store, id, saved, capture, operation_deadline)?;
        remaining(operation_deadline)
    }
    .await;
    let close_timeout = match checked {
        Ok(timeout) => timeout,
        Err(error) => {
            run_rollback_if_time(
                &page,
                &claimed_expression("rollback"),
                &arguments("rollback"),
                deadline,
            )
            .await;
            return Err(error);
        }
    };
    let _ = browser
        .close_owned_target(&capture.target_id, close_timeout, &CancellationToken::new())
        .await;
    loop {
        if targets(browser, operation_deadline)
            .await?
            .iter()
            .all(|row| row["targetId"] != capture.target_id)
        {
            return Ok(
                json!({"decision":"retired","absence":"confirmed-absent","reason":"exact-target-absent",
                    "retirement":saved["browser"]["runtime"]["creatorlessRetirement"]}),
            );
        }
        tokio::time::sleep(Duration::from_millis(25).min(remaining(operation_deadline)?)).await;
    }
}

pub(crate) fn require_controllers(
    store: &SessionStore,
    creator: &Value,
    deadline: Instant,
    allow_current_owner: bool,
) -> Result<()> {
    require_target_controllers(
        store,
        creator["sessionId"].as_str(),
        &creator["target"],
        Some(creator),
        deadline,
        allow_current_owner,
    )
}
pub(crate) fn require_target_controllers(
    store: &SessionStore,
    current_session: Option<&str>,
    target: &Value,
    creator: Option<&Value>,
    deadline: Instant,
    allow_current_owner: bool,
) -> Result<()> {
    remaining(deadline)?;
    let mut profiles = std::collections::BTreeSet::new();
    if let Some(id) = current_session {
        let session = store.require(id)?;
        require_session_controller(&session, creator.filter(|_| allow_current_owner))?;
        for value in [
            &session["browser"]["runtime"]["userDataDir"],
            &session["browser"]["runtime"]["chromeProfileRoot"],
            &session["browser"]["runtime"]["profileDir"],
            &session["browser"]["config"]["manualLoginProfileDir"],
        ] {
            if let Some(path) = value.as_str().filter(|path| !path.is_empty()) {
                profiles.insert(path.to_owned());
            }
        }
    }
    // Retirement repeats this check up to 3 times within a 2 to 5 s deadline, and reading
    // all 4,100 sessions of a live store took about 320 ms per check, so read only the
    // sessions the target index cannot rule out.
    let sessions = match target["targetId"].as_str() {
        Some(id) => store.list_naming_target(id)?,
        None => store.list(true)?,
    };
    for session in sessions {
        remaining(deadline)?;
        if session["id"].as_str() == current_session {
            continue;
        }
        let runtime = &session["browser"]["runtime"];
        if session_target(runtime, target) {
            require_session_controller(&session, None)?;
        }
    }
    if let Some(path) = creator.and_then(|creator| creator["lease"]["profileDir"].as_str()) {
        profiles.insert(path.to_owned());
    }
    for path in profiles {
        remaining(deadline)?;
        let profile = ProfileRegistry::open_existing(Path::new(&path))?;
        let registry = profile.records_until(deadline)?;
        for lease in registry["leases"].as_array().into_iter().flatten() {
            if !lease_target(lease, target) {
                continue;
            }
            let own = creator.is_some_and(|creator| {
                lease["id"] == creator["lease"]["id"]
                    && lease["pid"] == creator["controllerPid"]
                    && lease["processStartedAtMs"] == creator["controllerStartedAtMs"]
                    && lease["sessionId"] == *crate::browser_disposition::creator_admission(creator)
                    && lease["targetDispositionAllocationId"] == creator["allocationId"]
            });
            if own {
                continue;
            }
            let dead = if let Some(native) = lease.get("processIdentity") {
                serde_json::from_value::<ProcessIdentity>(native.clone())
                    .is_ok_and(|identity| identity.liveness() == Liveness::Dead)
            } else {
                lease["pid"]
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok())
                    .is_some_and(|pid| {
                        ProcessIdentity::read(pid).is_ok_and(|identity| identity.is_none())
                    })
            };
            ensure!(
                dead,
                "Another live or unknown browser lease owns this target"
            );
        }
    }
    remaining(deadline)?;
    Ok(())
}
fn require_session_controller(session: &Value, creator: Option<&Value>) -> Result<()> {
    for (pid, started) in [
        (
            session["lifecycle"]["workerPid"].as_u64(),
            &session["lifecycle"]["workerProcessStartedAtMs"],
        ),
        (
            session["browser"]["runtime"]["controllerPid"].as_u64(),
            &session["browser"]["runtime"]["controllerProcessStartedAtMs"],
        ),
    ]
    .into_iter()
    .filter_map(|(pid, started)| pid.map(|pid| (pid, started)))
    {
        if let Some(creator) = creator {
            let current = ProcessIdentity::current()?;
            if creator["controllerPid"] == current.pid
                && creator["controllerStartedAtMs"].as_f64() == Some(current.started_at_ms)
                && pid == u64::from(current.pid)
                && started.as_f64() == Some(current.started_at_ms)
            {
                continue;
            }
        }
        ensure!(
            ProcessIdentity::read(u32::try_from(pid)?).is_ok_and(|identity| {
                identity.is_none_or(|actual| {
                    creator.is_none()
                        && started
                            .as_f64()
                            .filter(|start| start.is_finite() && *start > 0.0)
                            .is_some_and(|start| start != actual.started_at_ms)
                })
            }),
            "Another live or unknown session controller owns this target"
        );
    }
    Ok(())
}
fn session_target(record: &Value, target: &Value) -> bool {
    record["chromeTargetId"] == target["targetId"]
        && record["chromePort"] == target["port"]
        && target["host"].as_str().is_some_and(|host| {
            browser::normalise_host(record["chromeHost"].as_str().unwrap_or("127.0.0.1"))
                == browser::normalise_host(host)
        })
}
fn lease_target(record: &Value, target: &Value) -> bool {
    record["chromeTargetId"] == target["targetId"]
        && (record["chromePort"].is_null()
            || record["chromePort"] == 0
            || record["chromePort"] == target["port"])
        && record["chromeHost"].as_str().is_none_or(|host| {
            host.is_empty()
                || target["host"].as_str().is_some_and(|expected| {
                    browser::normalise_host(host) == browser::normalise_host(expected)
                })
        })
}
async fn targets(browser: &Cdp, deadline: Instant) -> Result<Vec<Value>> {
    let raw = browser
        .call(
            "Target.getTargets",
            json!({}),
            remaining(deadline)?,
            &CancellationToken::new(),
        )
        .await?;
    let rows = raw["targetInfos"]
        .as_array()
        .context("Target absence evidence is incomplete")?;
    ensure!(
        rows.iter().all(|row| row["targetId"]
            .as_str()
            .is_some_and(crate::browser_target::valid_id)),
        "Target absence evidence contains malformed identities"
    );
    Ok(rows.clone())
}
pub(crate) fn research_retirement_config(
    record: &Value,
    session: &Value,
    marker: Option<&str>,
) -> Value {
    let native_marked = marker.is_some() && record.get("nativeOwnerIdentity").is_some();
    let owner = if native_marked {
        session["browser"]["runtime"]["submissionOwner"].clone()
    } else {
        json!({"claimId":record["creator"]["target"]["claimId"]})
    };
    json!({"disposition":!native_marked,"owner":owner,
        "receipt":session["browser"]["runtime"]["userCommitReceipt"],"retirementId":marker})
}

async fn observe(
    store: &SessionStore,
    record: &Value,
    page: &Cdp,
    marker: Option<&str>,
    deadline: Instant,
) -> Result<Value> {
    let commit = &record["commit"];
    if commit["kind"] == "gemini-session" {
        marker.context("Gemini retirement needs its exact completed marker")?;
        let id = commit["sessionId"]
            .as_str()
            .context("Gemini session ID missing")?;
        let session = store.require(id)?;
        let request = crate::browser_runner::request(store, id)?;
        let observed = page.evaluate_with_arguments(crate::browser_gemini::DOM, &json!([{
            "action":"observe","id":commit["geminiCommitReceipt"]["id"],"prompt":request.prompt.replace("\r\n", "\n")
        }]), remaining(deadline)?, &CancellationToken::new()).await?;
        crate::browser_gemini::accept_saved_answer(&request, &session, &observed)?;
        return Ok(observed);
    }
    if commit["kind"] == "grok-session" {
        let session = store.require(
            commit["sessionId"]
                .as_str()
                .context("Committed Grok session is missing")?,
        )?;
        return crate::browser_grok::observe_retirement(
            store,
            &session,
            page,
            marker.context("Grok retirement needs its exact completed marker")?,
            remaining(deadline)?,
        )
        .await;
    }
    if commit["kind"] == "research-report" {
        let session = store.require(
            commit["sessionId"]
                .as_str()
                .context("Committed research session is missing")?,
        )?;
        return observe_research_retirement(page, record, &session, commit, marker, deadline).await;
    }
    let native = commit["kind"] == "native";
    let legacy = commit["kind"] == "session" && record.get("nativeOwnerIdentity").is_none();
    ensure!(
        native
            || commit.get("submittedPromptHashFormat").is_none()
            || commit["submittedPromptHashFormat"] == "original-source-v1",
        "Committed prompt fingerprint format is unsupported"
    );
    let user_id = if native {
        commit["userMessageId"].clone()
    } else if legacy {
        Value::Null
    } else {
        store.require(
            commit["sessionId"]
                .as_str()
                .context("Committed session is missing")?,
        )?["browser"]["runtime"]["userCommitReceipt"]["messageId"]
            .clone()
    };
    let owner = if !legacy && !native && marker.is_some() {
        store.require(
            commit["sessionId"]
                .as_str()
                .context("Committed session is missing")?,
        )?["browser"]["runtime"]["submissionOwner"]
            .clone()
    } else {
        json!({"claimId":record["creator"]["target"]["claimId"]})
    };
    let observed = page.evaluate_with_arguments(&result_expression(),
        &json!([{"disposition":legacy || native || marker.is_none(),"native":native,"legacyDisposition":legacy,"originalSourceRequired":!legacy || commit["submittedPromptHashFormat"]=="original-source-v1","owner":owner,
            "receipt":{"messageId":user_id,"conversation":{"origin":"https://chatgpt.com","conversationId":commit["conversationId"]}},
            "retirementId":marker}]), remaining(deadline)?, &CancellationToken::new()).await?;
    ensure!(
        observed["conversationId"] == commit["conversationId"]
            && observed["stopExists"] == false
            && observed["strongThinkingActive"] == false
            && observed["completionVisible"] == true
            && observed["assistantFollowsLatestUser"] == true
            && browser::assistant_identity(&observed)
                .is_some_and(|id| id == &commit["assistantMessageId"]),
        "Committed assistant or conversation changed"
    );
    if native {
        ensure!(
            observed["lastUserMessageId"] == commit["userMessageId"]
                && observed["lastUserText"] == commit["userText"],
            "Native committed user message changed"
        );
    } else {
        let original = commit["submittedPromptHashFormat"] == "original-source-v1";
        let text = if original {
            observed["lastUserOriginalSourceText"].as_str()
        } else {
            observed["lastUserTextRaw"]
                .as_str()
                .or_else(|| observed["lastUserText"].as_str())
        }
        .context("Committed user source is unavailable")?;
        let id = observed[if original {
            "lastUserOriginalSourceMessageId"
        } else {
            "lastUserMessageId"
        }]
        .as_str()
        .context("Committed user identity is unavailable")?;
        ensure!(
            browser::prompt_fingerprint(text, id) == commit["submittedPromptHash"],
            "Committed user source changed"
        );
    }
    Ok(observed)
}
fn copy_expression() -> String {
    let (_, body) = browser_script!("copy-markdown.js")
        .split_once("return (() => {")
        .expect("Retained copy expression body");
    let body = body
        .replace(
            "const TIMEOUT_MS = 10000;",
            "const TIMEOUT_MS = cfg.timeoutMs;",
        )
        .replace(
            "const conversationChanged = () =>",
            "const conversationChanged = () => !oracleSubmissionIsActive() ||",
        )
        .replace("const deadline = Date.now() + TIMEOUT_MS;", "")
        .replace("}, TIMEOUT_MS);", "}, Math.max(1, deadline - Date.now()));");
    format!(
        "(cfg) => {{ /* alcuin-dom:disposition-copy */ {} const deadline=Date.now()+cfg.timeoutMs; const oracleSubmissionIsActive=()=>{{ try {{const claim=readOracleTargetClaim();return window===window.top && Date.now()<deadline && claim?.id===cfg.claimId && !claim.submission && !claim.inspection && (cfg.retirementId ? claim.retiring===true && claim.retirementId===cfg.retirementId : !claim.retiring);}}catch{{return false;}}}}; return (() => {{{body}",
        include_str!("../browser-scripts/ownership-prelude.js")
    )
}
/// A live observation without its assistant content: every user, assistant, ownership
/// and completion field stays.
fn live_identity(observed: &Value) -> Value {
    let mut identity = observed.clone();
    if let Some(fields) = identity.as_object_mut() {
        for key in ["text", "html", "images", "files", "withheld", "unloaded"] {
            fields.remove(key);
        }
    }
    identity
}
async fn authorise(
    store: &SessionStore,
    journal: &TargetJournal,
    record: &Value,
    page: &Cdp,
    marker: Option<&str>,
    deadline: Instant,
    allow_current_owner: bool,
) -> Result<()> {
    journal.verify(record)?;
    let observed = observe(store, record, page, marker, deadline).await?;
    let commit = &record["commit"];
    let text = observed["text"]
        .as_str()
        .context("Committed assistant text is unavailable")?;
    let content = if commit["kind"] == "research-report"
        || commit["kind"] == "grok-session"
        || commit["kind"] == "gemini-session"
        || commit["kind"] == "session" && commit["assistantContent"]["representation"] == "text"
    {
        text.to_owned()
    } else {
        let copied = page.evaluate_with_arguments(&copy_expression(), &json!([{
            "claimId":record["creator"]["target"]["claimId"], "retirementId":marker,
            "timeoutMs":remaining(deadline)?.as_millis().saturating_sub(10).max(1),
            "receipt":{"conversation":{"origin":"https://chatgpt.com","conversationId":commit["conversationId"]}},
            "meta":{"messageId":observed["lastAssistantMessageId"],"turnId":observed["lastAssistantTurnId"]}
        }]), remaining(deadline)?, &CancellationToken::new()).await?;
        let after = observe(store, record, page, marker, deadline).await?;
        // Identity, ownership and completion must hold across the capture; re-rendered
        // answer content may drift, as the final content check below tolerates.
        ensure!(
            live_identity(&after) == live_identity(&observed),
            "Source or assistant changed during retirement Markdown capture"
        );
        ensure!(
            copied["status"] != "conversation-changed",
            "Retirement Markdown ownership changed"
        );
        if copied["success"] == true {
            copied["markdown"]
                .as_str()
                .context("Retirement Markdown is unavailable")?
                .to_owned()
        } else {
            crate::policy::trim(text).to_owned()
        }
    };
    let expected = expected_commit_sha256(commit);
    // The saved answer is already verified on disk and the tab's identity matched above.
    // ChatGPT can re-render a finished turn, so drifted live text no longer keeps the tab.
    let live = sha256(content.as_bytes());
    if live != *expected {
        eprintln!(
            "Live tab text differs from the saved answer for target allocation {}; closing the tab anyway (saved {expected}, live {live})",
            record["creator"]["allocationId"]
        );
    }
    require_controllers(store, &record["creator"], deadline, allow_current_owner)?;
    journal.verify(record)
}

pub(crate) fn retirement_mark_expression() -> String {
    retirement_mark(false)
}

/// Only a verified completed native dispatch may quarantine its exact original
/// submission and initialise retirement. Historical claims keep the stricter gate.
pub(crate) fn completed_retirement_mark_expression() -> String {
    retirement_mark(true)
}

fn retirement_mark(completed: bool) -> String {
    let child_marker = if completed { "" } else { "!claim.retiring || " };
    let submission_states = if completed {
        "'active','quarantined','releasing'"
    } else {
        "'quarantined','releasing'"
    };
    let quarantine = if completed {
        "if(claim.submission){claim.submission.state='quarantined';if(claim.submission.dispatch==='started')claim.submission.dispatch='ambiguous';}"
    } else {
        ""
    };
    let expression = format!(
        "(cfg)=>{{ /* alcuin-dom:disposition-retire */ {} const claim=readOracleTargetClaim(); const url=new URL(location.href);if(window!==window.top || !claim || claim.id!==cfg.claimId || (claim.retiring && claim.retirementId!==cfg.retirementId) || (claim.submission && ({child_marker}claim.submission.id!==cfg.owner.reservationId || ![{submission_states}].includes(claim.submission.state))) || (claim.inspection && ({child_marker}claim.inspection.parentReservationId!==cfg.owner.reservationId || !['quarantined','clean'].includes(claim.inspection.state))) || url.origin!=='https://chatgpt.com' || url.pathname.match(/(?:^|\\/)c\\/([a-zA-Z0-9-]+)(?=[/]|$)/)?.[1]!==cfg.conversationId)return false;{quarantine}claim.retiring=true;claim.retirementId=cfg.retirementId;writeOracleTargetClaim(claim);return true;}}",
        include_str!("../browser-scripts/ownership-prelude.js")
    );
    if completed {
        expression.replace(
            "alcuin-dom:disposition-retire",
            "alcuin-dom:completed-disposition-retire",
        )
    } else {
        expression
    }
}

pub(crate) async fn pending_marker(
    page: &Cdp,
    owner: &Value,
    marker: &str,
    deadline: Instant,
) -> Result<Option<String>> {
    let expression = format!(
        "(cfg)=>{{ /* alcuin-dom:pending-retirement */ {} const claim=readOracleTargetClaim();if(window!==window.top||!claim||claim.id!==cfg.owner.claimId)return 'foreign';if(!claim.retiring)return 'unmarked';if(claim.retirementId!==cfg.retirementId)return 'foreign';if(claim.submission&&(claim.submission.id!==cfg.owner.reservationId||!['quarantined','releasing'].includes(claim.submission.state)))return 'foreign';if(claim.inspection&&(claim.inspection.parentReservationId!==cfg.owner.reservationId||!['quarantined','clean'].includes(claim.inspection.state)))return 'foreign';return 'marked';}}",
        include_str!("../browser-scripts/ownership-prelude.js")
    );
    let state = page
        .evaluate_with_arguments(
            &expression,
            &json!([{"owner":owner,"retirementId":marker}]),
            remaining(deadline)?,
            &CancellationToken::new(),
        )
        .await?;
    match state.as_str() {
        Some("unmarked") => Ok(None),
        Some("marked") => Ok(Some(marker.to_owned())),
        _ => anyhow::bail!("Pending retirement marker or exact target claim changed"),
    }
}

#[allow(clippy::too_many_arguments)] // Recovery adds a revocable permit to the existing independent retirement witnesses.
async fn retire(
    store: &SessionStore,
    journal: &TargetJournal,
    existing: &Cdp,
    endpoint: &AttachmentEndpoint,
    record: Value,
    deadline: Instant,
    allow_current_owner: bool,
    check: Option<&(dyn Fn() -> Result<()> + Send + Sync)>,
    cancel: &CancellationToken,
) -> Result<(String, String)> {
    if let Some(check) = check {
        check()?;
    }
    let operation_deadline = deadline
        .checked_sub(Duration::from_millis(100))
        .context("Target disposition deadline reached")?;
    let creator = &record["creator"];
    let target = &creator["target"];
    let host = target["host"]
        .as_str()
        .context("Creator endpoint is missing")?;
    let port = u16::try_from(target["port"].as_u64().context("Creator port is missing")?)?;
    let id = target["targetId"]
        .as_str()
        .context("Creator target is missing")?;
    let use_existing = browser::normalise_host(host) == browser::normalise_host(&endpoint.host)
        && port == endpoint.port
        && target
            .get("browserWSEndpoint")
            .is_none_or(|ws| ws.as_str() == Some(&endpoint.browser_ws_endpoint));
    let browser = if use_existing {
        existing.clone()
    } else {
        let saved = match target["browserWSEndpoint"].as_str() {
            Some(ws) => AttachmentEndpoint {
                host: host.into(),
                port,
                browser_ws_endpoint: ws.into(),
            },
            None => {
                AttachmentEndpoint::inspect(
                    host,
                    port,
                    remaining(operation_deadline)?,
                    &CancellationToken::new(),
                )
                .await?
            }
        };
        match saved
            .connect(remaining(operation_deadline)?, &CancellationToken::new())
            .await
        {
            // The old browser instance, and with it every target it created, has exited.
            Err(_) if restarted(target, endpoint, existing) => {
                return Ok(("confirmed-absent".into(), "browser-restarted".into()));
            }
            connected => connected?,
        }
    };
    let rows = targets(&browser, operation_deadline).await?;
    require_controllers(store, creator, operation_deadline, allow_current_owner)?;
    if rows.iter().all(|row| row["targetId"] != id) {
        if record["disposition"]["reason"] != "settled-pre-dispatch-close-pending" {
            journal.verify(&record)?;
        }
        return Ok(("confirmed-absent".into(), "already-absent".into()));
    }
    ensure!(
        record["disposition"]["reason"] != "settled-pre-dispatch-close-pending",
        "Present pre-dispatch target requires its original settled owner"
    );
    let page = browser
        .attach_target(
            id,
            remaining(operation_deadline)?,
            &CancellationToken::new(),
        )
        .await?;
    let marker = journal.retirement_id(creator, &record["commit"])?;
    let owner = if let Some(id) = record["commit"]["sessionId"]
        .as_str()
        .filter(|_| record.get("nativeOwnerIdentity").is_some())
    {
        store.require(id)?["browser"]["runtime"]["submissionOwner"].clone()
    } else {
        json!({"claimId":target["claimId"]})
    };
    let resumed = pending_marker(&page, &owner, &marker, operation_deadline).await?;
    let initialise_completed = resumed.is_none()
        && record.get("nativeOwnerIdentity").is_some()
        && crate::browser_disposition::retirable_kind(record["commit"]["kind"].as_str());
    let resumed = if initialise_completed {
        // Persisted journal attempt and completed dispatch are verified before
        // changing the renderer. Full source/content verification follows marking.
        journal.verify(&record)?;
        require_controllers(store, creator, operation_deadline, allow_current_owner)?;
        if let Some(check) = check {
            check()?;
        }
        let (mark, cfg) = retirement_marker(store, &record, &owner, &marker, true)?;
        ensure!(
            page.evaluate_with_arguments(
                &mark,
                &json!([cfg]),
                remaining(operation_deadline)?,
                cancel
            )
            .await?
                == true,
            "Completed native retirement marker was not confirmed"
        );
        Some(marker.clone())
    } else {
        resumed
    };
    authorise(
        store,
        journal,
        &record,
        &page,
        resumed.as_deref(),
        operation_deadline,
        allow_current_owner,
    )
    .await?;
    let _last_page = last_page_lock(store, host, port, operation_deadline)?;
    let rows = targets(&browser, operation_deadline).await?;
    if !rows
        .iter()
        .any(|row| row["type"] == "page" && row["targetId"] != id)
    {
        if let Some(check) = check {
            check()?;
        }
        let replacement = browser
            .call(
                "Target.createTarget",
                json!({"url":"about:blank"}),
                remaining(operation_deadline)?,
                cancel,
            )
            .await?;
        let replacement = replacement["targetId"]
            .as_str()
            .filter(|target| crate::browser_target::valid_id(target) && *target != id)
            .context("Unable to preserve the browser's final page")?;
        crate::browser_chrome::record_fresh_survivor(
            store,
            &record,
            replacement,
            operation_deadline,
        )?;
        // A missing persistent survivor receipt only retains the idle browser; it must not
        // stop this conversation target from closing.
        if let Err(error) = crate::browser_chrome::record_idle_survivor(
            store,
            &record,
            replacement,
            operation_deadline,
        ) {
            eprintln!(
                "Persistent survivor receipt was not recorded; its browser stays open: {error:#}"
            );
        }
    }
    let (mark, cfg) = retirement_marker(store, &record, &owner, &marker, false)?;
    require_controllers(store, creator, operation_deadline, allow_current_owner)?;
    let locked = page
        .evaluate_with_arguments(
            &mark,
            &json!([cfg]),
            remaining(operation_deadline)?,
            &CancellationToken::new(),
        )
        .await;
    let checked = async {
        ensure!(
            locked? == true,
            "Exact target retirement marker was not confirmed"
        );
        authorise(
            store,
            journal,
            &record,
            &page,
            Some(&marker),
            operation_deadline,
            allow_current_owner,
        )
        .await
    }
    .await;
    if let Err(error) = checked {
        let rollback = format!(
            "(cfg)=>{{ /* alcuin-dom:retirement-rollback */ {} const claim=readOracleTargetClaim();if(claim?.id===cfg.claimId && claim.retirementId===cfg.retirementId){{claim.retiring=false;delete claim.retirementId;writeOracleTargetClaim(claim);}}}}",
            include_str!("../browser-scripts/ownership-prelude.js")
        );
        let args = json!([{"claimId":target["claimId"],"retirementId":marker}]);
        run_rollback_if_time(&page, &rollback, &args, operation_deadline).await;
        return Err(error);
    }
    if let Some(check) = check {
        check()?;
    }
    let _ = browser
        .close_owned_target(id, remaining(operation_deadline)?, cancel)
        .await;
    #[cfg(test)]
    let operation_deadline = crate::browser_target::TEST_CLOSE_WAIT
        .get()
        .map_or(operation_deadline, |wait| {
            operation_deadline.min(Instant::now() + wait)
        });
    loop {
        if targets(&browser, operation_deadline)
            .await?
            .iter()
            .all(|row| row["targetId"] != id)
        {
            return Ok(("confirmed-absent".into(), "exact-target-absent".into()));
        }
        tokio::time::sleep(Duration::from_millis(25).min(remaining(operation_deadline)?)).await;
    }
}

fn retirement_marker(
    store: &SessionStore,
    record: &Value,
    owner: &Value,
    marker: &str,
    completed: bool,
) -> Result<(String, Value)> {
    if record["commit"]["kind"] == "gemini-session" {
        return Ok((
            crate::browser_gemini::DOM.to_owned(),
            json!({"action":"retire","id":record["commit"]["geminiCommitReceipt"]["id"],"owner":owner,"retirementId":marker}),
        ));
    }
    if record["commit"]["kind"] == "grok-session" {
        let session = store.require(
            record["commit"]["sessionId"]
                .as_str()
                .context("Committed Grok session is missing")?,
        )?;
        return Ok((
            crate::browser_grok::retirement_mark(),
            crate::browser_grok::retirement_config(&session, marker),
        ));
    }
    Ok((
        if completed {
            completed_retirement_mark_expression()
        } else {
            retirement_mark_expression()
        },
        json!({"claimId":record["creator"]["target"]["claimId"],"owner":owner,"conversationId":record["commit"]["conversationId"],"retirementId":marker}),
    ))
}

fn record_failed_sweep_error<T>(errors: &mut Vec<String>, result: Result<T>) {
    if let Err(error) = result {
        errors.push(format!("Failed runs' tabs remain open: {error:#}"));
    }
}
fn log_sweep_disconnect_error(result: Result<()>) {
    if let Err(error) = result {
        eprintln!("Failed-run tab cleanup connection remains open: {error:#}");
    }
}
async fn finish_failed_sweep_connection(browser: &Cdp, left: Result<Duration>) {
    match left {
        Ok(wait) => {
            log_sweep_disconnect_error(
                browser
                    .disconnect_and_wait(wait.min(Duration::from_secs(1)))
                    .await,
            );
        }
        Err(_) => browser.disconnect(),
    }
}
fn log_failed_run_receipt_error(result: Result<Value>) {
    if let Err(error) = result {
        eprintln!("Failed run's tab is closed but its session receipt was not recorded: {error:#}");
    }
}
fn release_failed_run_slot(
    profile_dir: Option<&str>,
    journal: &TargetJournal,
    creator: &Value,
    disposed: &Value,
    receipts: Instant,
    current: bool,
) {
    if let Some(path) = profile_dir
        && let Err(error) = ProfileRegistry::open_existing(Path::new(path)).and_then(|profile| {
            profile.release_disposed(journal, creator, disposed, receipts, current)
        })
    {
        eprintln!("Failed run's tab is closed but its browser slot remains held: {error:#}");
    }
}
fn log_failed_run_lock_release(result: Result<()>) {
    if let Err(error) = result {
        eprintln!("Failed-run recovery lock release remains pending: {error:#}");
    }
}
async fn run_rollback_if_time(page: &Cdp, expression: &str, args: &Value, deadline: Instant) {
    if let Ok(timeout) = remaining(deadline) {
        let _ = page
            .evaluate_with_arguments(expression, args, timeout, &CancellationToken::new())
            .await;
    }
}
fn expected_commit_sha256(commit: &Value) -> &Value {
    if commit["kind"] == "native" {
        &commit["output"]["sha256"]
    } else if commit["kind"] == "research-report" {
        &commit["reportContent"]["sha256"]
    } else {
        &commit["assistantContent"]["sha256"]
    }
}
async fn observe_research_retirement(
    page: &Cdp,
    record: &Value,
    session: &Value,
    commit: &Value,
    marker: Option<&str>,
    deadline: Instant,
) -> Result<Value> {
    let cfg = research_retirement_config(record, session, marker);
    let timeout = remaining(deadline)?;
    let cancel = CancellationToken::new();
    let observed =
        crate::browser_research::observe_report(page, session, &cfg, timeout, &cancel).await?;
    verify_research_retirement_report(observed.report, commit)
}
fn verify_research_retirement_report(report: Option<Value>, commit: &Value) -> Result<Value> {
    let observed = report.context("Committed research report is unavailable")?;
    // Report identity must match; drifted report text only warns in authorise().
    let identity = |report: &Value| {
        let mut report = report.clone();
        if let Some(fields) = report.as_object_mut() {
            fields.remove("textSha256");
        }
        report
    };
    ensure!(
        identity(&observed["report"]) == identity(&commit["report"])
            && observed["stopExists"] == false
            && observed["strongThinkingActive"] == false
            && observed["completionVisible"] == true,
        "Committed research report changed"
    );
    Ok(observed)
}

#[cfg(test)]
#[path = "browser_retirement_a2_tests.rs"]
mod a2_tests;
#[cfg(test)]
#[path = "browser_retirement_legacy_tests.rs"]
mod legacy_tests;
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{browser_disposition::TargetCreation, storage::atomic_json};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex};
    use tokio_tungstenite::{
        WebSocketStream,
        tungstenite::{Message, protocol::Role},
    };

    #[derive(Clone, Copy)]
    enum Fault {
        None,
        ChangedAfterMarker,
        AssistantChangedAfterMarker,
        TextChangesDuringCopy,
        AssistantChangesDuringCopy,
        UncertainClose,
        AssistantTurnOnly,
        CopyUnavailable,
        MalformedFreshOwner,
        MalformedIdleOwner,
    }
    #[test]
    fn unused_authentication_settlement_preserves_changed_or_live_sessions() {
        for case in [
            "error",
            "cancelled",
            "running",
            "not-started",
            "live",
            "dispatched",
            "started",
            "wrong-reservation",
            "submission",
            "creator",
            "target",
            "endpoint",
            "claim",
            "lease",
            "completed",
            "unmarked",
            "unconfirmed",
        ] {
            let home = tempfile::tempdir().unwrap();
            let store = SessionStore::new(home.path().join(".oracle"));
            let meta = store.create(json!({"prompt":"PUBLIC unused authentication","model":"gpt-6-pro","mode":"browser"}),home.path(),None).unwrap();
            let id = meta["id"].as_str().unwrap();
            let reservation = Uuid::new_v4().to_string();
            let request = crate::browser_runner::BrowserRequest {
                version: 1,
                session_id: id.into(),
                reservation_id: reservation.clone(),
                prompt: "PUBLIC unused authentication".into(),
                prompt_sha256: sha256(b"PUBLIC unused authentication"),
                options_sha256: sha256(&serde_json::to_vec(&meta["options"]).unwrap()),
                upload_paths: vec![],
                staged_uploads: None,
                fallback: None,
                fallback_used: false,
                extra: serde_json::Map::new(),
            };
            atomic_json(
                &store.directory(id).unwrap().join("browser-request.json"),
                &json!(request),
            )
            .unwrap();
            let journal = TargetJournal::open(&store).unwrap();
            let creator = journal.record_creation(&TargetCreation::allocated("UNUSED-PUBLIC"),&json!({"host":"127.0.0.1","port":9222,"browserWSEndpoint":"ws://127.0.0.1:9222/devtools/browser/PUBLIC","targetId":"UNUSED-PUBLIC","claimId":Uuid::new_v4().to_string()}),&ProcessIdentity::current().unwrap(),Some(id),Some(json!({"profileDir":home.path(),"id":Uuid::new_v4().to_string()}))).unwrap();
            let disposed = journal
                .record_disposition(
                    &creator,
                    if case == "unconfirmed" {
                        "unknown"
                    } else {
                        "confirmed-absent"
                    },
                    "unused-authentication-target",
                )
                .unwrap();
            let status = if matches!(case, "error" | "cancelled" | "running" | "completed") {
                case
            } else {
                "error"
            };
            let mut runtime = json!({"preNavigationCleanupPending":true,"targetDispositionPending":true,"controllerPid":u32::MAX,"chromeTargetId":creator["target"]["targetId"],"chromePort":creator["target"]["port"],"chromeHost":creator["target"]["host"],"browserWSEndpoint":creator["target"]["browserWSEndpoint"],"targetClaimId":creator["target"]["claimId"],"tabLeaseId":creator["lease"]["id"],"ownedRecoveryTarget":{"creator":creator},"PUBLIC-unrelated":"preserve"});
            match case {
                "live" => runtime["controllerPid"] = json!(std::process::id()),
                "creator" => {
                    runtime["ownedRecoveryTarget"]["creator"]["createdAt"] =
                        json!("PUBLIC replacement")
                }
                "target" => runtime["chromeTargetId"] = json!("FOREIGN-PUBLIC"),
                "endpoint" => runtime["chromePort"] = json!(9223),
                "claim" => runtime["targetClaimId"] = json!(Uuid::new_v4().to_string()),
                "lease" => runtime["tabLeaseId"] = json!(Uuid::new_v4().to_string()),
                "unmarked" => runtime["preNavigationCleanupPending"] = json!(false),
                "submission" => runtime["userCommitReceipt"] = json!({"PUBLIC":"submitted"}),
                _ => {}
            }
            store.update_session_and_model(id,"gpt-6-pro",|_,_|{
                let mut patch=json!({"status":status,"errorMessage":"PUBLIC original error","recoveryRequired":true,"browser":{"runtime":runtime},"lifecycle":{"workerPid":u32::MAX}});
                if case=="dispatched"{patch["dispatch"]=json!({"state":"uncertain"});}
                if case=="started"{patch["dispatch"]=json!({"state":"started","reservationId":reservation});}
                if case=="not-started"{patch["dispatch"]=json!({"state":"not-started","reservationId":reservation});}
                if case=="wrong-reservation"{patch["dispatch"]=json!({"state":"not-started","reservationId":Uuid::new_v4().to_string()});}
                Ok(Some((patch,Some(json!({"status":status,"errorMessage":"PUBLIC original error"})))))
            }).unwrap();
            let before = store.require(id).unwrap();
            let result = settle_unused_authentication(
                &store,
                &journal,
                &creator,
                &disposed,
                Instant::now() + Duration::from_secs(1),
            );
            let after = store.require(id).unwrap();
            if matches!(case, "error" | "cancelled" | "running" | "not-started") {
                result.unwrap();
                assert_eq!(
                    after["status"],
                    if case == "running" { "error" } else { status }
                );
                assert_eq!(after["recoveryRequired"], false);
                assert_eq!(
                    after["browser"]["runtime"]["preNavigationCleanupPending"],
                    false
                );
                assert_eq!(
                    after["browser"]["runtime"]["targetDispositionPending"],
                    false
                );
                assert_eq!(after["browser"]["runtime"]["PUBLIC-unrelated"], "preserve");
                if case == "running" {
                    assert_eq!(store.model_runs(id).unwrap()[0]["status"], "error");
                } else {
                    assert_eq!(after["errorMessage"], before["errorMessage"]);
                }
            } else {
                assert_eq!(result.is_ok(), case == "unmarked", "{case}: {result:?}");
                assert_eq!(after, before, "{case}");
            }
        }
    }
    #[test]
    fn current_owner_retirement_requires_exact_native_controller_incarnation() {
        let current = ProcessIdentity::current().unwrap();
        let creator =
            json!({"controllerPid":current.pid,"controllerStartedAtMs":current.started_at_ms});
        let session = json!({"lifecycle":{"workerPid":current.pid,"workerProcessStartedAtMs":current.started_at_ms},
            "browser":{"runtime":{"controllerPid":current.pid,"controllerProcessStartedAtMs":current.started_at_ms}}});
        assert!(require_session_controller(&session, None).is_err());
        assert!(require_session_controller(&session, Some(&creator)).is_ok());
        let mut changed = session.clone();
        changed["lifecycle"]["workerProcessStartedAtMs"] = json!(current.started_at_ms + 1.0);
        assert!(require_session_controller(&changed, Some(&creator)).is_err());
        let mut changed_creator = creator;
        changed_creator["controllerStartedAtMs"] = json!(current.started_at_ms + 1.0);
        assert!(require_session_controller(&session, Some(&changed_creator)).is_err());
    }
    #[tokio::test]
    async fn live_legacy_leases_with_missing_endpoint_fields_block_retirement() {
        for (host, port) in [(None, None), (Some("127.0.0.1"), None), (None, Some(9222))] {
            let home = tempfile::tempdir().unwrap();
            let store = SessionStore::new(home.path().join(".oracle"));
            let profile = ProfileRegistry::open(&home.path().join("PUBLIC-profile")).unwrap();
            let lease = profile
                .acquire(
                    "PUBLIC-other",
                    Duration::from_secs(1),
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            let mut patch = json!({"chromeTargetId":"PUBLIC-target"});
            if let Some(host) = host {
                patch["chromeHost"] = json!(host);
            }
            if let Some(port) = port {
                patch["chromePort"] = json!(port);
            }
            lease.update(&patch).unwrap();
            let creator = json!({"controllerPid":u32::MAX,"controllerStartedAtMs":1.0,
                "target":{"host":"127.0.0.1","port":9222,"targetId":"PUBLIC-target"},
                "lease":{"id":"PUBLIC-unrelated-lease","profileDir":profile.path()}});
            assert!(
                require_controllers(
                    &store,
                    &creator,
                    Instant::now() + Duration::from_secs(1),
                    false
                )
                .is_err()
            );
            assert_eq!(
                profile.records().unwrap()["leases"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            lease.release().unwrap();
        }
    }
    #[test]
    fn another_session_with_a_missing_host_defaults_to_loopback_and_blocks_retirement() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let session = store
            .create(
                json!({"prompt":"PUBLIC other session","model":"gpt-6-pro","mode":"browser"}),
                home.path(),
                Some("PUBLIC-other"),
            )
            .unwrap();
        let id = session["id"].as_str().unwrap();
        store
            .update(id, |_| {
                Ok(Some(json!({"lifecycle":{"workerPid":std::process::id()},
            "browser":{"runtime":{"chromeTargetId":"PUBLIC-target","chromePort":9222}}})))
            })
            .unwrap();
        let creator = json!({"target":{"host":"127.0.0.1","port":9222,"targetId":"PUBLIC-target"}});
        assert!(
            require_controllers(
                &store,
                &creator,
                Instant::now() + Duration::from_secs(1),
                false
            )
            .is_err()
        );
    }
    async fn fixture(present: bool, pending: bool, fault: Fault) -> (Value, Vec<Value>) {
        fixture_owner(present, pending, fault, false).await
    }
    async fn fixture_owner(
        present: bool,
        pending: bool,
        fault: Fault,
        current_owner: bool,
    ) -> (Value, Vec<Value>) {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let journal = TargetJournal::open(&store).unwrap();
        let creation = TargetCreation::allocated("PUBLIC-native-target");
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC-browser".into(),
        };
        // A creator session whose survivor owner receipt cannot be parsed.
        let receipt = match fault {
            Fault::MalformedFreshOwner => Some("freshProfileOwner"),
            Fault::MalformedIdleOwner => Some("persistentBrowserOwner"),
            _ => None,
        };
        let session = receipt.map(|receipt| {
            let meta = store
                .create(
                    json!({"prompt":"PUBLIC survivor","model":"gpt-6-pro","mode":"browser"}),
                    home.path(),
                    None,
                )
                .unwrap();
            let id = meta["id"].as_str().unwrap().to_owned();
            store
                .update(&id, |current| {
                    let mut next = current.clone();
                    next["browser"]["runtime"][receipt] = json!({"version":"PUBLIC-malformed"});
                    Ok(Some(next))
                })
                .unwrap();
            id
        });
        let creator = journal.record_creation(&creation,
            &json!({"host":endpoint.host,"port":endpoint.port,"browserWSEndpoint":endpoint.browser_ws_endpoint,
                "targetId":"PUBLIC-native-target","claimId":Uuid::new_v4().to_string()}),
            &ProcessIdentity::current().unwrap(), session.as_deref(), None).unwrap();
        let output = home.path().join("PUBLIC-native.md");
        std::fs::write(&output, b"**PUBLIC native answer**").unwrap();
        let commit = json!({"version":1,"kind":"native","allocationId":creator["allocationId"],
            "claimId":creator["target"]["claimId"],"conversationId":"PUBLIC-conversation",
            "output":{"file":output,"bytes":b"**PUBLIC native answer**".len(),"sha256":sha256(b"**PUBLIC native answer**")},
            "userMessageId":"PUBLIC-user","userText":"PUBLIC source","assistantMessageId":if matches!(fault, Fault::AssistantTurnOnly) { "PUBLIC-turn" } else { "PUBLIC-assistant" },
            "committedAt":"PUBLIC commitment"});
        if pending {
            journal
                .record_disposition(&creator, "unknown", "settled-pre-dispatch-close-pending")
                .unwrap();
        } else {
            journal.commit(&creator, &commit).unwrap();
            journal.finalise(&commit).unwrap();
        }
        let mut record = journal.read(&creator["allocationId"]).unwrap();
        if !current_owner {
            record["creator"]["controllerPid"] = json!(u32::MAX);
            record["nativeOwnerIdentity"]["pid"] = json!(u32::MAX);
        }
        atomic_json(
            &store
                .home()
                .join("target-dispositions")
                .join(format!("{}.json", creation.allocation_id())),
            &record,
        )
        .unwrap();
        let (client, server) = tokio::io::duplex(262144);
        let cdp = Cdp::from_socket(
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            Duration::from_secs(1),
        );
        let mut peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let requests = Arc::new(Mutex::new(vec![]));
        let seen = requests.clone();
        let worker = tokio::spawn(async move {
            let mut present = present;
            let mut marked = false;
            let mut closed = false;
            let mut replacement = false;
            let mut copies = 0;
            while let Some(Ok(Message::Text(text))) = peer.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                seen.lock().unwrap().push(request.clone());
                let result = match request["method"].as_str().unwrap() {
                    "Target.getTargets" => {
                        if closed && matches!(fault, Fault::UncertainClose) {
                            peer.send(Message::Text(json!({"id":request["id"],"error":{"message":"PUBLIC lost absence acknowledgement"}}).to_string().into())).await.unwrap();
                            continue;
                        }
                        let mut rows = vec![];
                        if present {
                            rows.push(json!({"targetId":"PUBLIC-native-target","type":"page"}));
                        }
                        if replacement {
                            rows.push(json!({"targetId":"PUBLIC-preserved-page","type":"page"}));
                        }
                        json!({"targetInfos":rows})
                    }
                    "Target.attachToTarget" => json!({"sessionId":"PUBLIC-attachment"}),
                    "Target.createTarget" => {
                        replacement = true;
                        json!({"targetId":"PUBLIC-preserved-page"})
                    }
                    "Target.closeTarget" => {
                        closed = true;
                        present = false;
                        json!({"success":true})
                    }
                    method => {
                        assert_eq!(
                            method, "Runtime.evaluate",
                            "Unexpected disposition command {method}"
                        );
                        let source = request["params"]["expression"].as_str().unwrap();
                        let value = if source.contains("alcuin-dom:pending-retirement") {
                            json!(if marked { "marked" } else { "unmarked" })
                        } else if source.contains("alcuin-dom:disposition-retire") {
                            marked = true;
                            json!(true)
                        } else if source.contains("alcuin-dom:retirement-rollback") {
                            marked = false;
                            json!(true)
                        } else if source.contains("alcuin-dom:disposition-copy")
                            && matches!(fault, Fault::CopyUnavailable)
                        {
                            copies += 1;
                            json!({"success":false})
                        } else if source.contains("alcuin-dom:disposition-copy") {
                            copies += 1;
                            json!({"success":true,"markdown":if marked && matches!(fault, Fault::ChangedAfterMarker) {"**PUBLIC changed**"} else {"**PUBLIC native answer**"}})
                        } else {
                            assert!(source.contains("alcuin-dom:result"));
                            json!({"conversationId":"PUBLIC-conversation","origin":"https://chatgpt.com",
                                "lastUserMessageId":"PUBLIC-user","lastUserText":"PUBLIC source",
                                "lastAssistantMessageId":if matches!(fault, Fault::AssistantTurnOnly) {Value::Null} else if marked && matches!(fault, Fault::AssistantChangedAfterMarker) || copies > 0 && matches!(fault, Fault::AssistantChangesDuringCopy) {json!("PUBLIC-replaced")} else {json!("PUBLIC-assistant")},"lastAssistantTurnId":"PUBLIC-turn",
                                "assistantFollowsLatestUser":true,"stopExists":false,"strongThinkingActive":false,"completionVisible":true,
                                "text":if marked && matches!(fault, Fault::ChangedAfterMarker) {"PUBLIC changed".to_owned()} else if matches!(fault, Fault::TextChangesDuringCopy) {format!("PUBLIC native answer {copies}")} else {"PUBLIC native answer".to_owned()}})
                        };
                        json!({"result":{"value":value}})
                    }
                };
                peer.send(Message::Text(
                    json!({"id":request["id"],"result":result})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }
        });
        if current_owner {
            // The guard runs before retirement and again before each browser change: the
            // marker, the replacement last page and the close.
            let checks = std::sync::atomic::AtomicUsize::new(0);
            let check = || {
                checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok::<_, anyhow::Error>(())
            };
            retire_committed_guarded(
                &store,
                &journal,
                &cdp,
                &endpoint,
                &creator,
                Some(&check),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(checks.load(std::sync::atomic::Ordering::SeqCst) >= 4);
        } else {
            reconcile(&store, &cdp, &endpoint).await.unwrap();
        }
        let record = journal.read(&creator["allocationId"]).unwrap();
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        worker.await.unwrap();
        let observed = requests.lock().unwrap().clone();
        (record, observed)
    }
    #[tokio::test]
    async fn native_reconciliation_has_no_lease_and_preserves_the_last_page() {
        let (record, requests) = fixture(true, false, Fault::None).await;
        assert_eq!(record["disposition"]["decision"], "retired");
        assert_eq!(record["disposition"]["absence"], "confirmed-absent");
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "Target.closeTarget")
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "Target.createTarget")
                .count(),
            1
        );
    }
    #[tokio::test]
    async fn an_unreadable_fresh_survivor_receipt_keeps_the_target_but_an_idle_one_only_warns() {
        // The fresh owner receipt is required, so the conversation target is retained.
        let (record, requests) = fixture(true, false, Fault::MalformedFreshOwner).await;
        assert_eq!(record["disposition"]["decision"], "retained");
        assert_eq!(record["disposition"]["absence"], "unknown");
        let count = |requests: &[Value], method: &str| {
            requests
                .iter()
                .filter(|request| request["method"] == method)
                .count()
        };
        assert_eq!(count(&requests, "Target.createTarget"), 1);
        assert_eq!(count(&requests, "Target.closeTarget"), 0);
        // A missing persistent survivor receipt only keeps the idle browser open.
        let (record, requests) = fixture_owner(true, false, Fault::MalformedIdleOwner, true).await;
        assert_eq!(record["disposition"]["decision"], "retired");
        assert_eq!(record["disposition"]["absence"], "confirmed-absent");
        assert_eq!(count(&requests, "Target.createTarget"), 1);
        assert_eq!(count(&requests, "Target.closeTarget"), 1);
    }
    #[tokio::test]
    async fn native_retirement_accepts_an_exact_assistant_turn_when_no_message_id_exists() {
        let (record, requests) = fixture_owner(true, false, Fault::AssistantTurnOnly, true).await;
        assert_eq!(record["disposition"]["absence"], "confirmed-absent");
        assert_eq!(
            requests
                .iter()
                .filter(|r| r["method"] == "Target.closeTarget")
                .count(),
            1
        );
    }
    #[tokio::test]
    async fn original_owner_retirement_closes_drifted_content_once_and_preserves_uncertain_close() {
        for fault in [
            Fault::None,
            Fault::ChangedAfterMarker,
            Fault::UncertainClose,
        ] {
            let (record, requests) = fixture_owner(true, false, fault, true).await;
            let closes = requests
                .iter()
                .filter(|request| request["method"] == "Target.closeTarget")
                .count();
            if matches!(fault, Fault::UncertainClose) {
                assert_eq!(record["disposition"]["decision"], "retained");
                assert_eq!(record["disposition"]["absence"], "unknown");
            } else {
                assert_eq!(record["disposition"]["decision"], "retired");
                assert_eq!(record["disposition"]["absence"], "confirmed-absent");
            }
            assert_eq!(closes, 1);
        }
    }
    #[tokio::test]
    async fn pending_reconciliation_only_confirms_an_already_absent_target() {
        for present in [false, true] {
            let (record, requests) = fixture(present, true, Fault::None).await;
            assert_eq!(
                record["disposition"]["decision"],
                if present { "retained" } else { "retired" }
            );
            assert!(
                requests
                    .iter()
                    .all(|request| request["method"] == "Target.getTargets")
            );
        }
    }
    #[tokio::test]
    async fn committed_target_with_drifted_live_content_retires() {
        let (record, requests) = fixture(true, false, Fault::ChangedAfterMarker).await;
        assert_eq!(record["disposition"]["decision"], "retired");
        assert_eq!(record["disposition"]["absence"], "confirmed-absent");
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "Target.closeTarget")
                .count(),
            1
        );
        assert!(requests.iter().all(|request| {
            !request["params"]["expression"]
                .as_str()
                .is_some_and(|source| source.contains("alcuin-dom:retirement-rollback"))
        }));
    }
    #[tokio::test]
    async fn text_drift_during_markdown_capture_closes_once_but_assistant_change_does_not() {
        let (record, requests) = fixture(true, false, Fault::TextChangesDuringCopy).await;
        assert_eq!(record["disposition"]["decision"], "retired");
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "Target.closeTarget")
                .count(),
            1
        );
        let (record, requests) = fixture(true, false, Fault::AssistantChangesDuringCopy).await;
        assert_eq!(record["disposition"]["decision"], "retained");
        assert!(
            requests
                .iter()
                .all(|request| request["method"] != "Target.closeTarget")
        );
    }
    #[tokio::test]
    async fn changed_identity_rolls_back_before_close_and_uncertain_close_keeps_its_marker() {
        let (record, requests) = fixture(true, false, Fault::AssistantChangedAfterMarker).await;
        assert_eq!(record["disposition"]["decision"], "retained");
        assert!(
            requests
                .iter()
                .all(|request| request["method"] != "Target.closeTarget")
        );
        assert!(requests.iter().any(|request| {
            request["params"]["expression"]
                .as_str()
                .is_some_and(|source| source.contains("alcuin-dom:retirement-rollback"))
        }));
        let (record, requests) = fixture(true, false, Fault::UncertainClose).await;
        assert_eq!(record["disposition"]["decision"], "retained");
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "Target.closeTarget")
                .count(),
            1
        );
        assert!(requests.iter().all(|request| {
            !request["params"]["expression"]
                .as_str()
                .is_some_and(|source| source.contains("alcuin-dom:retirement-rollback"))
        }));
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Failed {
        DeadController,
        CurrentController,
        ParentRunning,
        LiveController,
        OtherBrowser,
        Committed,
        ForeignClaim,
        Unclaimed,
        NotPage,
        CrowdedStore,
        Inspecting,
        Sending,
        Settled,
        Restarted,
        RestartedLive,
        RestartedHung,
        UncertainRecent,
        UncertainExpired,
        UncertainAnswered,
    }
    #[test]
    fn only_a_recent_sent_prompt_keeps_its_tab() {
        let now = jiff::Timestamp::now();
        let failed = |state: &str, minutes: i64| {
            let at = now - jiff::SignedDuration::from_mins(minutes);
            json!({"dispatch":{"state":state},"completedAt":at.to_string()})
        };
        assert!(kept_for_recovery(&failed("uncertain", 59), now));
        assert!(!kept_for_recovery(&failed("uncertain", 60), now));
        // An answer that would not load: its error says to reattach and read it again.
        assert!(kept_for_recovery(&failed("acknowledged", 59), now));
        assert!(!kept_for_recovery(&failed("acknowledged", 60), now));
        assert!(!kept_for_recovery(&failed("not-started", 1), now));
        assert!(!kept_for_recovery(&failed("uncertain", -5), now));
        assert!(!kept_for_recovery(
            &json!({"dispatch":{"state":"uncertain"},"completedAt":"PUBLIC unreadable"}),
            now
        ));
        assert!(!kept_for_recovery(
            &json!({"dispatch":{"state":"uncertain"}}),
            now
        ));
    }
    pub(crate) fn live_foreign() -> (std::process::Child, ProcessIdentity) {
        #[cfg(windows)]
        let child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let identity = ProcessIdentity::read(child.id()).unwrap().unwrap();
        (child, identity)
    }
    /// Fake browser: `PUBLIC-failed-target` plus, unless `last_page`, a user page. The tab
    /// reports `claim` to the failed-run ownership check.
    async fn serve_failed<S>(
        mut peer: WebSocketStream<S>,
        last_page: bool,
        target_type: &'static str,
        claim: Value,
        seen: Arc<Mutex<Vec<Value>>>,
    ) where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let mut pages = vec![("PUBLIC-failed-target".to_owned(), target_type)];
        if !last_page {
            pages.push(("PUBLIC-user-page".into(), "page"));
        }
        while let Some(Ok(Message::Text(text))) = peer.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            seen.lock().unwrap().push(request.clone());
            let result = match request["method"].as_str().unwrap() {
                "Target.getTargets" => {
                    json!({"targetInfos":pages.iter().map(|(id, kind)| json!({"targetId":id,"type":kind})).collect::<Vec<_>>()})
                }
                "Target.attachToTarget" => json!({"sessionId":"PUBLIC-attachment"}),
                "Runtime.evaluate" => {
                    let source = request["params"]["expression"].as_str().unwrap();
                    assert!(source.contains("alcuin-dom:failed-run-claim"));
                    json!({"result":{"value":claim}})
                }
                "Target.createTarget" => {
                    pages.push(("PUBLIC-preserved-page".into(), "page"));
                    json!({"targetId":"PUBLIC-preserved-page"})
                }
                method => {
                    assert_eq!(
                        method, "Target.closeTarget",
                        "Unexpected failed-run cleanup command {method}"
                    );
                    pages.retain(|(id, _)| *id != request["params"]["targetId"]);
                    json!({"success":true})
                }
            };
            peer.send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        }
    }
    fn session(store: &SessionStore, home: &Path, prompt: &str) -> String {
        store
            .create(
                json!({"prompt":prompt,"model":"gpt-6-pro","mode":"browser"}),
                home,
                None,
            )
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    /// A failed attempt of `parent` whose saved creator names `target` at `ws`. The record
    /// moves to `allocation` so tests control journal order.
    fn failed_attempt(
        store: &SessionStore,
        home: &Path,
        parent: &str,
        ws: &str,
        allocation: &str,
    ) -> (String, Value) {
        failed_attempt_on(store, home, parent, ws, allocation, "PUBLIC-failed-target")
    }
    fn failed_attempt_on(
        store: &SessionStore,
        home: &Path,
        parent: &str,
        ws: &str,
        allocation: &str,
        target: &str,
    ) -> (String, Value) {
        let journal = TargetJournal::open(store).unwrap();
        let child = session(store, home, "PUBLIC failed attempt");
        let created = journal
            .record_creation(
                &TargetCreation::allocated(target),
                &json!({"host":"127.0.0.1","port":9222,"browserWSEndpoint":ws,
                    "targetId":target,"claimId":Uuid::new_v4().to_string()}),
                &ProcessIdentity::current().unwrap(),
                Some(&child),
                None,
            )
            .unwrap();
        let mut record = journal.read(&created["allocationId"]).unwrap();
        let directory = store.home().join("target-dispositions");
        std::fs::remove_file(directory.join(format!(
            "{}.json",
            created["allocationId"].as_str().unwrap()
        )))
        .unwrap();
        record["creator"]["allocationId"] = json!(allocation);
        record["disposition"]["allocationId"] = json!(allocation);
        atomic_json(&directory.join(format!("{allocation}.json")), &record).unwrap();
        let creator = record["creator"].clone();
        store
            .update(&child, |_| {
                Ok(Some(json!({"status":"error","errorMessage":"PUBLIC attempt error",
                    "lifecycle":{"workerPid":u32::MAX},
                    "browser":{"attempt":{"parentId":parent},
                        "runtime":{"chromeTargetId":target,"targetDispositionPending":true,
                            "ownedRecoveryTarget":{"creator":creator},"PUBLIC-unrelated":"preserve"}}})))
            })
            .unwrap();
        (child, creator)
    }
    struct FailedRun {
        _home: tempfile::TempDir,
        store: SessionStore,
        record: Value,
        session: Value,
        requests: Vec<Value>,
    }
    /// A failed provider attempt whose tab is `PUBLIC-failed-target` on a fake browser.
    async fn failed_fixture(case: Failed, last_page: bool) -> FailedRun {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let journal = TargetJournal::open(&store).unwrap();
        // A restarted browser's endpoint is a real local port: its earlier socket is refused
        // there, for RestartedLive still accepted, and for RestartedHung never answered.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = match case {
            Failed::Restarted | Failed::RestartedLive | Failed::RestartedHung => {
                listener.local_addr().unwrap().port()
            }
            _ => 9222,
        };
        // The earlier browser accepts until the fixture stops it.
        let stop = CancellationToken::new();
        let accepting = stop.clone();
        let earlier = match case {
            Failed::RestartedLive => tokio::spawn(async move {
                while let Some(Ok((socket, _))) =
                    accepting.run_until_cancelled(listener.accept()).await
                {
                    let _socket = tokio_tungstenite::accept_async(socket).await;
                }
            }),
            Failed::RestartedHung => tokio::spawn(async move {
                let mut held = vec![];
                while let Some(Ok((socket, _))) =
                    accepting.run_until_cancelled(listener.accept()).await
                {
                    held.push(socket);
                }
            }),
            _ => {
                drop(listener);
                tokio::spawn(async {})
            }
        };
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port,
            browser_ws_endpoint: format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-browser"),
        };
        let parent = session(&store, home.path(), "PUBLIC failed consultation");
        let ws = match case {
            Failed::OtherBrowser => {
                "ws://127.0.0.1:9223/devtools/browser/PUBLIC-other-browser".into()
            }
            Failed::Restarted | Failed::RestartedLive | Failed::RestartedHung => {
                format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-earlier-browser")
            }
            _ => endpoint.browser_ws_endpoint.clone(),
        };
        let (child, creator) = failed_attempt(
            &store,
            home.path(),
            &parent,
            &ws,
            &Uuid::new_v4().to_string(),
        );
        store
            .update(&parent, |_| {
                Ok(Some(json!({"status":match case {
                        Failed::ParentRunning => "running",
                        Failed::UncertainAnswered => "completed",
                        _ => "error",
                    },
                    "errorMessage":"PUBLIC parent error",
                    "browser":{"consultation":{"attempts":[{"childId":child}]}}})))
            })
            .unwrap();
        if matches!(
            case,
            Failed::UncertainRecent | Failed::UncertainExpired | Failed::UncertainAnswered
        ) {
            let minutes = if case == Failed::UncertainExpired {
                61
            } else {
                1
            };
            let at = jiff::Timestamp::now() - jiff::SignedDuration::from_mins(minutes);
            store
                .update(&child, |_| {
                    Ok(Some(
                        json!({"dispatch":{"state":"uncertain"},"completedAt":at.to_string()}),
                    ))
                })
                .unwrap();
        }
        let mut record = journal.read(&creator["allocationId"]).unwrap();
        let (mut foreign_process, foreign) = live_foreign();
        match case {
            Failed::CurrentController => {}
            Failed::LiveController => {
                record["creator"]["controllerPid"] = json!(foreign.pid);
                record["creator"]["controllerStartedAtMs"] = json!(foreign.started_at_ms);
                record["nativeOwnerIdentity"] = json!(foreign);
            }
            _ => {
                record["creator"]["controllerPid"] = json!(u32::MAX);
                record["nativeOwnerIdentity"]["pid"] = json!(u32::MAX);
            }
        }
        if case == Failed::Committed {
            record["commit"] = json!({"version":1,"kind":"native","PUBLIC":"committed"});
        }
        let record_port = if case == Failed::OtherBrowser {
            9223
        } else {
            port
        };
        record["creator"]["target"]["port"] = json!(record_port);
        record["disposition"]["target"]["port"] = json!(record_port);
        atomic_json(
            &store.home().join("target-dispositions").join(format!(
                "{}.json",
                creator["allocationId"].as_str().unwrap()
            )),
            &record,
        )
        .unwrap();
        let saved_creator = record["creator"].clone();
        store
            .update(&child, |current| {
                Ok(Some(
                    json!({"browser":crate::sessions::merge_object(&current["browser"],&json!({"runtime":crate::sessions::merge_object(&current["browser"]["runtime"],&json!({"ownedRecoveryTarget":{"creator":saved_creator}}))}))}),
                ))
            })
            .unwrap();
        let (client, server) = tokio::io::duplex(262144);
        let cdp = Cdp::from_socket(
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            Duration::from_secs(1),
        );
        let peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let requests = Arc::new(Mutex::new(vec![]));
        let claim = match case {
            Failed::ForeignClaim => {
                json!({"claimed":true,"own":false,"url":"https://chatgpt.com/","stopExists":false,"submission":null,"inspection":null})
            }
            Failed::Unclaimed => json!({"claimed":false}),
            Failed::Inspecting => {
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":false,"submission":{"state":"active","dispatch":"not-started"},"inspection":{"state":"active"}})
            }
            Failed::Sending => {
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":false,"submission":{"state":"active","dispatch":"started"},"inspection":null})
            }
            Failed::Settled => {
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":false,"submission":{"state":"quarantined","dispatch":"ambiguous"},"inspection":{"state":"quarantined"}})
            }
            _ => {
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":false,"submission":null,"inspection":null})
            }
        };
        let target_type = if case == Failed::NotPage {
            "service_worker"
        } else {
            "page"
        };
        let worker = tokio::spawn(serve_failed(
            peer,
            last_page,
            target_type,
            claim,
            requests.clone(),
        ));
        if case == Failed::CrowdedStore {
            // Unrelated sessions the controller checks must not read whole: reading all 4,096
            // sessions of a live store on each check outlasted the per-target budget. The test
            // counts those reads rather than timing them, so machine load cannot fail it.
            for index in 0..200 {
                let id = format!("public-unrelated-{index}");
                let directory = store.root().join(&id);
                std::fs::create_dir_all(&directory).unwrap();
                atomic_json(
                    &directory.join("meta.json"),
                    &json!({"id":id,"status":"completed","createdAt":"PUBLIC earlier"}),
                )
                .unwrap();
            }
            crate::sessions::READ_SESSIONS.take();
        }
        if case == Failed::CurrentController {
            // The failing worker's own cleanup, scoped to its consultation.
            close_failed_targets(
                &store,
                &cdp,
                &endpoint,
                Some(&parent),
                Instant::now() + Duration::from_secs(5),
                &mut vec![],
            )
            .await
            .unwrap();
        } else {
            reconcile(&store, &cdp, &endpoint).await.unwrap();
        }
        if case == Failed::CrowdedStore {
            let read = crate::sessions::READ_SESSIONS.take();
            assert!(
                !read.iter().any(|id| id.starts_with("public-unrelated-")),
                "{read:?}"
            );
        }
        let record = journal.read(&creator["allocationId"]).unwrap();
        let session = store.stored_for_update(&child).unwrap();
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        worker.await.unwrap();
        stop.cancel();
        earlier.await.unwrap();
        let _ = foreign_process.kill();
        let _ = foreign_process.wait();
        let requests = requests.lock().unwrap().clone();
        FailedRun {
            _home: home,
            store,
            record,
            session,
            requests,
        }
    }
    fn closes(requests: &[Value]) -> Vec<&Value> {
        requests
            .iter()
            .filter(|request| request["method"] == "Target.closeTarget")
            .map(|request| &request["params"]["targetId"])
            .collect()
    }
    #[tokio::test]
    async fn failed_run_target_closes_and_records_the_failure_closure() {
        for (case, last_page) in [
            (Failed::DeadController, true),
            (Failed::CurrentController, false),
            (Failed::CrowdedStore, false),
            (Failed::Settled, false),
            (Failed::UncertainExpired, false),
            (Failed::UncertainAnswered, false),
        ] {
            let run = failed_fixture(case, last_page).await;
            let (record, session, requests) = (&run.record, &run.session, &run.requests);
            assert_eq!(record["disposition"]["decision"], "retired", "{case:?}");
            assert_eq!(record["disposition"]["absence"], "confirmed-absent");
            assert_eq!(record["disposition"]["reason"], "failed-run-closed");
            assert_eq!(closes(requests), [&json!("PUBLIC-failed-target")]);
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| request["method"] == "Target.createTarget")
                    .count(),
                usize::from(last_page)
            );
            assert_eq!(session["status"], "error");
            assert_eq!(session["errorMessage"], "PUBLIC attempt error");
            let runtime = &session["browser"]["runtime"];
            assert_eq!(runtime["recoveryUnavailable"], FAILED_RUN_TARGET_CLOSED);
            assert_eq!(runtime["targetDispositionPending"], false);
            assert_eq!(runtime["PUBLIC-unrelated"], "preserve");
            let refused = require_target_open(&run.store, session)
                .unwrap_err()
                .to_string();
            assert!(refused.contains("closed after the run failed"), "{refused}");
        }
    }
    #[tokio::test]
    async fn failed_run_target_is_kept_while_its_owner_or_browser_differs_or_it_committed() {
        for case in [
            Failed::ParentRunning,
            Failed::LiveController,
            Failed::OtherBrowser,
            Failed::Committed,
            Failed::ForeignClaim,
            Failed::Unclaimed,
            Failed::NotPage,
            Failed::Inspecting,
            Failed::Sending,
            Failed::RestartedLive,
            Failed::UncertainRecent,
        ] {
            let run = failed_fixture(case, false).await;
            assert_eq!(
                run.record["disposition"]["decision"], "retained",
                "{case:?}"
            );
            assert_eq!(
                run.record["disposition"]["reason"], "commit-missing",
                "{case:?}"
            );
            assert!(closes(&run.requests).is_empty(), "{case:?}");
            assert!(
                run.requests
                    .iter()
                    .all(|request| request["method"] != "Target.createTarget"),
                "{case:?}"
            );
            assert!(run.session["browser"]["runtime"]["recoveryUnavailable"].is_null());
            require_target_open(&run.store, &run.session).unwrap();
        }
    }
    #[tokio::test]
    async fn a_restarted_browsers_uncommitted_record_is_marked_absent_without_a_close() {
        // A refused or unanswered earlier socket both leave time to save the retirement.
        for case in [Failed::Restarted, Failed::RestartedHung] {
            let run = failed_fixture(case, false).await;
            assert_eq!(run.record["disposition"]["decision"], "retired", "{case:?}");
            assert_eq!(run.record["disposition"]["absence"], "confirmed-absent");
            assert_eq!(run.record["disposition"]["reason"], "browser-restarted");
            assert!(closes(&run.requests).is_empty());
            assert!(
                run.requests
                    .iter()
                    .all(|request| request["method"] != "Target.attachToTarget")
            );
        }
    }
    #[test]
    fn only_another_browser_id_counts_as_a_restart_and_cleanup_errors_stay_bounded() {
        let ws = |host: &str, id: &str| format!("ws://{host}:9333/devtools/browser/{id}");
        assert!(!other_browser(
            &ws("localhost", "PUBLIC-same"),
            &ws("127.0.0.1", "PUBLIC-same")
        ));
        assert!(other_browser(
            &ws("127.0.0.1", "PUBLIC-earlier"),
            &ws("127.0.0.1", "PUBLIC-current")
        ));
        assert!(!other_browser(
            "PUBLIC-not-an-endpoint",
            &ws("127.0.0.1", "PUBLIC-current")
        ));
        assert_eq!(cleanup_error(&"é".repeat(600)), "é".repeat(600));
        let long = cleanup_error(&"é".repeat(601));
        assert_eq!(long.chars().count(), 600);
        assert!(long.ends_with("é..."));
    }
    #[test]
    fn failed_tab_claim_is_owned_only_when_exact_and_idle() {
        let base_url = "https://chatgpt.com/";
        for (observed, expected_conversation, expected) in [
            (
                json!({"claimed":true,"own":true,"url":base_url,"stopExists":false}),
                None,
                "owned",
            ),
            (
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/?temporary-chat=true","stopExists":false}),
                None,
                "owned",
            ),
            (
                json!({"claimed":true,"own":true,"url":"about:blank","stopExists":false}),
                None,
                "owned",
            ),
            (
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/c/conv-a","stopExists":false}),
                Some("conv-a"),
                "owned",
            ),
            (
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/g/g-1/project/c/conv-a","stopExists":false}),
                Some("conv-a"),
                "owned",
            ),
            (
                json!({"claimed":true,"own":true,"url":base_url,"stopExists":false,"submission":{"state":"active","dispatch":"not-started"},"inspection":{"state":"clean"}}),
                None,
                "owned",
            ),
            (
                json!({"claimed":true,"own":true,"url":base_url,"stopExists":false,"submission":{"state":"quarantined","dispatch":"ambiguous"}}),
                None,
                "owned",
            ),
            (json!({"claimed":false}), None, "unclaimed"),
            (json!(null), None, "foreign"),
            (
                json!({"claimed":true,"own":false,"url":base_url,"stopExists":false}),
                None,
                "foreign",
            ),
            (
                json!({"claimed":true,"own":true,"url":base_url,"stopExists":false,"inspection":{"state":"active"}}),
                None,
                "in use",
            ),
            (
                json!({"claimed":true,"own":true,"url":base_url,"stopExists":false,"inspection":{"state":null}}),
                None,
                "in use",
            ),
            (
                json!({"claimed":true,"own":true,"url":base_url,"stopExists":false,"submission":{"state":"active","dispatch":"started"}}),
                None,
                "in use",
            ),
            (
                json!({"claimed":true,"own":true,"url":base_url,"stopExists":true}),
                None,
                "generating",
            ),
            (
                json!({"claimed":true,"own":true,"url":base_url}),
                None,
                "generating",
            ),
            (
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/c/user-chat","stopExists":false}),
                None,
                "navigated",
            ),
            (
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/c/user-chat","stopExists":false}),
                Some("conv-a"),
                "navigated",
            ),
            (
                json!({"claimed":true,"own":true,"url":"https://example.invalid/","stopExists":false}),
                None,
                "navigated",
            ),
            (
                json!({"claimed":true,"own":true,"stopExists":false}),
                None,
                "navigated",
            ),
        ] {
            assert_eq!(
                failed_claim(
                    &observed,
                    crate::browser_attempt::Provider::Chatgpt,
                    expected_conversation
                ),
                expected,
                "{observed} ({expected_conversation:?})"
            );
        }

        use crate::browser_attempt::Provider;
        for (provider, observed, expected) in [
            (
                Provider::Grok,
                json!({"claimed":true,"own":true,"url":"https://grok.com/","stopExists":false}),
                "owned",
            ),
            (
                Provider::Grok,
                json!({"claimed":true,"own":true,"url":"https://grok.com/c/private-1","stopExists":false}),
                "navigated",
            ),
            (
                Provider::Grok,
                json!({"claimed":true,"own":true,"url":"https://grok.com/files","stopExists":false}),
                "navigated",
            ),
            (
                Provider::Grok,
                json!({"claimed":true,"own":true,"url":"about:blank","stopExists":false}),
                "owned",
            ),
            (
                Provider::Grok,
                json!({"claimed":true,"own":true,"url":"https://grok.com/","stopExists":true}),
                "generating",
            ),
            (
                Provider::Grok,
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":false}),
                "navigated",
            ),
            (
                Provider::Grok,
                json!({"claimed":true,"own":true,"url":"http://grok.com/","stopExists":false}),
                "navigated",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://gemini.google.com/app","stopExists":false}),
                "owned",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://gemini.google.com/app/","stopExists":false}),
                "owned",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://gemini.google.com/u/1/app","stopExists":false}),
                "owned",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://gemini.google.com/u/12/app/?hl=en","stopExists":false}),
                "owned",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"about:blank","stopExists":false}),
                "owned",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://gemini.google.com/app","stopExists":true}),
                "generating",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://gemini.google.com/app/saved-chat","stopExists":false}),
                "navigated",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://gemini.google.com/u/1/app/saved-chat","stopExists":false}),
                "navigated",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://gemini.google.com/gems/123","stopExists":false}),
                "navigated",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://gemini.google.com/u//app","stopExists":false}),
                "navigated",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://gemini.google.com/u/abc/app","stopExists":false}),
                "navigated",
            ),
            (
                Provider::Gemini,
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":false}),
                "navigated",
            ),
        ] {
            assert_eq!(
                failed_claim(&observed, provider, None),
                expected,
                "{provider:?}: {observed}"
            );
        }

        let grok_expr = failed_claim_expression(Provider::Grok);
        assert!(grok_expr.contains("button[aria-label*=\"Stop\" i]"));
        assert!(grok_expr.contains("[role=\"progressbar\"]"));
        let gemini_expr = failed_claim_expression(Provider::Gemini);
        assert!(gemini_expr.contains("button,[role=\"button\"]"));
        assert!(gemini_expr.contains("^Stop(?: response| generation| generating)?$"));

        assert_eq!(
            failed_provider(&json!({}), &json!({})).unwrap(),
            Provider::Chatgpt
        );
        assert_eq!(
            failed_provider(&json!({}), &json!({"provider":"grok"})).unwrap(),
            Provider::Grok
        );
        assert_eq!(
            failed_provider(
                &json!({"browser":{"attempt":{"provider":"gemini"}}}),
                &json!({"target":{"provider":"gemini"}})
            )
            .unwrap(),
            Provider::Gemini
        );
        assert!(
            failed_provider(
                &json!({"browser":{"runtime":{"provider":"claude"}}}),
                &json!({})
            )
            .is_err()
        );
        assert!(
            failed_provider(
                &json!({"browser":{"runtime":{"provider":"grok"},"attempt":{"provider":"gemini"}}}),
                &json!({})
            )
            .is_err()
        );
    }
    #[test]
    fn failed_grok_claim_binds_saved_conversation_identity() {
        use crate::browser_attempt::Provider;
        assert_eq!(
            expected_conversation_id(
                &json!({"browser":{"archive":{"conversationUrl":"https://chatgpt.com/c/conv-a"}}}),
                &json!({}),
                Provider::Grok
            ),
            None
        );
        for (observed, expected_conversation, expected) in [
            (
                json!({"claimed":true,"own":true,"url":"https://grok.com/c/private-1","stopExists":false}),
                Some("private-1"),
                "owned",
            ),
            (
                json!({"claimed":true,"own":true,"url":"https://grok.com/c/private-2","stopExists":false}),
                Some("private-1"),
                "navigated",
            ),
            (
                json!({"claimed":true,"own":true,"url":"https://grok.com/","stopExists":false}),
                Some("private-1"),
                "navigated",
            ),
            (
                json!({"claimed":true,"own":true,"url":"about:blank","stopExists":false}),
                Some("private-1"),
                "navigated",
            ),
            (
                json!({"claimed":true,"own":true,"url":"https://grok.com/c/bad!id","stopExists":false}),
                Some("private-1"),
                "navigated",
            ),
            (
                json!({"claimed":true,"own":true,"url":"https://grok.com/c/private-1/extra","stopExists":false}),
                Some("private-1"),
                "navigated",
            ),
        ] {
            assert_eq!(
                failed_claim(&observed, Provider::Grok, expected_conversation),
                expected,
                "{observed} ({expected_conversation:?})"
            );
        }
        assert_eq!(
            expected_conversation_id(
                &json!({"browser":{"runtime":{"tabUrl":"https://grok.com/c/private-1/"}}}),
                &json!({}),
                Provider::Grok
            )
            .as_deref(),
            Some("private-1")
        );
        assert_eq!(
            expected_conversation_id(
                &json!({"browser":{"archive":{"conversationUrl":"https://grok.com/c/private-2"},"runtime":{"tabUrl":"https://grok.com/"}}}),
                &json!({}),
                Provider::Grok
            )
            .as_deref(),
            Some("private-2")
        );
        assert_eq!(
            expected_conversation_id(
                &json!({"browser":{"runtime":{"tabUrl":"https://grok.com/","conversationId":"private-3"}}}),
                &json!({}),
                Provider::Grok
            )
            .as_deref(),
            Some("private-3")
        );
        assert_eq!(
            expected_conversation_id(
                &json!({"browser":{"runtime":{"tabUrl":"https://grok.com/"}}}),
                &json!({"target":{"conversationId":"private-4"}}),
                Provider::Grok
            )
            .as_deref(),
            Some("private-4")
        );
        assert_eq!(
            expected_conversation_id(
                &json!({"browser":{"archive":{"conversationUrl":"https://gemini.google.com/c/private-1"}}}),
                &json!({"target":{"conversationId":"private-1"}}),
                Provider::Gemini
            ),
            None
        );
    }
    #[test]
    fn recovery_refuses_a_tab_whose_journal_record_cannot_be_verified() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let parent = session(&store, home.path(), "PUBLIC failed consultation");
        let (child, creator) = failed_attempt(
            &store,
            home.path(),
            &parent,
            "ws://127.0.0.1:9222/devtools/browser/PUBLIC-browser",
            &Uuid::new_v4().to_string(),
        );
        let meta = store.stored_for_update(&child).unwrap();
        require_target_open(&store, &meta).unwrap();
        let path = store.home().join("target-dispositions").join(format!(
            "{}.json",
            creator["allocationId"].as_str().unwrap()
        ));
        std::fs::write(&path, b"PUBLIC unreadable record").unwrap();
        let refused = require_target_open(&store, &meta).unwrap_err().to_string();
        assert!(refused.contains("cannot be verified"), "{refused}");
        // A record that names another creator does not show this tab open either.
        let mut record = json!({"version":1});
        record["creator"] = creator.clone();
        record["creator"]["controllerPid"] = json!(1);
        record["disposition"] = json!({"version":1,"allocationId":creator["allocationId"]});
        atomic_json(&path, &record).unwrap();
        assert!(require_target_open(&store, &meta).is_err());
    }
    #[tokio::test]
    async fn recovery_refuses_a_closed_failed_tab_without_its_session_receipt() {
        let run = failed_fixture(Failed::DeadController, false).await;
        let id = run.session["id"].as_str().unwrap();
        // As if the receipt write had failed after the durable closure.
        let session = run
            .store
            .update(id, |current| {
                let mut browser = current["browser"].clone();
                browser["runtime"]
                    .as_object_mut()
                    .unwrap()
                    .remove("recoveryUnavailable");
                Ok(Some(json!({"browser":browser})))
            })
            .unwrap();
        assert!(session["browser"]["runtime"]["recoveryUnavailable"].is_null());
        let refused = require_target_open(&run.store, &session)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("closed after the run failed"), "{refused}");
    }
    #[tokio::test]
    async fn failed_consultation_cleanup_continues_past_an_unreachable_browser() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gone_port = gone.local_addr().unwrap().port();
        drop(gone);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let parent = session(&store, home.path(), "PUBLIC failed consultation");
        // Journal order puts the unreachable browser first.
        let (first, _) = failed_attempt(
            &store,
            home.path(),
            &parent,
            &format!("ws://127.0.0.1:{gone_port}/devtools/browser/PUBLIC-gone"),
            "00000000-0000-4000-8000-000000000001",
        );
        let (second, creator) = failed_attempt(
            &store,
            home.path(),
            &parent,
            &format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-live"),
            "ffffffff-ffff-4fff-8fff-ffffffffffff",
        );
        // Both records name port 9222; the reachable one is rewritten to its real port.
        let journal = TargetJournal::open(&store).unwrap();
        for (id, port) in [
            ("00000000-0000-4000-8000-000000000001", gone_port),
            ("ffffffff-ffff-4fff-8fff-ffffffffffff", port),
        ] {
            let mut record = journal.read(&json!(id)).unwrap();
            record["creator"]["target"]["port"] = json!(port);
            record["disposition"]["target"]["port"] = json!(port);
            atomic_json(
                &store
                    .home()
                    .join("target-dispositions")
                    .join(format!("{id}.json")),
                &record,
            )
            .unwrap();
            let child = record["creator"]["sessionId"].as_str().unwrap().to_owned();
            let saved = record["creator"].clone();
            store
                .update(&child, |current| {
                    Ok(Some(
                        json!({"browser":crate::sessions::merge_object(&current["browser"],&json!({"runtime":crate::sessions::merge_object(&current["browser"]["runtime"],&json!({"ownedRecoveryTarget":{"creator":saved}}))}))}),
                    ))
                })
                .unwrap();
        }
        store
            .update(&parent, |_| {
                Ok(Some(json!({"status":"error","errorMessage":"PUBLIC parent error",
                    "browser":{"consultation":{"attempts":[{"childId":first},{"childId":second}]}}})))
            })
            .unwrap();
        let requests = Arc::new(Mutex::new(vec![]));
        let seen = requests.clone();
        let mut server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            serve_failed(
                peer,
                false,
                "page",
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":false,"submission":null,"inspection":null}),
                seen,
            )
            .await;
        });
        close_failed_consultation(&store, &parent).await;
        // Without per-browser handling nothing connects; fail instead of waiting forever.
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut server).await;
        server.abort();
        let record = journal.read(&creator["allocationId"]).unwrap();
        assert_eq!(record["disposition"]["reason"], "failed-run-closed");
        assert_eq!(
            closes(&requests.lock().unwrap()),
            [&json!("PUBLIC-failed-target")]
        );
        let unreachable = journal
            .read(&json!("00000000-0000-4000-8000-000000000001"))
            .unwrap();
        assert_eq!(unreachable["disposition"]["reason"], "commit-missing");
        let parent = store.stored_for_update(&parent).unwrap();
        assert_eq!(parent["errorMessage"], "PUBLIC parent error");
        // The open tab's real error is kept with the consultation.
        let warning = parent["failedTabCleanupWarning"]["error"].as_str().unwrap();
        // The transport error itself varies: a refusal, or a timeout where the OS retries.
        assert!(
            warning.contains(&format!(
                "127.0.0.1:{gone_port}/devtools/browser/PUBLIC-gone"
            )),
            "{warning}"
        );
        assert!(parent["failedTabCleanupWarning"]["checkedAt"].is_string());
    }
    #[tokio::test]
    async fn a_grok_completion_closes_the_failed_chatgpt_attempts_tab() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let parent = session(&store, home.path(), "PUBLIC Grok consultation");
        let (chatgpt, creator) = failed_attempt(
            &store,
            home.path(),
            &parent,
            &format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-live"),
            "ffffffff-ffff-4fff-8fff-ffffffffffff",
        );
        let journal = TargetJournal::open(&store).unwrap();
        let mut record = journal.read(&creator["allocationId"]).unwrap();
        record["creator"]["target"]["port"] = json!(port);
        record["disposition"]["target"]["port"] = json!(port);
        atomic_json(
            &store
                .home()
                .join("target-dispositions")
                .join("ffffffff-ffff-4fff-8fff-ffffffffffff.json"),
            &record,
        )
        .unwrap();
        let saved = record["creator"].clone();
        store
            .update(&chatgpt, |current| {
                Ok(Some(
                    json!({"browser":crate::sessions::merge_object(&current["browser"],&json!({"runtime":crate::sessions::merge_object(&current["browser"]["runtime"],&json!({"ownedRecoveryTarget":{"creator":saved}}))}))}),
                ))
            })
            .unwrap();
        let grok = session(&store, home.path(), "PUBLIC Grok attempt");
        store
            .update(&grok, |_| Ok(Some(json!({"status":"completed"}))))
            .unwrap();
        store
            .update(&parent, |_| {
                Ok(Some(json!({"status":"completed",
                    "browser":{"consultation":{"attempts":[{"childId":chatgpt},{"childId":grok}]}}})))
            })
            .unwrap();
        let requests = Arc::new(Mutex::new(vec![]));
        let seen = requests.clone();
        let mut server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            serve_failed(
                peer,
                false,
                "page",
                json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":false,"submission":null,"inspection":null}),
                seen,
            )
            .await;
        });
        close_failed_consultation(&store, &parent).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut server).await;
        server.abort();
        let record = journal.read(&creator["allocationId"]).unwrap();
        assert_eq!(record["disposition"]["reason"], "failed-run-closed");
        assert_eq!(
            closes(&requests.lock().unwrap()),
            [&json!("PUBLIC-failed-target")]
        );
        let parent = store.stored_for_update(&parent).unwrap();
        assert_eq!(parent["status"], "completed");
        assert!(parent["failedTabCleanupWarning"].is_null());
    }

    /// S6 measurement: `ALCUIN_SWEEP_RECORDS=1200 cargo test --lib failed_sweep_mixed_journal -- --nocapture`.
    #[tokio::test]
    async fn failed_sweep_mixed_journal_closes_only_failed_owned_pages() {
        let records = std::env::var("ALCUIN_SWEEP_RECORDS").map_or(100, |n| n.parse().unwrap());
        let (candidates, pages, errors) = exercise_failed_sweep_journal(records).await;

        // One failed owned record in each hundred, plus the template's.
        let failed = records / 100 + 1;
        assert_eq!(candidates, [failed, failed]);
        assert_eq!(pages, ["PUBLIC-user-page"]);
        assert!(errors.is_empty(), "{errors:?}");
    }

    async fn exercise_failed_sweep_journal(
        record_count: usize,
    ) -> ([usize; 2], Vec<String>, Vec<String>) {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let journal = TargetJournal::open(&store).unwrap();
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC-browser".into(),
        };
        let parent = session(&store, home.path(), "PUBLIC failed consultation");
        let (template_child, template) = failed_attempt(
            &store,
            home.path(),
            &parent,
            &endpoint.browser_ws_endpoint,
            &Uuid::new_v4().to_string(),
        );
        let base = journal.read(&template["allocationId"]).unwrap();
        let directory = store.home().join("target-dispositions");
        let mut children = vec![json!({"childId":template_child})];
        let mut targets = vec!["PUBLIC-failed-target".to_owned()];
        let started = Instant::now();
        for index in 0..record_count {
            let allocation = Uuid::new_v4().to_string();
            let mut record = base.clone();
            record["creator"]["allocationId"] = json!(allocation);
            record["disposition"]["allocationId"] = json!(allocation);
            record["creator"]["controllerPid"] = json!(u32::MAX);
            record["nativeOwnerIdentity"]["pid"] = json!(u32::MAX);
            let target = format!("PUBLIC-target-{index}");
            record["creator"]["target"]["targetId"] = json!(target);
            match index % 100 {
                0..50 => record["disposition"]["decision"] = json!("retired"),
                50..75 => record["commit"] = json!({"version":1,"kind":"native"}),
                75..96 => record["creator"]["target"]["port"] = json!(9333),
                96..99 => record["creator"]["sessionId"] = json!("public-pruned-session"),
                _ => {
                    let (child, creator) = failed_attempt(
                        &store,
                        home.path(),
                        &parent,
                        &endpoint.browser_ws_endpoint,
                        &allocation,
                    );
                    record["creator"]["sessionId"] = json!(child);
                    record["creator"]["claimId"] = creator["target"]["claimId"].clone();
                    children.push(json!({"childId":child}));
                    targets.push(target.clone());
                    let saved = record["creator"].clone();
                    store
                        .update(&child, |current| {
                            Ok(Some(json!({"browser":crate::sessions::merge_object(&current["browser"],&json!({"runtime":crate::sessions::merge_object(&current["browser"]["runtime"],&json!({"ownedRecoveryTarget":{"creator":saved}}))}))})))
                        })
                        .unwrap();
                }
            }
            atomic_json(&directory.join(format!("{allocation}.json")), &record).unwrap();
        }
        eprintln!("built {record_count} records in {:?}", started.elapsed());
        store
            .update(&parent, |_| {
                Ok(Some(
                    json!({"status":"error","browser":{"consultation":{"attempts":children}}}),
                ))
            })
            .unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let scan = Instant::now();
        let records = failed_records(&store, &journal, None, far).unwrap();
        let backstop = failed_candidates(&store, &records, Some(&endpoint), None, far);
        eprintln!(
            "backstop candidate scan: {:?} for {} candidates",
            scan.elapsed(),
            backstop.len()
        );
        let scan = Instant::now();
        let records = failed_records(&store, &journal, Some(&parent), far).unwrap();
        let scoped = failed_candidates(&store, &records, None, Some(&parent), far);
        eprintln!(
            "consultation lookup: {:?} for {} candidates",
            scan.elapsed(),
            scoped.len()
        );
        let (client, server) = tokio::io::duplex(262144);
        let cdp = Cdp::from_socket(
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            Duration::from_secs(1),
        );
        let peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let mut pages = targets;
        pages.push("PUBLIC-user-page".into());
        let worker = tokio::spawn(serve_pages(peer, pages, Arc::default()));
        let mut errors = vec![];
        let sweep = Instant::now();
        let closed = close_failed_targets(
            &store,
            &cdp,
            &endpoint,
            None,
            Instant::now() + FAILED_SWEEP_BUDGET,
            &mut errors,
        )
        .await
        .unwrap();
        eprintln!(
            "backstop sweep: {:?}, closed {}",
            sweep.elapsed(),
            closed.len()
        );
        let sweep = Instant::now();
        let closed = close_failed_targets(
            &store,
            &cdp,
            &endpoint,
            Some(&parent),
            Instant::now() + FAILED_SWEEP_BUDGET,
            &mut errors,
        )
        .await
        .unwrap();
        eprintln!(
            "consultation cleanup after backstop: {:?}, closed {}",
            sweep.elapsed(),
            closed.len()
        );
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        (
            [backstop.len(), scoped.len()],
            worker.await.unwrap(),
            errors,
        )
    }
    /// Fake browser listing `pages`; it never answers attachment to a page named `*stall*`.
    /// Returns the pages left open.
    async fn serve_pages<S>(
        mut peer: WebSocketStream<S>,
        mut pages: Vec<String>,
        seen: Arc<Mutex<Vec<Value>>>,
    ) -> Vec<String>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        while let Some(Ok(Message::Text(text))) = peer.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            seen.lock().unwrap().push(request.clone());
            let result = match request["method"].as_str().unwrap() {
                "Target.getTargets" => {
                    json!({"targetInfos":pages.iter().map(|id| json!({"targetId":id,"type":"page"})).collect::<Vec<_>>()})
                }
                "Target.attachToTarget" => {
                    if request["params"]["targetId"]
                        .as_str()
                        .is_some_and(|id| id.contains("stall"))
                    {
                        continue;
                    }
                    json!({"sessionId":"PUBLIC-attachment"})
                }
                "Runtime.evaluate" => {
                    json!({"result":{"value":json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":false,"submission":null,"inspection":null})}})
                }
                method => {
                    assert_eq!(
                        method, "Target.closeTarget",
                        "Unexpected failed-run cleanup command {method}"
                    );
                    pages.retain(|id| *id != request["params"]["targetId"]);
                    json!({"success":true})
                }
            };
            peer.send(Message::Text(
                json!({"id":request["id"],"result":result})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        }
        pages
    }
    async fn fake_browser(
        pages: Vec<String>,
    ) -> (
        Cdp,
        tokio::task::JoinHandle<Vec<String>>,
        Arc<Mutex<Vec<Value>>>,
    ) {
        let (client, server) = tokio::io::duplex(262144);
        let cdp = Cdp::from_socket(
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            Duration::from_secs(1),
        );
        let peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let seen = Arc::new(Mutex::new(vec![]));
        let worker = tokio::spawn(serve_pages(peer, pages, seen.clone()));
        (cdp, worker, seen)
    }
    #[tokio::test]
    async fn failed_consultation_cleanup_bounds_a_browser_that_never_completes_its_handshake() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_port = silent.local_addr().unwrap().port();
        // Accepts TCP and never answers the WebSocket upgrade, until the test stops it.
        let stop = CancellationToken::new();
        let accepting = stop.clone();
        let held = tokio::spawn(async move {
            let mut sockets = vec![];
            while let Some(Ok((socket, _))) = accepting.run_until_cancelled(silent.accept()).await {
                sockets.push(socket);
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let parent = session(&store, home.path(), "PUBLIC failed consultation");
        let journal = TargetJournal::open(&store).unwrap();
        let mut children = vec![];
        let mut healthy = Value::Null;
        for (allocation, port, ws) in [
            (
                "00000000-0000-4000-8000-000000000001",
                silent_port,
                format!("ws://127.0.0.1:{silent_port}/devtools/browser/PUBLIC-silent"),
            ),
            (
                "ffffffff-ffff-4fff-8fff-ffffffffffff",
                port,
                format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-live"),
            ),
        ] {
            let (child, _) = failed_attempt(&store, home.path(), &parent, &ws, allocation);
            let mut record = journal.read(&json!(allocation)).unwrap();
            record["creator"]["target"]["port"] = json!(port);
            record["disposition"]["target"]["port"] = json!(port);
            atomic_json(
                &store
                    .home()
                    .join("target-dispositions")
                    .join(format!("{allocation}.json")),
                &record,
            )
            .unwrap();
            let saved = record["creator"].clone();
            store
                .update(&child, |current| {
                    Ok(Some(
                        json!({"browser":crate::sessions::merge_object(&current["browser"],&json!({"runtime":crate::sessions::merge_object(&current["browser"]["runtime"],&json!({"ownedRecoveryTarget":{"creator":saved}}))}))}),
                    ))
                })
                .unwrap();
            children.push(json!({"childId":child}));
            healthy = record["creator"].clone();
        }
        store
            .update(&parent, |_| {
                Ok(Some(
                    json!({"status":"error","errorMessage":"PUBLIC parent error",
                    "browser":{"consultation":{"attempts":children}}}),
                ))
            })
            .unwrap();
        let requests = Arc::new(Mutex::new(vec![]));
        let seen = requests.clone();
        let mut server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            serve_pages(
                peer,
                vec!["PUBLIC-failed-target".into(), "PUBLIC-user-page".into()],
                seen,
            )
            .await;
        });
        close_failed_consultation(&store, &parent).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut server).await;
        server.abort();
        stop.cancel();
        held.await.unwrap();
        let record = journal.read(&healthy["allocationId"]).unwrap();
        assert_eq!(record["disposition"]["reason"], "failed-run-closed");
        assert_eq!(
            closes(&requests.lock().unwrap()),
            [&json!("PUBLIC-failed-target")]
        );
    }
    #[tokio::test]
    async fn backstop_sweep_progress_is_kept_per_browser() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let journal = TargetJournal::open(&store).unwrap();
        let browser = |name: &str| AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: format!("ws://127.0.0.1:9222/devtools/browser/PUBLIC-{name}"),
        };
        let (a, b) = (browser("a"), browser("b"));
        let parent = session(&store, home.path(), "PUBLIC failed consultation");
        let mut children = vec![];
        for (endpoint, allocation, target) in [
            (
                &a,
                "00000000-0000-4000-8000-000000000001",
                "PUBLIC-a-stall-1",
            ),
            (
                &a,
                "00000000-0000-4000-8000-000000000002",
                "PUBLIC-a-stall-2",
            ),
            (
                &a,
                "00000000-0000-4000-8000-000000000003",
                "PUBLIC-a-closable",
            ),
            (&b, "ffffffff-ffff-4fff-8fff-ffffffffffff", "PUBLIC-b-stall"),
        ] {
            let (child, _) = failed_attempt_on(
                &store,
                home.path(),
                &parent,
                &endpoint.browser_ws_endpoint,
                allocation,
                target,
            );
            children.push(json!({"childId":child}));
        }
        store
            .update(&parent, |_| {
                Ok(Some(
                    json!({"status":"error","browser":{"consultation":{"attempts":children}}}),
                ))
            })
            .unwrap();
        let (cdp_a, worker_a, seen_a) = fake_browser(vec![
            "PUBLIC-a-stall-1".into(),
            "PUBLIC-a-stall-2".into(),
            "PUBLIC-a-closable".into(),
            "PUBLIC-user-page".into(),
        ])
        .await;
        let (cdp_b, worker_b, _) =
            fake_browser(vec!["PUBLIC-b-stall".into(), "PUBLIC-user-page".into()]).await;
        let closable = json!("00000000-0000-4000-8000-000000000003");
        // Each pass has time for one stalled record; alternating browsers must not reset A.
        for _ in 0..4 {
            close_failed_targets(
                &store,
                &cdp_a,
                &a,
                None,
                Instant::now() + Duration::from_millis(600),
                &mut vec![],
            )
            .await
            .unwrap();
            if journal.read(&closable).unwrap()["disposition"]["decision"] == "retired" {
                break;
            }
            close_failed_targets(
                &store,
                &cdp_b,
                &b,
                None,
                Instant::now() + Duration::from_millis(600),
                &mut vec![],
            )
            .await
            .unwrap();
        }
        assert_eq!(
            journal.read(&closable).unwrap()["disposition"]["reason"],
            "failed-run-closed"
        );
        assert_eq!(
            closes(&seen_a.lock().unwrap()),
            [&json!("PUBLIC-a-closable")]
        );
        for cdp in [cdp_a, cdp_b] {
            cdp.disconnect_and_wait(Duration::from_secs(1))
                .await
                .unwrap();
        }
        worker_a.await.unwrap();
        worker_b.await.unwrap();
    }
    #[test]
    fn a_harvested_answer_ends_its_tab_retention() {
        let now = jiff::Timestamp::now();
        let at = now - jiff::SignedDuration::from_mins(1);
        let mut session = json!({"dispatch":{"state":"uncertain"},"completedAt":at.to_string(),
            "browser":{"runtime":{"PUBLIC-unrelated":"preserve"}}});
        assert!(kept_for_recovery(&session, now));
        session["browser"]["runtime"]["answerHarvestedAt"] = json!(crate::sessions::timestamp());
        assert!(!kept_for_recovery(&session, now));
        session["browser"]["runtime"]["answerHarvestedAt"] = Value::Null;
        assert!(kept_for_recovery(&session, now));
    }
    #[tokio::test]
    async fn only_answered_runs_left_pending_on_this_browser_are_named() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC-browser".into(),
        };
        let (mut pages, mut named) = (vec![], vec![]);
        for case in [
            "completed",
            "partial",
            "running",
            "error",
            "settled",
            "other-browser",
            "other-port",
            "other-session",
            "other-target",
            "closed",
        ] {
            let id = session(&store, home.path(), "PUBLIC finished run");
            let target = format!("PUBLIC-{case}-target");
            let allocation = Uuid::new_v4().to_string();
            let mut creator = json!({"sessionId":id,"allocationId":allocation,
                "target":{"host":"127.0.0.1","port":9222,"targetId":target,
                    "browserWSEndpoint":endpoint.browser_ws_endpoint}});
            match case {
                "other-browser" => {
                    creator["target"]["browserWSEndpoint"] =
                        json!("ws://127.0.0.1:9222/devtools/browser/PUBLIC-other-browser")
                }
                "other-port" => creator["target"]["port"] = json!(9223),
                "other-session" => creator["sessionId"] = json!("PUBLIC-other-session"),
                "other-target" => creator["target"]["targetId"] = json!("PUBLIC-elsewhere"),
                _ => {}
            }
            let status = if matches!(case, "partial" | "running" | "error") {
                case
            } else {
                "completed"
            };
            store
                .update(&id, |_| {
                    Ok(Some(json!({"status":status,"browser":{"runtime":{
                        "chromeTargetId":target,"targetDispositionPending":case != "settled",
                        "ownedRecoveryTarget":{"creator":creator}}}})))
                })
                .unwrap();
            if case != "closed" {
                pages.push(target);
            }
            if matches!(case, "completed" | "partial") {
                named.push(allocation);
            }
        }
        // An unreadable index entry, and one naming a session whose metadata the store refuses,
        // skip only their own tabs: the tabs listed after them are still named.
        let index = store.home().join("sessions-target-index").join("targets");
        std::fs::create_dir_all(index.join("PUBLIC-gone-session-target")).unwrap();
        std::fs::write(index.join("PUBLIC-gone-session-target/PUBLIC-gone"), b"").unwrap();
        let refused = store.directory("PUBLIC-gone").unwrap();
        std::fs::create_dir_all(&refused).unwrap();
        std::fs::write(refused.join("meta.json"), r#"{"id":"PUBLIC-other"}"#).unwrap();
        std::fs::write(index.join("PUBLIC-unreadable-target"), b"").unwrap();
        pages.insert(0, "PUBLIC-gone-session-target".to_owned());
        pages.insert(0, "PUBLIC-unreadable-target".to_owned());
        let (cdp, worker, _) = fake_browser(pages).await;
        let mut found = open_completed_allocations(
            &store,
            &cdp,
            &endpoint,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        worker.await.unwrap();
        found.sort();
        named.sort();
        assert_eq!(found, named);
    }
    #[tokio::test]
    async fn a_pass_names_no_more_finished_runs_than_its_cap() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC-browser".into(),
        };
        let mut pages = vec![];
        for n in 0..=PENDING_SWEEP_TABS {
            let id = session(&store, home.path(), "PUBLIC finished run");
            let target = format!("PUBLIC-finished-{n}-target");
            let creator = json!({"sessionId":id,"allocationId":Uuid::new_v4().to_string(),
                "target":{"host":"127.0.0.1","port":9222,"targetId":target,
                    "browserWSEndpoint":endpoint.browser_ws_endpoint}});
            store
                .update(&id, |_| {
                    Ok(Some(json!({"status":"completed","browser":{"runtime":{
                        "chromeTargetId":target,"targetDispositionPending":true,
                        "ownedRecoveryTarget":{"creator":creator}}}})))
                })
                .unwrap();
            pages.push(target);
        }
        let (cdp, worker, _) = fake_browser(pages).await;
        let found = open_completed_allocations(
            &store,
            &cdp,
            &endpoint,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        worker.await.unwrap();
        assert_eq!(found.len(), PENDING_SWEEP_TABS);
    }
    #[tokio::test]
    async fn a_harvest_of_a_session_the_store_cannot_read_closes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        // A missing session reads as a placeholder; metadata naming another session does not.
        let dir = store.directory("PUBLIC-unknown").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), r#"{"id":"PUBLIC-other"}"#).unwrap();
        close_harvested(&store, "PUBLIC-unknown", "PUBLIC-failed-target").await;
        assert!(store.stored_for_update("PUBLIC-unknown").is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("meta.json")).unwrap(),
            r#"{"id":"PUBLIC-other"}"#
        );
    }
    /// A failed consultation whose failed attempt (status `status`) sent its prompt a minute
    /// ago, so its tab `PUBLIC-failed-target` is still kept for recovery, on a live local
    /// browser that `listener` serves. Returns the consultation, the attempt and its creator.
    async fn harvested_consultation(
        store: &SessionStore,
        home: &Path,
        status: &str,
    ) -> (String, String, Value, tokio::net::TcpListener) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ws = format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-live");
        let parent = session(store, home, "PUBLIC failed consultation");
        let allocation = Uuid::new_v4().to_string();
        let (child, _) = failed_attempt(store, home, &parent, &ws, &allocation);
        let journal = TargetJournal::open(store).unwrap();
        let mut record = journal.read(&json!(allocation)).unwrap();
        record["creator"]["target"]["port"] = json!(port);
        record["disposition"]["target"]["port"] = json!(port);
        atomic_json(
            &store
                .home()
                .join("target-dispositions")
                .join(format!("{allocation}.json")),
            &record,
        )
        .unwrap();
        let saved = record["creator"].clone();
        let at = jiff::Timestamp::now() - jiff::SignedDuration::from_mins(1);
        store
            .update(&child, |current| {
                Ok(Some(
                    json!({"status":status,"dispatch":{"state":"uncertain"},"completedAt":at.to_string(),
                        "browser":crate::sessions::merge_object(&current["browser"],&json!({"runtime":crate::sessions::merge_object(&current["browser"]["runtime"],&json!({"ownedRecoveryTarget":{"creator":saved}}))}))}),
                ))
            })
            .unwrap();
        store
            .update(&parent, |_| {
                Ok(Some(
                    json!({"status":"error","errorMessage":"PUBLIC parent error",
                    "browser":{"consultation":{"attempts":[{"childId":child}]}}}),
                ))
            })
            .unwrap();
        (parent, child, saved, listener)
    }
    #[tokio::test]
    async fn a_harvest_closes_only_the_failed_run_tab_whose_answer_it_saved() {
        for case in ["error", "cancelled", "running", "other-target"] {
            let home = tempfile::tempdir().unwrap();
            let store = SessionStore::new(home.path().join(".oracle"));
            let status = if case == "other-target" {
                "error"
            } else {
                case
            };
            let (parent, child, creator, listener) =
                harvested_consultation(&store, home.path(), status).await;
            let requests = Arc::new(Mutex::new(vec![]));
            let seen = requests.clone();
            let mut server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let peer = tokio_tungstenite::accept_async(socket).await.unwrap();
                serve_pages(
                    peer,
                    vec!["PUBLIC-failed-target".into(), "PUBLIC-user-page".into()],
                    seen,
                )
                .await;
            });
            // The failed run's tab is inside its 60-minute retention.
            let target = if case == "other-target" {
                "PUBLIC-user-page"
            } else {
                "PUBLIC-failed-target"
            };
            close_harvested(&store, &parent, target).await;
            if tokio::time::timeout(Duration::from_secs(2), &mut server)
                .await
                .is_err()
            {
                server.abort();
            }
            let closed = matches!(case, "error" | "cancelled");
            let child = store.stored_for_update(&child).unwrap();
            assert_eq!(
                child["browser"]["runtime"]["answerHarvestedAt"].is_string(),
                closed,
                "{case}"
            );
            assert_eq!(child["browser"]["runtime"]["PUBLIC-unrelated"], "preserve");
            let record = TargetJournal::open(&store)
                .unwrap()
                .read(&creator["allocationId"])
                .unwrap();
            assert_eq!(
                record["disposition"]["reason"] == "failed-run-closed",
                closed,
                "{case}"
            );
            let failed_target = json!("PUBLIC-failed-target");
            let expected: Vec<&Value> = if closed { vec![&failed_target] } else { vec![] };
            assert_eq!(closes(&requests.lock().unwrap()), expected, "{case}");
        }
    }
    #[tokio::test]
    async fn failed_run_target_stays_open_when_navigated_generating_or_changed_before_close() {
        for case in [
            "navigated-saved-url",
            "navigated-unsaved-temp",
            "generating",
            "toctou-generating",
            "toctou-navigated",
            "matching-saved-url",
        ] {
            let home = tempfile::tempdir().unwrap();
            let store = SessionStore::new(home.path().join(".oracle"));
            let journal = TargetJournal::open(&store).unwrap();
            let endpoint = AttachmentEndpoint {
                host: "127.0.0.1".into(),
                port: 9222,
                browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC-browser".into(),
            };
            let parent = session(&store, home.path(), "PUBLIC failed consultation");
            let allocation = Uuid::new_v4().to_string();
            let (child, _creator) = failed_attempt(
                &store,
                home.path(),
                &parent,
                &endpoint.browser_ws_endpoint,
                &allocation,
            );
            let mut record = journal.read(&json!(allocation)).unwrap();
            record["creator"]["controllerPid"] = json!(u32::MAX);
            record["nativeOwnerIdentity"]["pid"] = json!(u32::MAX);
            atomic_json(
                &store
                    .home()
                    .join("target-dispositions")
                    .join(format!("{allocation}.json")),
                &record,
            )
            .unwrap();
            let saved_creator = record["creator"].clone();
            store
                .update(&parent, |_| {
                    Ok(Some(
                        json!({"status":"error","errorMessage":"PUBLIC parent error",
                            "browser":{"consultation":{"attempts":[{"childId":child}]}}}),
                    ))
                })
                .unwrap();
            let saved_url = match case {
                "navigated-saved-url" | "matching-saved-url" => {
                    Some("https://chatgpt.com/c/public-saved")
                }
                _ => None,
            };
            store
                .update(&child, |current| {
                    let mut runtime = crate::sessions::merge_object(
                        &current["browser"]["runtime"],
                        &json!({"ownedRecoveryTarget":{"creator":saved_creator}}),
                    );
                    let mut browser = crate::sessions::merge_object(
                        &current["browser"],
                        &json!({"runtime":runtime}),
                    );
                    if let Some(url) = saved_url {
                        browser["archive"] = json!({"conversationUrl":url});
                        runtime["tabUrl"] = json!(url);
                        browser["runtime"] = runtime;
                    }
                    Ok(Some(json!({"browser":browser})))
                })
                .unwrap();
            let (client, server) = tokio::io::duplex(262144);
            let cdp = Cdp::from_socket(
                WebSocketStream::from_raw_socket(client, Role::Client, None).await,
                Duration::from_secs(1),
            );
            let mut peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let requests = Arc::new(Mutex::new(vec![]));
            let seen = requests.clone();
            let worker = tokio::spawn(async move {
                let mut pages = vec![
                    "PUBLIC-failed-target".to_owned(),
                    "PUBLIC-user-page".to_owned(),
                ];
                let mut evals = 0usize;
                while let Some(Ok(frame)) = peer.next().await {
                    if !frame.is_text() {
                        break;
                    }
                    let request: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    seen.lock().unwrap().push(request.clone());
                    let result = match request["method"].as_str().unwrap() {
                        "Target.getTargets" => json!({
                            "targetInfos": pages.iter().map(|id| json!({"targetId":id,"type":"page"})).collect::<Vec<_>>()
                        }),
                        "Target.attachToTarget" => json!({"sessionId":"PUBLIC-attachment"}),
                        "Runtime.evaluate" => {
                            evals += 1;
                            let value = match case {
                                "navigated-saved-url" | "navigated-unsaved-temp" => {
                                    json!({"claimed":true,"own":true,"url":"https://chatgpt.com/c/public-user","stopExists":false})
                                }
                                "generating" => {
                                    json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":true})
                                }
                                "toctou-generating" if evals > 1 => {
                                    json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":true})
                                }
                                "toctou-navigated" if evals > 1 => {
                                    json!({"claimed":true,"own":true,"url":"https://chatgpt.com/c/public-user","stopExists":false})
                                }
                                "matching-saved-url" => {
                                    json!({"claimed":true,"own":true,"url":"https://chatgpt.com/c/public-saved","stopExists":false})
                                }
                                _ => {
                                    json!({"claimed":true,"own":true,"url":"https://chatgpt.com/","stopExists":false})
                                }
                            };
                            json!({"result":{"value":value}})
                        }
                        "Target.closeTarget" => {
                            pages.retain(|id| *id != request["params"]["targetId"]);
                            json!({"success":true})
                        }
                        other => panic!("Unexpected failed-run command {other}"),
                    };
                    peer.send(Message::Text(
                        json!({"id":request["id"],"result":result})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                }
                evals
            });
            let (closed, errors) = run_close_failed_targets(&store, &cdp, &endpoint, &parent).await;
            let evals = worker.await.unwrap();
            let record = journal.read(&json!(allocation)).unwrap();
            if case == "matching-saved-url" {
                assert_eq!(evals, 2);
                assert_eq!(closed.len(), 1);
                assert_eq!(record["disposition"]["reason"], "failed-run-closed");
                assert_eq!(
                    closes(&requests.lock().unwrap()),
                    [&json!("PUBLIC-failed-target")]
                );
            } else {
                assert!(closed.is_empty(), "{case}");
                assert!(closes(&requests.lock().unwrap()).is_empty(), "{case}");
                assert_eq!(record["disposition"]["decision"], "retained", "{case}");
                assert_eq!(errors.len(), 1, "{case}: {errors:?}");
                if matches!(case, "toctou-generating" | "toctou-navigated") {
                    assert_eq!(evals, 2, "{case}");
                    // The last-page lock released cleanly once revalidation inside the lock failed.
                    let key = sha256(b"loopback\n9222");
                    assert!(
                        !store
                            .home()
                            .join("target-dispositions")
                            .join(format!("last-page-{key}.lock"))
                            .exists()
                    );
                } else {
                    assert_eq!(evals, 1, "{case}");
                }
            }
        }
    }
    #[tokio::test]
    async fn open_completed_allocations_caps_session_fanout_and_stops_on_expired_deadline() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC-browser".into(),
        };
        let target = "PUBLIC-fanout-target";
        for _ in 0..(PENDING_SWEEP_TABS + 3) {
            let id = session(&store, home.path(), "PUBLIC fanout run");
            let creator = json!({"sessionId":id,"allocationId":Uuid::new_v4().to_string(),
                "target":{"host":"127.0.0.1","port":9222,"targetId":target,
                    "browserWSEndpoint":endpoint.browser_ws_endpoint}});
            store
                .update(&id, |_| {
                    Ok(Some(json!({"status":"completed","browser":{"runtime":{
                        "chromeTargetId":target,"targetDispositionPending":true,
                        "ownedRecoveryTarget":{"creator":creator}}}})))
                })
                .unwrap();
        }
        let (cdp, worker, seen) = fake_browser(vec![target.into()]).await;
        let found = open_completed_allocations(
            &store,
            &cdp,
            &endpoint,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(found.len(), PENDING_SWEEP_TABS);

        let before_expired = seen.lock().unwrap().len();
        let expired = open_completed_allocations(
            &store,
            &cdp,
            &endpoint,
            Instant::now() - Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert!(expired.is_empty());
        assert_eq!(seen.lock().unwrap().len(), before_expired);

        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn failed_grok_and_gemini_tabs_close_only_when_idle_on_provider_and_on_harvest() {
        use crate::browser_attempt::Provider;
        for provider in [Provider::Grok, Provider::Gemini] {
            let base_url = match provider {
                Provider::Grok => "https://grok.com/",
                Provider::Gemini => "https://gemini.google.com/u/1/app",
                Provider::Chatgpt => unreachable!(),
            };
            for case in [
                "idle",
                "idle-pre-deliver",
                "generating",
                "navigated",
                "harvest",
                "invalid-provider",
            ] {
                let home = tempfile::tempdir().unwrap();
                let store = SessionStore::new(home.path().join(".oracle"));
                let journal = TargetJournal::open(&store).unwrap();
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let ws = format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-live");
                let endpoint = AttachmentEndpoint {
                    host: "127.0.0.1".into(),
                    port,
                    browser_ws_endpoint: ws.clone(),
                };
                let parent = session(&store, home.path(), "PUBLIC alternate failed consultation");
                let allocation = Uuid::new_v4().to_string();
                let (child, _) = failed_attempt(&store, home.path(), &parent, &ws, &allocation);
                let mut record = journal.read(&json!(allocation)).unwrap();
                record["creator"]["target"]["port"] = json!(port);
                record["disposition"]["target"]["port"] = json!(port);
                if case != "harvest" {
                    record["creator"]["controllerPid"] = json!(u32::MAX);
                    record["nativeOwnerIdentity"]["pid"] = json!(u32::MAX);
                }
                atomic_json(
                    &store
                        .home()
                        .join("target-dispositions")
                        .join(format!("{allocation}.json")),
                    &record,
                )
                .unwrap();
                let saved_creator = record["creator"].clone();
                let at = jiff::Timestamp::now() - jiff::SignedDuration::from_mins(1);
                store
                    .update(&child, |current| {
                        let mut runtime = crate::sessions::merge_object(
                            &current["browser"]["runtime"],
                            &json!({"ownedRecoveryTarget":{"creator":saved_creator}}),
                        );
                        if case != "idle-pre-deliver" {
                            runtime["provider"] = json!(if case == "invalid-provider" {
                                "claude"
                            } else {
                                provider.id()
                            });
                            runtime["tabUrl"] = json!(if provider == Provider::Grok {
                                "https://grok.com/"
                            } else {
                                crate::browser_gemini::URL
                            });
                        }
                        let mut patch = json!({
                            "browser": {
                                "attempt": {"parentId": parent, "provider": provider.id()},
                                "runtime": runtime
                            }
                        });
                        if provider == Provider::Grok && case != "idle-pre-deliver" {
                            patch["browser"]["provider"] = json!("grok");
                        }
                        if case == "harvest" {
                            patch["dispatch"] = json!({"state":"uncertain"});
                            patch["completedAt"] = json!(at.to_string());
                        }
                        Ok(Some(patch))
                    })
                    .unwrap();
                store
                    .update(&parent, |_| {
                        Ok(Some(json!({
                            "status": "error",
                            "errorMessage": "PUBLIC parent error",
                            "browser": {"consultation": {"attempts": [{"childId": child}]}}
                        })))
                    })
                    .unwrap();

                let observed_url = match (provider, case) {
                    (Provider::Grok, "navigated") => "https://example.invalid/",
                    (Provider::Grok, "idle-pre-deliver") => "about:blank",
                    (Provider::Gemini, "navigated") => "https://gemini.google.com/app/user-chat",
                    _ => base_url,
                };
                let claim = json!({
                    "claimed": true,
                    "own": true,
                    "url": observed_url,
                    "stopExists": case == "generating",
                    "submission": null,
                    "inspection": null
                });
                let requests = Arc::new(Mutex::new(vec![]));
                let seen = requests.clone();
                if case == "harvest" {
                    let server = tokio::spawn(async move {
                        let (socket, _) = listener.accept().await.unwrap();
                        let peer = tokio_tungstenite::accept_async(socket).await.unwrap();
                        serve_failed(peer, false, "page", claim, seen).await;
                    });
                    close_harvested(&store, &parent, "PUBLIC-failed-target").await;
                    tokio::time::timeout(Duration::from_secs(2), server)
                        .await
                        .unwrap()
                        .unwrap();
                } else {
                    drop(listener);
                    let (client, server) = tokio::io::duplex(262144);
                    let cdp = Cdp::from_socket(
                        WebSocketStream::from_raw_socket(client, Role::Client, None).await,
                        Duration::from_secs(1),
                    );
                    let peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
                    let worker = tokio::spawn(serve_failed(peer, false, "page", claim, seen));
                    let (_, errors) =
                        run_close_failed_targets(&store, &cdp, &endpoint, &parent).await;
                    worker.await.unwrap();
                    assert_eq!(
                        errors.is_empty(),
                        !matches!(case, "generating" | "navigated" | "invalid-provider"),
                        "{provider:?}/{case}: {errors:?}"
                    );
                }

                let requests = requests.lock().unwrap();
                if case != "invalid-provider" {
                    let eval_expr = requests
                        .iter()
                        .find(|req| req["method"] == "Runtime.evaluate")
                        .and_then(|req| req["params"]["expression"].as_str())
                        .unwrap();
                    match provider {
                        Provider::Grok => {
                            assert!(eval_expr.contains("button[aria-label*=\"Stop\" i]"));
                        }
                        Provider::Gemini => {
                            assert!(eval_expr.contains("button,[role=\"button\"]"));
                        }
                        Provider::Chatgpt => unreachable!(),
                    }
                }
                let should_close = matches!(case, "idle" | "idle-pre-deliver" | "harvest");
                let record = journal.read(&json!(allocation)).unwrap();
                assert_eq!(
                    record["disposition"]["reason"] == "failed-run-closed",
                    should_close,
                    "{provider:?}/{case}"
                );
                assert_eq!(
                    closes(&requests).len(),
                    usize::from(should_close),
                    "{provider:?}/{case}"
                );
            }
        }
    }

    #[tokio::test]
    async fn failed_grok_tab_with_changed_conversation_and_unchanged_claim_stays_open() {
        for (saved_url, live_url, expected_close) in [
            ("https://grok.com/", "https://grok.com/c/private-1", false),
            (
                "https://grok.com/c/private-1",
                "https://grok.com/c/private-2",
                false,
            ),
            (
                "https://grok.com/c/private-1",
                "https://grok.com/c/private-1",
                true,
            ),
        ] {
            let home = tempfile::tempdir().unwrap();
            let store = SessionStore::new(home.path().join(".oracle"));
            let journal = TargetJournal::open(&store).unwrap();
            let ws = "ws://127.0.0.1:9222/devtools/browser/PUBLIC-live".to_owned();
            let endpoint = AttachmentEndpoint {
                host: "127.0.0.1".into(),
                port: 9222,
                browser_ws_endpoint: ws.clone(),
            };
            let parent = session(&store, home.path(), "PUBLIC grok conversation consultation");
            let allocation = Uuid::new_v4().to_string();
            let (child, _) = failed_attempt(&store, home.path(), &parent, &ws, &allocation);
            let mut record = journal.read(&json!(allocation)).unwrap();
            record["creator"]["controllerPid"] = json!(u32::MAX);
            record["nativeOwnerIdentity"]["pid"] = json!(u32::MAX);
            atomic_json(
                &store
                    .home()
                    .join("target-dispositions")
                    .join(format!("{allocation}.json")),
                &record,
            )
            .unwrap();
            let saved_creator = record["creator"].clone();
            store
                .update(&child, |current| {
                    let mut runtime = crate::sessions::merge_object(
                        &current["browser"]["runtime"],
                        &json!({"ownedRecoveryTarget":{"creator":saved_creator}}),
                    );
                    runtime["provider"] = json!("grok");
                    runtime["tabUrl"] = json!(saved_url);
                    Ok(Some(json!({
                        "browser": {
                            "provider": "grok",
                            "attempt": {"parentId": parent, "provider": "grok"},
                            "runtime": runtime
                        }
                    })))
                })
                .unwrap();
            store
                .update(&parent, |_| {
                    Ok(Some(json!({
                        "status": "error",
                        "errorMessage": "PUBLIC parent error",
                        "browser": {"consultation": {"attempts": [{"childId": child}]}}
                    })))
                })
                .unwrap();
            let claim = json!({
                "claimed": true,
                "own": true,
                "url": live_url,
                "stopExists": false,
                "submission": null,
                "inspection": null
            });
            let requests = Arc::new(Mutex::new(vec![]));
            let (client, server) = tokio::io::duplex(262144);
            let cdp = Cdp::from_socket(
                WebSocketStream::from_raw_socket(client, Role::Client, None).await,
                Duration::from_secs(1),
            );
            let peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let worker = tokio::spawn(serve_failed(peer, false, "page", claim, requests.clone()));
            let (_, errors) = run_close_failed_targets(&store, &cdp, &endpoint, &parent).await;
            worker.await.unwrap();
            let requests = requests.lock().unwrap();
            assert_eq!(
                errors.is_empty(),
                expected_close,
                "{saved_url} -> {live_url}: {errors:?}"
            );
            assert_eq!(
                closes(&requests).len(),
                usize::from(expected_close),
                "{saved_url} -> {live_url}"
            );
            let updated = journal.read(&json!(allocation)).unwrap();
            assert_eq!(
                updated["disposition"]["reason"] == "failed-run-closed",
                expected_close,
                "{saved_url} -> {live_url}"
            );
        }
    }

    async fn run_close_failed_targets(
        store: &SessionStore,
        cdp: &Cdp,
        endpoint: &AttachmentEndpoint,
        parent: &str,
    ) -> (Vec<Value>, Vec<String>) {
        let mut errors = vec![];
        let closed = close_failed_targets(
            store,
            cdp,
            endpoint,
            Some(parent),
            Instant::now() + Duration::from_secs(5),
            &mut errors,
        )
        .await
        .unwrap();
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        (closed, errors)
    }

    fn failed_close_fixture() -> (
        tempfile::TempDir,
        SessionStore,
        TargetJournal,
        String,
        Value,
        std::path::PathBuf,
    ) {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let journal = TargetJournal::open(&store).unwrap();
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC-browser".into(),
        };
        let parent = session(&store, home.path(), "PUBLIC failed consultation");
        let allocation = Uuid::new_v4().to_string();
        let (_child, _creator) = failed_attempt(
            &store,
            home.path(),
            &parent,
            &endpoint.browser_ws_endpoint,
            &allocation,
        );
        let record = journal.read(&json!(allocation)).unwrap();
        let key = sha256(b"loopback\n9222");
        let lock_path = store
            .home()
            .join("target-dispositions")
            .join(format!("last-page-{key}.lock"));
        (home, store, journal, allocation, record, lock_path)
    }

    #[tokio::test]
    async fn close_exact_releases_last_page_lock_under_contention_after_spent_deadline() {
        for case in [
            "contended-spent",
            "release-warning",
            "absent-before-lock",
            "already-absent",
            "delayed-close",
        ] {
            let (_home, store, _journal, _allocation, record, lock_path) = failed_close_fixture();
            let lock_for_peer = lock_path.clone();
            let (holder_tx, mut holder_rx) = tokio::sync::mpsc::unbounded_channel();
            let (client, server) = tokio::io::duplex(262144);
            let cdp = Cdp::from_socket(
                WebSocketStream::from_raw_socket(client, Role::Client, None).await,
                Duration::from_secs(2),
            );
            let mut peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let worker = tokio::spawn(async move {
                let mut targets_calls = 0usize;
                let mut closed = false;
                while let Some(Ok(frame)) = peer.next().await {
                    if !frame.is_text() {
                        break;
                    }
                    let request: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    let result = match request["method"].as_str().unwrap() {
                        "Target.getTargets" => {
                            targets_calls += 1;
                            if case == "contended-spent" && targets_calls == 2 {
                                assert!(lock_for_peer.exists());
                                holder_tx
                                    .send(crate::storage::hold_recovery_mutex(
                                        &lock_for_peer,
                                        Duration::from_millis(550),
                                    ))
                                    .unwrap();
                                tokio::time::sleep(Duration::from_millis(260)).await;
                            }
                            let absent_now = closed
                                || case == "absent-before-lock"
                                || (case == "already-absent" && targets_calls >= 2)
                                || (case == "delayed-close" && targets_calls >= 4);
                            let mut rows =
                                vec![json!({"targetId":"PUBLIC-user-page","type":"page"})];
                            if !absent_now {
                                rows.insert(
                                    0,
                                    json!({"targetId":"PUBLIC-failed-target","type":"page"}),
                                );
                            }
                            json!({"targetInfos":rows})
                        }
                        "Target.attachToTarget" => json!({"sessionId":"PUBLIC-attachment"}),
                        "Runtime.evaluate" => json!({"result":{"value":{
                            "claimed":true,"own":true,"url":"https://chatgpt.com/",
                            "stopExists":false,"submission":null,"inspection":null
                        }}}),
                        "Target.closeTarget" => {
                            if case == "release-warning" {
                                let _ = std::fs::remove_file(lock_for_peer.join("owner.json"));
                            }
                            closed = case != "delayed-close";
                            json!({"success":true})
                        }
                        other => panic!("Unexpected command {other}"),
                    };
                    if peer
                        .send(Message::Text(
                            json!({"id":request["id"],"result":result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let deadline = Instant::now()
                + if case == "contended-spent" {
                    Duration::from_millis(300)
                } else {
                    Duration::from_secs(5)
                };
            let result = close_exact(
                &store,
                &cdp,
                &record_endpoint(&record).unwrap(),
                &record,
                crate::browser_attempt::Provider::Chatgpt,
                None,
                deadline,
                true,
            )
            .await;
            match case {
                "contended-spent" => {
                    assert!(result.is_err(), "{result:?}");
                    holder_rx.recv().await.unwrap().join().unwrap();
                    assert!(!lock_path.exists(), "contended last-page lock was stranded");
                }
                "release-warning" => {
                    assert_eq!(result.unwrap(), "failed-run-closed");
                    assert!(lock_path.exists());
                }
                "absent-before-lock" | "already-absent" => {
                    assert_eq!(result.unwrap(), "failed-run-already-absent");
                    assert!(!lock_path.exists());
                }
                _ => {
                    assert_eq!(result.unwrap(), "failed-run-closed");
                    assert!(!lock_path.exists());
                }
            }
            cdp.disconnect_and_wait(Duration::from_secs(1))
                .await
                .unwrap();
            worker.await.unwrap();
        }
    }

    #[tokio::test]
    async fn retire_uncommitted_close_exact_releases_last_page_lock_under_timeout_and_contention() {
        let (_home, store, journal, allocation, record, lock_path) = failed_close_fixture();
        let lock_for_peer = lock_path.clone();
        let (holder_tx, mut holder_rx) = tokio::sync::mpsc::unbounded_channel();
        let (cdp, peer) = crate::cdp::fake::async_peer(Duration::from_secs(2), move |request| {
            let lock_for_peer = lock_for_peer.clone();
            let holder_tx = holder_tx.clone();
            async move {
                match request.method.as_str() {
                    "Target.getTargets" => {
                        if lock_for_peer.exists() {
                            // Hold the recovery mutex across retire_uncommitted's timeout drop, then stall CDP.
                            holder_tx
                                .send(crate::storage::hold_recovery_mutex(
                                    &lock_for_peer,
                                    Duration::from_millis(900),
                                ))
                                .unwrap();
                            tokio::time::sleep(Duration::from_millis(800)).await;
                        }
                        crate::cdp::fake::Reply::Result(json!({"targetInfos":[
                            {"targetId":"PUBLIC-failed-target","type":"page"},
                            {"targetId":"PUBLIC-user-page","type":"page"}
                        ]}))
                    }
                    "Target.attachToTarget" => {
                        crate::cdp::fake::Reply::Result(json!({"sessionId":"PUBLIC-attachment"}))
                    }
                    other => {
                        assert_eq!(other, "Runtime.evaluate");
                        crate::cdp::fake::Reply::value(json!({
                            "claimed":true,"own":true,"url":"https://chatgpt.com/",
                            "stopExists":false,"submission":null,"inspection":null
                        }))
                    }
                }
            }
        })
        .await;
        let deadline = Instant::now() + Duration::from_millis(500);
        let endpoint = record_endpoint(&record).unwrap();
        let (store_ref, cdp_ref, endpoint_ref) = (&store, &cdp, &endpoint);
        let result = journal
            .retire_uncommitted(&record["creator"], deadline, |locked| async move {
                close_exact(
                    store_ref,
                    cdp_ref,
                    endpoint_ref,
                    &locked,
                    crate::browser_attempt::Provider::Chatgpt,
                    None,
                    deadline,
                    true,
                )
                .await
            })
            .await;
        assert!(result.is_err(), "{result:?}");
        holder_rx.recv().await.unwrap().join().unwrap();
        assert!(
            !lock_path.exists(),
            "last-page lock stranded after retire_uncommitted timeout"
        );
        assert!(
            !store
                .home()
                .join("target-dispositions")
                .join(format!("{allocation}.lock"))
                .exists()
        );
        assert_eq!(
            journal.read(&json!(allocation)).unwrap()["disposition"]["decision"],
            "retained"
        );
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        let trace = peer.await.unwrap();
        assert!(trace.iter().all(|request| matches!(
            request["method"].as_str(),
            Some("Target.getTargets" | "Target.attachToTarget" | "Runtime.evaluate")
        )));
    }

    #[tokio::test]
    async fn settle_disposed_browsers_skips_unreadable_records_and_current_endpoints() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let journal = TargetJournal::open(&store).unwrap();
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC-current".into(),
        };
        let missing_session_id = session(&store, home.path(), "PUBLIC missing session");
        let missing_session_creator = journal
            .record_creation(
                &TargetCreation::allocated("PUBLIC-missing-session"),
                &json!({"host":"127.0.0.1","port":9222,"targetId":"PUBLIC-missing-session","claimId":Uuid::new_v4().to_string()}),
                &ProcessIdentity::current().unwrap(),
                Some(&missing_session_id),
                None,
            )
            .unwrap();
        std::fs::write(
            store
                .directory(&missing_session_id)
                .unwrap()
                .join("meta.json"),
            "{corrupt",
        )
        .unwrap();
        let current_id = session(&store, home.path(), "PUBLIC current endpoint");
        let current_creator = journal
            .record_creation(
                &TargetCreation::allocated("PUBLIC-current-endpoint"),
                &json!({"host":"127.0.0.1","port":9222,"targetId":"PUBLIC-current-endpoint","claimId":Uuid::new_v4().to_string()}),
                &ProcessIdentity::current().unwrap(),
                Some(&current_id),
                None,
            )
            .unwrap();
        store
            .update(&current_id, |_| {
                Ok(Some(json!({"browser":{"runtime":{
                    "freshProfileOwner":{"endpoint":{"browserWsEndpoint":endpoint.browser_ws_endpoint}},
                    "persistentBrowserOwner":{"endpoint":{"browserWsEndpoint":endpoint.browser_ws_endpoint}}
                }}})))
            })
            .unwrap();
        let disposed = vec![
            json!({"allocationId": Uuid::new_v4().to_string()}),
            json!({"allocationId": missing_session_creator["allocationId"]}),
            json!({"allocationId": current_creator["allocationId"]}),
        ];
        settle_disposed_browsers(&store, &journal, &endpoint, &disposed, false).await;
        assert_eq!(
            store.require(&current_id).unwrap()["browser"]["runtime"]["freshProfileOwner"]["endpoint"]
                ["browserWsEndpoint"],
            endpoint.browser_ws_endpoint
        );
    }

    fn pending_completed_record(
        store: &SessionStore,
        home: &Path,
        endpoint: &AttachmentEndpoint,
        target: &str,
        alloc: &str,
    ) -> String {
        let journal = TargetJournal::open(store).unwrap();
        let id = session(store, home, "PUBLIC pending run");
        let creator = journal
            .record_creation(
                &TargetCreation::allocated(target),
                &json!({"host":"127.0.0.1","port":endpoint.port,"browserWSEndpoint":endpoint.browser_ws_endpoint,"targetId":target,"claimId":Uuid::new_v4().to_string()}),
                &ProcessIdentity::current().unwrap(),
                Some(&id),
                None,
            )
            .unwrap();
        let output = home.join(format!("{target}.md"));
        std::fs::write(&output, b"**PUBLIC native answer**").unwrap();
        let commit = json!({
            "version": 1,
            "kind": "native",
            "allocationId": creator["allocationId"],
            "claimId": creator["target"]["claimId"],
            "conversationId": "PUBLIC-conversation",
            "output": {"file": output, "bytes": b"**PUBLIC native answer**".len(), "sha256": sha256(b"**PUBLIC native answer**")},
            "userMessageId": "PUBLIC-user",
            "userText": "PUBLIC source",
            "assistantMessageId": "PUBLIC-assistant",
            "committedAt": "PUBLIC commitment"
        });
        journal.commit(&creator, &commit).unwrap();
        journal.finalise(&commit).unwrap();
        let mut record = journal.read(&creator["allocationId"]).unwrap();
        let dispositions = store.home().join("target-dispositions");
        let from = dispositions.join(format!(
            "{}.json",
            creator["allocationId"].as_str().unwrap()
        ));
        std::fs::remove_file(from).unwrap();
        record["creator"]["allocationId"] = json!(alloc);
        record["creator"]["controllerPid"] = json!(u32::MAX);
        record["nativeOwnerIdentity"]["pid"] = json!(u32::MAX);
        record["commit"]["allocationId"] = json!(alloc);
        record["disposition"]["allocationId"] = json!(alloc);
        atomic_json(&dispositions.join(format!("{alloc}.json")), &record).unwrap();
        let saved_creator = record["creator"].clone();
        store
            .update(&id, |_| {
                Ok(Some(json!({"status":"completed","browser":{"runtime":{
                    "chromeTargetId": target,
                    "targetDispositionPending": true,
                    "ownedRecoveryTarget": {"creator": saved_creator}
                }}})))
            })
            .unwrap();
        alloc.to_owned()
    }

    async fn fake_pending_browser(
        pages: Vec<String>,
        stall_targets: Vec<String>,
        error_targets: Vec<String>,
    ) -> (Cdp, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<Value>>>) {
        let (client, server) = tokio::io::duplex(262144);
        let cdp = Cdp::from_socket(
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            Duration::from_secs(1),
        );
        let mut peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let requests = Arc::new(Mutex::new(vec![]));
        let seen = requests.clone();
        let worker = tokio::spawn(async move {
            let mut pages = pages;
            let mut marked = false;
            while let Some(Ok(Message::Text(text))) = peer.next().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                seen.lock().unwrap().push(request.clone());
                let method = request["method"].as_str().unwrap();
                assert!(matches!(
                    method,
                    "Target.getTargets"
                        | "Target.attachToTarget"
                        | "Runtime.evaluate"
                        | "Target.closeTarget"
                ));
                if method == "Target.attachToTarget" {
                    let target = request["params"]["targetId"].as_str().unwrap();
                    if stall_targets.iter().any(|t| t == target) {
                        continue;
                    }
                    if error_targets.iter().any(|t| t == target) {
                        peer.send(Message::Text(
                            json!({"id":request["id"],"error":{"message":"PUBLIC-attach-busy"}})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        continue;
                    }
                }
                let result = match method {
                    "Target.getTargets" => json!({
                        "targetInfos": pages.iter().map(|id| json!({"targetId":id,"type":"page"})).collect::<Vec<_>>()
                    }),
                    "Target.attachToTarget" => json!({"sessionId":"PUBLIC-attachment"}),
                    "Runtime.evaluate" => {
                        let source = request["params"]["expression"].as_str().unwrap();
                        let value = if source.contains("alcuin-dom:pending-retirement") {
                            json!(if marked { "marked" } else { "unmarked" })
                        } else if source.contains("alcuin-dom:disposition-retire") {
                            marked = true;
                            json!(true)
                        } else if source.contains("alcuin-dom:disposition-copy") {
                            json!({"success":true,"markdown":"**PUBLIC native answer**"})
                        } else {
                            json!({
                                "conversationId":"PUBLIC-conversation","origin":"https://chatgpt.com",
                                "lastUserMessageId":"PUBLIC-user","lastUserText":"PUBLIC source",
                                "lastAssistantMessageId":"PUBLIC-assistant","lastAssistantTurnId":"PUBLIC-turn",
                                "assistantFollowsLatestUser":true,"stopExists":false,"strongThinkingActive":false,
                                "completionVisible":true,"text":"PUBLIC native answer"
                            })
                        };
                        json!({"result":{"value":value}})
                    }
                    _ => {
                        pages.retain(|id| *id != request["params"]["targetId"]);
                        json!({"success":true})
                    }
                };
                peer.send(Message::Text(
                    json!({"id":request["id"],"result":result})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }
        });
        (cdp, worker, requests)
    }

    #[tokio::test]
    async fn named_reconciliation_does_not_starve_later_pending_tabs_behind_a_stalled_tab() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let journal = TargetJournal::open(&store).unwrap();
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC-browser".into(),
        };
        let allocs = [
            pending_completed_record(
                &store,
                home.path(),
                &endpoint,
                "PUBLIC-pending-stall",
                "00000000-0000-4000-8000-000000000001",
            ),
            pending_completed_record(
                &store,
                home.path(),
                &endpoint,
                "PUBLIC-pending-healthy",
                "00000000-0000-4000-8000-000000000002",
            ),
        ];
        let (cdp, worker, requests) = fake_pending_browser(
            vec![
                "PUBLIC-pending-stall".into(),
                "PUBLIC-pending-healthy".into(),
                "PUBLIC-user-page".into(),
            ],
            vec!["PUBLIC-pending-stall".into()],
            vec![],
        )
        .await;

        let started = Instant::now();
        reconcile(&store, &cdp, &endpoint).await.unwrap();
        assert!(started.elapsed() < PENDING_SWEEP_BUDGET);
        assert_eq!(
            journal.read(&json!(allocs[0])).unwrap()["disposition"]["decision"],
            "retained"
        );
        assert_eq!(
            journal.read(&json!(allocs[1])).unwrap()["disposition"]["decision"],
            "retired"
        );
        assert_eq!(
            closes(&requests.lock().unwrap()),
            [&json!("PUBLIC-pending-healthy")]
        );
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn named_reconciliation_progress_is_kept_per_browser() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let journal = TargetJournal::open(&store).unwrap();
        let browser = |name: &str, port: u16| AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port,
            browser_ws_endpoint: format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-{name}"),
        };
        let (a, b) = (browser("a", 9222), browser("b", 9223));
        let a1 = pending_completed_record(
            &store,
            home.path(),
            &a,
            "PUBLIC-a-stall-1",
            "00000000-0000-4000-8000-000000000001",
        );
        let a2 = pending_completed_record(
            &store,
            home.path(),
            &a,
            "PUBLIC-a-stall-2",
            "00000000-0000-4000-8000-000000000002",
        );
        let a3 = pending_completed_record(
            &store,
            home.path(),
            &a,
            "PUBLIC-a-stall-3",
            "00000000-0000-4000-8000-000000000003",
        );
        let a4 = pending_completed_record(
            &store,
            home.path(),
            &a,
            "PUBLIC-a-closable",
            "00000000-0000-4000-8000-000000000004",
        );
        let _b1 = pending_completed_record(
            &store,
            home.path(),
            &b,
            "PUBLIC-b-busy",
            "ffffffff-ffff-4fff-8fff-ffffffffffff",
        );
        let (cdp_a, worker_a, seen_a) = fake_pending_browser(
            vec![
                "PUBLIC-a-stall-1".into(),
                "PUBLIC-a-stall-2".into(),
                "PUBLIC-a-stall-3".into(),
                "PUBLIC-a-closable".into(),
                "PUBLIC-user-page".into(),
            ],
            vec![
                "PUBLIC-a-stall-1".into(),
                "PUBLIC-a-stall-2".into(),
                "PUBLIC-a-stall-3".into(),
            ],
            vec![],
        )
        .await;
        let (cdp_b, worker_b, _) = fake_pending_browser(
            vec!["PUBLIC-b-busy".into(), "PUBLIC-user-page".into()],
            vec![],
            vec!["PUBLIC-b-busy".into()],
        )
        .await;

        // Pass 1 on A spends the 5 s named sweep across the first 3 stalled tabs before reaching a4.
        reconcile(&store, &cdp_a, &a).await.unwrap();
        assert_eq!(
            journal.read(&json!(a4)).unwrap()["disposition"]["decision"],
            "pending"
        );
        // Sweeping B must keep its own cursor rather than resetting A behind its stalled tabs.
        reconcile(&store, &cdp_b, &b).await.unwrap();
        reconcile(&store, &cdp_a, &a).await.unwrap();
        assert_eq!(
            journal.read(&json!(a4)).unwrap()["disposition"]["decision"],
            "retired"
        );
        for id in [&a1, &a2, &a3] {
            assert_eq!(
                journal.read(&json!(id)).unwrap()["disposition"]["decision"],
                "retained"
            );
        }
        assert_eq!(
            closes(&seen_a.lock().unwrap()),
            [&json!("PUBLIC-a-closable")]
        );
        for cdp in [cdp_a, cdp_b] {
            cdp.disconnect_and_wait(Duration::from_secs(1))
                .await
                .unwrap();
        }
        worker_a.await.unwrap();
        worker_b.await.unwrap();
    }
    #[tokio::test]
    async fn retirement_falls_back_to_the_live_text_when_markdown_capture_is_unavailable() {
        let (record, requests) = fixture(true, false, Fault::CopyUnavailable).await;
        assert_eq!(record["disposition"]["decision"], "retired");
        assert_eq!(record["disposition"]["absence"], "confirmed-absent");
        assert_eq!(closes(&requests), [&json!("PUBLIC-native-target")]);
    }
    #[tokio::test]
    async fn an_unreadable_consultation_keeps_its_tabs_and_records_no_warning() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let id = session(&store, home.path(), "PUBLIC unreadable consultation");
        let meta = store.directory(&id).unwrap().join("meta.json");
        atomic_json(&meta, &json!({"id":id})).unwrap();
        let before = std::fs::read(&meta).unwrap();
        let mut errors = vec![];
        close_failed_consultation_tabs(&store, &id, &mut errors).await;
        assert_eq!(
            errors,
            [format!(
                "Failed run's tabs remain open: Invalid stored metadata for session {id}."
            )]
        );
        close_failed_consultation(&store, &id).await;
        assert_eq!(std::fs::read(&meta).unwrap(), before);
    }
    #[tokio::test]
    async fn consultation_cleanup_visits_each_browser_once_and_reports_an_unusable_socket() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let parent = session(&store, home.path(), "PUBLIC failed consultation");
        let journal = TargetJournal::open(&store).unwrap();
        let allocation = "00000000-0000-4000-8000-000000000001";
        let (child, _) = failed_attempt(
            &store,
            home.path(),
            &parent,
            &format!("ws://127.0.0.1:{port}/devtools/browser/PUBLIC-live"),
            allocation,
        );
        let mut record = journal.read(&json!(allocation)).unwrap();
        record["creator"]["target"]["port"] = json!(port);
        record["disposition"]["target"]["port"] = json!(port);
        atomic_json(
            &store
                .home()
                .join("target-dispositions")
                .join(format!("{allocation}.json")),
            &record,
        )
        .unwrap();
        let saved = record["creator"].clone();
        store
            .update(&child, |current| {
                Ok(Some(
                    json!({"browser":crate::sessions::merge_object(&current["browser"],&json!({"runtime":crate::sessions::merge_object(&current["browser"]["runtime"],&json!({"ownedRecoveryTarget":{"creator":saved}}))}))}),
                ))
            })
            .unwrap();
        // A socket path naming a page rather than a browser yields no endpoint.
        let (unusable, _) = failed_attempt_on(
            &store,
            home.path(),
            &parent,
            "ws://127.0.0.1:9222/devtools/page/PUBLIC-page",
            "ffffffff-ffff-4fff-8fff-ffffffffffff",
            "PUBLIC-unusable-target",
        );
        // An attempt listed twice yields its record twice; the second finds it retired.
        store
            .update(&parent, |_| {
                Ok(Some(json!({"status":"error","errorMessage":"PUBLIC parent error",
                    "browser":{"consultation":{"attempts":[{"childId":child},{"childId":child},{"childId":unusable}]}}})))
            })
            .unwrap();
        let requests = Arc::new(Mutex::new(vec![]));
        let seen = requests.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            serve_pages(
                peer,
                vec!["PUBLIC-failed-target".into(), "PUBLIC-user-page".into()],
                seen,
            )
            .await
        });
        let mut errors = vec![];
        close_failed_consultation_tabs(&store, &parent, &mut errors).await;
        let pages = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].starts_with(
                "Failed run's tab \"PUBLIC-unusable-target\" remains open: CDP endpoint identity is invalid"
            ),
            "{errors:?}"
        );
        assert_eq!(
            journal.read(&json!(allocation)).unwrap()["disposition"]["reason"],
            "failed-run-closed"
        );
        assert_eq!(
            closes(&requests.lock().unwrap()),
            [&json!("PUBLIC-failed-target")]
        );
        assert_eq!(pages, ["PUBLIC-user-page"]);
    }
    #[tokio::test]
    async fn a_busy_sweep_cursor_does_not_stop_the_backstop_closing_a_failed_tab() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 9222,
            browser_ws_endpoint: "ws://127.0.0.1:9222/devtools/browser/PUBLIC-browser".into(),
        };
        let parent = session(&store, home.path(), "PUBLIC failed consultation");
        let (child, _) = failed_attempt(
            &store,
            home.path(),
            &parent,
            &endpoint.browser_ws_endpoint,
            "00000000-0000-4000-8000-000000000001",
        );
        store
            .update(&parent, |_| {
                Ok(Some(
                    json!({"status":"error","errorMessage":"PUBLIC parent error",
                    "browser":{"consultation":{"attempts":[{"childId":child}]}}}),
                ))
            })
            .unwrap();
        let journal = TargetJournal::open(&store).unwrap();
        let held = DirectoryLock::acquire(
            &store
                .home()
                .join("target-dispositions")
                .join("failed-sweep-cursor.lock"),
            Duration::from_secs(1),
        )
        .unwrap();
        let (cdp, worker, seen) = fake_browser(vec![
            "PUBLIC-failed-target".into(),
            "PUBLIC-user-page".into(),
        ])
        .await;
        let mut errors = vec![];
        let closed = close_failed_targets(
            &store,
            &cdp,
            &endpoint,
            None,
            Instant::now() + FAILED_SWEEP_BUDGET,
            &mut errors,
        )
        .await
        .unwrap();
        held.release().unwrap();
        assert_eq!(closed.len(), 1);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            closes(&seen.lock().unwrap()),
            [&json!("PUBLIC-failed-target")]
        );
        assert_eq!(
            journal.failed_sweep_cursor(&endpoint_cursor_key(&endpoint)),
            ""
        );
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(worker.await.unwrap(), ["PUBLIC-user-page"]);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn legacy_leases_block_retirement_only_while_their_process_runs() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let profile = ProfileRegistry::open(&home.path().join("PUBLIC-profile")).unwrap();
        let creator = json!({"target":{"host":"127.0.0.1","port":9222,"targetId":"PUBLIC-target"},
            "lease":{"id":"PUBLIC-own-lease","profileDir":profile.path()}});
        // A legacy lease names only a pid: it has no native process identity.
        let lease = |id: &str, pid: u32, target: &str| json!({"id":id,"pid":pid,"createdAt":"PUBLIC","updatedAt":"PUBLIC","chromeTargetId":target});
        let check = |leases: Vec<Value>| {
            atomic_json(
                &profile.path().join("oracle-tab-leases.json"),
                &json!({"version":1,"leases":leases}),
            )
            .unwrap();
            require_controllers(
                &store,
                &creator,
                Instant::now() + Duration::from_secs(1),
                false,
            )
        };
        check(vec![
            lease(
                "PUBLIC-elsewhere",
                std::process::id(),
                "PUBLIC-other-target",
            ),
            lease("PUBLIC-exited", u32::MAX, "PUBLIC-target"),
        ])
        .unwrap();
        let error = check(vec![lease(
            "PUBLIC-running",
            std::process::id(),
            "PUBLIC-target",
        )])
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Another live or unknown browser lease owns this target"
        );
    }
    #[tokio::test]
    async fn grok_and_research_retirement_need_their_committed_session() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let (cdp, worker, seen) = fake_browser(vec![]).await;
        for kind in ["grok-session", "research-report"] {
            let record = json!({"commit":{"kind":kind,"sessionId":"PUBLIC-missing"}});
            let error = observe(
                &store,
                &record,
                &cdp,
                Some("PUBLIC-marker"),
                Instant::now() + Duration::from_secs(1),
            )
            .await
            .unwrap_err();
            assert_eq!(error.to_string(), "Session \"PUBLIC-missing\" not found.");
        }
        let record = json!({"commit":{"kind":"grok-session","sessionId":"PUBLIC-missing"}});
        let error =
            retirement_marker(&store, &record, &json!({}), "PUBLIC-marker", true).unwrap_err();
        assert_eq!(error.to_string(), "Session \"PUBLIC-missing\" not found.");
        assert!(seen.lock().unwrap().is_empty());
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        assert!(worker.await.unwrap().is_empty());
    }
    #[tokio::test]
    async fn a_record_on_another_socket_is_absent_after_a_restart_and_otherwise_needs_its_browser()
    {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path().join(".oracle"));
        let journal = TargetJournal::open(&store).unwrap();
        // Ports with nothing listening refuse the saved socket and the endpoint lookup.
        let (current_port, other_port) = {
            let a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let b = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            (
                a.local_addr().unwrap().port(),
                b.local_addr().unwrap().port(),
            )
        };
        let endpoint = AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: current_port,
            browser_ws_endpoint: format!(
                "ws://127.0.0.1:{current_port}/devtools/browser/PUBLIC-current"
            ),
        };
        let (cdp, worker, seen) = fake_browser(vec![]).await;
        let restarted = retire(
            &store,
            &journal,
            &cdp,
            &endpoint,
            json!({"creator":{"target":{"host":"127.0.0.1","port":current_port,"targetId":"PUBLIC-target",
                "browserWSEndpoint":format!("ws://127.0.0.1:{current_port}/devtools/browser/PUBLIC-earlier")}}}),
            Instant::now() + Duration::from_secs(2),
            false,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            restarted,
            (
                "confirmed-absent".to_owned(),
                "browser-restarted".to_owned()
            )
        );
        // Without a saved socket the other port's browser is looked up, and it is gone.
        assert!(
            retire(
                &store,
                &journal,
                &cdp,
                &endpoint,
                json!({"creator":{"target":{"host":"127.0.0.1","port":other_port,"targetId":"PUBLIC-target"}}}),
                Instant::now() + Duration::from_secs(2),
                false,
                None,
                &CancellationToken::new(),
            )
            .await
            .is_err()
        );
        assert!(seen.lock().unwrap().is_empty());
        cdp.disconnect_and_wait(Duration::from_secs(1))
            .await
            .unwrap();
        assert!(worker.await.unwrap().is_empty());
    }
    #[tokio::test]
    async fn retirement_helpers_cover_sweep_logs_rollbacks_and_research_report_checks() {
        use crate::cdp::fake::{Reply, peer};

        let mut errors = Vec::new();
        record_failed_sweep_error(&mut errors, Ok(()));
        assert!(errors.is_empty());
        record_failed_sweep_error::<()>(&mut errors, Err(anyhow::anyhow!("tab stuck")));
        assert_eq!(errors.len(), 1);

        log_sweep_disconnect_error(Ok(()));
        log_sweep_disconnect_error(Err(anyhow::anyhow!("still open")));
        log_failed_run_receipt_error(Ok(json!({})));
        log_failed_run_receipt_error(Err(anyhow::anyhow!("store busy")));
        log_failed_run_lock_release(Ok(()));
        log_failed_run_lock_release(Err(anyhow::anyhow!("lock busy")));

        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::new(home.path());
        let journal = TargetJournal::open(&store).unwrap();
        let missing = home.path().join("no-such-profile");
        let existing = home.path().join("existing-profile");
        ProfileRegistry::open(&existing).unwrap();
        release_failed_run_slot(
            None,
            &journal,
            &json!({}),
            &json!({}),
            Instant::now() + Duration::from_secs(1),
            false,
        );
        release_failed_run_slot(
            missing.to_str(),
            &journal,
            &json!({}),
            &json!({}),
            Instant::now() + Duration::from_secs(1),
            false,
        );
        release_failed_run_slot(
            existing.to_str(),
            &journal,
            &json!({}),
            &json!({}),
            Instant::now() + Duration::from_secs(1),
            false,
        );

        let (cdp, _peer) = peer(Duration::from_secs(2), |_| Reply::ok()).await;
        run_rollback_if_time(&cdp, "() => true", &json!([]), Instant::now()).await;
        run_rollback_if_time(
            &cdp,
            "() => true",
            &json!([]),
            Instant::now() + Duration::from_secs(2),
        )
        .await;
        finish_failed_sweep_connection(&cdp, Ok(Duration::from_secs(1))).await;
        let (cdp2, _peer2) = peer(Duration::from_secs(2), |_| Reply::ok()).await;
        finish_failed_sweep_connection(&cdp2, Err(anyhow::anyhow!("expired"))).await;

        assert_eq!(
            expected_commit_sha256(&json!({"kind":"native","output":{"sha256":"a"}})),
            &json!("a")
        );
        assert_eq!(
            expected_commit_sha256(
                &json!({"kind":"research-report","reportContent":{"sha256":"b"}})
            ),
            &json!("b")
        );
        assert_eq!(
            expected_commit_sha256(&json!({"kind":"session","assistantContent":{"sha256":"c"}})),
            &json!("c")
        );

        let commit = json!({"report": {"id": "r1", "textSha256": "old"}});
        let observed = json!({
            "report": {"id": "r1", "textSha256": "new"},
            "stopExists": false,
            "strongThinkingActive": false,
            "completionVisible": true
        });
        assert_eq!(
            verify_research_retirement_report(Some(observed.clone()), &commit).unwrap(),
            observed
        );
        assert!(verify_research_retirement_report(None, &commit).is_err());
        assert!(
            verify_research_retirement_report(
                Some(json!({"report":{"id":"r2"},"stopExists":false,"strongThinkingActive":false,"completionVisible":true})),
                &commit
            )
            .is_err()
        );
        let (cdp3, _peer3) = peer(Duration::from_secs(2), |_| Reply::ok()).await;
        assert!(
            observe_research_retirement(
                &cdp3,
                &json!({}),
                &json!({}),
                &commit,
                Some("m1"),
                Instant::now() + Duration::from_secs(2),
            )
            .await
            .is_err()
        );

        let prompt = "PUBLIC research retirement";
        let user = "PUBLIC-user";
        let page_url = "https://chatgpt.com/c/public-research-retirement";
        let hash = browser::prompt_fingerprint(prompt, user);
        let owner = json!({"reservationId": "PUBLIC-reservation"});
        let research = store
            .create(json!({"prompt": prompt}), home.path(), Some("research-ret"))
            .unwrap();
        let research_id = research["id"].as_str().unwrap().to_owned();
        store
            .update(&research_id, |_| {
                Ok(Some(json!({
                    "dispatch": {"submissionOwner": owner},
                    "browser": {
                        "config": {"researchMode": "deep"},
                        "runtime": {
                            "chromeTargetId": "PUBLIC-page",
                            "conversationId": "public-research-retirement",
                            "tabUrl": page_url,
                            "submittedPromptHash": hash,
                            "submittedPromptHashFormat": "original-source-v1",
                            "ownedRecoveryTarget": {"targetId": "PUBLIC-page", "conversationId": "public-research-retirement"},
                            "userCommitReceipt": {"messageId": user, "messageFingerprint": hash},
                            "researchTargetBaseline": {
                                "version": 1,
                                "pageTargetId": "PUBLIC-page",
                                "submissionOwner": owner,
                                "targetIds": []
                            }
                        }
                    }
                })))
            })
            .unwrap();
        let snapshot = json!({
            "currentUrl": page_url,
            "conversationId": "public-research-retirement",
            "lastUserMessageId": user,
            "lastUserOriginalSourceMessageId": user,
            "lastUserOriginalSourceText": prompt,
            "lastUserTurnIndex": 2,
            "scopedResearchIframeCount": 0,
            "researchStatus": {
                "accountBlocked": false,
                "researchActivity": false,
                "hasActiveScopedResearch": false,
                "incompleteResult": false
            }
        });
        let (cdp4, _peer4) = peer(Duration::from_secs(2), move |request| {
            match request.method.as_str() {
                "Runtime.evaluate" => Reply::value(snapshot.clone()),
                "Target.getTargetInfo" => Reply::Result(json!({
                    "targetInfo": {"type": "page", "targetId": "PUBLIC-page", "url": page_url}
                })),
                "Page.getFrameTree" => Reply::Result(json!({
                    "frameTree": {
                        "frame": {"id": "PUBLIC-page-frame", "url": page_url},
                        "childFrames": []
                    }
                })),
                _ => Reply::ok(),
            }
        })
        .await;
        let record = json!({
            "commit": {
                "kind": "research-report",
                "sessionId": research_id,
                "report": {"id": "r1"}
            }
        });
        let page4 = cdp4.with_session("PUBLIC-session".into());
        let err = observe(
            &store,
            &record,
            &page4,
            Some("m1"),
            Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("Committed research report is unavailable"),
            "{err:#}"
        );
    }
}
