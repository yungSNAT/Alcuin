//! One bounded observation episode on the original live reservation, without resubmission.
use super::*;
use anyhow::Context as _;

#[cfg(test)]
thread_local! {
    /// Runs once before this thread's next observation read, as another process would act then.
    pub(super) static TEST_BEFORE_OBSERVATION_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    /// Delays this thread's next observation read once, as a slow page would.
    pub(super) static TEST_OBSERVATION_READ_DELAY: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(Duration::ZERO) };
    /// Runs once as this thread's next observation read starts, as another process would act
    /// whilst the read is pending.
    pub(super) static TEST_DURING_OBSERVATION_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

pub(super) struct Budget {
    enabled: bool,
    deadline: Option<Instant>,
}
impl Budget {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            deadline: None,
        }
    }
    /// Whether this run is the one newly owned submission recovery may act on.
    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }
    /// A recovered commitment cannot start a fresh full answer timeout.
    pub(super) fn limits(&self, limits: &RunnerLimits) -> RunnerLimits {
        let mut bounded = limits.clone();
        if let Some(deadline) = self.deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let reading = remaining.saturating_sub(Duration::from_millis(50));
            bounded.command = bounded.command.min(remaining);
            bounded.commit = bounded.commit.min(reading);
            bounded.answer = bounded.answer.min(reading);
            bounded.poll = bounded.poll.min(remaining);
        }
        bounded
    }
    pub(super) async fn within<T>(
        &self,
        future: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let Some(deadline) = self.deadline else {
            return future.await;
        };
        anyhow::ensure!(
            Instant::now() < deadline,
            "Original-target observation budget expired; recovery retained"
        );
        Self::settle(deadline, future).await
    }
    /// An answer wait due to start after the episode ended has met its deadline, so it never
    /// starts. The typed failure decides provider eligibility; `observe` revalidates authority.
    /// The wait gets these limits bounded by what is left of the episode, so a recovered
    /// commitment cannot restart the full answer timeout.
    pub(super) async fn answer_within<T, Fut>(
        &self,
        limits: &RunnerLimits,
        wait: impl FnOnce(RunnerLimits) -> Fut,
    ) -> Result<T>
    where
        Fut: std::future::Future<Output = Result<T>>,
    {
        let Some(deadline) = self.deadline else {
            return wait(limits.clone()).await;
        };
        if Instant::now() >= deadline {
            return Err(crate::browser_provider::Failure::AnswerDeadline.into());
        }
        Self::settle(deadline, wait(self.limits(limits))).await
    }
    async fn settle<T>(
        deadline: Instant,
        future: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::time::timeout_at(deadline, future).await.context(
            "Original-target observation did not settle before its deadline; recovery retained",
        )?
    }
    pub(super) async fn observe<T, F, Fut>(
        &mut self,
        initial: Result<T>,
        context: &Context<'_>,
        limits: &RunnerLimits,
        cancel: &CancellationToken,
        mut read: F,
    ) -> Result<T>
    where
        F: FnMut(RunnerLimits) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let original = match initial {
            Ok(value) => {
                if self.deadline.is_some() {
                    context.require(cancel)?;
                }
                return Ok(value);
            }
            Err(error) => error,
        };
        if !self.enabled || !eligible(&original) {
            return Err(original);
        }
        if self.deadline.is_some() {
            context.require(cancel)?;
            return Err(original);
        }
        context.require(cancel)?;
        let duration = Duration::from_secs(30)
            .min(limits.commit)
            .min(limits.answer);
        if duration.is_zero() {
            return Err(original);
        }
        let deadline = Instant::now() + duration;
        self.deadline = Some(deadline);
        context.record("observing", cancel)?;
        loop {
            context.require(cancel)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            // Leave time to verify identity and persist the outcome after the read loop ends.
            if remaining <= Duration::from_millis(50) {
                context.record("expired", cancel)?;
                return Err(original.context("Bounded original-target observation expired"));
            }
            #[cfg(test)]
            if let Some(hook) = TEST_BEFORE_OBSERVATION_READ.take() {
                hook();
            }
            // The tab check has the command budget, not what is left of this one: a check the
            // deadline cut short would prove nothing, and one that fails within its own budget
            // is a real failure.
            context.require_browser(limits.command, cancel).await?;
            let result = tokio::time::timeout_at(deadline, async {
                let mut bounded = self.limits(limits);
                let reading = deadline
                    .saturating_duration_since(Instant::now())
                    .saturating_sub(Duration::from_millis(50));
                if reading.is_zero() {
                    return Err(crate::browser_provider::Failure::AnswerDeadline.into());
                }
                bounded.commit = reading;
                bounded.answer = reading;
                #[cfg(test)]
                {
                    if let Some(hook) = TEST_DURING_OBSERVATION_READ.take() {
                        hook();
                    }
                    // A zero delay adds no scheduling point that production reads lack.
                    let delay = TEST_OBSERVATION_READ_DELAY.take();
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
                let result = read(bounded).await;
                context.require(cancel)?;
                result
            })
            .await;
            match result {
                Ok(Ok(value)) => {
                    context.record("recovered", cancel)?;
                    return Ok(value);
                }
                Ok(Err(error)) if eligible(&error) => {
                    if !matches!(
                        error.downcast_ref::<crate::browser_provider::Failure>(),
                        Some(crate::browser_provider::Failure::ResponseLoadFailed)
                    ) {
                        context.record("expired", cancel)?;
                        return Err(original.context("Bounded original-target observation expired"));
                    }
                    // A load-error label can disappear. Keep observing within the same deadline.
                    pause(
                        limits
                            .poll
                            .min(deadline.saturating_duration_since(Instant::now())),
                        cancel,
                    )
                    .await?;
                }
                // Privacy, source, ownership, storage and transport failures must not retain a
                // provider-eligible error in their source chain.
                Ok(Err(error)) => return Err(error),
                // A read still pending at the deadline, such as a slow page call, proves no fault:
                // the tab is checked again before the observation expires.
                Err(_) => {
                    context.require_browser(limits.command, cancel).await?;
                    context.record("expired", cancel)?;
                    return Err(original.context("Bounded original-target observation expired"));
                }
            }
        }
    }
}

fn eligible(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<crate::browser_provider::Failure>(),
        Some(
            crate::browser_provider::Failure::CommitDeadline
                | crate::browser_provider::Failure::AnswerDeadline
                | crate::browser_provider::Failure::ResponseLoadFailed
        )
    )
}

/// Snapshot only the existing authority. This type grants no target, renderer or close permit.
pub(super) struct Context<'a> {
    store: &'a SessionStore,
    id: &'a str,
    witness: &'a ExecutionWitness,
    committed: &'a BrowserRequest,
    target: &'a OwnedTarget,
    endpoint: &'a AttachmentEndpoint,
    authority: TargetAuthority<'a>,
    owner: Value,
    identity: Value,
}
fn identity(metadata: &Value) -> Value {
    let mut recovery = recovery_identity(metadata);
    // A Pending commitment may save its observed conversation URL. Receipt/source identity
    // is separately pinned below and cannot be changed by that diagnostic persistence.
    recovery.as_object_mut().unwrap().remove("conversationId");
    let runtime = &metadata["browser"]["runtime"];
    json!({"recovery":recovery,"dispatch":dispatch_identity(metadata),
        "config":metadata["browser"]["config"],"commitSnapshot":runtime["commitSnapshot"],
        "receipt":runtime["userCommitReceipt"],"model":runtime["modelSelection"],
        "thinking":runtime["thinkingSelection"],"effectiveModel":runtime["effectiveModel"],
        "profileDir":runtime["profileDir"],"leaseId":runtime["tabLeaseId"]})
}
impl<'a> Context<'a> {
    #[allow(clippy::too_many_arguments)] // Preserve the same explicit witnesses as the original send.
    pub(super) fn capture(
        store: &'a SessionStore,
        id: &'a str,
        witness: &'a ExecutionWitness,
        committed: &'a BrowserRequest,
        target: &'a OwnedTarget,
        endpoint: &'a AttachmentEndpoint,
        authority: TargetAuthority<'a>,
        reservation: &RendererReservation,
    ) -> Result<Self> {
        Ok(Self {
            store,
            id,
            witness,
            committed,
            target,
            endpoint,
            authority,
            owner: json!(reservation.owner()),
            identity: identity(&store.require(id)?),
        })
    }
    pub(super) fn require(&self, cancel: &CancellationToken) -> Result<()> {
        anyhow::ensure!(
            !cancel.is_cancelled(),
            "Original-target observation cancelled; recovery retained"
        );
        let current = self.store.require(self.id)?;
        self.witness.require(&current)?;
        crate::browser_attempt::require_if_child(self.store, self.id, cancel)?;
        let runtime = &current["browser"]["runtime"];
        let model = current["models"].as_array().and_then(|models| {
            models
                .iter()
                .find(|model| model["model"] == current["model"])
        });
        anyhow::ensure!(
            current["status"] == "running"
                && model.is_none_or(|model| !sessions::terminal(
                    model["status"].as_str().unwrap_or("")
                ))
                && identity(&current) == self.identity
                && serde_json::to_value(request(self.store, self.id)?)?
                    == serde_json::to_value(self.committed)?
                && runtime["chromeTargetId"] == self.target.id()
                && runtime["chromeHost"] == self.endpoint.host
                && runtime["chromePort"] == self.endpoint.port
                && runtime["browserWSEndpoint"] == self.endpoint.browser_ws_endpoint
                && runtime["submissionOwner"] == self.owner
                && current["dispatch"]["submissionOwner"] == self.owner
                && current["dispatch"]["reservationId"] == self.committed.reservation_id
                && current["dispatch"]["promptSha256"] == self.committed.prompt_sha256
                && matches!(
                    current["dispatch"]["state"].as_str(),
                    Some("started" | "acknowledged")
                )
                && self.authority.holds(runtime, self.target.id()),
            "Original-target observation lost its request, dispatch or target authority"
        );
        let TargetAuthority::Created(Some(creator)) = self.authority else {
            bail!("Original-target observation needs its original allocated target creator");
        };
        let record = TargetJournal::open(self.store)?.read(&creator["allocationId"])?;
        anyhow::ensure!(
            record["creator"] == *creator
                && record["commit"].is_null()
                && record["finalisedAt"].is_null()
                && record["retirement"].is_null()
                && record["disposition"]["decision"] != "retired",
            "Original-target observation found a changed or completed target journal"
        );
        self.target.lease().require()?;
        Ok(())
    }
    pub(super) async fn require_browser(
        &self,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.target.require(timeout, cancel).await?;
        self.require(cancel)?;
        crate::browser_privacy::require(self.target.page(), timeout, cancel).await?;
        self.require(cancel)
    }
    fn record(&self, state: &str, cancel: &CancellationToken) -> Result<()> {
        self.require(cancel)?;
        runtime_patch(
            self.store,
            self.id,
            self.witness,
            json!({"providerReadRecovery":{
                "version":1,"state":state,"checkedAt":timestamp(),"readOnly":true,
                "targetId":self.target.id(),"submissionOwner":self.owner
            }}),
        )?;
        self.require(cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(deadline: Instant) -> Budget {
        Budget {
            enabled: true,
            deadline: Some(deadline),
        }
    }
    #[tokio::test]
    async fn an_answer_wait_after_the_budget_is_not_polled_and_reports_the_answer_deadline() {
        // A polled wait would succeed, so `unwrap_err` proves it never ran.
        let wait = std::future::ready(Ok(()));
        let error = budget(Instant::now())
            .answer_within(&RunnerLimits::default(), |_| wait)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<crate::browser_provider::Failure>(),
                Some(crate::browser_provider::Failure::AnswerDeadline)
            ),
            "{error:#}"
        );
    }
    #[tokio::test]
    async fn an_answer_wait_still_unsettled_at_the_deadline_stays_ineligible() {
        let deadline = Instant::now() + Duration::from_millis(50);
        let error = budget(deadline)
            .answer_within(&RunnerLimits::default(), |_| {
                std::future::pending::<Result<()>>()
            })
            .await
            .unwrap_err();
        assert!(!eligible(&error), "{error:#}");
    }
    #[tokio::test]
    async fn a_recovered_answer_wait_gets_only_what_is_left_of_the_episode() {
        // The full timeouts are 60 s; the episode that recovered the commitment has 3 s left.
        let full = RunnerLimits {
            commit: Duration::from_secs(60),
            answer: Duration::from_secs(60),
            ..RunnerLimits::default()
        };
        let left = Duration::from_secs(3);
        let given = budget(Instant::now() + left)
            .answer_within(&full, |bounded| async move { Ok(bounded) })
            .await
            .unwrap();
        assert!(given.answer < left, "{:?}", given.answer);
        assert!(given.commit < left, "{:?}", given.commit);
        // Outside an episode the wait keeps its full timeout.
        let unbounded = Budget::new(true)
            .answer_within(&full, |bounded| async move { Ok(bounded) })
            .await
            .unwrap();
        assert_eq!(unbounded.answer, full.answer);
    }
    #[tokio::test]
    async fn observe_zero_budget_record_io_error_and_borrowed_authority_fail_closed() {
        use crate::browser_runner::cov_support_tests::{
            CONV_ID, ChatgptSetup, assert_err_contains, assert_io_err, block_store_writes,
            unblock_store_writes,
        };
        use crate::cdp::fake::{Reply, peer};

        let target_id = "PUBLIC-target-rr";
        let url = format!("https://chatgpt.com/c/{CONV_ID}?temporary-chat=true");
        let (browser, _task) = peer(Duration::from_secs(2), move |req| match req.method.as_str() {
            "Target.attachToTarget" => Reply::Result(json!({"sessionId": "PUBLIC-sess"})),
            "Target.getTargetInfo" => Reply::Result(json!({
                "targetInfo": {"targetId": target_id, "type": "page", "url": url, "attached": true}
            })),
            _ => Reply::value(json!(true)),
        })
        .await;
        let options = json!({
            "prompt": "PUBLIC rr prompt", "model": "gpt-6-pro", "mode": "browser",
        });
        let setup = ChatgptSetup::new("127.0.0.1", target_id, options, browser, |_, _, _, _| {
            json!({})
        })
        .await;
        let ctx = Context::capture(
            &setup.store,
            &setup.id,
            &setup.witness,
            &setup.committed,
            &setup.target,
            &setup.endpoint,
            TargetAuthority::Created(Some(&setup.creator)),
            &setup.reservation,
        )
        .unwrap();
        let zero = RunnerLimits {
            commit: Duration::ZERO,
            ..setup.limits.clone()
        };
        let noop = |_limits: RunnerLimits| async { Ok(()) };
        noop(zero.clone()).await.unwrap();
        let err = Budget::new(true)
            .observe(
                Err::<(), _>(crate::browser_provider::Failure::CommitDeadline.into()),
                &ctx,
                &zero,
                &setup.cancel,
                noop,
            )
            .await
            .unwrap_err();
        use crate::browser_provider::Failure;
        let ok = matches!(err.downcast_ref::<Failure>(), Some(Failure::CommitDeadline));
        assert!(ok, "{err:#}");
        let locks = block_store_writes(&setup.store);
        let record_res = ctx.record("observing", &setup.cancel);
        unblock_store_writes(&locks);
        assert_io_err(record_res, "read-recovery-record-write-error");

        setup
            .store
            .update(&setup.id, |current| {
                let mut browser = current["browser"].clone();
                let runtime = browser["runtime"].as_object_mut().unwrap();
                runtime.remove("ownedRecoveryTarget");
                runtime.insert(
                    "borrowedTarget".into(),
                    json!({
                        "host": setup.endpoint.host,
                        "port": setup.endpoint.port,
                        "targetId": target_id,
                    }),
                );
                Ok(Some(json!({"browser": browser})))
            })
            .unwrap();
        let borrowed_ctx = Context::capture(
            &setup.store,
            &setup.id,
            &setup.witness,
            &setup.committed,
            &setup.target,
            &setup.endpoint,
            TargetAuthority::Borrowed,
            &setup.reservation,
        )
        .unwrap();
        assert_err_contains(
            borrowed_ctx.require(&setup.cancel),
            "read-recovery-borrowed-authority",
            "Original-target observation needs its original allocated target creator",
        );
    }
}
