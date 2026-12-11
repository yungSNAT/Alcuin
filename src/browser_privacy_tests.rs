//! Opt-in native Chrome fixtures. No account, cookies or provider traffic are used.
use super::*;
use crate::{
    browser_chrome::{ChromeConnection, ChromeLaunch},
    browser_dom::{self, PreparedPrompt},
    browser_profile::ProfileRegistry,
    browser_renderer::RendererReservation,
};
use anyhow::Context;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::FutureExt;
use serde_json::Value;
use std::time::Instant;

const SHORT: Duration = Duration::from_secs(5);
/// An unknown predicate is re-read until its whole timeout, so refusal cases use a short one.
const UNKNOWN: Duration = Duration::from_millis(300);
const ACTIVE: &str = "<main><header data-app-shell-titlebar='true'><button aria-label='Turn off temporary chat'>Temporary</button></header><form><textarea id='prompt-textarea' name='prompt-textarea'></textarea><input type='file' id='PUBLIC-file'><button data-testid='send-button' type='submit'>Send</button></form><div id='view'>PUBLIC view</div></main>";

#[tokio::test]
async fn a_failed_privacy_observation_keeps_its_refusal_and_original_transport_cause() {
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
    let (client, _peer) = tokio::io::duplex(64);
    let page = Cdp::from_socket(
        WebSocketStream::from_raw_socket(client, Role::Client, None).await,
        SHORT,
    );
    page.disconnect_and_wait(SHORT).await.unwrap();
    let cancel = CancellationToken::new();
    let error = require(&page, SHORT, &cancel).await.unwrap_err();
    let message = error.to_string();
    assert!(message.contains(REFUSAL), "{error:#}");
    assert!(
        message.contains("CDP connection is closed; command was not sent"),
        "{error:#}"
    );
    assert!(
        error.downcast_ref::<crate::cdp::NotSent>().is_some(),
        "{error:#}"
    );
    assert!(!cancel.is_cancelled());
}

#[test]
fn landing_url_requests_temporary_mode_without_claiming_it_is_verified() {
    assert_eq!(
        landing_url("https://chatgpt.com/?temporary-chat=false&public=1").unwrap(),
        "https://chatgpt.com/?public=1&temporary-chat=true"
    );
    for raw in [
        "http://chatgpt.com/",
        "https://chatgpt.com.evil/",
        "https://user@chatgpt.com/",
        "https://chatgpt.com/c/PUBLIC-id",
        "https://chatgpt.com/g/PUBLIC-project",
    ] {
        assert!(landing_url(raw).is_err(), "{raw}");
    }
}

#[test]
fn an_unverified_deadline_names_the_last_unknown_reason_or_that_none_was_read() {
    assert_eq!(
        unverified(Some("PUBLIC reason"), Duration::from_millis(300)),
        format!("PUBLIC reason; still unknown after 300 ms. {REFUSAL}")
    );
    assert_eq!(
        unverified(None, Duration::ZERO),
        format!("Temporary Chat was not verified within 0 ms. {REFUSAL}")
    );
}

async fn mount(page: &Cdp, html: &str, path: &str, setup: &str) -> Result<()> {
    page.evaluate_with_arguments(
        "(cfg) => { window.__oracleSubmissionWitness?.cleanup?.();delete window.__oracleSubmissionWitness; history.replaceState(null,'',cfg.path); document.body.innerHTML=cfg.html; return true; }",
        &json!([{"html":html,"path":path}]),
        SHORT,
        &CancellationToken::new(),
    )
    .await?;
    if !setup.is_empty() {
        page.evaluate_with_arguments(
            &format!("(cfg)=>{{ ({setup})(cfg); return true; }}"),
            &json!([{}]),
            SHORT,
            &CancellationToken::new(),
        )
        .await?;
    }
    Ok(())
}

/// Both privacy gates refuse the mounted page and name the predicate's `reason`: `require`
/// ahead of `REFUSAL`, and a guarded script through what the page threw.
async fn refuses(page: &Cdp, timeout: Duration, reason: &str) -> Result<()> {
    let cancel = CancellationToken::new();
    let waited = match require(page, timeout, &cancel).await {
        Ok(()) => anyhow::bail!("require accepted a page that should refuse with: {reason}"),
        Err(error) => format!("{error:#}"),
    };
    anyhow::ensure!(
        waited.starts_with(reason) && waited.ends_with(REFUSAL),
        "require should name '{reason}': {waited}"
    );
    let guarded = match page
        .evaluate_with_arguments(&guard("(cfg) => true"), &json!([{}]), SHORT, &cancel)
        .await
    {
        Ok(value) => anyhow::bail!("guard ran its script ({value}) instead of refusing: {reason}"),
        Err(error) => format!("{error:#}"),
    };
    anyhow::ensure!(
        guarded
            == format!(
                "Browser expression failed; result was not accepted. The page threw: {reason}. {REFUSAL}"
            ),
        "guard should name '{reason}': {guarded}"
    );
    Ok(())
}

/// Captured ChatGPT pages through the real inspection script and completion gate.
async fn captured_pages_meet_the_completion_gate(page: &Cdp) -> Result<()> {
    let inspection = crate::browser_tabs::INSPECT;
    let cfg =
        json!([{"expectedConversationId":"PUBLIC-fixture","expectedOrigin":"https://chatgpt.com"}]);
    for (name, html, stopped, finished) in [
        (
            "streaming",
            include_str!("../fixtures/browser-dom/streaming.html"),
            false,
            false,
        ),
        (
            "completed",
            include_str!("../fixtures/browser-dom/completed.html"),
            true,
            true,
        ),
    ] {
        mount(page, html, "/c/PUBLIC-fixture?temporary-chat=true", "").await?;
        let mut gate = crate::browser_tabs::HarvestCompletionGate::default();
        let mut tab = Value::Null;
        // Well past the live gate's 3 confirmations and 1,200 ms of stability.
        for sample in 0..8 {
            tab = page
                .evaluate_with_arguments(inspection, &cfg, SHORT, &CancellationToken::new())
                .await?;
            anyhow::ensure!(tab.is_object(), "{name}: inspection returned {tab}");
            gate.observe(&mut tab, sample * 500, 3, 1200);
        }
        anyhow::ensure!(
            tab["stopExists"] == !stopped
                && tab["completionVisible"] == finished
                && tab["completionConfirmed"] == finished,
            "{name}: stop={} visible={} confirmed={} state={}",
            tab["stopExists"],
            tab["completionVisible"],
            tab["completionConfirmed"],
            tab["state"]
        );
    }
    Ok(())
}

async fn cases(page: &Cdp, file: &std::path::Path) -> Result<()> {
    crate::browser_page::tests::native_cases(page)
        .await
        .context("Page gate regression")?;
    captured_pages_meet_the_completion_gate(page)
        .await
        .context("Captured page gate regression")?;
    crate::project_sources::native_surface_scope_cases(page)
        .await
        .context("Sources scope/list regression")?;
    initial_readiness_cases(page)
        .await
        .context("Initial readiness regression")?;
    generic_upload_input_cases(page, file)
        .await
        .context("Generic upload regression")?;
    plus_menu_upload_case(page, file)
        .await
        .context("Composer plus upload regression")?;
    web_search_captured_menu_case(page)
        .await
        .context("Web search captured menu regression")?;
    pro_model_picker_cases(page)
        .await
        .context("GPT-6 Pro picker regression")?;
    file_card_candidate_cases(page)
        .await
        .context("File card download candidate regression")?;
    unrendered_completion_cases(page)
        .await
        .context("Unrendered answer completion regression")?;
    answerless_tracker_cases(page)
        .await
        .context("Answerless completion tracker regression")?;
    failed_turn_cases(page)
        .await
        .context("Failed assistant turn regression")?;
    login_probe_cases(page)
        .await
        .context("Login probe regression")?;
    ui_warning_code_case(page)
        .await
        .context("UI warning code regression")?;
    deferred_editor_render_case(page)
        .await
        .context("Deferred composer render regression")?;
    data_transfer_upload_case(
        page,
        file.parent().context("Fixture file has no directory")?,
    )
    .await
    .context("Remote data-transfer upload regression")?;
    stale_conversation_cookie_case(page)
        .await
        .context("Stale conversation cookie regression")?;
    upload_selection_seal_cases(page).await?;
    attachment_identity_cases(page)
        .await
        .context("Attachment identity regression")?;
    remounted_attachment_control_cases(page, file)
        .await
        .context("Remounted attachment control regression")?;
    upload_reset_privacy_cases(page, file)
        .await
        .context("Reset privacy regression")?;
    failed_upload_settlement_cases(page, file)
        .await
        .context("Failed upload settlement regression")?;
    witness_cases(page).await.context("Witness regression")?;
    receipt_privacy_read_cases(page)
        .await
        .context("Receipt privacy read regression")?;
    live_receipt_privacy_read_cases(page)
        .await
        .context("Live receipt privacy read regression")?;
    witness_closure_release_cases(page)
        .await
        .context("Witness closure regression")?;
    witness_route_transition_cases(page)
        .await
        .context("Route-transition regression")?;
    unknown_privacy_send_case(page).await?;
    retirement_marker_cases(page).await?;
    quarantine_guard_disposal_case(page)
        .await
        .context("Quarantine guard disposal regression")?;
    let cancel = CancellationToken::new();
    temporary_chat_view_cases(page, &cancel).await?;
    // The guard is installed whilst Temporary Chat is valid, then the mode changes
    // before the native key event. A preflight-only implementation fails this case.
    mount(page, ACTIVE, "/", "(cfg)=>{window.PUBLIC_sends=0;document.querySelector('form').onsubmit=e=>{e.preventDefault();window.PUBLIC_sends++;};}").await?;
    let mut reservation =
        RendererReservation::acquire(page.clone(), "PUBLIC-claim".into(), SHORT, &cancel).await?;
    let (_, nav) = browser_dom::capture_navigation(&reservation, SHORT, &cancel).await?;
    // CDP changes the FileList before emitting input/change. The capture-phase
    // guard must restore that list before the app can read any file after a flip.
    page.evaluate_with_arguments("(cfg)=>{window.PUBLIC_fileReads=0;document.querySelector('#PUBLIC-file').addEventListener('input',()=>{window.PUBLIC_fileReads+=document.querySelector('#PUBLIC-file').files.length;});document.querySelector('#PUBLIC-file').addEventListener('change',()=>{window.PUBLIC_fileReads+=document.querySelector('#PUBLIC-file').files.length;});return true;}",&json!([{}]),SHORT,&cancel).await?;
    for changed in [false, true] {
        let cfg = json!({"id":"PUBLIC-file-guard","navigation":nav,"selector":"#PUBLIC-file","names":[file.file_name().unwrap().to_str().unwrap()],"fileBytes":std::fs::metadata(file)?.len()});
        let prepared = reservation
            .evaluate_mutation(
                browser_script!("file-input-prepare.js"),
                cfg.clone(),
                SHORT,
                &cancel,
            )
            .await?;
        anyhow::ensure!(
            prepared["ready"] == true,
            "Fixture file guard was not prepared: {prepared}"
        );
        if changed {
            page.evaluate_with_arguments("(cfg)=>{document.querySelector('header button').setAttribute('aria-label','Turn on temporary chat');return true;}",&json!([{}]),SHORT,&cancel).await?;
        }
        let document = page
            .call("DOM.getDocument", json!({}), SHORT, &cancel)
            .await?;
        let input = page
            .call(
                "DOM.querySelector",
                json!({"nodeId":document["root"]["nodeId"],"selector":"#PUBLIC-file"}),
                SHORT,
                &cancel,
            )
            .await?;
        page.call(
            "DOM.setFileInputFiles",
            json!({"nodeId":input["nodeId"],"files":[file]}),
            SHORT,
            &cancel,
        )
        .await?;
        let state=page.evaluate_with_arguments("(cfg)=>{const r=window.__oracleFileInputGuards[cfg.id];const out={blocked:r.guard.blocked,rollbackComplete:r.guard.rollbackComplete,files:r.input.files.length,reads:window.PUBLIC_fileReads};r.guard.cleanup();delete window.__oracleFileInputGuards[cfg.id];r.input.value='';window.PUBLIC_fileReads=0;document.querySelector('header button').setAttribute('aria-label','Turn off temporary chat');return out;}",&json!([cfg]),SHORT,&cancel).await?;
        if changed {
            anyhow::ensure!(
                !state["blocked"].is_null()
                    && state["rollbackComplete"] == true
                    && state["files"] == 0
                    && state["reads"] == 0,
                "Mode flip exposed a file to the app: {state}"
            );
        } else {
            anyhow::ensure!(
                state["blocked"].is_null()
                    && state["files"] == 1
                    && state["reads"].as_u64().is_some_and(|n| n > 0),
                "Valid file event fixture never reached the app: {state}"
            );
        }
    }
    let prompt =
        PreparedPrompt::stage(&mut reservation, "PUBLIC prompt", &nav, &[], SHORT, &cancel).await?;
    page.evaluate_with_arguments("(cfg)=>{const button=document.createElement('button');button.id='composer-plus-btn';button.type='button';button.textContent='Tools';window.PUBLIC_toolClicks=0;button.onclick=()=>window.PUBLIC_toolClicks++;document.querySelector('form').append(button);return true;}",&json!([{}]),SHORT,&cancel).await?;
    let guard_id = page
        .evaluate_with_arguments(
            "(cfg)=>Object.keys(window.__oracleAttachmentPromptGuards)[0]",
            &json!([{}]),
            SHORT,
            &cancel,
        )
        .await?;
    for changed in [false, true] {
        let cfg = json!({"guardId":guard_id,"plusGuardId":"PUBLIC-tools","navigation":nav,"owner":reservation.owner()});
        let probe = crate::browser_search::evaluate(
            &mut reservation,
            include_str!("../browser-scripts/composer-plus-probe.js"),
            &cfg,
            SHORT,
            &cancel,
        )
        .await?;
        anyhow::ensure!(
            probe["focused"] == true,
            "Fixture tools control was not focused: {probe}"
        );
        let prepared = crate::browser_search::evaluate(
            &mut reservation,
            include_str!("../browser-scripts/composer-plus-prepare.js"),
            &cfg,
            SHORT,
            &cancel,
        )
        .await?;
        anyhow::ensure!(
            prepared["focused"] == true,
            "Fixture tools guard was not prepared: {prepared}"
        );
        if changed {
            page.evaluate_with_arguments("(cfg)=>{document.querySelector('header button').setAttribute('aria-label','Turn on temporary chat');return true;}",&json!([{}]),SHORT,&cancel).await?;
        }
        for event in ["keyDown", "keyUp"] {
            page.call("Input.dispatchKeyEvent",json!({"type":event,"key":"Enter","code":"Enter","windowsVirtualKeyCode":13,"nativeVirtualKeyCode":13,"text":if event=="keyDown" {"\r"} else {""}}),SHORT,&cancel).await?;
        }
        let cleaned = page
            .evaluate_with_arguments(
                &crate::browser_search::expression(
                    include_str!("../browser-scripts/composer-plus-clean.js"),
                    false,
                ),
                &json!([cfg]),
                SHORT,
                &cancel,
            )
            .await?;
        let clicks=page.evaluate_with_arguments("(cfg)=>{const count=window.PUBLIC_toolClicks;window.PUBLIC_toolClicks=0;document.querySelector('header button').setAttribute('aria-label','Turn off temporary chat');return count;}",&json!([{}]),SHORT,&cancel).await?;
        assert_eq!(
            clicks,
            usize::from(!changed),
            "Tool callback crossed the privacy boundary: {cleaned}"
        );
        assert_eq!(cleaned["blocked"].is_null(), !changed);
    }
    // Start the real asynchronous copy poll without awaiting it. The button appears
    // only after the privacy mode can change, so a preflight-only guard fails.
    let copy = guard(&format!(
        "(cfg)=>{{window.PUBLIC_copyResult=null;({})(cfg).then(value=>window.PUBLIC_copyResult=value,error=>window.PUBLIC_copyResult={{error:String(error)}});return true;}}",
        browser_script!("copy-markdown.js")
    ));
    for changed in [false, true] {
        page.evaluate_with_arguments("(cfg)=>{document.querySelector('[data-turn-key]')?.remove();window.PUBLIC_copyClicks=0;return true;}",&json!([{}]),SHORT,&cancel).await?;
        page.evaluate_with_arguments(&copy,&json!([{"owner":reservation.owner(),"receipt":{"conversation":{"origin":"https://chatgpt.com","conversationId":null}},"meta":{"messageId":"PUBLIC-assistant","turnId":"PUBLIC-turn"}}]),SHORT,&cancel).await?;
        page.evaluate_with_arguments(r#"(cfg)=>{if(cfg.changed)document.querySelector('header button').setAttribute('aria-label','Turn on temporary chat');const turn=document.createElement('article');turn.setAttribute('data-turn-key','PUBLIC-turn');turn.innerHTML='<div data-message-author-role="assistant" data-message-id="PUBLIC-assistant"><button type="button" data-testid="copy-turn-action-button">Copy</button></div>';turn.querySelector('button').onclick=()=>{window.PUBLIC_copyClicks++;navigator.clipboard.writeText('PUBLIC answer');};document.querySelector('main').append(turn);return true;}"#,&json!([{"changed":changed}]),SHORT,&cancel).await?;
        let deadline = tokio::time::Instant::now() + SHORT;
        let result = loop {
            let result = page
                .evaluate_with_arguments(
                    "(cfg)=>window.PUBLIC_copyResult",
                    &json!([{}]),
                    SHORT,
                    &cancel,
                )
                .await?;
            if !result.is_null() {
                break result;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "Copy fixture did not settle"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        let clicks=page.evaluate_with_arguments("(cfg)=>{document.querySelector('header button').setAttribute('aria-label','Turn off temporary chat');return window.PUBLIC_copyClicks;}",&json!([{}]),SHORT,&cancel).await?;
        assert_eq!(
            clicks,
            usize::from(!changed),
            "Delayed copy crossed the privacy boundary: {result}"
        );
        if changed {
            assert_eq!(result["status"], "conversation-changed");
        } else {
            assert_eq!(result["success"], true);
        }
    }
    copy_action_cases(page, &reservation, &copy, &cancel).await?;
    prompt.arm_send(&mut reservation, SHORT, &cancel).await?;
    page.evaluate_with_arguments("(cfg)=>{document.querySelector('header button').setAttribute('aria-label','Turn on temporary chat');return true;}", &json!([{}]), SHORT, &cancel).await?;
    reservation.dispatch_started(SHORT, &cancel).await?;
    assert!(
        prompt
            .send_once(&mut reservation, SHORT, &cancel)
            .await
            .is_err()
    );
    let sends = page
        .evaluate_with_arguments("(cfg)=>window.PUBLIC_sends", &json!([{}]), SHORT, &cancel)
        .await?;
    assert_eq!(sends, 0, "Mode flip reached the app's submit handler");
    // Preparation failures still remove only this upload's preflight records and quarantine.
    failed_preparation_cases(page, file, &cancel).await?;
    Ok(())
}
/// A file selection seal holds whether the selection changed, was consumed, or neither.
async fn upload_selection_seal_cases(page: &Cdp) -> Result<()> {
    for (changed, consumed) in [(false, false), (false, true), (true, false)] {
        mount(
            page,
            ACTIVE,
            "/",
            "()=>{sessionStorage.removeItem('oracle:target-claim');}",
        )
        .await?;
        let mut reservation = RendererReservation::acquire(
            page.clone(),
            uuid::Uuid::new_v4().to_string(),
            SHORT,
            &CancellationToken::new(),
        )
        .await?;
        browser_dom::native_upload_selection_case(&mut reservation, changed, consumed)
            .await
            .context("File selection seal regression")?;
        page.evaluate(
            "sessionStorage.removeItem('oracle:target-claim');true",
            SHORT,
            &CancellationToken::new(),
        )
        .await?;
    }
    Ok(())
}
/// A failed upload preparation leaves no guard or evidence and quarantines its renderer.
async fn failed_preparation_cases(
    page: &Cdp,
    file: &std::path::Path,
    cancel: &CancellationToken,
) -> Result<()> {
    for setup in [
        "document.querySelector('input').remove();",
        "const form=document.createElement('form');form.innerHTML='<input type=file>';document.body.prepend(form);",
        "const input=document.querySelector('input');Object.defineProperty(input,'type',{get(){document.querySelector('header button').setAttribute('aria-label','Turn on temporary chat');return 'file';}});",
    ] {
        mount(page, ACTIVE, "/", "").await?;
        page.evaluate_with_arguments(
            &format!(
                "(cfg)=>{{sessionStorage.removeItem('oracle:target-claim');{setup}return true;}}"
            ),
            &json!([{}]),
            SHORT,
            cancel,
        )
        .await?;
        let mut failed = RendererReservation::acquire(
            page.clone(),
            uuid::Uuid::new_v4().to_string(),
            SHORT,
            cancel,
        )
        .await?;
        let mut upload = browser_dom::UploadFile::open(file)?;
        let nav = browser_dom::navigation("https://chatgpt.com/")?;
        assert!(
            browser_dom::upload(&mut failed, &mut upload, &nav, SHORT, cancel)
                .await
                .is_err()
        );
        let retained=page.evaluate_with_arguments("(cfg)=>({guards:Object.keys(window.__oracleFileInputGuards??{}).length,evidence:window.__oracleAttachmentEvidence?.size??0,state:JSON.parse(sessionStorage.getItem('oracle:target-claim')).submission.state,files:Array.from(document.querySelectorAll('input[type=file]')).reduce((n,input)=>n+input.files.length,0)})",&json!([{}]),SHORT,cancel).await?;
        assert_eq!(
            retained,
            json!({"guards":0,"evidence":0,"state":"quarantined","files":0})
        );
    }
    Ok(())
}
/// The Temporary Chat check refuses every view it cannot prove temporary, and reads a cut-short
/// re-read as a stalled read.
async fn temporary_chat_view_cases(page: &Cdp, cancel: &CancellationToken) -> Result<()> {
    mount(page, ACTIVE, "/", "").await?;
    require(page, SHORT, cancel).await?;
    let off = "Header shows Temporary Chat turned off";
    let landing = "Landing page shows no Temporary Chat control";
    for (html, reason) in [
        (
            ACTIVE.replace("Turn off temporary chat", "Turn on temporary chat"),
            off,
        ),
        (ACTIVE.replace("<header ", "<header hidden "), landing),
        (
            ACTIVE.replace("<button aria-label", "<button disabled aria-label"),
            landing,
        ),
        (
            ACTIVE.replace(
                "</header>",
                "<button aria-label='Turn on temporary chat'>Ordinary</button></header>",
            ),
            off,
        ),
        (
            ACTIVE.replace(
                "</header>",
                "<button aria-label='Turn off temporary chat'>Duplicate</button></header>",
            ),
            "Header shows more than one Temporary Chat control",
        ),
        (
            format!("<article data-message-author-role='assistant'>{ACTIVE}</article>"),
            landing,
        ),
        (
            ACTIVE.replace(
                "data-app-shell-titlebar='true'",
                "data-app-shell-titlebar='false'",
            ),
            landing,
        ),
    ] {
        mount(page, &html, "/", "").await?;
        refuses(page, UNKNOWN, reason)
            .await
            .with_context(|| format!("Accepted or misnamed unverified fixture: {html}"))?;
    }
    mount(page, ACTIVE, "/g/PUBLIC-project", "").await?;
    refuses(
        page,
        UNKNOWN,
        "Page is neither the landing page nor a conversation",
    )
    .await?;
    let current_view = "(cfg) => { const root={return:null,stateNode:{}}; root.stateNode.current=root; const props={scrollStateConversationId:'PUBLIC-id',isChatConversation:true,isTemporaryChat:true,isWorkConversation:false,isSharedConversation:false}; document.querySelector('#view').__reactFiber$PUBLIC={return:root,memoizedProps:props}; }";
    for temporary in [false, true] {
        let setup = current_view
            .replace(
                "PUBLIC-id",
                "local-chatgpt:11111111-2222-4333-8444-555555555555",
            )
            .replace(
                "isTemporaryChat:true",
                &format!("isTemporaryChat:{temporary}"),
            );
        mount(
            page,
            ACTIVE,
            "/c/local-chatgpt%3A11111111-2222-4333-8444-555555555555",
            &setup,
        )
        .await?;
        let state = page.evaluate(PROBE, SHORT, cancel).await?;
        assert_eq!(
            state["state"],
            if temporary { json!(null) } else { json!(false) },
            "Provisional client route authorised privacy"
        );
        refuses(
            page,
            UNKNOWN,
            if temporary {
                "Conversation has only its provisional local route"
            } else {
                "Conversation view is not marked Temporary Chat"
            },
        )
        .await?;
    }
    mount(page, ACTIVE, "/c/PUBLIC-id", current_view).await?;
    require(page, SHORT, cancel).await?;
    page.evaluate_with_arguments("(cfg)=>{const node=document.querySelector('#view'),old=node.__reactFiber$PUBLIC,root={return:null,stateNode:{}};root.stateNode.current=root;old.return.stateNode.current=root;old.alternate={return:root,memoizedProps:old.memoizedProps};return true;}",&json!([{}]),SHORT,cancel).await?;
    require(page, SHORT, cancel).await?;
    let not_temporary = "Conversation view is not marked Temporary Chat";
    let unbound = "Temporary Chat binding not found for the conversation view";
    for (change, reason) in [
        (
            "(cfg)=>{document.querySelector('#view').__reactFiber$PUBLIC.memoizedProps.isTemporaryChat=false;}",
            not_temporary,
        ),
        (
            "(cfg)=>{document.querySelector('#view').__reactFiber$PUBLIC.memoizedProps.isSharedConversation=true;}",
            "Conversation view is not confirmed unshared",
        ),
        (
            "(cfg)=>{document.querySelector('#view').__reactFiber$PUBLIC.memoizedProps.isWorkConversation=true;}",
            "Conversation view is not confirmed outside Work",
        ),
        (
            "(cfg)=>{document.querySelector('#view').__reactFiber$PUBLIC.memoizedProps.scrollStateConversationId='PUBLIC-other';}",
            unbound,
        ),
        (
            "(cfg)=>{document.querySelector('#view').__reactFiber$PUBLIC.return.stateNode.current={};}",
            unbound,
        ),
        (
            "(cfg)=>{const n=document.createElement('div');n.textContent='PUBLIC conflicting view';document.querySelector('main').append(n);const f=document.querySelector('#view').__reactFiber$PUBLIC;n.__reactFiber$PUBLIC={return:f.return,memoizedProps:{...f.memoizedProps,isTemporaryChat:false}};}",
            not_temporary,
        ),
    ] {
        mount(page, ACTIVE, "/c/PUBLIC-id", current_view).await?;
        page.evaluate_with_arguments(
            &format!("(cfg)=>{{ ({change})(cfg); return true; }}"),
            &json!([{}]),
            SHORT,
            cancel,
        )
        .await?;
        refuses(page, SHORT, reason).await.with_context(|| {
            format!("Accepted or misnamed conflicting or stale React view: {change}")
        })?;
    }
    // A slow renderer can make the deadline cut the last re-read short. The view stays unbound,
    // and from 200 ms each read of it holds the renderer until 1.5 s, past require's 600 ms.
    mount(page, ACTIVE, "/c/PUBLIC-id", current_view).await?;
    page.evaluate_with_arguments("(cfg)=>{const node=document.querySelector('#view'),fiber=node.__reactFiber$PUBLIC,start=Date.now();fiber.memoizedProps.scrollStateConversationId='PUBLIC-other';delete node.__reactFiber$PUBLIC;Object.defineProperty(node,'__reactFiber$PUBLIC',{configurable:true,enumerable:true,get(){if(Date.now()-start>200)while(Date.now()<start+1500){}return fiber;}});return true;}",&json!([{}]),SHORT,cancel).await?;
    // It stays a stalled read, which the answer wait rides out.
    let stalled = require(page, Duration::from_millis(600), cancel)
        .await
        .unwrap_err();
    anyhow::ensure!(
        stalled
            .downcast_ref::<crate::cdp::PageReadStalled>()
            .is_some(),
        "A deadline-cut re-read is no longer a stalled read: {stalled:#}"
    );
    mount(page, ACTIVE, "/c/PUBLIC-id", current_view).await?;
    page.evaluate_with_arguments("(cfg)=>{const node=document.querySelector('#view'),fiber=node.__reactFiber$PUBLIC,start=Date.now();fiber.memoizedProps.scrollStateConversationId='PUBLIC-other';delete node.__reactFiber$PUBLIC;Object.defineProperty(node,'__reactFiber$PUBLIC',{configurable:true,enumerable:true,get(){if(Date.now()-start>200)while(Date.now()<start+1500){}return fiber;}});return true;}",&json!([{}]),SHORT,cancel).await?;
    refuses(page, Duration::from_millis(600), unbound)
        .await
        .context("Misnamed an unknown view whose last re-read the deadline cut short")?;
    // From 10 November 2026 ChatGPT keys the view by its local client ID and names the server
    // ID only in its history; scrollStateConversationId is gone.
    let history_view = current_view.replace(
        "scrollStateConversationId:'PUBLIC-id'",
        "conversationId:'local-chatgpt:11111111-2222-4333-8444-555555555555',history:{serverConversationId:'PUBLIC-id'}",
    );
    for (setup, expected, reason) in [
        (history_view.clone(), json!(true), None),
        // The 10 November 2026 failure: the view's server ID does not bind it to the route.
        (
            history_view.replace(
                "serverConversationId:'PUBLIC-id'",
                "serverConversationId:'PUBLIC-other'",
            ),
            json!(null),
            Some(unbound),
        ),
        (
            history_view.replace("isTemporaryChat:true", "isTemporaryChat:false"),
            json!(false),
            Some(not_temporary),
        ),
    ] {
        mount(page, ACTIVE, "/c/PUBLIC-id", &setup).await?;
        let state = page.evaluate(PROBE, SHORT, cancel).await?;
        assert_eq!(state["state"], expected, "History-bound view: {setup}");
        assert_eq!(
            state["reason"],
            json!(reason),
            "History-bound view: {setup}"
        );
        if let Some(reason) = reason {
            refuses(page, UNKNOWN, reason).await?;
        }
    }
    Ok(())
}
/// A copy action reads only the current message's Markdown, in either DOM order, and a Copy
/// button still showing 'Copied' ignores clicks until it resets.
async fn copy_action_cases(
    page: &Cdp,
    reservation: &RendererReservation,
    copy: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    // Multiple actions cannot substitute a different message's Markdown, in either DOM order.
    for historical in [false, true] {
        let copy = if historical {
            format!(
                "(cfg)=>{{window.PUBLIC_copyResult=null;({})(cfg).then(value=>window.PUBLIC_copyResult=value,error=>window.PUBLIC_copyResult={{error:String(error)}});return true;}}",
                include_str!("../browser-scripts/historical-copy-markdown.js")
            )
        } else {
            copy.to_owned()
        };
        for (html, expected) in [
            (
                r#"<div data-message-author-role="assistant" data-message-id="PUBLIC-assistant"><button id="correct" data-testid="copy-turn-action-button">Copy</button></div><div data-message-author-role="assistant" data-message-id="PUBLIC-other"><button id="wrong" data-testid="copy-turn-action-button">Copy</button></div>"#,
                true,
            ),
            (
                r#"<div data-message-author-role="assistant" data-message-id="PUBLIC-other"><button id="wrong" data-testid="copy-turn-action-button">Copy</button></div><div data-message-author-role="assistant" data-message-id="PUBLIC-assistant"><button id="correct" data-testid="copy-turn-action-button">Copy</button></div>"#,
                true,
            ),
            (
                r#"<div data-message-author-role="assistant" data-message-id="PUBLIC-assistant"><button id="correct" data-testid="copy-turn-action-button">Copy</button><button id="wrong" data-testid="copy-turn-action-button">Copy</button></div>"#,
                false,
            ),
            (
                r#"<div data-message-author-role="assistant" data-message-id="PUBLIC-assistant">PUBLIC answer</div><button id="correct" data-testid="copy-turn-action-button">Copy</button><button id="wrong" data-testid="copy-turn-action-button">Copy</button>"#,
                false,
            ),
            (
                r#"<div data-message-author-role="assistant" data-message-id="PUBLIC-assistant"><button id="correct" data-testid="copy-turn-action-button">Copy</button></div><div data-message-author-role="assistant" data-message-id="PUBLIC-assistant"><button id="wrong" data-testid="copy-turn-action-button">Copy</button></div>"#,
                false,
            ),
            (
                r#"<div data-message-author-role="assistant" data-message-id="PUBLIC-assistant"><pre><button id="wrong" data-testid="copy-turn-action-button">Copy code</button></pre><button id="correct" data-testid="copy-turn-action-button">Copy</button></div>"#,
                true,
            ),
            (
                r#"<div data-content-search-unit-key="PUBLIC:1:user"><div class="turn-action-controls"><button id="wrong" aria-label="Copy message"></button></div></div><div data-content-search-unit-key="PUBLIC:2:assistant" data-chatgpt-search-message-ids="PUBLIC-assistant PUBLIC-assistant">PUBLIC answer<button id="wrong" aria-label="Copy code"></button></div><div class="turn-action-controls"><button id="correct" aria-label="Copy"></button></div>"#,
                true,
            ),
        ] {
            page.evaluate_with_arguments(r#"(cfg)=>{document.querySelector('[data-turn-key]')?.remove();const turn=document.createElement('article');turn.setAttribute('data-turn-key','PUBLIC-turn');turn.innerHTML=cfg.html;window.PUBLIC_copyClicks=0;for(const button of turn.querySelectorAll('button'))button.onclick=()=>{window.PUBLIC_copyClicks++;if(button.getAttribute('aria-label')==='Copy')button.setAttribute('aria-label','Copied');navigator.clipboard.writeText(button.id==='correct'?'PUBLIC exact answer':'PUBLIC wrong answer');};document.querySelector('main').append(turn);return true;}"#,&json!([{"html":html}]),SHORT,cancel).await?;
            let mut cfg = json!({"owner":reservation.owner(),"receipt":{"conversation":{"origin":"https://chatgpt.com","conversationId":null}},"meta":{"messageId":"PUBLIC-assistant","turnId":"PUBLIC-turn"},"captureToken":uuid::Uuid::new_v4().to_string(),"timeoutMs":5000,"action":"prepare"});
            if historical {
                let prepared = page
                    .evaluate_with_arguments(
                        include_str!("../browser-scripts/historical-copy-markdown.js"),
                        &json!([cfg]),
                        SHORT,
                        cancel,
                    )
                    .await?;
                assert_eq!(prepared["prepared"], true);
            }
            cfg["action"] = json!("run");
            page.evaluate_with_arguments(&copy, &json!([cfg]), SHORT, cancel)
                .await?;
            let deadline = Instant::now() + SHORT;
            let result = loop {
                let result = page
                    .evaluate_with_arguments(
                        "(cfg)=>window.PUBLIC_copyResult",
                        &json!([{}]),
                        SHORT,
                        cancel,
                    )
                    .await?;
                if !result.is_null() {
                    break result;
                }
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "Exact copy fixture did not settle"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            };
            let clicks = page
                .evaluate_with_arguments(
                    "(cfg)=>window.PUBLIC_copyClicks",
                    &json!([{}]),
                    SHORT,
                    cancel,
                )
                .await?;
            assert_eq!(
                clicks,
                usize::from(expected),
                "Wrong copy action clicked: {result}"
            );
            if expected {
                assert_eq!(result["markdown"], "PUBLIC exact answer");
            } else {
                assert_eq!(result["status"], "ambiguous-copy-control");
            }
        }
    }
    page.evaluate_with_arguments(r#"(cfg)=>{document.querySelector('[data-turn-key]')?.remove();const turn=document.createElement('article');turn.setAttribute('data-turn-key','PUBLIC-turn');turn.innerHTML='<div data-message-author-role="assistant" data-message-id="PUBLIC-assistant">PUBLIC answer</div>';document.querySelector('main').append(turn);return true;}"#,&json!([{}]),SHORT,cancel).await?;
    let historical = include_str!("../browser-scripts/historical-copy-markdown.js");
    let mut cfg = json!({"receipt":{"conversation":{"origin":"https://chatgpt.com","conversationId":null}},"meta":{"messageId":"PUBLIC-assistant","turnId":"PUBLIC-turn"},"captureToken":uuid::Uuid::new_v4().to_string(),"timeoutMs":300,"action":"prepare"});
    let prepared = page
        .evaluate_with_arguments(historical, &json!([cfg]), SHORT, cancel)
        .await?;
    assert_eq!(prepared["prepared"], true);
    cfg["action"] = json!("run");
    let expired = page
        .evaluate_with_arguments(historical, &json!([cfg]), SHORT, cancel)
        .await?;
    assert_eq!(expired["status"], "missing-button", "{expired}");
    // A Copy still reading 'Copied' from an earlier capture ignores clicks until it resets.
    page.evaluate_with_arguments(r#"(cfg)=>{document.querySelector('[data-turn-key]')?.remove();const turn=document.createElement('article');turn.setAttribute('data-turn-key','PUBLIC-turn');turn.innerHTML='<div data-content-search-unit-key="PUBLIC:2:assistant" data-chatgpt-search-message-ids="PUBLIC-assistant">PUBLIC answer</div><div class="turn-action-controls"><button aria-label="Copied"></button></div>';const button=turn.querySelector('button');button.onclick=()=>{if(button.getAttribute('aria-label')==='Copy'){button.setAttribute('aria-label','Copied');navigator.clipboard.writeText('PUBLIC reset answer');}};setTimeout(()=>button.setAttribute('aria-label','Copy'),300);document.querySelector('main').append(turn);return true;}"#,&json!([{}]),SHORT,cancel).await?;
    let mut cfg = json!({"receipt":{"conversation":{"origin":"https://chatgpt.com","conversationId":null}},"meta":{"messageId":"PUBLIC-assistant","turnId":"PUBLIC-turn"},"captureToken":uuid::Uuid::new_v4().to_string(),"timeoutMs":2000,"action":"prepare"});
    let prepared = page
        .evaluate_with_arguments(historical, &json!([cfg]), SHORT, cancel)
        .await?;
    assert_eq!(prepared["prepared"], true);
    cfg["action"] = json!("run");
    let reset = page
        .evaluate_with_arguments(historical, &json!([cfg]), SHORT, cancel)
        .await?;
    assert_eq!(reset["markdown"], "PUBLIC reset answer", "{reset}");
    Ok(())
}

async fn generic_upload_input_cases(page: &Cdp, file: &std::path::Path) -> Result<()> {
    let cancel = CancellationToken::new();
    let html = ACTIVE.replace(
        "<input type='file' id='PUBLIC-file'>",
        "<input type='file' accept='image/*' id='PUBLIC-camera'><input type='file' accept='image/*,video/*' multiple><input type='file' accept='image/*' multiple><input type='file' accept='' multiple id='PUBLIC-file'>",
    );
    for case in [
        "typed",
        "bare",
        "bare-wrong-name",
        "bare-ambiguous",
        "nested-controls",
        "nested-wrong-name",
        "nested-ambiguous",
        "nested-reset-foreign",
        "nested-replaced-form",
    ] {
        let setup = "(cfg)=>{sessionStorage.removeItem('oracle:target-claim');window.PUBLIC_uploadInputs=[];window.PUBLIC_removeClicks=0;document.querySelector('form').addEventListener('change',event=>{if(event.target.type!=='file')return;window.PUBLIC_uploadInputs.push(event.target.id);if(event.target.id!=='PUBLIC-file')return;for(const file of event.target.files){const chip=document.createElement('div');chip.dataset.testid='attachment-chip';chip.textContent=file.name;const remove=document.createElement('button');remove.type='button';remove.setAttribute('aria-label','Remove file '+file.name);remove.textContent='Remove';remove.onclick=()=>{window.PUBLIC_removeClicks++;chip.remove();};chip.append(remove);document.querySelector('form').append(chip);}});}";
        let setup = if case != "typed" {
            setup
                .replace("chip.dataset.testid='attachment-chip';", "")
                .replace("'Remove file '", "'Remove '")
        } else {
            setup.into()
        };
        let setup = match case {
            "bare-wrong-name" | "nested-wrong-name" => setup.replace("'Remove '+file.name", "'Remove PUBLIC-other.txt'"),
            "bare-ambiguous" | "nested-ambiguous" => setup.replace("chip.append(remove);", "const extra=remove.cloneNode(true);extra.setAttribute('aria-label','Remove PUBLIC-other.txt');chip.append(extra);chip.append(remove);"),
            _ => setup,
        };
        let nested = case.starts_with("nested-");
        let case_html = if nested {
            // The input remains in the same form, outside the editor/send wrapper.
            // Its first attachment makes that smaller wrapper newly match the old heuristic.
            ACTIVE
                .replace("<input type='file' id='PUBLIC-file'>", "")
                .replace(
                    "<form>",
                    "<form><input type='file' id='PUBLIC-file'><div id='PUBLIC-nested'>",
                )
                .replace("</form>", "</div></form>")
        } else {
            html.clone()
        };
        let setup = if nested {
            setup.replace(
                "document.querySelector('form').append(chip);",
                "document.querySelector('#PUBLIC-nested').append(chip);",
            )
        } else {
            setup
        };
        let setup = if case == "nested-replaced-form" {
            setup.replace("document.querySelector('#PUBLIC-nested').append(chip);", "document.querySelector('#PUBLIC-nested').append(chip);const form=document.querySelector('form');form.replaceWith(form.cloneNode(true));")
        } else {
            setup
        };
        mount(page, &case_html, "/", &setup).await?;
        let mut reservation = RendererReservation::acquire(
            page.clone(),
            uuid::Uuid::new_v4().to_string(),
            SHORT,
            &cancel,
        )
        .await?;
        let mut upload = browser_dom::UploadFile::open(file)?;
        let manifest = browser_dom::upload(
            &mut reservation,
            &mut upload,
            &browser_dom::navigation("https://chatgpt.com/")?,
            if matches!(
                case,
                "typed" | "bare" | "nested-controls" | "nested-reset-foreign"
            ) {
                SHORT
            } else {
                Duration::from_millis(300)
            },
            &cancel,
        )
        .await;
        if !matches!(
            case,
            "typed" | "bare" | "nested-controls" | "nested-reset-foreign"
        ) {
            anyhow::ensure!(
                manifest.is_err(),
                "Unrelated or ambiguous bare attachment control was accepted: {case}"
            );
            anyhow::ensure!(
                reservation.settled_before_dispatch() == (case != "nested-replaced-form"),
                "Rejected bare attachment guard/evidence cleanup did not settle: {case}"
            );
            page.evaluate(
                "sessionStorage.removeItem('oracle:target-claim');true",
                SHORT,
                &cancel,
            )
            .await?;
            continue;
        }
        let manifest = manifest.with_context(|| format!("PUBLIC generic upload case {case}"))?;
        assert_eq!(manifest["name"], upload.name);
        let selected = page
            .evaluate("window.PUBLIC_uploadInputs", SHORT, &cancel)
            .await?;
        assert_eq!(selected, json!(["PUBLIC-file"]));
        assert_eq!(
            reservation.state(),
            crate::browser_renderer::DispatchState::NotStarted
        );
        let nav = browser_dom::navigation("https://chatgpt.com/")?;
        if case == "nested-controls" {
            let prepared = PreparedPrompt::stage(
                &mut reservation,
                "PUBLIC nested attachment preparation",
                &nav,
                &[browser_dom::receipt_expectation(&manifest, false)?],
                SHORT,
                &cancel,
            )
            .await?;
            prepared.arm_send(&mut reservation, SHORT, &cancel).await?;
            reservation
                .evaluate_mutation(
                    "()=>{window.__oracleAttachmentDispatchGuard.cleanup();return true;}",
                    json!({}),
                    SHORT,
                    &cancel,
                )
                .await?;
            prepared.cleanup_witness(&reservation, false, SHORT).await?;
            prepared.cleanup(&mut reservation, SHORT).await?;
        }
        if case == "nested-reset-foreign" {
            reservation.evaluate_mutation(
                "()=>{const extra=document.createElement('button');extra.type='button';extra.setAttribute('aria-label','Remove PUBLIC-foreign.txt');extra.textContent='Foreign';document.querySelector('form').append(extra);return true;}",
                json!({}), SHORT, &cancel,
            ).await?;
        }
        let reset =
            browser_dom::reset_uploads(&mut reservation, &[manifest], &nav, SHORT, &cancel).await;
        if case == "nested-reset-foreign" {
            anyhow::ensure!(
                reset.is_err(),
                "Reset accepted an unowned bare removal control"
            );
            assert_eq!(
                page.evaluate("window.PUBLIC_removeClicks", SHORT, &cancel)
                    .await?,
                0
            );
            page.evaluate(
                "sessionStorage.removeItem('oracle:target-claim');true",
                SHORT,
                &cancel,
            )
            .await?;
            continue;
        }
        reset?;
        assert_eq!(page.evaluate("({clicks:window.PUBLIC_removeClicks,files:document.querySelector('#PUBLIC-file').files.length,evidence:window.__oracleAttachmentEvidence.size})", SHORT, &cancel).await?, json!({"clicks":1,"files":0,"evidence":0}));
        reservation.release_clean(SHORT).await?;
        page.evaluate(
            "sessionStorage.removeItem('oracle:target-claim');true",
            SHORT,
            &cancel,
        )
        .await?;
    }
    Ok(())
}

/// Reference clearStaleChatGptConversationCookies on installed Chrome: only the unused
/// synthetic conversation cookie of this disposable profile is deleted.
async fn stale_conversation_cookie_case(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    for name in ["conv_key_PUBLIC-stale", "conv_key_PUBLIC-kept"] {
        let set = page
            .call(
                "Network.setCookie",
                json!({"name":name,"value":"PUBLIC-cookie-value","url":"https://chatgpt.com/","secure":true}),
                SHORT,
                &cancel,
            )
            .await?;
        anyhow::ensure!(set["success"] == true, "Synthetic cookie was not stored");
    }
    let lines = crate::browser_auth::clear_stale_conversation_cookies(
        &page.browser_scope(),
        page,
        &[Some("PUBLIC-kept".into())],
        SHORT,
        &cancel,
    )
    .await;
    anyhow::ensure!(
        lines == ["[cookies] Cleared 1 stale ChatGPT conversation cookie."],
        "{lines:?}"
    );
    let names = |reply: Value| -> Vec<String> {
        reply["cookies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|cookie| cookie["name"].as_str().map(str::to_owned))
            .collect()
    };
    let remaining = names(
        page.call(
            "Network.getCookies",
            json!({"urls":["https://chatgpt.com/"]}),
            SHORT,
            &cancel,
        )
        .await?,
    );
    anyhow::ensure!(remaining == ["conv_key_PUBLIC-kept"], "{remaining:?}");
    page.call(
        "Network.deleteCookies",
        json!({"name":"conv_key_PUBLIC-kept","url":"https://chatgpt.com/"}),
        SHORT,
        &cancel,
    )
    .await?;
    Ok(())
}

/// Reference activateComposerPlus: the composer mounts its file input only after one trusted
/// '+' activation, and the upload then uses that input exactly once.
/// Remote hosts receive bytes through the page. Two chunks prove ordered reassembly, and the
/// counted native setter proves no local path was handed to the browser.
async fn data_transfer_upload_case(page: &Cdp, dir: &std::path::Path) -> Result<()> {
    let cancel = CancellationToken::new();
    let path = dir.join("PUBLIC-transfer.txt");
    let content = "PUBLIC transfer bytes ".repeat(40_000);
    std::fs::write(&path, &content)?; // NOSONAR: test setup on a local temporary file
    let setup = "(cfg)=>{sessionStorage.removeItem('oracle:target-claim');window.PUBLIC_setterCalls=0;window.PUBLIC_received=null;const descriptor=Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'files');window.PUBLIC_filesDescriptor=descriptor;Object.defineProperty(HTMLInputElement.prototype,'files',{configurable:true,get(){return descriptor.get.call(this);},set(value){window.PUBLIC_setterCalls++;descriptor.set.call(this,value);}});const form=document.querySelector('form');form.addEventListener('change',event=>{if(event.target.type!=='file')return;const file=event.target.files[0];file.text().then(text=>{window.PUBLIC_received={name:file.name,type:file.type,size:file.size,text};});const chip=document.createElement('div');chip.dataset.testid='attachment-chip';chip.textContent=file.name;const remove=document.createElement('button');remove.type='button';remove.setAttribute('aria-label','Remove file '+file.name);remove.textContent='Remove';chip.append(remove);form.append(chip);});}";
    let restore = "Object.defineProperty(HTMLInputElement.prototype,'files',window.PUBLIC_filesDescriptor);sessionStorage.removeItem('oracle:target-claim');true";
    let result = async {
        mount(page, ACTIVE, "/", setup).await?;
        let mut reservation = RendererReservation::acquire(
            page.clone(),
            uuid::Uuid::new_v4().to_string(),
            SHORT,
            &cancel,
        )
        .await?;
        let mut upload = browser_dom::UploadFile::open(&path)?;
        upload.data_transfer = true;
        let nav = browser_dom::navigation("https://chatgpt.com/")?;
        let manifest = browser_dom::upload(&mut reservation, &mut upload, &nav, SHORT, &cancel)
            .await
            .context("PUBLIC data-transfer upload")?;
        assert_eq!(manifest["bytes"], content.len());
        let deadline = tokio::time::Instant::now() + SHORT;
        let received = loop {
            let received = page.evaluate("window.PUBLIC_received", SHORT, &cancel).await?;
            if !received.is_null() {
                break received;
            }
            anyhow::ensure!(tokio::time::Instant::now() < deadline, "Transferred file was not readable");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(
            received,
            json!({"name":"PUBLIC-transfer.txt","type":"text/plain","size":content.len(),"text":content})
        );
        assert_eq!(page.evaluate("window.PUBLIC_setterCalls", SHORT, &cancel).await?, 1);
        assert_eq!(
            reservation.state(),
            crate::browser_renderer::DispatchState::NotStarted
        );
        reservation.release_clean(SHORT).await?;
        page.evaluate("sessionStorage.removeItem('oracle:target-claim');true", SHORT, &cancel)
            .await?;
        // The reference cap is refused before any page work.
        let large = dir.join("PUBLIC-large.bin");
        std::fs::File::create(&large)?.set_len(20 * 1024 * 1024 + 1)?; // NOSONAR: test setup on a local temporary file
        let mut reservation = RendererReservation::acquire(
            page.clone(),
            uuid::Uuid::new_v4().to_string(),
            SHORT,
            &cancel,
        )
        .await?;
        let mut upload = browser_dom::UploadFile::open(&large)?;
        upload.data_transfer = true;
        let refused = browser_dom::upload(&mut reservation, &mut upload, &nav, SHORT, &cancel)
            .await
            .unwrap_err();
        assert_eq!(
            refused.to_string(),
            "Attachment PUBLIC-large.bin is too large for data transfer (20971521 bytes). Maximum size is 20971520 bytes."
        );
        assert_eq!(
            reservation.state(),
            crate::browser_renderer::DispatchState::NotStarted
        );
        assert_eq!(page.evaluate("window.PUBLIC_setterCalls", SHORT, &cancel).await?, 1);
        // A clean release proves the refusal left no upload work or quarantine behind.
        reservation.release_clean(SHORT).await?;
        Ok(())
    }
    .await;
    page.evaluate(restore, SHORT, &cancel).await?;
    result
}
async fn plus_menu_upload_case(page: &Cdp, file: &std::path::Path) -> Result<()> {
    let cancel = CancellationToken::new();
    let html = ACTIVE.replace(
        "<input type='file' id='PUBLIC-file'>",
        "<button type='button' id='composer-plus-btn' aria-label='Add files and more'>+</button>",
    );
    let setup = "(cfg)=>{sessionStorage.removeItem('oracle:target-claim');window.PUBLIC_uploadInputs=[];window.PUBLIC_plusClicks=0;const form=document.querySelector('form');document.querySelector('#composer-plus-btn').addEventListener('click',()=>{window.PUBLIC_plusClicks++;if(!document.querySelector('#PUBLIC-file')){const input=document.createElement('input');input.type='file';input.id='PUBLIC-file';form.append(input);}});form.addEventListener('change',event=>{if(event.target.type!=='file')return;window.PUBLIC_uploadInputs.push(event.target.id);for(const file of event.target.files){const chip=document.createElement('div');chip.dataset.testid='attachment-chip';chip.textContent=file.name;const remove=document.createElement('button');remove.type='button';remove.setAttribute('aria-label','Remove file '+file.name);remove.textContent='Remove';chip.append(remove);form.append(chip);}});}";
    mount(page, &html, "/", setup).await?;
    let mut reservation = RendererReservation::acquire(
        page.clone(),
        uuid::Uuid::new_v4().to_string(),
        SHORT,
        &cancel,
    )
    .await?;
    let mut upload = browser_dom::UploadFile::open(file)?;
    let manifest = browser_dom::upload(
        &mut reservation,
        &mut upload,
        &browser_dom::navigation("https://chatgpt.com/")?,
        SHORT,
        &cancel,
    )
    .await
    .context("PUBLIC composer plus upload")?;
    assert_eq!(manifest["name"], upload.name);
    assert_eq!(
        page.evaluate(
            "({plus:window.PUBLIC_plusClicks,inputs:window.PUBLIC_uploadInputs})",
            SHORT,
            &cancel
        )
        .await?,
        json!({"plus":1,"inputs":["PUBLIC-file"]})
    );
    assert_eq!(
        reservation.state(),
        crate::browser_renderer::DispatchState::NotStarted
    );
    reservation.release_clean(SHORT).await?;
    page.evaluate(
        "sessionStorage.removeItem('oracle:target-claim');true",
        SHORT,
        &cancel,
    )
    .await?;
    Ok(())
}

/// The ChatGPT composer and tools menu captured live on 27 October 2026 (labels, roles,
/// attributes and nesting kept; Tailwind classes trimmed except the row content class).
/// Each menu button holds a row div whose class contains 'menu-item' and whose text is
/// the button's label, and selecting Web search appends an inline pill and one space.
const SEARCH_COMPOSER: &str = "<main><header data-app-shell-titlebar='true'><button aria-label='Turn off temporary chat'>Temporary</button></header><form data-chatgpt-composer='' data-composer-placement='home'><div contenteditable='true' role='textbox' aria-label='Ask ChatGPT' aria-multiline='true' class='ProseMirror' data-composer-markdown=''><p><br class='ProseMirror-trailingBreak'></p></div><button type='button' aria-label='Add files and more' aria-expanded='false' data-composer-navigation-target='add-context' data-state='closed'>+</button><button type='button' id='radix-PUBLIC' aria-label='Select ChatGPT model' aria-haspopup='menu' aria-expanded='false' data-state='closed'>Thinking effort</button><button type='submit' data-testid='send-button' aria-label='Send'>Send</button></form></main>";
const SEARCH_MENU_SETUP: &str = r#"(cfg)=>{
  sessionStorage.removeItem('oracle:target-claim');
  window.PUBLIC_searchClicks=0;
  const plus=document.querySelector('form button[aria-label="Add files and more"]');
  const row=(label,description)=>`<button class="text-default outline-hidden cursor-interaction flex w-full shrink-0 items-center" type="button" data-list-navigation-item="true"><div data-menu-row-content="true" class="flex w-full min-w-0 items-center gap-[var(--spacing-menu-item-content,calc(var(--spacing)*1.5))]"><span data-leading-icon-slot="menu" class="inline-flex flex-none items-center justify-center"></span><span class="flex-1 min-w-0 truncate"><span class="flex min-w-0 items-center gap-menu-row-content"><span class="min-w-0 truncate shrink-0">${label}</span><span class="min-w-0 flex-1 truncate text-sm text-codex-description">${description}</span></span></span></div></button>`;
  plus.addEventListener('click',()=>{
    if(document.querySelector('[class*="ComposerTopMenuShell"]'))return;
    plus.setAttribute('data-state','open');plus.setAttribute('aria-expanded','true');
    const host=document.createElement('div');
    host.innerHTML=`<div><div data-composer-overlay-floating-ui="true" class="ComposerTopMenuShell-ZaKxCC max-h-[inherit]"><div class="flex flex-col overflow-hidden"><div class="vertical-scroll-fade-mask flex w-full flex-1 flex-col overflow-y-auto" data-mention-list-scroll-area=""><div data-mention-section-id="chatgpt-primary"><div data-mention-section-items="true">${row('Add photos &amp; files','Upload from computer')}${row('Add from library','Browse and search your files')}${row('Web search','Find real-time news and info')}</div></div><div data-mention-section-id="plugins"><div data-mention-section-items="true">${row('Data','Answer questions with data')}</div></div></div></div></div></div>`;
    document.body.append(host);
    const search=Array.from(host.querySelectorAll('button')).find(node=>node.textContent==='Web searchFind real-time news and info');
    search.addEventListener('click',()=>{
      window.PUBLIC_searchClicks++;
      host.remove();plus.setAttribute('data-state','closed');plus.setAttribute('aria-expanded','false');
      const pill=document.createElement('span');
      for(const [name,value] of [['data-inline-selection-pill',''],['data-system-hint-type','search'],['data-system-hint-label','Web search'],['data-prompt-link-href','chatgpt-system-hint://search'],['data-prompt-link-label','Web search'],['class','Mention-hIgCkC'],['data-appearance','inline-mention'],['contenteditable','false']])pill.setAttribute(name,value);
      pill.innerHTML='<span class="IconContainer-K62H88" contenteditable="false"></span><span class="Label-arpLwJ">Web search</span>';
      document.querySelector('form [contenteditable="true"] p').append(pill,document.createTextNode(' '));
    });
  });
}"#;

async fn web_search_captured_menu_case(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    mount(page, SEARCH_COMPOSER, "/", SEARCH_MENU_SETUP).await?;
    let mut reservation = RendererReservation::acquire(
        page.clone(),
        uuid::Uuid::new_v4().to_string(),
        SHORT,
        &cancel,
    )
    .await?;
    let mut prompt = PreparedPrompt::stage(
        &mut reservation,
        "PUBLIC web search prompt",
        &browser_dom::navigation("https://chatgpt.com/")?,
        &[],
        SHORT,
        &cancel,
    )
    .await?;
    let selected = prompt
        .activate_search(&mut reservation, SHORT, &cancel)
        .await
        .context("Captured Web search menu")?;
    assert!(selected, "Web search was reported as already selected");
    assert_eq!(
        page.evaluate("({clicks:window.PUBLIC_searchClicks,pills:document.querySelectorAll('form [data-inline-selection-pill][data-system-hint-type=\"search\"]').length,menus:document.querySelectorAll('[class*=\"ComposerTopMenuShell\"]').length})", SHORT, &cancel)
            .await?,
        json!({"clicks":1,"pills":1,"menus":0})
    );
    // The send guard re-reads the staged prompt with the pill and its space present.
    prompt.arm_send(&mut reservation, SHORT, &cancel).await?;
    reservation
        .evaluate_mutation(
            "()=>{window.__oracleAttachmentDispatchGuard.cleanup();return true;}",
            json!({}),
            SHORT,
            &cancel,
        )
        .await?;
    assert_eq!(
        reservation.state(),
        crate::browser_renderer::DispatchState::NotStarted
    );
    prompt.cleanup_witness(&reservation, false, SHORT).await?;
    prompt.cleanup(&mut reservation, SHORT).await?;
    reservation.release_clean(SHORT).await?;
    page.evaluate(
        "sessionStorage.removeItem('oracle:target-claim');true",
        SHORT,
        &cancel,
    )
    .await?;
    Ok(())
}

/// The unified ChatGPT picker as captured on 27 October 2026 (classes removed): a simple view
/// with the Power slider and an inert model view whose radios keep their layout. Selecting
/// GPT-6's top Power step, labelled Pro, also checks the Pro radio. Updates happen in place,
/// as React's do, so retained-node checks see one control. `japanese` gives the trigger the
/// ja-JP composer's attributes (Oracle, 5 November 2026): a translated aria-label and only the
/// composer-scoped navigation target. `decoy` adds a second composer pill ahead of it.
const PRO_PICKER_SETUP: &str = r#"(cfg)=>{
  sessionStorage.removeItem('oracle:target-claim');
  const state=window.PUBLIC_picker=Object.assign({model:'GPT-6',level:2,max:4},cfg);
  const names=['Light','Medium','High','Extra High','Pro'];
  const trigger=document.createElement('button');
  trigger.type='button';
  trigger.id='PUBLIC-trigger';
  const identity=state.japanese?{'aria-label':'ChatGPT モデルを選択','data-composer-navigation-target':'reasoning'}:{'aria-label':'Select ChatGPT model','data-codex-intelligence-trigger':'true'};
  for(const [name,value] of Object.entries({...identity,'aria-haspopup':'menu','aria-expanded':'false','data-state':'closed'}))trigger.setAttribute(name,value);
  trigger.innerHTML='<span>Thinking effort</span><span aria-hidden="true"></span>';
  const form=document.querySelector('form');
  if(state.japanese)form.setAttribute('data-chatgpt-composer','');
  if(state.decoy)form.insertAdjacentHTML('beforeend',`<button type="button" class="__composer-pill"${state.decoy==='menu'?' aria-haspopup="menu"':''}>Thinking</button>`);
  form.append(trigger);
  const radio=(label)=>`<div role="menuitemradio" aria-checked="false" tabindex="-1" data-orientation="vertical" data-radix-collection-item=""${label==='Pro'&&state.max<4?' aria-disabled="true" data-disabled=""':''}><div data-menu-row-content="true"><span>${label}</span></div></div>`;
  let wrapper=null;
  const close=()=>{if(state.stuck)return;wrapper?.remove();wrapper=null;trigger.setAttribute('aria-expanded','false');trigger.setAttribute('data-state','closed');};
  const update=()=>{
    const name=names[state.level];
    trigger.lastChild.textContent=name;
    if(!wrapper)return;
    wrapper.querySelector('[role=status]').textContent=`${name}, ${state.level+1} of ${state.max+1}.`;
    wrapper.querySelector('[data-effort-only]').textContent=name;
    wrapper.querySelector('[role=slider]').setAttribute('aria-valuenow',String(state.level));
    for(const row of wrapper.querySelectorAll('[role=menuitemradio]')){
      const checked=row.textContent===state.model;
      row.setAttribute('aria-checked',String(checked));
      if(checked)row.setAttribute('data-model-selected','true');else row.removeAttribute('data-model-selected');
    }
  };
  const view=(simple)=>{
    wrapper.querySelector('[data-model-picker-view]').setAttribute('data-model-picker-view',simple?'simple':'advanced');
    for(const [node,active] of [[wrapper.querySelector('#PUBLIC-simple'),simple],[wrapper.querySelector('#PUBLIC-models'),!simple]]){
      node.setAttribute('aria-hidden',String(!active));
      node.setAttribute('data-active',String(active));
      if(active)node.removeAttribute('inert');else node.setAttribute('inert','');
      for(const inner of node.querySelectorAll('[data-active]'))inner.setAttribute('data-active',String(active));
    }
    const power=wrapper.querySelector('[data-reasoning-slider]');
    if(simple){power.removeAttribute('aria-disabled');power.removeAttribute('data-disabled');}
    else{power.setAttribute('aria-disabled','true');power.setAttribute('data-disabled','');}
  };
  const open=()=>{
    wrapper=document.createElement('div');
    wrapper.setAttribute('data-radix-popper-content-wrapper','');
    const powerMarkup=cfg.wrappedSlider
      ? `<div data-keyboard-focused="false" data-model-picker-power-slider=""><span dir="ltr" data-orientation="horizontal" aria-disabled="false" data-locked="false"><div data-passed=""><div role="menuitem" aria-describedby="PUBLIC-status PUBLIC-hint" aria-keyshortcuts="ArrowLeft ArrowRight" aria-label="Power" data-reasoning-slider="true" tabindex="-1" data-orientation="vertical" data-radix-collection-item=""><span role="slider" aria-valuemin="0" aria-valuemax="${state.max}" aria-orientation="horizontal" data-orientation="horizontal" tabindex="-1" aria-hidden="true" data-radix-collection-item="" aria-valuenow="0"></span></div></div></span></div>`
      : `<div role="menuitem" aria-describedby="PUBLIC-status PUBLIC-hint" aria-keyshortcuts="ArrowLeft ArrowRight" aria-label="Power" data-reasoning-slider="true" tabindex="-1" data-orientation="vertical" data-radix-collection-item=""><div data-menu-row-content="true"><span><div data-keyboard-focused="false" data-model-picker-power-slider=""><span dir="ltr" data-orientation="horizontal" aria-disabled="false" data-locked="false"><span><span role="slider" aria-valuemin="0" aria-valuemax="${state.max}" aria-orientation="horizontal" data-orientation="horizontal" tabindex="-1" aria-hidden="true" data-radix-collection-item="" aria-valuenow="0"></span></span></span></div></span></div></div>`;
    wrapper.innerHTML=`<style>[role=menu] [role=menuitem],[role=menu] [role=menuitemradio],[role=slider]{display:block;min-width:40px;min-height:10px}</style><div data-side="bottom" data-align="center" role="menu" aria-orientation="vertical" data-state="open" data-radix-menu-content="" dir="ltr" id="PUBLIC-menu" aria-labelledby="PUBLIC-trigger" tabindex="-1" data-orientation="vertical"><div data-reduced-motion="false" data-transitions-ready="true" data-model-picker-view="simple"><div id="PUBLIC-simple" aria-hidden="false" data-active="true"><div><div data-active="true"><div data-explicit-model="false" data-inline-model="false" data-effort-header="true" data-ultra-warning-visible="false"><div role="menuitem" aria-label="Select model" data-interactive="true" data-model-picker-view-toggle="true" tabindex="0" data-orientation="vertical" data-radix-collection-item=""><div data-menu-row-content="true"><span><span><span data-power-disabled="false" data-accent="false" data-effort-only="true" data-maximum="false"></span></span></span></div></div></div></div><div data-active="true"><div><span aria-live="polite" id="PUBLIC-status" role="status"></span><span id="PUBLIC-hint">Use Left and Right arrow keys to adjust power</span>${powerMarkup}</div></div></div></div><div id="PUBLIC-models" aria-hidden="true" data-active="false" inert=""><div><div data-active="false"><div>${radio('GPT-6')}${radio('GPT-5.6 Sol')}${radio('GPT-6.2 Sol')}${radio('Pro')}</div></div></div></div></div></div>`;
    document.body.append(wrapper);
    trigger.setAttribute('aria-expanded','true');
    trigger.setAttribute('data-state','open');
    update();
    wrapper.querySelector('[data-model-picker-view-toggle]').addEventListener('click',()=>view(false));
    for(const row of wrapper.querySelectorAll('[role=menuitemradio]'))row.addEventListener('click',()=>{
      if(row.getAttribute('aria-disabled')==='true')return;
      state.model=row.textContent;
      if(state.model==='Pro')state.level=4;
      else if(state.level===4)state.level=3;
      update();
      close();
    });
    wrapper.querySelector('[data-reasoning-slider]').addEventListener('keydown',(event)=>{
      const step={ArrowRight:1,ArrowLeft:-1}[event.key];
      if(!step||!['GPT-6','Pro'].includes(state.model))return;
      state.level=Math.max(0,Math.min(state.max,state.level+step));
      state.model=state.level===4?'Pro':'GPT-6';
      update();
    });
  };
  update();
  trigger.addEventListener('click',()=>wrapper?close():open());
  document.addEventListener('keydown',(event)=>{if(event.key==='Escape')close();});
}"#;

/// Mapping A (27 October 2026): Pro is GPT-6's top Power step, which also checks the Pro radio.
async fn pro_model_picker_cases(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    let picker = async |initial: Value| -> Result<RendererReservation> {
        mount(page, ACTIVE, "/", "()=>{}").await?;
        page.evaluate_with_arguments(
            &format!("(cfg)=>{{ ({PRO_PICKER_SETUP})(cfg); return true; }}"),
            &json!([initial]),
            SHORT,
            &cancel,
        )
        .await?;
        RendererReservation::acquire(
            page.clone(),
            uuid::Uuid::new_v4().to_string(),
            SHORT,
            &cancel,
        )
        .await
    };
    let state = async || {
        page.evaluate(
            "({model:window.PUBLIC_picker.model,level:window.PUBLIC_picker.level,open:Boolean(document.querySelector('[role=menu]'))})",
            SHORT,
            &cancel,
        )
        .await
    };
    // Pro available: GPT-6 High steps up to Pro, which checks the Pro radio.
    // Pro locked: the four-step slider has no Pro, so GPT-6 Extra High.
    // A requested Extra High ends on GPT-6 Extra High whether Pro is available, already
    // selected or locked, so a routine run leaves Pro unused.
    for (start, max, requested, effective, model, level) in [
        (("GPT-6", 2), 4, "pro", "gpt-6-pro", "Pro", 4),
        (("GPT-6", 2), 3, "pro", "gpt-6-astra", "GPT-6", 3),
        (("GPT-6", 2), 4, "extra-high", "gpt-6-astra", "GPT-6", 3),
        (("Pro", 4), 4, "extra-high", "gpt-6-astra", "GPT-6", 3),
        (("GPT-6", 2), 3, "extra-high", "gpt-6-astra", "GPT-6", 3),
        // GPT-6.2 Sol (27 November 2026) is another model, never GPT-6: a request leaves it.
        (("GPT-6.2 Sol", 2), 4, "pro", "gpt-6-pro", "Pro", 4),
        (
            ("GPT-6.2 Sol", 2),
            4,
            "extra-high",
            "gpt-6-astra",
            "GPT-6",
            3,
        ),
    ] {
        let mut reservation = picker(json!({"model":start.0,"level":start.1,"max":max})).await?;
        let (_, thinking, chosen) = reservation
            .select_pair("select", "GPT-6", requested, SHORT, &cancel)
            .await
            .with_context(|| {
                format!(
                    "Select {requested} from {start:?} with a {}-step slider",
                    max + 1
                )
            })?;
        anyhow::ensure!(
            chosen == effective,
            "{requested} from {start:?}, {max}: {chosen}"
        );
        let thinking = serde_json::to_value(&thinking)?;
        anyhow::ensure!(thinking["observedModelLabel"] == model, "{thinking}");
        let after = state().await?;
        anyhow::ensure!(
            after == json!({"model":model,"level":level,"open":false}),
            "{requested} from {start:?}, {max}: {after}"
        );
        reservation.release_clean(SHORT).await?;
    }
    // 11 December 2026 DOM wrap: [data-model-picker-power-slider] wraps [role=menuitem][data-reasoning-slider].
    let mut wrapped = picker(json!({"model":"Pro","level":4,"max":4,"wrappedSlider":true})).await?;
    let observed = wrapped
        .inspect_current_effort("pro", SHORT, &cancel)
        .await?;
    anyhow::ensure!(observed["status"] == "ready", "wrapped inspect: {observed}");
    let (_, _, chosen) = wrapped
        .select_pair("select", "GPT-6", "extra-high", SHORT, &cancel)
        .await
        .context("Select extra-high on wrapped power slider")?;
    anyhow::ensure!(chosen == "gpt-6-astra", "wrapped select: {chosen}");
    anyhow::ensure!(
        state().await? == json!({"model":"GPT-6","level":3,"open":false}),
        "wrapped state after extra-high"
    );
    wrapped.release_clean(SHORT).await?;
    // The Pro radio counts only whilst the slider reads Pro, and only for a Pro target.
    for (model, level, target, status) in [
        ("Pro", 4, "pro", "ready"),
        ("Pro", 4, "extra-high", "selection_unknown"),
        ("Pro", 3, "pro", "selection_unknown"),
        ("GPT-5.6 Sol", 4, "pro", "selection_unknown"),
        ("GPT-6.2 Sol", 4, "pro", "selection_unknown"),
        ("GPT-6.2 Sol", 3, "extra-high", "selection_unknown"),
    ] {
        let mut reservation = picker(json!({"model":model,"level":level})).await?;
        let observed = reservation
            .inspect_current_effort(target, SHORT, &cancel)
            .await?;
        anyhow::ensure!(
            observed["status"] == status,
            "{model} at {level} for {target}: {observed}"
        );
        reservation.release_clean(SHORT).await?;
    }
    // The Japanese trigger is found by its navigation target for selection and inspection,
    // and owns inspection ahead of another composer pill.
    let mut reservation = picker(json!({"japanese":true})).await?;
    let (_, _, chosen) = reservation
        .select_pair("select", "GPT-6", "pro", SHORT, &cancel)
        .await
        .context("Select pair through the Japanese trigger")?;
    anyhow::ensure!(chosen == "gpt-6-pro", "Japanese trigger: {chosen}");
    reservation.release_clean(SHORT).await?;
    let mut reservation =
        picker(json!({"model":"Pro","level":4,"japanese":true,"decoy":true})).await?;
    let observed = reservation
        .inspect_current_effort("pro", SHORT, &cancel)
        .await?;
    anyhow::ensure!(
        observed["status"] == "ready",
        "Japanese trigger beside a decoy pill: {observed}"
    );
    reservation.release_clean(SHORT).await?;
    // A composer pill ahead of the trigger that matches only the legacy fallback selector,
    // `button.__composer-pill[aria-haspopup="menu"]`, does not outrank the named trigger.
    for japanese in [true, false] {
        let mut reservation = picker(json!({"japanese":japanese,"decoy":"menu"})).await?;
        let (_, _, chosen) = reservation
            .select_pair("select", "GPT-6", "pro", SHORT, &cancel)
            .await
            .with_context(|| format!("Select pair beside a menu pill (Japanese: {japanese})"))?;
        anyhow::ensure!(
            chosen == "gpt-6-pro",
            "Trigger beside a menu pill (Japanese: {japanese}): {chosen}"
        );
        reservation.release_clean(SHORT).await?;
        let mut reservation =
            picker(json!({"model":"Pro","level":4,"japanese":japanese,"decoy":"menu"})).await?;
        let observed = reservation
            .inspect_current_effort("pro", SHORT, &cancel)
            .await?;
        anyhow::ensure!(
            observed["status"] == "ready",
            "Inspection beside a menu pill (Japanese: {japanese}): {observed}"
        );
        reservation.release_clean(SHORT).await?;
    }
    // A menu that will not close fails closed and names what stayed open.
    let mut reservation = picker(json!({"stuck":true})).await?;
    let error = reservation
        .select_pair("select", "GPT-6", "pro", SHORT, &cancel)
        .await
        .err()
        .context("A picker that stays open must not pass cleanup")?;
    anyhow::ensure!(
        error.to_string()
            == "Picker cleanup is unconfirmed (model picker, still open: menu-visible); refusing target reuse",
        "{error:#}"
    );
    page.evaluate(
        "sessionStorage.removeItem('oracle:target-claim');true",
        SHORT,
        &cancel,
    )
    .await?;
    Ok(())
}

/// ChatGPT's October 2026 answer renderer (observed 27 October 2026): the inline file link is a
/// `role=link` span with no URL, and the file card names its file only through the card's
/// 'Open preview of <name>' button beside a bare 'Download file' button.
async fn file_card_candidate_cases(page: &Cdp) -> Result<()> {
    let card = |name: &str| {
        format!(
            r#"<span><button type="button" aria-busy="false" aria-label="Open preview of {name}"></button><span><span><span title="{name}">{name}</span><span><span>Document</span></span></span><span><span><button type="button" aria-label="Download file"></button></span></span></span></span>"#
        )
    };
    let files_beside = async |cards: &str, other_turn: &str| -> Result<Value> {
        let html = format!(
            r#"<div><div data-content-search-unit-key="PUBLIC:2:assistant" id="PUBLIC-unit"><p><span role="link" tabindex="0" aria-label="Open Download PUBLIC-L5d.txt"><span>Download</span> <span>PUBLIC-L5d.txt</span></span></p><div>{cards}</div></div><div data-content-search-unit-key="PUBLIC:4:assistant">{other_turn}</div></div>"#
        );
        mount(page, &html, "/c/PUBLIC-files?temporary-chat=true", "").await?;
        page.evaluate(
            &format!(
                "(() => {{ {} ; return serializeFiles(document.getElementById('PUBLIC-unit'), 3).map(file => ({{filename: file.filename, url: file.url, candidateId: file.candidateId}})); }})()",
                include_str!("../browser-scripts/artifact-prelude.js")
            ),
            SHORT,
            &CancellationToken::new(),
        )
        .await
    };
    let files = async |cards: &str| files_beside(cards, "").await;
    // One card: its Download file button is the only candidate, named by the card.
    let one = files(&card("PUBLIC-L5d.txt")).await?;
    anyhow::ensure!(
        one.as_array().map(Vec::len) == Some(1)
            && one[0]["filename"] == "PUBLIC-L5d.txt"
            && one[0]["url"] == "browser-download"
            && one[0]["candidateId"]
                .as_str()
                .is_some_and(|id| id.starts_with("3:")),
        "single file card: {one}"
    );
    // Two cards: each button takes its own card's name.
    let two = files(&(card("PUBLIC-a.txt") + &card("PUBLIC-b.csv"))).await?;
    anyhow::ensure!(
        two.as_array().map(Vec::len) == Some(2)
            && two[0]["filename"] == "PUBLIC-a.txt"
            && two[1]["filename"] == "PUBLIC-b.csv",
        "two file cards: {two}"
    );
    // A Download file button whose nearest card holds two previews has no single name.
    let ambiguous = files(r#"<span><button aria-label="Open preview of PUBLIC-a.txt"></button><button aria-label="Open preview of PUBLIC-b.txt"></button><span><button aria-label="Download file"></button></span></span>"#).await?;
    anyhow::ensure!(ambiguous == json!([]), "ambiguous card: {ambiguous}");
    // A card name that is a path is refused.
    let path = files(&card("PUBLIC/escape.txt")).await?;
    anyhow::ensure!(path == json!([]), "path name: {path}");
    // An orphan Download file button never borrows a sibling card's or another answer's name.
    let orphan = files(
        &(card("PUBLIC-a.txt") + r#"<span><button aria-label="Download file"></button></span>"#),
    )
    .await?;
    anyhow::ensure!(
        orphan.as_array().map(Vec::len) == Some(1) && orphan[0]["filename"] == "PUBLIC-a.txt",
        "orphan beside a card: {orphan}"
    );
    let foreign = files_beside(
        r#"<span><button aria-label="Download file"></button></span>"#,
        &card("PUBLIC-other.txt"),
    )
    .await?;
    anyhow::ensure!(
        foreign == json!([]),
        "orphan beside another answer's card: {foreign}"
    );
    Ok(())
}

/// ChatGPT's October 2026 renderer can show the finished-turn controls while a text block still
/// holds raw streamed text (observed 27 October 2026: a capture held only '[Download PUBLIC-L').
async fn unrendered_completion_cases(page: &Cdp) -> Result<()> {
    // Each finished-turn proof: the legacy Copy, a file card, and the October action bar's Copy
    // reading 'Copied' straight after a click, outside the answer unit.
    let complete = async |paragraph: &str, proof: &str| -> Result<Value> {
        let (card, bar) = match proof {
            "card" => (
                r#"<span><button aria-busy="false" aria-label="Open preview of PUBLIC.txt"></button><button aria-label="Download file"></button></span>"#,
                "",
            ),
            "copied" => (
                "",
                r#"<div class="turn-action-controls"><button aria-label="Copied"></button></div>"#,
            ),
            _ => (
                r#"<button data-testid="copy-turn-action-button">Copy</button>"#,
                "",
            ),
        };
        let html = format!(
            r#"<main><div data-turn-key="PUBLIC-turn"><div data-content-search-unit-key="PUBLIC:0:user">PUBLIC prompt</div><div data-content-search-unit-key="PUBLIC:2:assistant" data-chatgpt-search-message-ids="PUBLIC-assistant"><div data-chatgpt-selection-message-id="PUBLIC-assistant"><div data-dil-message-id="PUBLIC-assistant">{paragraph}</div></div>{card}</div>{bar}</div></main>"#
        );
        mount(page, &html, "/c/PUBLIC-render?temporary-chat=true", "").await?;
        // Live completion, then harvest's inspection of the same page.
        page.evaluate(
            &format!(
                "(() => {{ {}\n{}\n return [hasTurnCompletion({{messageId: 'PUBLIC-assistant'}}, -1, false), ({})({{expectedConversationId: 'PUBLIC-render', expectedOrigin: location.origin}}).completionVisible]; }})()",
                include_str!("../browser-scripts/ownership-prelude.js"),
                include_str!("../browser-scripts/result-prelude.js"),
                crate::browser_tabs::INSPECT
            ),
            SHORT,
            &CancellationToken::new(),
        )
        .await
    };
    let rendered = r#"<p data-d-text-flow="" data-d-component="text"><span data-d-text-flow="word" data-d-stream-word="">Download</span> <span data-d-text-flow="word" data-d-stream-word="">PUBLIC.txt</span></p><p data-d-text-flow="" data-d-component="text"><code data-d-component="code"><span data-d-text-flow="word">PUBLIC-ok</span></code></p>"#;
    let raw = r#"<p data-d-text-flow="" data-d-component="text">[Download PUBLIC-L</p>"#;
    for proof in ["copy", "card", "copied"] {
        let done = complete(rendered, proof).await?;
        anyhow::ensure!(
            done == json!([true, true]),
            "rendered answer ({proof}): {done}"
        );
        let pending = complete(raw, proof).await?;
        anyhow::ensure!(
            pending == json!([false, false]),
            "raw streamed text ({proof}): {pending}"
        );
    }
    Ok(())
}

/// The completion tracker flags a turn ChatGPT announces complete without an answer only when the
/// announcement follows the submitted message and activity after it, and an answer that mounts
/// later clears the flag.
async fn answerless_tracker_cases(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    let install = browser_script!("completion-install.js");
    let step = async |script: &str| -> Result<Value> {
        page.evaluate(&format!("(() => {{ {script} }})()"), SHORT, &cancel)
            .await
    };
    let flag = "const t = window.__oracleCurrentTurnCompletionV1; return [t.completeWithoutAnswer, t.completedTurnIndex !== null];";
    let bare = "const turn = document.createElement('div'); turn.setAttribute('data-turn-key', 'PUBLIC-new'); turn.innerHTML = '<div data-content-search-unit-key=\"PUBLIC:0:user\">PUBLIC prompt</div>'; document.querySelector('main').append(turn); return true;";
    let activity = "document.querySelector('[data-turn-key=\"PUBLIC-new\"]').insertAdjacentHTML('beforeend', '<div data-markdown-text-style=\"assistant-message\" data-markdown-text-tone=\"tertiary\">PUBLIC thinking</div>'); return true;";
    let user = format!("{}{}", bare.trim_end_matches("return true;"), activity);
    let announce = |text: &str| {
        format!("document.querySelector('[role=\"status\"]').textContent = '{text}'; return true;")
    };
    let earlier = r#"<main><div data-turn-key="PUBLIC-old"><div data-content-search-unit-key="PUBLIC:0:user">PUBLIC earlier</div><div data-content-search-unit-key="PUBLIC:1:assistant">PUBLIC earlier answer</div></div><span role="status" aria-live="polite">STATUS</span></main>"#;
    // A fresh chat: the announcement comes after the submitted turn, with no answer unit.
    mount(
        page,
        r#"<main><span role="status" aria-live="polite"></span></main>"#,
        "/c/PUBLIC-answerless?temporary-chat=true",
        "",
    )
    .await?;
    page.evaluate_with_arguments(install, &json!([{}]), SHORT, &cancel)
        .await?;
    step(&user).await?;
    step(&announce("Response complete")).await?;
    anyhow::ensure!(
        step(flag).await? == json!([true, false]),
        "answerless turn not flagged"
    );
    step("document.querySelector('[data-turn-key=\"PUBLIC-new\"]').insertAdjacentHTML('beforeend', '<div data-content-search-unit-key=\"PUBLIC:2:assistant\">PUBLIC answer</div>'); return true;").await?;
    anyhow::ensure!(
        step(flag).await? == json!([false, true]),
        "a late answer did not clear the flag"
    );
    // An earlier turn's announcement still showing at install is stale, even when React replaces
    // its node with an identical one, until it is cleared after the submitted turn's activity.
    let path = "/c/PUBLIC-answerless?temporary-chat=true";
    mount(
        page,
        &earlier.replace("STATUS", "Response complete"),
        path,
        "",
    )
    .await?;
    page.evaluate_with_arguments(install, &json!([{}]), SHORT, &cancel)
        .await?;
    step(&user).await?;
    anyhow::ensure!(
        step(flag).await? == json!([false, false]),
        "a stale announcement was flagged"
    );
    step("const node = document.querySelector('[role=\"status\"]'); node.replaceWith(node.cloneNode(true)); return true;").await?;
    anyhow::ensure!(
        step(flag).await? == json!([false, false]),
        "a re-rendered stale announcement was flagged"
    );
    step(&announce("")).await?;
    step(&announce("Response complete")).await?;
    anyhow::ensure!(
        step(flag).await? == json!([true, false]),
        "a fresh announcement after a stale one was not flagged"
    );
    // An earlier turn's late announcement, before the submitted message or before its activity,
    // does not count once the activity mounts.
    let late = announce("Response complete");
    for (order, steps) in [
        ("before the message", [late.as_str(), bare, activity]),
        ("before its activity", [bare, late.as_str(), activity]),
    ] {
        mount(page, &earlier.replace("STATUS", ""), path, "").await?;
        page.evaluate_with_arguments(install, &json!([{}]), SHORT, &cancel)
            .await?;
        for script in steps {
            step(script).await?;
        }
        anyhow::ensure!(
            step(flag).await? == json!([false, false]),
            "a late earlier announcement {order} was flagged"
        );
    }
    step("window.__oracleCurrentTurnCompletionV1.observer.disconnect(); delete window.__oracleCurrentTurnCompletionV1; return true;").await?;
    Ok(())
}

/// The failed-turn fixture's conversation view, its user turn, a load-failure notice and
/// ChatGPT's Regenerate control.
const FAILED_VIEW: &str = "()=>{const root={return:null,stateNode:{}};root.stateNode.current=root;document.querySelector('#view').__reactFiber$PUBLIC={return:root,memoizedProps:{scrollStateConversationId:'PUBLIC-id',isChatConversation:true,isTemporaryChat:true,isWorkConversation:false,isSharedConversation:false}};}";
const FAILED_USER: &str = "<article data-turn-key='PUBLIC-user-turn'><div data-message-author-role='user' data-message-id='PUBLIC-user'>PUBLIC prompt</div></article>";
const FAILED_NOTICE: &str = "This response couldn\u{2019}t load";
const FAILED_REGENERATE: &str =
    "<button aria-label='Regenerate response' aria-haspopup='menu'>PUBLIC</button>";
/// The fixture's assistant turn holding `text`, followed by `controls`.
fn failed_assistant(text: &str, controls: &str) -> String {
    format!(
        "<article data-turn-key='PUBLIC-assistant-turn'><div data-message-author-role='assistant' data-message-id='PUBLIC-assistant'><div class='markdown'>{text}</div></div>{controls}</article>"
    )
}
/// A result read for the fixture's claim that refuses a failed turn.
fn failed_refusing() -> Value {
    json!({"owner":{"claimId":"PUBLIC-claim","reservationId":"PUBLIC-reservation"},
        "receipt":{"messageId":"PUBLIC-user","conversation":{"origin":"https://chatgpt.com","conversationId":"PUBLIC-id"}},
        "cleanup":true,"native":true})
}
/// A result read that reports a failed turn instead of refusing it.
fn failed_reporting() -> Value {
    let mut reporting = failed_refusing();
    reporting["uiErrors"] = json!(true);
    reporting
}
/// Mounts the fixture conversation holding `turns`, with the run's claim saved.
async fn failed_open(page: &Cdp, turns: &str) -> Result<()> {
    mount(
        page,
        &ACTIVE.replace("</main>", &format!("{turns}</main>")),
        "/c/PUBLIC-id",
        FAILED_VIEW,
    )
    .await?;
    page.evaluate_with_arguments(
        "(cfg)=>{sessionStorage.setItem('oracle:target-claim',JSON.stringify(cfg.claim));return true;}",
        &json!([{"claim":{"id":"PUBLIC-claim","retiring":false}}]),
        SHORT,
        &CancellationToken::new(),
    )
    .await?;
    Ok(())
}
/// The live result read of the fixture page.
async fn failed_live(page: &Cdp, cfg: &Value) -> Result<Value> {
    page.evaluate_with_arguments(
        &crate::browser_runner::result_expression(),
        &json!([cfg]),
        SHORT,
        &CancellationToken::new(),
    )
    .await
}
/// Historical inspection of the fixture page.
async fn failed_historical(page: &Cdp) -> Result<Value> {
    page.evaluate_with_arguments(
        crate::browser_tabs::INSPECT,
        &json!([{"expectedConversationId":"PUBLIC-id","expectedOrigin":"https://chatgpt.com"}]),
        SHORT,
        &CancellationToken::new(),
    )
    .await
}
/// The page's own retry control: found and hit-tested here, clicked only by Rust.
async fn failed_retry(page: &Cdp, cfg: &Value) -> Result<Value> {
    page.evaluate_with_arguments(
        &crate::browser_runner::turn_retry::expression(),
        &json!([cfg]),
        SHORT,
        &CancellationToken::new(),
    )
    .await
}
/// A terminal failed turn is refused with or without Retry, by the live read and by historical
/// inspection, as in the reference's failure proof. Prose that quotes it, active generation and
/// earlier turns are not failures of the submitted turn.
async fn failed_turn_cases(page: &Cdp) -> Result<()> {
    failed_turn_refusal_cases(page).await?;
    failed_turn_retry_control_cases(page).await?;
    failed_turn_banner_cases(page).await
}
/// A failed turn is refused by the live read and historical inspection, and its Regenerate
/// control and Try again item are found.
async fn failed_turn_refusal_cases(page: &Cdp) -> Result<()> {
    let user = FAILED_USER;
    let assistant = failed_assistant;
    let refusing = failed_refusing();
    let reporting = failed_reporting();
    let open = async |turns: &str| failed_open(page, turns).await;
    let live = async |cfg: &Value| failed_live(page, cfg).await;
    let historical = async || failed_historical(page).await;
    let retry = async |cfg: &Value| failed_retry(page, cfg).await;
    let notice = FAILED_NOTICE;
    let regenerate = FAILED_REGENERATE;
    for (case, text, controls, refused) in [
        ("without Retry", "Thinking failed", "", true),
        (
            "with Retry",
            "Thinking failed",
            "<button>Retry</button>",
            true,
        ),
        ("Retry in the text", "Thinking failed<br>Retry", "", true),
        (
            "connection failure with Retry",
            "No response from ChatGPT. Check your connection.",
            "<button>Retry</button>",
            true,
        ),
        (
            "feedback chrome",
            "Thinking failed.<br>Is this conversation helpful so far?",
            "",
            true,
        ),
        (
            "quoted in prose",
            "The UI says \"Thinking failed\" when a request fails.",
            "",
            false,
        ),
        (
            "opening a sentence",
            "Thinking failed to account for this case.",
            "",
            false,
        ),
        (
            "active generation",
            "Thinking failed",
            "<button data-testid='stop-button'>Stop</button>",
            false,
        ),
        (
            "busy turn",
            "Thinking failed",
            "<span class='loading-shimmer'>PUBLIC</span>",
            false,
        ),
    ] {
        open(&format!("{user}{}", assistant(text, controls))).await?;
        let reported = live(&reporting).await?;
        anyhow::ensure!(
            (reported["uiError"] == "temporary_unavailable") == refused,
            "Live read, {case}: {reported}"
        );
        let thrown = live(&refusing).await;
        anyhow::ensure!(
            thrown.is_err() == refused,
            "Live read without uiErrors, {case}: {thrown:?}"
        );
        let inspected = historical().await?;
        anyhow::ensure!(
            (inspected["assistantSnapshot"]["uiError"] == "temporary_unavailable") == refused,
            "Historical inspection, {case}: {inspected}"
        );
    }
    // The earlier failure is the newest assistant turn, but the submitted turn has no reply yet.
    let earlier = "<article data-turn-key='PUBLIC-earlier-turn'><div data-message-author-role='user' data-message-id='PUBLIC-earlier'>PUBLIC earlier</div></article>";
    open(&format!(
        "{earlier}{}{user}",
        assistant("Thinking failed", "")
    ))
    .await?;
    let reported = live(&reporting).await?;
    anyhow::ensure!(
        reported["pending"] == true && reported.get("uiError").is_none(),
        "Live read, earlier turn: {reported}"
    );
    let inspected = historical().await?;
    anyhow::ensure!(
        inspected["assistantFollowsLatestUser"] == false,
        "Historical inspection, earlier turn: {inspected}"
    );
    open(&format!("{user}{}", assistant(notice, regenerate))).await?;
    let found = retry(&reporting).await?;
    anyhow::ensure!(
        found["ok"] == true
            && found["menu"] == true
            && found["baseline"] == 0
            && found["messageId"] == "PUBLIC-assistant",
        "Regenerate control: {found}"
    );
    let menu = "<div role='menu'><div role='menuitem'>Try again \u{2022} 6 Thinking</div></div>";
    open(&format!("{user}{}{menu}", assistant(notice, regenerate))).await?;
    let mut choosing = reporting.clone();
    choosing["menu"] = json!(true);
    let item = retry(&choosing).await?;
    anyhow::ensure!(
        item["ok"] == true
            && item["menu"].is_null()
            && item["label"] == "Try again \u{2022} 6 Thinking",
        "Try again item: {item}"
    );
    Ok(())
}
/// Retry controls inside a shared turn, beside the notice or behind an activity summary, and
/// a restarted turn's detection.
async fn failed_turn_retry_control_cases(page: &Cdp) -> Result<()> {
    let user = FAILED_USER;
    let assistant = failed_assistant;
    let reporting = failed_reporting();
    let open = async |turns: &str| failed_open(page, turns).await;
    let live = async |cfg: &Value| failed_live(page, cfg).await;
    let retry = async |cfg: &Value| failed_retry(page, cfg).await;
    let notice = FAILED_NOTICE;
    let regenerate = FAILED_REGENERATE;
    // A turn can hold the user's message too, and nothing before the assistant's may be pressed,
    // wrapped as the user's or not, nor make a good answer look failed.
    let shared = |before: &str, text: &str, after: &str| {
        format!(
            "<article data-turn-key='PUBLIC-turn'><div data-message-author-role='user' data-message-id='PUBLIC-user'>PUBLIC prompt</div>{before}<div data-message-author-role='assistant' data-message-id='PUBLIC-assistant'><div class='markdown'>{text}</div></div>{after}</article>"
        )
    };
    open(&shared("<button>Retry</button>", notice, regenerate)).await?;
    let found = retry(&reporting).await?;
    anyhow::ensure!(
        found["ok"] == true && found["menu"] == true,
        "Retry before the assistant: {found}"
    );
    open(&shared("<button>Retry</button>", "PUBLIC answer", "")).await?;
    let reported = live(&reporting).await?;
    anyhow::ensure!(
        reported.get("uiError").is_none() && reported["text"] == "PUBLIC answer",
        "Good answer after a Retry: {reported}"
    );
    let found = retry(&reporting).await?;
    anyhow::ensure!(found["failed"] == false, "Good answer retried: {found}");
    // A Retry beside the notice leaves it a load failure, so the read recovery still runs first.
    open(&format!(
        "{user}{}",
        assistant(notice, "<button>Retry</button>")
    ))
    .await?;
    let reported = live(&reporting).await?;
    anyhow::ensure!(
        reported.get("uiError").is_none()
            && reported["text"] == notice
            && reported["completionVisible"] == true,
        "Load notice beside Retry: {reported}"
    );
    let found = retry(&reporting).await?;
    anyhow::ensure!(
        found["ok"] == true && found["menu"].is_null() && found["label"] == "Retry",
        "Plain Retry: {found}"
    );
    // An activity summary in the assistant node leaves it the same load failure.
    open(&format!(
        "{user}<article data-turn-key='PUBLIC-assistant-turn'><div data-message-author-role='assistant' data-message-id='PUBLIC-assistant'><button>Worked for 9m 1s</button><div class='markdown'></div><p>{notice}</p></div><button>Retry</button></article>"
    ))
    .await?;
    let reported = live(&reporting).await?;
    anyhow::ensure!(
        reported.get("uiError").is_none() && reported["unloaded"] == true,
        "Load notice beside activity: {reported}"
    );
    open(&format!(
        "{user}{}",
        assistant("Thinking failed", "<button>Retry</button>")
    ))
    .await?;
    let found = retry(&reporting).await?;
    anyhow::ensure!(
        found["ok"] == true && found["messageId"] == "PUBLIC-assistant",
        "Generation failure: {found}"
    );
    // The same failure with only ChatGPT's Regenerate menu in the turn.
    open(&format!(
        "{user}{}",
        assistant("Thinking failed", regenerate)
    ))
    .await?;
    let found = retry(&reporting).await?;
    anyhow::ensure!(
        found["ok"] == true && found["menu"] == true,
        "Generation failure with Regenerate: {found}"
    );
    for (case, controls) in [
        (
            "still generating",
            format!("{regenerate}<button data-testid='stop-button'>Stop</button>"),
        ),
        (
            "covered control",
            format!("{regenerate}<div style='position:fixed;inset:0;background:#fff'></div>"),
        ),
    ] {
        open(&format!("{user}{}", assistant(notice, &controls))).await?;
        let found = retry(&reporting).await?;
        anyhow::ensure!(
            found["ok"] == false && found["failed"] == true,
            "{case}: {found}"
        );
    }
    open(&format!("{user}{}", assistant("PUBLIC answer", ""))).await?;
    let mut waiting = reporting.clone();
    waiting["before"] = json!("PUBLIC-assistant");
    let same = retry(&waiting).await?;
    anyhow::ensure!(
        same["failed"] == false && same["started"] == false,
        "Same message, no activity: {same}"
    );
    waiting["before"] = json!("PUBLIC-older");
    let replaced = retry(&waiting).await?;
    anyhow::ensure!(replaced["started"] == true, "New message: {replaced}");
    waiting["before"] = json!("PUBLIC-assistant");
    open(&format!(
        "{user}{}",
        assistant(
            "PUBLIC answer",
            "<button data-testid='stop-button'>Stop</button>"
        )
    ))
    .await?;
    let generating = retry(&waiting).await?;
    anyhow::ensure!(generating["started"] == true, "Stop control: {generating}");
    Ok(())
}
/// ChatGPT's failed-reply banner outside the assistant's turn.
async fn failed_turn_banner_cases(page: &Cdp) -> Result<()> {
    let user = FAILED_USER;
    let cancel = CancellationToken::new();
    let assistant = failed_assistant;
    let refusing = failed_refusing();
    let reporting = failed_reporting();
    let open = async |turns: &str| failed_open(page, turns).await;
    let live = async |cfg: &Value| failed_live(page, cfg).await;
    let retry = async |cfg: &Value| failed_retry(page, cfg).await;
    let regenerate = FAILED_REGENERATE;
    // ChatGPT's failed reply: its error line and a Retry, outside the assistant's turn, before any
    // assistant message or beside a turn still marked as thinking. Answer text, an earlier turn's
    // failure and the line without a Retry are not the submitted turn's failure. No Retry is offered
    // for pressing: nothing in the page ties one to the failure, so the run ends instead.
    let shimmer = "<span class='loading-shimmer'>PUBLIC</span>";
    let banner =
        |line: &str| format!("<div role='alert'><div>{line}</div><button>Retry</button></div>");
    let partial = assistant("PUBLIC partial", shimmer);
    let earlier = "<article data-turn-key='PUBLIC-earlier-turn'><div data-message-author-role='user' data-message-id='PUBLIC-earlier'>PUBLIC earlier</div></article>";
    let alternate = |text: &str| {
        format!(
            "<article data-turn-key='PUBLIC-assistant-turn'><div data-message-author-role='assistant' data-chatgpt-selection-message-id='PUBLIC-alt'><div class='markdown'>{text}</div></div></article>"
        )
    };
    let unmarked = "<article data-turn-key='PUBLIC-assistant-turn'><div data-message-author-role='assistant' data-message-id='PUBLIC-assistant'><p>Error in message stream</p></div></article>";
    for (case, turns, line, message) in [
        (
            "split across elements",
            format!("{user}{}", banner("Error in <span>message</span> stream")),
            Some("Error in message stream"),
            Value::Null,
        ),
        (
            "banner without its own Retry",
            format!(
                "{user}<div><div role='alert'>Error in message stream</div><div><button>Retry</button></div></div>"
            ),
            Some("Error in message stream"),
            Value::Null,
        ),
        (
            "unrelated Retry after the banner",
            format!(
                "{user}{}<div><button>Retry</button></div>",
                banner("Error in message stream")
            ),
            Some("Error in message stream"),
            Value::Null,
        ),
        (
            "two Retry controls in the banner",
            format!(
                "{user}<div role='alert'><div>Error in message stream</div><button>Retry</button><button>Retry</button></div>"
            ),
            Some("Error in message stream"),
            Value::Null,
        ),
        (
            "alternate assistant identity",
            format!(
                "{user}{}{}",
                alternate("PUBLIC partial"),
                banner("Error in message stream")
            ),
            Some("Error in message stream"),
            json!("PUBLIC-alt"),
        ),
        (
            "unmarked answer text",
            format!("{user}{unmarked}<div><button>Retry</button></div>"),
            None,
            Value::Null,
        ),
        (
            "no assistant message",
            format!("{user}{}", banner("Error in message stream")),
            Some("Error in message stream"),
            Value::Null,
        ),
        (
            "beside a finished turn's Regenerate menu",
            format!(
                "{user}{}{}",
                assistant("PUBLIC partial", regenerate),
                banner("Error in message stream")
            ),
            Some("Error in message stream"),
            json!("PUBLIC-assistant"),
        ),
        (
            "beside a thinking turn",
            format!("{user}{partial}{}", banner("Error in message stream")),
            Some("Error in message stream"),
            json!("PUBLIC-assistant"),
        ),
        (
            "delivery timeout",
            format!(
                "{user}{}",
                banner("Message delivery timed out. Please try again.")
            ),
            Some("Message delivery timed out. Please try again."),
            Value::Null,
        ),
        (
            "still generating",
            format!(
                "{user}{}<button data-testid='stop-button'>Stop</button>",
                banner("Error in message stream")
            ),
            Some("Error in message stream"),
            Value::Null,
        ),
        (
            "without Retry",
            format!("{user}<div role='alert'>Error in message stream</div>"),
            None,
            Value::Null,
        ),
        (
            "earlier turn",
            format!("{earlier}{}{user}", banner("Error in message stream")),
            None,
            Value::Null,
        ),
        (
            "quoted in the answer",
            format!(
                "{user}{}<div><button>Retry</button></div>",
                assistant("<p>Error in message stream</p>", "")
            ),
            None,
            Value::Null,
        ),
    ] {
        open(&turns).await?;
        let reported = live(&reporting).await?;
        match line {
            Some(line) => anyhow::ensure!(
                reported["uiError"] == "temporary_unavailable"
                    && reported["uiErrorText"] == line
                    && reported["lastAssistantMessageId"] == message,
                "Stream failure, {case}: {reported}"
            ),
            None => anyhow::ensure!(
                reported.get("uiError").is_none() && reported.get("uiErrorText").is_none(),
                "Not a stream failure, {case}: {reported}"
            ),
        }
        anyhow::ensure!(
            live(&refusing).await.is_err() == line.is_some(),
            "Stream failure without uiErrors, {case}"
        );
        if line.is_some() {
            let found = retry(&reporting).await?;
            anyhow::ensure!(
                found["ok"] == false && found["failed"] == true,
                "Stream failure offered a Retry, {case}: {found}"
            );
        }
    }
    // Once the banner is gone, the unchanged assistant is not a restarted turn.
    open(&format!("{user}{}", alternate("PUBLIC partial"))).await?;
    let mut waiting = reporting.clone();
    waiting["before"] = json!("PUBLIC-alt");
    let same = retry(&waiting).await?;
    anyhow::ensure!(
        same["failed"] == false && same["started"] == false,
        "Banner gone, same alternate-identity assistant: {same}"
    );
    page.evaluate_with_arguments(
        "()=>{sessionStorage.removeItem('oracle:target-claim');return true;}",
        &json!([]),
        SHORT,
        &cancel,
    )
    .await?;
    Ok(())
}

/// A stray login control vetoes nothing once the session and the app both prove sign-in, and
/// stays authoritative without either proof or on an auth route.
async fn login_probe_cases(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    let signed_in = r#"{"user":{}}"#;
    let profile = "<button data-testid='accounts-profile-button'>PUBLIC</button>";
    let history = "<a data-testid='history-item-0'>PUBLIC</a>";
    for (case, path, session, body, backend, app, ok) in [
        ("profile", "/", 200, signed_in, 200, profile, true),
        ("history", "/", 200, signed_in, 200, history, true),
        (
            "auth route",
            "/auth/login",
            200,
            signed_in,
            200,
            history,
            false,
        ),
        ("no session user", "/", 200, "{}", 200, history, false),
        (
            "session down, backend up",
            "/",
            503,
            "{}",
            200,
            history,
            false,
        ),
        (
            "session down, backend denied",
            "/",
            503,
            "{}",
            401,
            history,
            false,
        ),
        ("composer only", "/", 200, signed_in, 200, "", false),
    ] {
        mount(
            page,
            &ACTIVE.replace(
                "</main>",
                &format!("<a href='/auth/login'>Log in</a>{app}</main>"),
            ),
            path,
            &format!(
                "()=>{{window.__fixtureFetch??=window.fetch;window.fetch=async url=>url==='/api/auth/session'?new Response({body:?},{{status:{session}}}):new Response('{{}}',{{status:{backend}}});}}"
            ),
        )
        .await?;
        let probe = page
            .evaluate_with_arguments(
                include_str!("../browser-scripts/health-login.js"),
                &json!([{"timeoutMs":1000}]),
                SHORT,
                &cancel,
            )
            .await?;
        anyhow::ensure!(
            probe["ok"] == ok && probe["domLoginCta"] == true,
            "Login probe, {case}: {probe}"
        );
    }
    page.evaluate_with_arguments(
        "()=>{window.fetch=window.__fixtureFetch;delete window.__fixtureFetch;return true;}",
        &json!([]),
        SHORT,
        &cancel,
    )
    .await?;
    Ok(())
}

/// An alert showing only an error code reaches the classifier.
async fn ui_warning_code_case(page: &Cdp) -> Result<()> {
    mount(
        page,
        &ACTIVE.replace(
            "</main>",
            "<aside role='alert'>rate_limit_exceeded <button>Retry</button></aside></main>",
        ),
        "/",
        "",
    )
    .await?;
    let raw = page
        .evaluate_with_arguments(
            include_str!("../browser-scripts/ui-warnings.js"),
            &json!([{}]),
            SHORT,
            &CancellationToken::new(),
        )
        .await?;
    anyhow::ensure!(
        crate::browser_page::first_ui_warning(&raw)
            == Some(("rate_limit", "rate_limit_exceeded Retry".to_owned())),
        "Warning code was not collected: {raw}"
    );
    // Limit wording no warning class names still reaches the retry hold.
    mount(
        page,
        &ACTIVE.replace(
            "</main>",
            "<aside role='alert'>Usage limit reached.</aside></main>",
        ),
        "/",
        "",
    )
    .await?;
    let raw = page
        .evaluate_with_arguments(
            include_str!("../browser-scripts/ui-warnings.js"),
            &json!([{}]),
            SHORT,
            &CancellationToken::new(),
        )
        .await?;
    anyhow::ensure!(
        raw[0]["text"] == "Usage limit reached.",
        "Limit wording was not collected: {raw}"
    );
    mount(
        page,
        &ACTIVE.replace(
            "</main>",
            "<aside role='alert'>No response from ChatGPT. Check your connection. <button>Retry</button></aside></main>",
        ),
        "/",
        "",
    )
    .await?;
    let raw = page
        .evaluate_with_arguments(
            include_str!("../browser-scripts/ui-warnings.js"),
            &json!([{}]),
            SHORT,
            &CancellationToken::new(),
        )
        .await?;
    anyhow::ensure!(
        crate::browser_page::first_ui_warning(&raw)
            == Some((
                "temporary_unavailable",
                "No response from ChatGPT. Check your connection. Retry".to_owned()
            )),
        "Connection warning was not collected: {raw}"
    );
    blocker_words_cases(page).await
}

/// Blocker words in the conversation are answer text, never a notice, wherever the page wraps
/// it; the same words in a notice outside the answer are a blocker, also inside an assistant turn.
async fn blocker_words_cases(page: &Cdp) -> Result<()> {
    let run = async |script: &str, turns: &str| -> Result<Value> {
        let html = ACTIVE.replace("</main>", &format!("{turns}</main>"));
        mount(page, &html, "/", "").await?;
        page.evaluate_with_arguments(script, &json!([{}]), SHORT, &CancellationToken::new())
            .await
    };
    let warnings = include_str!("../browser-scripts/ui-warnings.js");
    let guard = crate::browser_health::GUARD;
    let words =
        "The usage_limit field and the captcha step return 429 Too many requests; rate limit them.";
    let user = format!(
        "<article data-turn-key='PUBLIC-user-turn'><div data-message-author-role='user' data-message-id='PUBLIC-user'>Explain {words}</div></article>"
    );
    let answer = |inner: &str, extra: &str| {
        format!(
            "<article data-turn-key='PUBLIC-assistant-turn'><div data-message-author-role='assistant' data-message-id='PUBLIC-assistant'><div class='markdown'><p>{words}</p><div class='banner'>Rate limit reached</div></div>{inner}</div>{extra}</article>"
        )
    };
    let rootless = |inner: &str| {
        format!("{user}<article><div data-message-author-role='assistant'>{inner}</div></article>")
    };
    for (case, turns) in [
        ("answer", format!("{user}{}", answer("", ""))),
        (
            "answer in a live region",
            format!("<div aria-live='polite'>{user}{}</div>", answer("", "")),
        ),
        (
            "answer with no marked root",
            format!(
                "{user}<article><div data-message-author-role='assistant' role='status'>{words}</div></article>"
            ),
        ),
        (
            "chat title in the sidebar",
            format!(
                "<nav><a href='/c/PUBLIC-chat'><div>Fix 429 Too many requests</div></a></nav>{user}{}",
                answer("", "")
            ),
        ),
        (
            "dialog inside the answer root",
            format!(
                "{user}<article><div data-message-author-role='assistant'><div class='markdown'><p>{words}</p><div role='dialog'>Too many requests</div></div></div></article>"
            ),
        ),
        (
            "page title beside the answer root",
            format!("{user}{}", answer("<div>429 Too Many Requests</div>", "")),
        ),
        (
            "hidden notice",
            format!(
                "{user}{}<div style='display:none'>You are making requests too quickly.</div>",
                answer("", "")
            ),
        ),
    ] {
        let raw = run(warnings, &turns).await?;
        anyhow::ensure!(
            raw == json!([]),
            "Conversation text was read as a notice ({case}): {raw}"
        );
        let found = run(guard, &turns).await?;
        anyhow::ensure!(
            found["throttled"] == false,
            "Conversation text was read as throttling ({case}): {found}"
        );
    }
    // The composer holds a draft about the same words, inside a wrapper the warning selectors match.
    let draft = ACTIVE.replace(
        "<textarea id='prompt-textarea' name='prompt-textarea'></textarea>",
        &format!(
            "<div class='composer-banner'><div id='prompt-textarea' contenteditable='true'><p>{words}</p></div></div>"
        ),
    );
    let cancel = CancellationToken::new();
    mount(page, &draft, "/", "").await?;
    let raw = page
        .evaluate_with_arguments(warnings, &json!([{}]), SHORT, &cancel)
        .await?;
    let found = page
        .evaluate_with_arguments(guard, &json!([{}]), SHORT, &cancel)
        .await?;
    anyhow::ensure!(
        raw == json!([]) && found["throttled"] == false,
        "A composer draft was read as a notice: {raw} {found}"
    );
    let limit = "<div role='alert'>You have reached your usage_limit for GPT-6 Pro.</div>";
    for (case, turns, kind) in [
        (
            "usage limit in the turn",
            format!("{user}{}", answer("", limit)),
            "rate_limit",
        ),
        (
            "usage limit beside the answer root",
            format!("{user}{}", answer(limit, "")),
            "rate_limit",
        ),
        (
            "usage limit in a message with no answer root",
            rootless(limit),
            "rate_limit",
        ),
        (
            "CAPTCHA dialog",
            format!(
                "{user}{}",
                answer(
                    "",
                    "<div role='dialog'><div class='markdown'>Complete the CAPTCHA to continue.</div></div>"
                )
            ),
            "auth_or_challenge",
        ),
    ] {
        let raw = run(warnings, &turns).await?;
        anyhow::ensure!(
            crate::browser_page::first_ui_warning(&raw).map(|(found, _)| found) == Some(kind),
            "A real blocker was missed ({case}): {raw}"
        );
    }
    // A notice inside an assistant message before the latest prompt belongs to that earlier turn,
    // so it never stops or describes the follow-up.
    let follow_up = "<article><div data-message-author-role='user' data-message-id='PUBLIC-user-2'>Next question</div></article>";
    for (case, turns) in [
        (
            "usage limit beside an earlier answer root",
            format!("{user}{}{follow_up}", answer(limit, "")),
        ),
        (
            "usage limit in an earlier message with no answer root",
            format!("{}{follow_up}", rootless(limit)),
        ),
        (
            "usage limit in an earlier turn beside its message",
            format!("{user}{}{follow_up}", answer("", limit)),
        ),
    ] {
        let raw = run(warnings, &turns).await?;
        anyhow::ensure!(
            raw == json!([]),
            "An earlier turn's notice was read ({case}): {raw}"
        );
    }
    for (case, turns, message) in [
        (
            "split notice beside the conversation",
            format!(
                "{user}{}<div>You are making requests <b>too quickly</b>.</div>",
                answer("", "")
            ),
            "You are making requests too quickly.",
        ),
        (
            "notice beside the answer root",
            format!(
                "{user}{}",
                answer(
                    "<div role='alert'>Too many requests. Wait a few minutes.</div>",
                    ""
                )
            ),
            "Too many requests. Wait a few minutes.",
        ),
        (
            "notice in a message with no answer root",
            rootless("<div role='alert'>Too many requests. Wait a few minutes.</div>"),
            "Too many requests. Wait a few minutes.",
        ),
        (
            "dialog",
            format!(
                "{user}{}<div role='dialog'>Too many requests</div>",
                answer("", "")
            ),
            "Too many requests",
        ),
    ] {
        let found = run(guard, &turns).await?;
        anyhow::ensure!(
            found["throttled"] == true && found["throttleMessage"] == message,
            "A throttling notice was missed ({case}): {found}"
        );
    }
    Ok(())
}

async fn deferred_editor_render_case(page: &Cdp) -> Result<()> {
    // October 2026: straight after insertText, ChatGPT's editor shows a blank line as a bare <br>
    // paragraph, which reads as an extra newline until it re-renders with a trailing break. The
    // fixture re-renders halfway through a settle restored for this case alone, long after a
    // staging round trip, so only a staging step that waits for it reads the re-rendered editor.
    const SETTLE: Duration = Duration::from_millis(100);
    browser_dom::TEST_EDITOR_SETTLE.set(Some(SETTLE));
    let checked = deferred_editor_stage(page, SETTLE).await;
    browser_dom::TEST_EDITOR_SETTLE.set(None);
    checked
}

async fn deferred_editor_stage(page: &Cdp, settle: Duration) -> Result<()> {
    let cancel = CancellationToken::new();
    let html = ACTIVE.replace(
        "<form><textarea id='prompt-textarea' name='prompt-textarea'></textarea>",
        "<form data-chatgpt-composer><div contenteditable='true' role='textbox'></div>",
    );
    let setup = r#"()=>{sessionStorage.removeItem('oracle:target-claim');const editor=document.querySelector('[role="textbox"]');let timer;editor.addEventListener('input',()=>{if(!editor.textContent.trim())return;const render=br=>'PUBLIC brief.\n\nPUBLIC question.'.split('\n').map(line=>`<p>${line||br}</p>`).join('');editor.innerHTML=render('<br>');clearTimeout(timer);timer=setTimeout(()=>{editor.innerHTML=render('<br class="ProseMirror-trailingBreak">');},RENDER_MS);});}"#
        .replace("RENDER_MS", &(settle.as_millis() / 2).to_string());
    mount(page, &html, "/", &setup).await?;
    let mut reservation =
        RendererReservation::acquire(page.clone(), "PUBLIC-deferred".into(), SHORT, &cancel)
            .await?;
    let (_, nav) = browser_dom::capture_navigation(&reservation, SHORT, &cancel).await?;
    let prepared = PreparedPrompt::stage(
        &mut reservation,
        "PUBLIC brief.\n\nPUBLIC question.",
        &nav,
        &[],
        SHORT,
        &cancel,
    )
    .await
    .context("Blank-line prompt was refused before the editor re-rendered")?;
    prepared.cleanup_witness(&reservation, false, SHORT).await?;
    prepared.cleanup(&mut reservation, SHORT).await
}

async fn upload_reset_privacy_cases(page: &Cdp, file: &std::path::Path) -> Result<()> {
    let cancel = CancellationToken::new();
    let other = tempfile::tempdir()?;
    let second = other.path().join("PUBLIC-second.txt");
    std::fs::write(&second, "PUBLIC second upload")?; // NOSONAR: test setup on a local temporary file
    for case in ["inactive", "unknown", "navigation"] {
        mount(page, ACTIVE, "/", "()=>{sessionStorage.removeItem('oracle:target-claim');window.PUBLIC_removeClicks=0;document.querySelector('form').addEventListener('change',event=>{if(event.target.type!=='file')return;for(const file of event.target.files){const chip=document.createElement('div');chip.dataset.testid='attachment-chip';chip.textContent=file.name;const remove=document.createElement('button');remove.type='button';remove.setAttribute('aria-label','Remove file '+file.name);remove.textContent='Remove';remove.onclick=()=>{window.PUBLIC_removeClicks++;chip.remove();if(window.PUBLIC_removeClicks===1){if(window.PUBLIC_resetCase==='inactive')document.querySelector('header button').setAttribute('aria-label','Turn on temporary chat');if(window.PUBLIC_resetCase==='unknown')document.querySelector('header').remove();if(window.PUBLIC_resetCase==='navigation')history.replaceState(null,'','/?PUBLIC-changed=1');}};chip.append(remove);document.querySelector('form').append(chip);}});}").await?;
        let mut reservation = RendererReservation::acquire(
            page.clone(),
            uuid::Uuid::new_v4().to_string(),
            SHORT,
            &cancel,
        )
        .await?;
        let nav = browser_dom::navigation("https://chatgpt.com/")?;
        let mut manifests = Vec::new();
        for path in [file, second.as_path()] {
            let mut upload = browser_dom::UploadFile::open(path)?;
            manifests.push(
                browser_dom::upload(&mut reservation, &mut upload, &nav, SHORT, &cancel).await?,
            );
        }
        page.evaluate_with_arguments(
            "(cfg)=>{window.PUBLIC_resetCase=cfg.case;return true;}",
            &json!([{"case":case}]),
            SHORT,
            &cancel,
        )
        .await?;
        assert!(
            browser_dom::reset_uploads(&mut reservation, &manifests, &nav, SHORT, &cancel)
                .await
                .is_err(),
            "Reset accepted {case}"
        );
        let observed = page.evaluate("({clicks:window.PUBLIC_removeClicks,files:document.querySelector('#PUBLIC-file').files.length,remaining:document.querySelectorAll('[data-testid=attachment-chip]').length})", SHORT, &cancel).await?;
        assert_eq!(
            observed,
            json!({"clicks":1,"files":1,"remaining":1}),
            "Reset crossed {case}: {observed}"
        );
        page.evaluate(
            "sessionStorage.removeItem('oracle:target-claim');true",
            SHORT,
            &cancel,
        )
        .await?;
    }
    Ok(())
}

async fn fixture_uploads(
    page: &Cdp,
    reservation: &RendererReservation,
    names: &[&str],
) -> Result<Vec<Value>> {
    let manifests = page.evaluate_with_arguments(r#"(cfg)=>{
        const form=document.querySelector('form'),input=form.querySelector('input[type=file]');
        const transfer=new DataTransfer();
        if(cfg.names.length)transfer.items.add(new File(['PUBLIC fixture bytes'],cfg.names.at(-1)));
        input.files=transfer.files;
        const files=Object.freeze(Array.from(input.files));
        const receipts=window.__oracleAttachmentEvidence=new Map();
        return cfg.names.map((name,i)=>{
            const chip=document.createElement('div');chip.dataset.testid='attachment-chip';chip.textContent=name;
            const control=document.createElement('button');control.type='button';control.setAttribute('aria-label','Remove file '+name);control.textContent='Remove';control.onclick=()=>chip.remove();chip.append(control);form.append(chip);
            const id='PUBLIC-upload-'+i;
            receipts.set(id,{name:name.toLowerCase().replace(/\s+/g,' ').trim(),owner:cfg.owner,document,composer:form,control,label:control.getAttribute('aria-label'),input,inputFiles:files});
            return {name,rendererReceiptId:id};
        });
    }"#, &json!([{"owner":reservation.owner(),"names":names}]), SHORT, &CancellationToken::new()).await?;
    manifests
        .as_array()
        .context("PUBLIC upload manifests missing")?
        .iter()
        .map(|manifest| browser_dom::receipt_expectation(manifest, false))
        .collect()
}

async fn attachment_identity_cases(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    for case in [
        "intact-duplicates",
        "replaced",
        "missing-duplicate",
        "reused-control",
        "extra",
        "zero-extra",
        "decoy-extra",
        "extra-tile",
        "changed-input",
    ] {
        mount(page,ACTIVE,"/","()=>{sessionStorage.removeItem('oracle:target-claim');window.PUBLIC_sends=0;document.querySelector('form').onsubmit=e=>{e.preventDefault();window.PUBLIC_sends++;};}").await?;
        let mut reservation = RendererReservation::acquire(
            page.clone(),
            uuid::Uuid::new_v4().to_string(),
            SHORT,
            &cancel,
        )
        .await?;
        let names: &[&str] = if matches!(case, "zero-extra" | "decoy-extra") {
            &[]
        } else if matches!(
            case,
            "intact-duplicates" | "missing-duplicate" | "reused-control"
        ) {
            &["PUBLIC-shared.txt", "PUBLIC-shared.txt"]
        } else {
            &["PUBLIC.txt"]
        };
        let expectations = fixture_uploads(page, &reservation, names).await?;
        let nav = browser_dom::navigation("https://chatgpt.com/")?;
        let prepared = PreparedPrompt::stage(
            &mut reservation,
            "PUBLIC attachment identity",
            &nav,
            &expectations,
            SHORT,
            &cancel,
        )
        .await?;
        prepared.arm_send(&mut reservation, SHORT, &cancel).await?;
        if case == "intact-duplicates" {
            reservation
                .evaluate_mutation(
                    "()=>{window.__oracleAttachmentDispatchGuard.cleanup();return true;}",
                    json!({}),
                    SHORT,
                    &cancel,
                )
                .await?;
            prepared.cleanup_witness(&reservation, false, SHORT).await?;
            prepared.cleanup(&mut reservation, SHORT).await?;
            let manifests:Vec<_>=expectations.iter().map(|item|json!({"name":item["name"],"rendererReceiptId":item["rendererReceiptId"]})).collect();
            browser_dom::reset_uploads(&mut reservation, &manifests, &nav, SHORT, &cancel).await?;
            assert_eq!(
                page.evaluate("window.__oracleAttachmentEvidence.size", SHORT, &cancel)
                    .await?,
                0
            );
            reservation.release_clean(SHORT).await?;
        } else {
            page.evaluate_with_arguments(r#"(cfg)=>{
                const controls=Array.from(document.querySelectorAll('[aria-label^="Remove file"]'));
                if(cfg.case==='replaced')controls[0].replaceWith(controls[0].cloneNode(true));
                if(cfg.case==='missing-duplicate')controls[0].parentElement.remove();
                if(cfg.case==='reused-control'){const receipts=Array.from(window.__oracleAttachmentEvidence.values());receipts[1].control=receipts[0].control;}
                if(['extra','zero-extra','decoy-extra','extra-tile'].includes(cfg.case)){const tile=document.createElement('div');tile.dataset.testid='attachment-chip';tile.textContent='PUBLIC-unexpected.png';if(cfg.case!=='extra-tile')tile.innerHTML+='<button type="button" aria-label="Remove file PUBLIC-unexpected.png">Remove</button>';document.querySelector('form').append(tile);}
                if(cfg.case==='decoy-extra'){const decoy=document.createElement('form');decoy.innerHTML='<textarea id="prompt-textarea"></textarea><button type="submit" data-testid="send-button">Send</button>';document.body.prepend(decoy);}
                if(cfg.case==='changed-input'){const transfer=new DataTransfer();transfer.items.add(new File(['PUBLIC changed'],'PUBLIC.txt'));document.querySelector('input[type=file]').files=transfer.files;}
                return true;
            }"#,&json!([{"case":case}]),SHORT,&cancel).await?;
            reservation.dispatch_started(SHORT, &cancel).await?;
            assert!(
                prepared
                    .send_once(&mut reservation, SHORT, &cancel)
                    .await
                    .is_err(),
                "Incorrect attachment set sent: {case}"
            );
            assert_eq!(
                page.evaluate("window.PUBLIC_sends", SHORT, &cancel).await?,
                0,
                "{case}"
            );
            assert_ne!(
                page.evaluate(
                    "window.__oracleSubmissionWitness?.read?.().state",
                    SHORT,
                    &cancel
                )
                .await?,
                "captured"
            );
            prepared.cleanup(&mut reservation, SHORT).await?;
            prepared.cleanup_witness(&reservation, false, SHORT).await?;
        }
        page.evaluate(
            "sessionStorage.removeItem('oracle:target-claim');true",
            SHORT,
            &cancel,
        )
        .await?;
    }
    Ok(())
}

/// ChatGPT's page build of 17 November 2026 empties the file input on change and remounts the
/// attachment's removal control, with the same label, once the upload finishes processing.
/// Send and reset follow the replacement only when its label names the file, and Send still
/// needs every control to be owned.
async fn remounted_attachment_control_cases(page: &Cdp, file: &std::path::Path) -> Result<()> {
    let cancel = CancellationToken::new();
    let words = tempfile::tempdir()?;
    let word = words.path().join("file");
    std::fs::write(&word, "PUBLIC generic word")?; // NOSONAR: test setup on a local temporary file
    let setup = "()=>{sessionStorage.removeItem('oracle:target-claim');window.PUBLIC_removeClicks=0;const form=document.querySelector('form');form.addEventListener('change',event=>{if(event.target.type!=='file')return;for(const file of event.target.files){const chip=document.createElement('div');chip.className='PUBLIC-chip';chip.textContent=file.name;const remove=document.createElement('button');remove.type='button';remove.setAttribute('aria-label','Remove '+file.name);remove.textContent='Remove';remove.onclick=()=>{window.PUBLIC_removeClicks++;chip.remove();};chip.append(remove);form.append(chip);}event.target.value='';});}";
    // The first chip's control is replaced; `renamed` names another file, `doubled` adds a
    // second control with the label.
    let remount = r#"(cfg)=>{
        const old=document.querySelector('.PUBLIC-chip button'),chip=old.parentElement;
        const label=cfg.case==='renamed'?'Remove PUBLIC-other.txt':old.getAttribute('aria-label');
        const fresh=()=>{const button=document.createElement('button');button.type='button';button.setAttribute('aria-label',label);button.textContent='Remove';button.onclick=()=>{window.PUBLIC_removeClicks++;chip.remove();};return button;};
        old.replaceWith(fresh());
        if(cfg.case==='doubled')chip.append(fresh());
        return document.querySelector('#PUBLIC-file').files.length;
    }"#;
    for case in [
        "remounted",
        "reset",
        "pair",
        "renamed",
        "doubled",
        "generic",
        "generic-word",
    ] {
        // `generic` uses a label that does not name the file, which cannot show what replaced it;
        // `generic-word` uploads a file named `file`, which that label only seems to name.
        let case_setup = if case.starts_with("generic") {
            setup.replace("'Remove '+file.name", "'Remove file'")
        } else {
            setup.into()
        };
        mount(page, ACTIVE, "/", &case_setup).await?;
        let mut reservation = RendererReservation::acquire(
            page.clone(),
            uuid::Uuid::new_v4().to_string(),
            SHORT,
            &cancel,
        )
        .await?;
        let nav = browser_dom::navigation("https://chatgpt.com/")?;
        // `pair` uploads the file twice, so the untouched control carries the same label.
        let mut manifests = Vec::new();
        for _ in 0..if case == "pair" { 2 } else { 1 } {
            let mut upload =
                browser_dom::UploadFile::open(if case == "generic-word" { &word } else { file })?;
            manifests.push(
                browser_dom::upload(&mut reservation, &mut upload, &nav, SHORT, &cancel).await?,
            );
        }
        let files = page
            .evaluate_with_arguments(remount, &json!([{"case":case}]), SHORT, &cancel)
            .await?;
        assert_eq!(files, 0, "{case}: the page left the file in its input");
        if case != "reset" {
            let expectations = manifests
                .iter()
                .map(|manifest| browser_dom::receipt_expectation(manifest, false))
                .collect::<Result<Vec<_>>>()?;
            let prepared = PreparedPrompt::stage(
                &mut reservation,
                "PUBLIC remounted attachment",
                &nav,
                &expectations,
                SHORT,
                &cancel,
            )
            .await?;
            let armed = prepared.arm_send(&mut reservation, SHORT, &cancel).await;
            if !matches!(case, "remounted" | "pair") {
                let error = format!("{:#}", armed.expect_err(case));
                assert!(error.contains("attachmentsReady"), "{case}: {error}");
                page.evaluate(
                    "sessionStorage.removeItem('oracle:target-claim');true",
                    SHORT,
                    &cancel,
                )
                .await?;
                continue;
            }
            armed.with_context(|| {
                format!("{case}: a remounted control naming the uploaded file was refused")
            })?;
            reservation
                .evaluate_mutation(
                    "()=>{window.__oracleAttachmentDispatchGuard.cleanup();return true;}",
                    json!({}),
                    SHORT,
                    &cancel,
                )
                .await?;
            prepared.cleanup_witness(&reservation, false, SHORT).await?;
            prepared.cleanup(&mut reservation, SHORT).await?;
        }
        browser_dom::reset_uploads(&mut reservation, &manifests, &nav, SHORT, &cancel)
            .await
            .with_context(|| format!("{case}: reset after a remounted control"))?;
        assert_eq!(
            page.evaluate(
                "({clicks:window.PUBLIC_removeClicks,evidence:window.__oracleAttachmentEvidence.size})",
                SHORT,
                &cancel
            )
            .await?,
            json!({"clicks":manifests.len(),"evidence":0}),
            "{case}"
        );
        reservation.release_clean(SHORT).await?;
        page.evaluate(
            "sessionStorage.removeItem('oracle:target-claim');true",
            SHORT,
            &cancel,
        )
        .await?;
    }
    Ok(())
}

async fn failed_upload_settlement_cases(page: &Cdp, file: &std::path::Path) -> Result<()> {
    let cancel = CancellationToken::new();
    for dropped in [false, true] {
        // No attachment-ready UI is mounted, so every command can finish whilst
        // the readiness condition stays false. The form never submits.
        mount(page, ACTIVE, "/", "()=>{sessionStorage.removeItem('oracle:target-claim');window.PUBLIC_sends=0;document.querySelector('form').addEventListener('submit',event=>{event.preventDefault();window.PUBLIC_sends++;});}").await?;
        let mut owner = RendererReservation::acquire(
            page.clone(),
            uuid::Uuid::new_v4().to_string(),
            SHORT,
            &cancel,
        )
        .await?;
        owner.seal_selection();
        let mut upload = browser_dom::UploadFile::open(file)?;
        let nav = browser_dom::navigation("https://chatgpt.com/")?;
        if dropped {
            anyhow::ensure!(
                tokio::time::timeout(
                    Duration::from_millis(500),
                    browser_dom::upload(&mut owner, &mut upload, &nav, SHORT, &cancel)
                )
                .await
                .is_err(),
                "Upload future finished before the drop fixture boundary"
            );
            anyhow::ensure!(
                page.evaluate(
                    "document.querySelector('input[type=file]').files.length",
                    SHORT,
                    &cancel
                )
                .await?
                    == 1,
                "Dropped upload did not reach the acknowledged file-input command"
            );
        } else {
            anyhow::ensure!(
                browser_dom::upload(
                    &mut owner,
                    &mut upload,
                    &nav,
                    Duration::from_millis(300),
                    &cancel
                )
                .await
                .is_err(),
                "Missing attachment readiness unexpectedly succeeded"
            );
        }
        owner.quarantine(SHORT).await?;
        anyhow::ensure!(
            owner.settled_before_dispatch() == !dropped,
            "Upload settlement did not distinguish acknowledged cleanup from a dropped future"
        );
        anyhow::ensure!(
            page.evaluate("window.PUBLIC_sends", SHORT, &cancel).await? == 0,
            "Failed upload reached submit"
        );
        // These are exclusively this fixture's records. A dropped upload retains
        // them for recovery; remove them before the next synthetic case.
        page.evaluate("for(const record of Object.values(window.__oracleFileInputGuards??{}))record.guard.cleanup();delete window.__oracleFileInputGuards;delete window.__oracleAttachmentEvidence;sessionStorage.removeItem('oracle:target-claim');true", SHORT, &cancel).await?;
    }
    Ok(())
}

/// Reference targetClaim: quarantine disposes delivery guards that no longer protect the page.
async fn quarantine_guard_disposal_case(page: &Cdp) -> Result<()> {
    const GUARDS: &str = "()=>{sessionStorage.removeItem('oracle:target-claim');window.PUBLIC_disposed=[];\
        const guard=(name,fields)=>({...fields,validate(){},cleanup(){window.PUBLIC_disposed.push(name);}});\
        window.__oracleFileInputGuards={rolled:{guard:guard('rolled',{rollbackComplete:true})},unrolled:{guard:guard('unrolled',{rollbackComplete:false})}};\
        window.__oracleAttachmentPromptGuards={prompt:guard('prompt',{})};\
        window.__oracleAttachmentPlusGuards={idle:guard('idle',{sawKeyDown:false}),pressed:guard('pressed',{sawKeyDown:true})};\
        window.__oracleAttachmentPlusNodes={idle:document.body,pressed:document.body,orphan:document.body};\
        window.__oracleAttachmentDispatchGuard=guard('dispatch',{sawKeyDown:false,sawPress:false});}";
    const STATE: &str = "({disposed:window.PUBLIC_disposed.slice().sort(),files:Object.keys(window.__oracleFileInputGuards),\
        prompts:Object.keys(window.__oracleAttachmentPromptGuards),plus:Object.keys(window.__oracleAttachmentPlusGuards),\
        nodes:Object.keys(window.__oracleAttachmentPlusNodes)})";
    let cancel = CancellationToken::new();
    mount(page, ACTIVE, "/", GUARDS).await?;
    let mut owner =
        RendererReservation::acquire(page.clone(), "PUBLIC-quarantine".into(), SHORT, &cancel)
            .await?;
    owner.quarantine(SHORT).await?;
    let state = page.evaluate(STATE, SHORT, &cancel).await?;
    page.evaluate(
        "delete window.__oracleFileInputGuards;delete window.__oracleAttachmentPromptGuards;delete window.__oracleAttachmentPlusGuards;delete window.__oracleAttachmentPlusNodes;delete window.__oracleAttachmentDispatchGuard;sessionStorage.removeItem('oracle:target-claim');true",
        SHORT,
        &cancel,
    )
    .await?;
    anyhow::ensure!(
        state
            == json!({"disposed":["dispatch","idle","prompt","rolled"],"files":["rolled","unrolled"],
                "prompts":["prompt"],"plus":["idle","pressed"],"nodes":["idle","pressed"]}),
        "Quarantine kept stale listeners, disposed protecting ones or unregistered owner guards: {state}"
    );
    Ok(())
}

async fn initial_readiness_cases(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    mount(page, ACTIVE, "/", "()=>{sessionStorage.removeItem('oracle:target-claim');window.PUBLIC_delayedForm=document.querySelector('form');window.PUBLIC_delayedForm.remove();}").await?;
    let header_first =
        RendererReservation::acquire(page.clone(), "PUBLIC-header-first".into(), SHORT, &cancel)
            .await?;
    let expected = browser_dom::navigation("https://chatgpt.com/")?;
    anyhow::ensure!(
        browser_dom::capture_navigation(&header_first, SHORT, &cancel)
            .await
            .is_err(),
        "Temporary header without a mounted composer was accepted"
    );
    anyhow::ensure!(
        browser_dom::wait_initial_navigation(
            &header_first,
            &expected,
            Duration::from_millis(150),
            &cancel
        )
        .await
        .is_err(),
        "Missing composer passed the readiness deadline"
    );
    let attach = async {
        tokio::time::sleep(Duration::from_millis(75)).await;
        page.evaluate_with_arguments(
            "()=>{document.querySelector('main').append(window.PUBLIC_delayedForm);return true;}",
            &json!([]),
            SHORT,
            &cancel,
        )
        .await
    };
    let (captured, attached) = tokio::join!(
        browser_dom::wait_initial_navigation(&header_first, &expected, SHORT, &cancel),
        attach
    );
    attached?;
    anyhow::ensure!(
        captured?.1 == expected
            && header_first.state() == crate::browser_renderer::DispatchState::NotStarted,
        "Delayed composer was not admitted without dispatch"
    );
    for change in ["hidden", "disabled", "readOnly", "work"] {
        page.evaluate_with_arguments("(change)=>{const editor=document.querySelector('#prompt-textarea');editor.hidden=change==='hidden';editor.disabled=change==='disabled';editor.readOnly=change==='readOnly';editor.placeholder=change==='work'?'Work on anything':'';return true;}", &json!([change]), SHORT, &cancel).await?;
        anyhow::ensure!(
            browser_dom::wait_initial_navigation(
                &header_first,
                &expected,
                Duration::from_millis(150),
                &cancel
            )
            .await
            .is_err(),
            "Unavailable or Work composer was admitted: {change}"
        );
    }
    let inactive = ACTIVE.replace("Turn off temporary chat", "Turn on temporary chat");
    mount(
        page,
        &inactive,
        "/",
        "()=>{sessionStorage.removeItem('oracle:target-claim');}",
    )
    .await?;
    let reservation =
        RendererReservation::acquire(page.clone(), "PUBLIC-readiness".into(), SHORT, &cancel)
            .await?;
    let expected = browser_dom::navigation("https://chatgpt.com/")?;
    anyhow::ensure!(
        browser_dom::capture_navigation(&reservation, SHORT, &cancel)
            .await
            .is_err(),
        "One-shot capture did not reproduce the unmounted Temporary state"
    );
    let activate = async {
        tokio::time::sleep(Duration::from_millis(75)).await;
        page.evaluate_with_arguments("()=>{document.querySelector('header button').setAttribute('aria-label','Turn off temporary chat');return true;}",
            &json!([]), SHORT, &cancel).await
    };
    let (captured, activated) = tokio::join!(
        browser_dom::wait_initial_navigation(&reservation, &expected, SHORT, &cancel),
        activate
    );
    activated?;
    anyhow::ensure!(
        captured?.1 == expected,
        "Delayed Temporary UI was not admitted"
    );
    page.evaluate_with_arguments("()=>{document.querySelector('header button').setAttribute('aria-label','Turn on temporary chat');return true;}",
        &json!([]), SHORT, &cancel).await?;
    anyhow::ensure!(
        browser_dom::wait_initial_navigation(
            &reservation,
            &expected,
            Duration::from_millis(150),
            &cancel
        )
        .await
        .is_err(),
        "Unverified Temporary mode passed its readiness deadline"
    );
    page.evaluate_with_arguments(
        "()=>{history.replaceState(null,'','/c/PUBLIC-other');return true;}",
        &json!([]),
        SHORT,
        &cancel,
    )
    .await?;
    anyhow::ensure!(
        browser_dom::wait_initial_navigation(&reservation, &expected, SHORT, &cancel)
            .await
            .is_err(),
        "Changed initial navigation was admitted"
    );
    anyhow::ensure!(
        reservation.state() == crate::browser_renderer::DispatchState::NotStarted
            && page
                .evaluate(
                    "document.querySelector('#prompt-textarea').value",
                    SHORT,
                    &cancel
                )
                .await?
                == "",
        "Readiness observation entered or submitted payload"
    );
    page.evaluate_with_arguments(
        "()=>{sessionStorage.removeItem('oracle:target-claim');return true;}",
        &json!([]),
        SHORT,
        &cancel,
    )
    .await?;
    Ok(())
}

async fn retirement_marker_cases(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    let owner = json!({"claimId":"PUBLIC-claim","reservationId":"PUBLIC-reservation"});
    let base = json!({"id":"PUBLIC-claim","retiring":true,"retirementId":"PUBLIC-retirement",
        "submission":{"id":"PUBLIC-reservation","state":"quarantined","dispatch":"acknowledged"},
        "inspection":{"token":"PUBLIC-inspection","rendererId":"PUBLIC-renderer","parentReservationId":"PUBLIC-reservation","state":"quarantined"}});
    for case in [
        "exact",
        "releasing-clean",
        "no-children",
        "foreign-marker",
        "foreign-claim",
        "foreign-submission",
        "active-submission",
        "foreign-inspection",
        "active-inspection",
        "unmarked-children",
        "completed-unmarked-children",
        "completed-active-submission",
        "completed-started-submission",
        "unmarked-clean",
        "changed-conversation",
    ] {
        let mut claim = base.clone();
        match case {
            "releasing-clean" => {
                claim["submission"]["state"] = json!("releasing");
                claim["inspection"]["state"] = json!("clean");
            }
            "no-children" | "unmarked-clean" => {
                claim.as_object_mut().unwrap().remove("submission");
                claim.as_object_mut().unwrap().remove("inspection");
            }
            "foreign-marker" => claim["retirementId"] = json!("PUBLIC-other"),
            "foreign-claim" => claim["id"] = json!("PUBLIC-other"),
            "foreign-submission" => claim["submission"]["id"] = json!("PUBLIC-other"),
            "active-submission"
            | "completed-active-submission"
            | "completed-started-submission" => {
                claim["submission"]["state"] = json!("active");
                if case == "completed-started-submission" {
                    claim["submission"]["dispatch"] = json!("started");
                }
            }
            "foreign-inspection" => {
                claim["inspection"]["parentReservationId"] = json!("PUBLIC-other")
            }
            "active-inspection" => claim["inspection"]["state"] = json!("active"),
            _ => {}
        }
        if case.starts_with("unmarked-") || case.starts_with("completed-") {
            claim["retiring"] = json!(false);
            claim.as_object_mut().unwrap().remove("retirementId");
        }
        mount(
            page,
            ACTIVE,
            if case == "changed-conversation" {
                "/c/PUBLIC-other"
            } else {
                "/c/PUBLIC-id"
            },
            "()=>{const root={return:null,stateNode:{}};root.stateNode.current=root;document.querySelector('#view').__reactFiber$PUBLIC={return:root,memoizedProps:{scrollStateConversationId:'PUBLIC-id',isChatConversation:true,isTemporaryChat:true,isWorkConversation:false,isSharedConversation:false}};}",
        )
        .await?;
        page.evaluate_with_arguments("(cfg)=>{sessionStorage.setItem('oracle:target-claim',JSON.stringify(cfg.claim));return true;}",&json!([{"claim":claim}]),SHORT,&cancel).await?;
        let expected = matches!(
            case,
            "exact"
                | "releasing-clean"
                | "no-children"
                | "unmarked-clean"
                | "completed-unmarked-children"
                | "completed-active-submission"
                | "completed-started-submission"
        );
        let expression = if case.starts_with("completed-") {
            crate::browser_retirement::completed_retirement_mark_expression()
        } else {
            crate::browser_retirement::retirement_mark_expression()
        };
        let observed=page.evaluate_with_arguments(&expression,&json!([{"claimId":"PUBLIC-claim","owner":owner,"conversationId":"PUBLIC-id","retirementId":"PUBLIC-retirement"}]),SHORT,&cancel).await?;
        anyhow::ensure!(
            observed == json!(expected),
            "Retirement marker case {case}: {observed}, expected {expected}"
        );
        // Research uses the same original-source gate before inspecting its report frames.
        page.evaluate_with_arguments(r#"()=>{const turn=document.createElement('article');turn.setAttribute('data-turn-key','PUBLIC-user-turn');turn.innerHTML='<div><div data-message-author-role="user" data-message-id="PUBLIC-user">PUBLIC research source</div></div><iframe name="deep-research" style="width:400px;height:300px"></iframe>';turn.querySelector('[data-message-author-role]').parentElement.__reactProps$PUBLIC={children:[null,null,{props:{children:[null,{props:{item:{type:'user-message',messageId:'PUBLIC-user',message:'PUBLIC research source'}}}]}}]};document.querySelector('main').append(turn);return true;}"#,&json!([]),SHORT,&cancel).await?;
        let session = json!({"browser":{"runtime":{"submissionOwner":owner,"userCommitReceipt":{"messageId":"PUBLIC-user","conversation":{"origin":"https://chatgpt.com","conversationId":"PUBLIC-id"}}}}});
        let record =
            json!({"nativeOwnerIdentity":{},"creator":{"target":{"claimId":"PUBLIC-claim"}}});
        let mut cfg = crate::browser_retirement::research_retirement_config(
            &record,
            &session,
            Some("PUBLIC-retirement"),
        );
        cfg["sourceOnly"] = json!(true);
        let research = page
            .evaluate_with_arguments(
                &crate::browser_runner::result_expression(),
                &json!([cfg]),
                SHORT,
                &cancel,
            )
            .await;
        anyhow::ensure!(
            research.is_ok() == expected,
            "Research source retirement gate accepted foreign ownership or refused its exact owner: {case}: {research:?}"
        );
        if let Ok(source) = research {
            anyhow::ensure!(
                source["lastUserOriginalSourceText"] == "PUBLIC research source"
                    && source["scopedResearchIframeCount"] == 1,
                "Research source/frame evidence was lost"
            );
        }
        let after = page
            .evaluate_with_arguments(
                "()=>JSON.parse(sessionStorage.getItem('oracle:target-claim'))",
                &json!([]),
                SHORT,
                &cancel,
            )
            .await?;
        if expected {
            claim["retiring"] = json!(true);
            claim["retirementId"] = json!("PUBLIC-retirement");
            if case.starts_with("completed-") && claim["submission"].is_object() {
                claim["submission"]["state"] = json!("quarantined");
                if case == "completed-started-submission" {
                    claim["submission"]["dispatch"] = json!("ambiguous");
                }
            }
        }
        anyhow::ensure!(
            after == claim,
            "Retirement marker changed unrelated ownership: {case}"
        );
        if !expected && !matches!(case, "unmarked-children" | "active-submission") {
            anyhow::ensure!(page.evaluate_with_arguments(
                &crate::browser_retirement::completed_retirement_mark_expression(),
                &json!([{"claimId":"PUBLIC-claim","owner":owner,"conversationId":"PUBLIC-id","retirementId":"PUBLIC-retirement"}]),
                SHORT, &cancel).await? == false,
                "Completed initial retirement accepted foreign or active ownership: {case}");
        }
    }
    for kind in ["claimed", "predispatch"] {
        for case in [
            "new",
            "retry",
            "foreign-marker",
            "foreign-claim",
            "active",
            "submitted",
        ] {
            mount(page, ACTIVE, "/c/PUBLIC-id", "()=>{}").await?;
            let mut claim = json!({"id":"PUBLIC-claim","retiring":case!="new","retirementId":"PUBLIC-retirement"});
            if kind == "predispatch" {
                claim["submission"] = json!({"id":"PUBLIC-reservation","state":"quarantined","dispatch":"not-started"});
                claim["inspection"] = json!({"token":"PUBLIC-inspect","rendererId":"PUBLIC-renderer","parentReservationId":"PUBLIC-reservation","state":"clean"});
            }
            match case {
                "foreign-marker" => claim["retirementId"] = json!("PUBLIC-other"),
                "foreign-claim" => claim["id"] = json!("PUBLIC-other"),
                "active" => {
                    claim["submission"] =
                        json!({"id":"PUBLIC-reservation","state":"active","dispatch":"not-started"})
                }
                "submitted" => {
                    claim["submission"] = json!({"id":"PUBLIC-reservation","state":"quarantined","dispatch":"acknowledged"})
                }
                _ => {}
            }
            page.evaluate_with_arguments("(cfg)=>{sessionStorage.setItem('oracle:target-claim',JSON.stringify(cfg.claim));return true;}",
                &json!([{"claim":claim}]), SHORT, &cancel).await?;
            let expression = if kind == "claimed" {
                crate::browser_retirement::claimed_expression("mark")
            } else {
                crate::browser_runner::pre_dispatch_mark_expression()
            };
            let args = json!([{"action":"mark","claimId":"PUBLIC-claim","owner":owner,"retirementId":"PUBLIC-retirement","conversationId":"PUBLIC-id",
                "navigation":{"origin":"https://chatgpt.com","conversationId":"PUBLIC-id"}}]);
            let observed = page
                .evaluate_with_arguments(&expression, &args, SHORT, &cancel)
                .await?;
            anyhow::ensure!(
                observed == json!(matches!(case, "new" | "retry")),
                "{kind} retirement {case} failed: {observed}"
            );
        }
    }
    page.evaluate_with_arguments(
        "()=>{sessionStorage.removeItem('oracle:target-claim');return true;}",
        &json!([]),
        SHORT,
        &cancel,
    )
    .await?;
    Ok(())
}
/// The message ID of the witness fixtures' submitted turn.
const MESSAGE: &str = "11111111-2222-4333-8444-555555555555";

async fn witness_cases(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    // The trace says whether the fetch below the hook looked like the browser's own: the fixture's
    // stub transport reads as wrapped (checked in the cases below), the untouched fetch as native.
    mount(page, ACTIVE, "/", "").await?;
    let looks = page.evaluate_with_arguments(&format!(r#"(cfg)=>{{
        window.PUBLIC_nativeFetch ??= window.fetch;
        const saved=window.fetch;window.fetch=window.PUBLIC_nativeFetch;
        const witness={{owner:{{claimId:'PUBLIC-native-claim',reservationId:'PUBLIC-native-reservation'}},prompt:'PUBLIC native prompt',witnessId:'PUBLIC-native-witness',dispatchGuardId:'PUBLIC-native-guard',promptSha256:'PUBLIC-digest',expectations:[]}};
        ({collector})(witness,{{admitted:true}},()=>{{}},()=>true);
        window.fetch('/backend-api/f/conversation',{{method:'POST',body:JSON.stringify({{action:'next',history_and_training_disabled:true,messages:[{{id:cfg.id,author:{{role:'user'}},content:{{content_type:'text',parts:['PUBLIC native prompt']}}}}]}})}}).catch(()=>{{}});
        const record=window.__oracleStreamEnd;
        window.__oracleSubmissionWitness.cleanup();window.fetch=saved;
        return record&&record.witnessId==='PUBLIC-native-witness'?record.fetch:null;
    }}"#, collector = crate::browser_dom::WITNESS), &json!([{"id":MESSAGE}]), SHORT, &cancel).await?;
    anyhow::ensure!(
        looks == "native",
        "Untouched fetch did not read as native: {looks}"
    );
    for case in [
        "immediate",
        "delayed",
        "source",
        "identity",
        "privacy",
        "privacy-view",
        "duplicate",
        "probe-conflict",
        "replaced-fetch",
        "unicode",
        "request-body",
        "query-endpoint",
        "credential-endpoint",
        "multimodal-image",
        "multimodal-reordered",
        "multimodal-two-images",
        "multimodal-unexpected-image",
        "multimodal-excess-image",
        "multimodal-missing-text",
        "multimodal-duplicate-text",
        "multimodal-unknown-part",
        "multimodal-unknown-field",
        "multimodal-empty-pointer",
        "multimodal-invalid-width",
        "multimodal-invalid-height",
        "multimodal-invalid-size",
        "multimodal-no-image",
        "multimodal-wrong-source",
        "search-inline",
        "search-suffix",
        "search-suffix-spaced",
        "search-plain",
        "search-unhinted",
        "search-unselected",
        "expired",
        "autolink",
        "autolink-other",
        "autolink-mislabelled",
        "autolink-extra",
        "escaped-unlinked",
        "literal-link",
        "literal-link-incomplete",
    ] {
        witness_case(page, case, &cancel)
            .await
            .with_context(|| format!("Witness case {case}"))?;
    }
    Ok(())
}
/// One submission witness case: the witness takes only its own request's prompt and
/// message, and cleans up after itself.
async fn witness_case(page: &Cdp, case: &str, cancel: &CancellationToken) -> Result<()> {
    mount(page, ACTIVE, "/", "").await?;
    // ChatGPT stores a prompt holding a web address or link syntax as escaped Markdown, the
    // address made a link (browser_commit.rs). The witness takes only that rewriting of this
    // prompt as the prompt; another address, a link whose label differs, added text, escapes
    // with no link, or link syntax left incomplete are not.
    let (prompt, sent) = match case {
        "unicode" => ("PUBLIC e\u{301} prompt", None),
        "autolink" => (
            "PUBLIC see https://public.example/a_b.",
            Some(r"PUBLIC see [https://public.example/a\_b](https://public.example/a\_b)\."),
        ),
        "autolink-other" => (
            "PUBLIC see https://public.example/a_b.",
            Some(r"PUBLIC see [https://other.example/a\_b](https://other.example/a\_b)\."),
        ),
        "autolink-mislabelled" => (
            "PUBLIC see https://public.example/a_b.",
            Some(r"PUBLIC see [https://public.example/a\_b](https://other.example/a\_b)\."),
        ),
        "autolink-extra" => (
            "PUBLIC see https://public.example/a_b.",
            Some(r"PUBLIC see [https://public.example/a\_b](https://public.example/a\_b)\. More"),
        ),
        "escaped-unlinked" => ("PUBLIC witness prompt.", Some(r"PUBLIC witness prompt\.")),
        "literal-link" => (
            "PUBLIC type [label](target).",
            Some(r"PUBLIC type \[label\]\(target\)\."),
        ),
        "literal-link-incomplete" => (
            "PUBLIC type [label]( now",
            Some(r"PUBLIC type [label]\( now"),
        ),
        _ => ("PUBLIC witness prompt", None),
    };
    mount_witness_fixture(page, case, prompt, sent, cancel).await?;
    let mut reservation =
        RendererReservation::acquire(page.clone(), "PUBLIC-witness-claim".into(), SHORT, cancel)
            .await?;
    let image_names: &[&str] = if case == "multimodal-two-images" {
        &["PUBLIC.png", "PUBLIC-second.png"]
    } else if case.starts_with("multimodal-") && case != "multimodal-unexpected-image" {
        &["PUBLIC.png"]
    } else {
        &[]
    };
    let expectations = fixture_uploads(page, &reservation, image_names).await?;
    let (_, nav) = browser_dom::capture_navigation(&reservation, SHORT, cancel).await?;
    let mut prepared =
        PreparedPrompt::stage(&mut reservation, prompt, &nav, &expectations, SHORT, cancel).await?;
    if case.starts_with("search-") && case != "search-unselected" {
        prepared.expect_web_search();
    }
    prepared.arm_send(&mut reservation, SHORT, cancel).await?;
    // A same-source background call before admission is not creation evidence.
    page.evaluate_with_arguments("(cfg)=>{window.fetch('/backend-api/f/conversation',{method:'POST',body:JSON.stringify({action:'next',history_and_training_disabled:true,messages:[{id:cfg.id,author:{role:'user'},content:{content_type:'text',parts:[cfg.prompt]}}]})});return window.__oracleSubmissionWitness.read().state;}",&json!([{"id":MESSAGE,"prompt":prompt}]),SHORT,cancel).await?;
    let pending = page
        .evaluate_with_arguments(
            "()=>window.__oracleSubmissionWitness.read()",
            &json!([]),
            SHORT,
            cancel,
        )
        .await?;
    assert_eq!(
        pending["state"], "pending",
        "Unadmitted request captured: {case}"
    );
    reservation.dispatch_started(SHORT, cancel).await?;
    prepared.send_once(&mut reservation, SHORT, cancel).await?;
    prepared.cleanup(&mut reservation, SHORT).await?;
    if !matches!(case, "immediate" | "unicode" | "probe-conflict") {
        page.evaluate_with_arguments("(cfg)=>{if(cfg.case==='expired'){window.PUBLIC_realNow=Date.now;Date.now=()=>window.PUBLIC_realNow()+120001;}window.PUBLIC_pending();if(window.PUBLIC_realNow){Date.now=window.PUBLIC_realNow;delete window.PUBLIC_realNow;}return true;}",&json!([{"case":case}]),SHORT,cancel).await?;
    }
    if case == "probe-conflict" {
        // Invalidate the collector while the original-source probe runs. The
        // receipt must read the final state in this same renderer task.
        page.evaluate_with_arguments(r#"(cfg)=>{
            const turn=document.createElement('article');turn.setAttribute('data-turn-key','PUBLIC-user-turn');
            turn.innerHTML='<div><div data-message-author-role="user" data-message-id="'+cfg.id+'">PUBLIC rendered source</div></div>';
            const user=turn.querySelector('[data-message-author-role]');
            user.parentElement.__reactProps$PUBLIC={children:[null,null,{props:{children:[null,{props:{item:{type:'user-message',messageId:cfg.id,message:cfg.prompt}}}]}}]};
            const original=user.getAttribute;let checked=false;
            user.getAttribute=function(name){if(!checked&&name==='data-message-id'){checked=true;window.PUBLIC_pending();}return original.call(this,name);};
            document.querySelector('main').append(turn);return true;
        }"#,&json!([{"id":MESSAGE,"prompt":prompt}]),SHORT,cancel).await?;
        let receipt=page.evaluate_with_arguments(&crate::browser_commit::receipt_probe(),
            &json!([{"owner":reservation.owner(),"ids":[],"prompt":prompt,"intent":prepared.submission_intent(),"saved":null}]),SHORT,cancel).await?;
        assert_eq!(
            receipt["probe"]["messages"][0]["matches"], true,
            "Source fixture was not complete: {receipt}"
        );
        assert_eq!(
            receipt["submission"]["state"], "invalid",
            "Stale witness survived source inspection: {receipt}"
        );
    }
    let observed=page.evaluate_with_arguments("()=>({state:window.__oracleSubmissionWitness.read?.()??window.__oracleSubmissionWitness.result,calls:window.PUBLIC_fetchCalls,receiver:window.PUBLIC_actualReceiver===window.PUBLIC_fetchReceiver,requestUntouched:window.PUBLIC_request?.bodyUsed===false})",&json!([]),SHORT,cancel).await?;
    let valid = matches!(
        case,
        "immediate"
            | "delayed"
            | "replaced-fetch"
            | "unicode"
            | "multimodal-image"
            | "multimodal-reordered"
            | "multimodal-two-images"
            | "search-inline"
            | "search-suffix"
            | "autolink"
            | "literal-link"
    );
    if case == "privacy" || case == "privacy-view" {
        assert_eq!(
            observed["state"]["failureDetail"],
            if case == "privacy" {
                "history-disabled-not-true"
            } else {
                "temporary-refused"
            }
        );
    }
    // A message whose text differs from the prompt is told apart from one with a bad ID.
    if case == "identity" || case == "source" || !valid && sent.is_some() {
        assert_eq!(
            observed["state"]["failureDetail"],
            if case == "identity" {
                "unqualified-identity"
            } else {
                "unqualified-content"
            },
            "{case}: {observed}"
        );
    }
    anyhow::ensure!(
        (observed["state"]["state"] == "captured") == valid,
        "{case}: {observed}"
    );
    // The stream-end trace takes a Resource Timing entry only for the request the witness
    // matched: same endpoint, started within that fetch call. A later same-endpoint request
    // that finishes first, or another path, leaves it pending; a second entry inside the call
    // makes it unavailable. It keeps exactly a version, the witness ID, a state and whole ms.
    if valid {
        stream_end_trace_cases(page, case, cancel).await?;
    }
    if matches!(case, "search-inline" | "search-suffix") {
        // The committed user turn stores the pill token where the witness saw it; only a
        // verified Web search intent lets the original-source probe accept it.
        let source = if case == "search-inline" {
            format!("@Web search {prompt}")
        } else {
            format!("{prompt}@Web search")
        };
        page.evaluate_with_arguments(r#"(cfg)=>{
            const turn=document.createElement('article');turn.setAttribute('data-turn-key','PUBLIC-user-turn');
            turn.innerHTML='<div><div data-message-author-role="user" data-message-id="'+cfg.id+'">PUBLIC rendered source</div></div>';
            turn.querySelector('[data-message-author-role]').parentElement.__reactProps$PUBLIC={children:[null,null,{props:{children:[null,{props:{item:{type:'user-message',messageId:cfg.id,message:cfg.source}}}]}}]};
            document.querySelector('main').append(turn);return true;
        }"#,&json!([{"id":MESSAGE,"source":source}]),SHORT,cancel).await?;
        for web_search in [true, false] {
            let mut intent = json!(prepared.submission_intent());
            intent["webSearch"] = json!(web_search);
            let receipt=page.evaluate_with_arguments(&crate::browser_commit::receipt_probe(),
                &json!([{"owner":reservation.owner(),"ids":[],"prompt":prompt,"intent":intent,"saved":null}]),SHORT,cancel).await?;
            anyhow::ensure!(
                receipt["probe"]["messages"][0]["matches"] == web_search,
                "{case} source with Web search {web_search}: {receipt}"
            );
        }
    }
    if case == "immediate" {
        // On 7 November 2026 ChatGPT put a sibling before the message element, moving the
        // item from child 1 to child 2. Two children that carry an item stay ambiguous. The
        // children's length is page data: one far past the bound, or one a getter misreports to
        // hide a second item, is ambiguous too, and neither may stall the walk. No item is
        // reported apart from a stored text that differs, so a page change does not read as a
        // prompt mismatch.
        for (layout, complete, invalid, unavailable) in [
            ("sibling", true, false, false),
            ("two-items", false, true, false),
            ("getter-length", false, true, false),
            ("huge-length", false, true, false),
            ("no-item", false, false, true),
            ("other-text", false, false, false),
        ] {
            page.evaluate_with_arguments(r#"(cfg)=>{
                document.querySelector('[data-turn-key="PUBLIC-user-turn"]')?.remove();
                const turn=document.createElement('article');turn.setAttribute('data-turn-key','PUBLIC-user-turn');
                turn.innerHTML='<div><div data-message-author-role="user" data-message-id="'+cfg.id+'">PUBLIC rendered source</div></div>';
                const message={props:{item:{type:'user-message',messageId:cfg.id,message:cfg.prompt}}};
                const sibling={props:{conversationId:'PUBLIC-conversation',messageIds:[cfg.id]}};
                const children=cfg.layout==='sibling'?[undefined,sibling,message,sibling,null]:
                    cfg.layout==='two-items'?[undefined,message,message]:
                    cfg.layout==='huge-length'?Object.assign([undefined,sibling,message],{length:2**32-1}):
                    cfg.layout==='no-item'?[undefined,sibling,null]:
                    cfg.layout==='other-text'?[undefined,{props:{item:{...message.props.item,message:'PUBLIC other prompt'}}}]:
                    new Proxy([undefined,message,sibling,message],{get:(target,key)=>key==='length'?2:target[key]});
                turn.querySelector('[data-message-author-role]').parentElement.__reactProps$PUBLIC={children:[null,null,{props:{children}}]};
                document.querySelector('main').append(turn);return true;
            }"#,&json!([{"id":MESSAGE,"prompt":prompt,"layout":layout}]),SHORT,cancel).await?;
            let receipt=page.evaluate_with_arguments(&crate::browser_commit::receipt_probe(),
                &json!([{"owner":reservation.owner(),"ids":[],"prompt":prompt,"intent":prepared.submission_intent(),"saved":null}]),SHORT,cancel).await?;
            anyhow::ensure!(
                receipt["probe"]["messages"][0]["matches"] == complete
                    && receipt["probe"]["invalid"] == invalid
                    && receipt["probe"]["messages"][0]["sourceUnavailable"]
                        == if unavailable {
                            json!(true)
                        } else {
                            json!(null)
                        },
                "{layout} layout: {receipt}"
            );
        }
    }
    assert_eq!(
        observed["calls"],
        if matches!(case, "duplicate" | "probe-conflict") {
            3
        } else {
            2
        },
        "Transport changed: {case}"
    );
    if !matches!(case, "duplicate" | "probe-conflict") {
        assert_eq!(observed["receiver"], true, "Fetch receiver changed: {case}");
    }
    if case == "request-body" {
        assert_eq!(observed["requestUntouched"], true);
    }
    if valid {
        assert_eq!(observed["state"]["witness"]["messageId"], MESSAGE);
        assert_eq!(
            observed["state"]["witness"]["owner"],
            json!(reservation.owner())
        );
        assert!(observed["state"]["witness"].get("prompt").is_none());
        prepared.cleanup_witness(&reservation, true, SHORT).await?;
        let retained = page
            .evaluate_with_arguments(
                "()=>({detached:typeof window.__oracleSubmissionWitness.read==='undefined'&&typeof window.__oracleSubmissionWitness.stop==='undefined'&&typeof window.__oracleSubmissionWitness.cleanup==='undefined',...window.__oracleSubmissionWitness.result})",
                &json!([]),
                SHORT,
                cancel,
            )
            .await?;
        assert_eq!(
            retained["detached"], true,
            "Collector closures were retained"
        );
        assert_eq!(
            retained["witness"], observed["state"]["witness"],
            "Lost settled recovery witness"
        );
    }
    if case == "replaced-fetch" {
        page.evaluate_with_arguments("()=>{window.PUBLIC_foreignFetch=()=>Promise.resolve(new Response());window.fetch=window.PUBLIC_foreignFetch;return true;}",&json!([]),SHORT,cancel).await?;
    }
    prepared.cleanup_witness(&reservation, false, SHORT).await?;
    let cleaned=page.evaluate_with_arguments("(cfg)=>{const result={absent:!window.__oracleSubmissionWitness,restored:window.fetch===(cfg.case==='replaced-fetch'?window.PUBLIC_foreignFetch:window.PUBLIC_transport)};window.fetch=window.PUBLIC_nativeFetch;sessionStorage.removeItem('oracle:target-claim');delete window.PUBLIC_request;return result;}",&json!([{"case":case}]),SHORT,cancel).await?;
    assert_eq!(cleaned, json!({"absent":true,"restored":true}), "{case}");
    Ok(())
}
/// Mounts the witness fixture page for `case`, its request stub answering with `sent` or
/// `prompt`.
async fn mount_witness_fixture(
    page: &Cdp,
    case: &str,
    prompt: &str,
    sent: Option<&str>,
    cancel: &CancellationToken,
) -> Result<()> {
    page.evaluate_with_arguments(r#"(cfg)=>{
        sessionStorage.removeItem('oracle:target-claim');
        window.PUBLIC_nativeFetch ??= window.fetch;
        window.PUBLIC_fetchCalls=0;
        window.PUBLIC_observers=[];
        window.PerformanceObserver=class{constructor(callback){this.callback=callback;this.resource=false;window.PUBLIC_observers.push(this);}observe(options){this.resource=options?.type==='resource';}disconnect(){this.resource=false;}};
        window.PUBLIC_fetchReceiver={public:true};
        window.PUBLIC_transport=function(){window.PUBLIC_fetchStart=performance.now();window.PUBLIC_fetchCalls++;window.PUBLIC_actualReceiver=this;window.PUBLIC_actualInput=arguments[0];return Promise.resolve(new Response('PUBLIC response'));};
        window.fetch=window.PUBLIC_transport;
        document.querySelector('form').onsubmit=e=>{
            e.preventDefault();
            const payload={action:'next',history_and_training_disabled:cfg.case!=='privacy',messages:[{id:cfg.case==='identity'?'PUBLIC unqualified':cfg.messageId,author:{role:'user'},content:{content_type:'text',parts:[cfg.sent??(cfg.case==='source'?'PUBLIC wrong source':cfg.case==='unicode'?cfg.prompt.normalize('NFC'):cfg.prompt)]}}]};
            if(cfg.case.startsWith('multimodal-')){
                const image={content_type:'image_asset_pointer',asset_pointer:'file-service://PUBLIC-image',width:1,height:1,size_bytes:68};
                let parts=[image,cfg.prompt];
                if(cfg.case==='multimodal-reordered')parts=[cfg.prompt,image];
                if(cfg.case==='multimodal-two-images'||cfg.case==='multimodal-excess-image')parts=[image,{...image,asset_pointer:'file-service://PUBLIC-second'},cfg.prompt];
                if(cfg.case==='multimodal-missing-text')parts=[image];
                if(cfg.case==='multimodal-duplicate-text')parts.push(cfg.prompt);
                if(cfg.case==='multimodal-unknown-part')parts.unshift({content_type:'audio_asset_pointer',asset_pointer:'PUBLIC-audio'});
                if(cfg.case==='multimodal-unknown-field')image.unqualified='PUBLIC';
                if(cfg.case==='multimodal-empty-pointer')image.asset_pointer='';
                if(cfg.case==='multimodal-invalid-width')image.width=0;
                if(cfg.case==='multimodal-invalid-height')image.height=0.5;
                if(cfg.case==='multimodal-invalid-size')image.size_bytes='68';
                if(cfg.case==='multimodal-no-image')parts=[cfg.prompt];
                if(cfg.case==='multimodal-wrong-source')parts=[image,'PUBLIC wrong source'];
                payload.messages[0].content={content_type:'multimodal_text',parts};
            }
            if(cfg.case.startsWith('search-')){
                payload.messages[0].content.parts=[cfg.case==='search-plain'?cfg.prompt:cfg.case==='search-suffix'?cfg.prompt+'@Web search':cfg.case==='search-suffix-spaced'?cfg.prompt+' @Web search':'@Web search '+cfg.prompt];
                if(cfg.case!=='search-unhinted'){payload.system_hints=['search'];payload.messages[0].metadata={system_hints:['search']};}
            }
            window.PUBLIC_pending=()=>{
                if(cfg.case==='privacy-view')document.querySelector('header button').setAttribute('aria-label','Turn on temporary chat');
                const body=JSON.stringify(payload);
                if(cfg.case==='request-body'){
                    const request=new Request('https://chatgpt.com/backend-api/f/conversation',{method:'POST',body});
                    window.PUBLIC_request=request;
                    window.fetch.call(window.PUBLIC_fetchReceiver,request);
                }else{
                    const endpoint=cfg.case==='query-endpoint'?'/backend-api/f/conversation?unqualified=1':cfg.case==='credential-endpoint'?'https://PUBLIC@chatgpt.com/backend-api/f/conversation':'/backend-api/f/conversation';
                    window.fetch.call(window.PUBLIC_fetchReceiver,endpoint,{method:'POST',body});
                    if(cfg.case==='duplicate')window.fetch('/backend-api/f/conversation',{method:'POST',body});
                }
            };
            if(cfg.case==='immediate'||cfg.case==='unicode'||cfg.case==='probe-conflict')window.PUBLIC_pending();
        };
        return true;
    }"#,&json!([{"case":case,"prompt":prompt,"sent":sent,"messageId":MESSAGE}]),SHORT,cancel).await?;
    Ok(())
}
/// The stream-end trace takes a Resource Timing entry only for the request the witness
/// matched.
async fn stream_end_trace_cases(page: &Cdp, case: &str, cancel: &CancellationToken) -> Result<()> {
    let feed = |path: &'static str, own: bool, ms: u64| {
        let args = json!([{"path":path,"own":own,"ms":ms}]);
        async move {
            page.evaluate_with_arguments("(cfg)=>{const url='https://chatgpt.com/backend-api/f/'+cfg.path;const start=cfg.own?window.PUBLIC_fetchStart:performance.now();const list={getEntries:()=>[{initiatorType:'fetch',name:url,startTime:start,responseEnd:start+cfg.ms}]};for(const observer of window.PUBLIC_observers.filter(item=>item.resource))observer.callback(list);const r=window.__oracleStreamEnd;return r&&r.witnessId===window.__oracleSubmissionWitness?.witnessId?{keys:Object.keys(r).sort(),frozen:Object.isFrozen(r),record:r,text:JSON.stringify(r)}:null;}", &args, SHORT, cancel)
                .await
        }
    };
    for (path, own) in [("conversation", false), ("other", true)] {
        let trace = feed(path, own, 5).await?;
        anyhow::ensure!(
            trace["record"]["state"] == "pending" && trace["record"]["ms"].is_null(),
            "{case} stream-end trace took a foreign entry ({path}, own {own}): {trace}"
        );
    }
    let trace = feed("conversation", true, 1234).await?;
    anyhow::ensure!(
        trace["keys"] == json!(["fetch", "ms", "state", "version", "witnessId"])
            && trace["record"]["fetch"] == "wrapped"
            && trace["frozen"] == true
            && trace["record"]["version"] == 1
            && trace["record"]["state"] == "ended"
            && trace["record"]["ms"] == 1234,
        "{case} stream-end trace: {trace}"
    );
    let text = trace["text"].as_str().unwrap_or_default();
    anyhow::ensure!(
        // The fixture's prompt and response body both carry the PUBLIC marker.
        !text.contains("PUBLIC"),
        "{case} stream-end trace kept content: {text}"
    );
    // The runner's read returns this record only for its own witness.
    let witness = trace["record"]["witnessId"].clone();
    for (id, expected) in [
        (
            witness,
            json!({"state":"ended","ms":1234,"fetch":"wrapped"}),
        ),
        (json!("PUBLIC-other-witness"), Value::Null),
    ] {
        let read = page
            .evaluate_with_arguments(
                crate::browser_runner::STREAM_END,
                &json!([{"witnessId":id}]),
                SHORT,
                cancel,
            )
            .await?;
        anyhow::ensure!(read == expected, "{case} stream-end read: {read}");
    }
    let trace = feed("conversation", true, 9).await?;
    anyhow::ensure!(
        trace["record"]["state"] == "unavailable" && trace["record"]["ms"].is_null(),
        "{case} stream-end trace kept an ambiguous entry: {trace}"
    );
    Ok(())
}

async fn unknown_privacy_send_case(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    mount(page, ACTIVE, "/", "()=>{sessionStorage.removeItem('oracle:target-claim');window.PUBLIC_sends=0;document.querySelector('form').onsubmit=e=>{e.preventDefault();window.PUBLIC_sends++;};}").await?;
    let mut reservation =
        RendererReservation::acquire(page.clone(), "PUBLIC-unknown-claim".into(), SHORT, &cancel)
            .await?;
    let (_, nav) = browser_dom::capture_navigation(&reservation, SHORT, &cancel).await?;
    let prepared = PreparedPrompt::stage(
        &mut reservation,
        "PUBLIC unknown privacy",
        &nav,
        &[],
        SHORT,
        &cancel,
    )
    .await?;
    prepared.arm_send(&mut reservation, SHORT, &cancel).await?;
    page.evaluate_with_arguments(
        "()=>{document.querySelector('header').remove();return true;}",
        &json!([]),
        SHORT,
        &cancel,
    )
    .await?;
    assert!(require(page, UNKNOWN, &cancel).await.is_err());
    reservation.dispatch_started(SHORT, &cancel).await?;
    assert!(
        prepared
            .send_once(&mut reservation, SHORT, &cancel)
            .await
            .is_err()
    );
    assert_eq!(
        page.evaluate("window.PUBLIC_sends", SHORT, &cancel).await?,
        0,
        "Unknown privacy allowed Send"
    );
    prepared.cleanup(&mut reservation, SHORT).await?;
    prepared.cleanup_witness(&reservation, false, SHORT).await?;
    page.evaluate(
        "(()=>{sessionStorage.removeItem('oracle:target-claim');return true;})()",
        SHORT,
        &cancel,
    )
    .await?;
    Ok(())
}

/// A receipt read of a retained witness on a conversation route evaluates the Temporary Chat
/// predicate, a walk of `main`, once before source inspection and once for the final state.
async fn receipt_privacy_read_cases(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    let view = "()=>{const root={return:null,stateNode:{}};root.stateNode.current=root;document.querySelector('#view').__reactFiber$PUBLIC={return:root,memoizedProps:{scrollStateConversationId:'PUBLIC-id',isChatConversation:true,isTemporaryChat:true,isWorkConversation:false,isSharedConversation:false}};}";
    mount(page, ACTIVE, "/c/PUBLIC-id", view).await?;
    let owner = json!({"claimId":"PUBLIC-claim","reservationId":"PUBLIC-reservation"});
    let intent = json!({"witnessId":"PUBLIC-witness","dispatchGuardId":"PUBLIC-guard","promptSha256":"PUBLIC-sha"});
    page.evaluate_with_arguments(r#"(cfg)=>{
        sessionStorage.setItem('oracle:target-claim',JSON.stringify({id:cfg.owner.claimId,retiring:false,
            submission:{id:cfg.owner.reservationId,state:'quarantined',dispatch:'acknowledged'}}));
        window.__oracleSubmissionWitness=Object.freeze({witnessId:cfg.intent.witnessId,dispatchGuardId:cfg.intent.dispatchGuardId,
            owner:cfg.owner,document,conversationId:'PUBLIC-id',result:{state:'pending'},candidate:{messageId:'PUBLIC-message'}});
        window.PUBLIC_walks=0;
        document.querySelectorAll=function(selector){if(selector==='main *')window.PUBLIC_walks++;return Document.prototype.querySelectorAll.call(this,selector);};
        return true;
    }"#,&json!([{"owner":owner,"intent":intent}]),SHORT,&cancel).await?;
    let receipt=page.evaluate_with_arguments(&crate::browser_commit::receipt_probe(),
        &json!([{"owner":owner,"ids":[],"prompt":"PUBLIC prompt","intent":intent,"saved":null}]),SHORT,&cancel).await?;
    let walks=page.evaluate_with_arguments("()=>{const walks=window.PUBLIC_walks;delete document.querySelectorAll;delete window.PUBLIC_walks;delete window.__oracleSubmissionWitness;sessionStorage.removeItem('oracle:target-claim');return walks;}",&json!([]),SHORT,&cancel).await?;
    assert!(
        receipt["probe"].is_object(),
        "Source was not inspected: {receipt}"
    );
    assert_eq!(
        receipt["submission"]["state"], "captured",
        "Retained witness was not read: {receipt}"
    );
    assert_eq!(walks, 2, "Receipt probe walked main {walks} times");
    Ok(())
}

/// A receipt read of a live witness hands it the Temporary Chat state the read already checked,
/// so the witness runs no predicate of its own. The witness's stub predicate says false, so had
/// it run, the witness would refuse the Temporary Chat view the read verified.
async fn live_receipt_privacy_read_cases(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    let view = "()=>{const root={return:null,stateNode:{}};root.stateNode.current=root;document.querySelector('#view').__reactFiber$PUBLIC={return:root,memoizedProps:{scrollStateConversationId:'PUBLIC-id',isChatConversation:true,isTemporaryChat:true,isWorkConversation:false,isSharedConversation:false}};}";
    mount(page, ACTIVE, "/c/PUBLIC-id", view).await?;
    let owner = json!({"claimId":"PUBLIC-claim","reservationId":"PUBLIC-reservation"});
    let intent = json!({"witnessId":"PUBLIC-witness","dispatchGuardId":"PUBLIC-guard","promptSha256":"PUBLIC-sha"});
    let install = format!(
        r#"(cfg)=>{{
        sessionStorage.setItem('oracle:target-claim',JSON.stringify({{id:cfg.owner.claimId,retiring:false,
            submission:{{id:cfg.owner.reservationId,state:'quarantined',dispatch:'acknowledged'}}}}));
        window.PUBLIC_witnessReads=0;
        ({collector})({{owner:cfg.owner,prompt:'PUBLIC prompt',witnessId:cfg.intent.witnessId,dispatchGuardId:cfg.intent.dispatchGuardId,
            promptSha256:cfg.intent.promptSha256,expectations:[]}},{{admitted:true}},()=>{{}},()=>{{window.PUBLIC_witnessReads++;return false;}});
        return true;
    }}"#,
        collector = crate::browser_dom::WITNESS
    );
    page.evaluate_with_arguments(
        &install,
        &json!([{"owner":owner,"intent":intent}]),
        SHORT,
        &cancel,
    )
    .await?;
    let receipt=page.evaluate_with_arguments(&crate::browser_commit::receipt_probe(),
        &json!([{"owner":owner,"ids":[],"prompt":"PUBLIC prompt","intent":intent,"saved":null}]),SHORT,&cancel).await?;
    let reads=page.evaluate_with_arguments("()=>{const reads=window.PUBLIC_witnessReads;window.__oracleSubmissionWitness.cleanup();delete window.PUBLIC_witnessReads;sessionStorage.removeItem('oracle:target-claim');return reads;}",&json!([]),SHORT,&cancel).await?;
    assert_eq!(
        reads, 0,
        "The live witness ran its own predicate {reads} times"
    );
    assert_eq!(receipt["submission"]["state"], "pending", "{receipt}");
    Ok(())
}

async fn witness_closure_release_cases(page: &Cdp) -> Result<()> {
    let cancel = CancellationToken::new();
    for case in [
        "normal",
        "privacy-throws",
        "stop-setter-throws",
        "cleanup-setter-throws",
    ] {
        let throwing = case == "privacy-throws";
        let setter_throws = case.ends_with("setter-throws");
        mount(page, ACTIVE, "/", "").await?;
        let install = format!(
            r#"()=>{{
            window.PUBLIC_savedFetch=window.fetch;
            window.PUBLIC_transportCalls=0;window.PUBLIC_privacyCalls=0;
            window.PUBLIC_throwAtStop=false;
            window.fetch=function(){{window.PUBLIC_transportCalls++;return Promise.resolve(new Response('PUBLIC'));}};
            const cfg={{owner:{{claimId:'PUBLIC-closure-claim',reservationId:'PUBLIC-closure-reservation'}},prompt:'PUBLIC closure prompt',witnessId:'PUBLIC-witness',dispatchGuardId:'PUBLIC-guard',promptSha256:'PUBLIC-digest',expectations:[]}};
            window.PUBLIC_configWeak=new WeakRef(cfg);
            ({collector})(cfg,{{admitted:true}},()=>{{}},()=>{{window.PUBLIC_privacyCalls++;if(window.PUBLIC_throwAtStop)throw Error('PUBLIC');return true;}});
            return true;
        }}"#,
            collector = crate::browser_dom::WITNESS
        );
        page.evaluate_with_arguments(&install, &json!([]), SHORT, &cancel)
            .await?;
        // Retain a real delegating wrapper, not an unrelated replacement stub.
        let stopped=page.evaluate_with_arguments("(cfg)=>{const delegate=window.fetch;window.PUBLIC_wrapper=function(){return Reflect.apply(delegate,this,arguments);};if(cfg.setterThrows)Object.defineProperty(window,'fetch',{configurable:true,get:()=>delegate,set:()=>{throw Error('PUBLIC restore refused');}});else window.fetch=window.PUBLIC_wrapper;window.PUBLIC_throwAtStop=cfg.throwing;try{return {ok:cfg.cleanup?window.__oracleSubmissionWitness.cleanup():window.__oracleSubmissionWitness.stop()};}catch{return {failed:true};}}",&json!([{"throwing":throwing,"setterThrows":setter_throws,"cleanup":case=="cleanup-setter-throws"}]),SHORT,&cancel).await?;
        assert_eq!(
            stopped["failed"] == true,
            setter_throws,
            "{case}: {stopped}"
        );
        page.call("HeapProfiler.collectGarbage", json!({}), SHORT, &cancel)
            .await?;
        let observed=page.evaluate_with_arguments("(cfg)=>{const r=window.__oracleSubmissionWitness;const probes=window.PUBLIC_privacyCalls;window.fetch('/PUBLIC-after-close');return {configReleased:window.PUBLIC_configWeak.deref()===undefined,detached:cfg.setterThrows||!r.read&&!r.stop&&!r.cleanup,wrapperPreserved:cfg.setterThrows||window.fetch===window.PUBLIC_wrapper,forwarded:window.PUBLIC_transportCalls===1,noProbe:window.PUBLIC_privacyCalls===probes,result:r.result};}",&json!([{"setterThrows":setter_throws}]),SHORT,&cancel).await?;
        for key in [
            "configReleased",
            "detached",
            "wrapperPreserved",
            "forwarded",
            "noProbe",
        ] {
            assert_eq!(observed[key], true, "Collector {case}, {key}: {observed}");
        }
        if throwing {
            assert_eq!(observed["result"]["state"], "invalid");
            assert_eq!(
                observed["result"]["failureDetail"],
                "privacy-probe-unavailable"
            );
            assert_eq!(observed["result"]["failurePhase"], "stop");
        }
        page.evaluate_with_arguments("()=>{Object.defineProperty(window,'fetch',{configurable:true,writable:true,value:window.PUBLIC_savedFetch});delete window.__oracleSubmissionWitness;delete window.PUBLIC_wrapper;return true;}",&json!([]),SHORT,&cancel).await?;
    }
    Ok(())
}

async fn witness_route_transition_cases(page: &Cdp) -> Result<()> {
    use crate::browser_commit::{self, CommitObservation};
    const MESSAGE: &str = "11111111-2222-4333-8444-555555555555";
    const PROMPT: &str = "PUBLIC route transition prompt";
    let cancel = CancellationToken::new();
    for case in [
        "fetch-before-route",
        "fetch-before-route-without-header",
        "retained-before-route-without-header",
        "fetch-after-route",
        "retained-gap",
        "retained-before-route",
        "quarantined-gap",
        "quarantined-before-route",
        "detached-competing-route",
        "quarantined-detached-competing-route",
        "provisional-route",
        "provisional-fetch",
        "quarantined-provisional-route",
        "server-to-provisional",
        "unqualified-client-route",
        "retained-changed-route",
        "no-fetch",
        "wrong-message",
        "ordinary-view",
        "changed-route",
    ] {
        mount(page, ACTIVE, "/", "").await?;
        page.evaluate_with_arguments(r#"(cfg)=>{
            sessionStorage.removeItem('oracle:target-claim');
            window.PUBLIC_nativeFetch=window.fetch;
            window.PUBLIC_sendCount=0;window.PUBLIC_fetchCount=0;
            window.fetch=()=>{window.PUBLIC_fetchCount++;return Promise.resolve(new Response('PUBLIC'));};
            window.PUBLIC_request=()=>window.fetch('/backend-api/f/conversation',{method:'POST',body:JSON.stringify({action:'next',history_and_training_disabled:true,messages:[{id:cfg.messageId,author:{role:'user'},content:{content_type:'text',parts:[cfg.prompt]}}]})});
            document.querySelector('form').onsubmit=e=>{e.preventDefault();window.PUBLIC_sendCount++;if(cfg.case.endsWith('without-header'))document.querySelector('header').remove();if(!['fetch-after-route','provisional-fetch','no-fetch'].includes(cfg.case))window.PUBLIC_request();};
            return true;
        }"#,&json!([{"case":case,"messageId":MESSAGE,"prompt":PROMPT}]),SHORT,&cancel).await?;
        let mut reservation =
            RendererReservation::acquire(page.clone(), "PUBLIC-route-claim".into(), SHORT, &cancel)
                .await?;
        let (_, navigation) = browser_dom::capture_navigation(&reservation, SHORT, &cancel).await?;
        let prepared =
            PreparedPrompt::stage(&mut reservation, PROMPT, &navigation, &[], SHORT, &cancel)
                .await?;
        let mut before =
            browser_commit::capture_snapshot(page, reservation.owner(), PROMPT, SHORT, &cancel)
                .await?;
        prepared.arm_send(&mut reservation, SHORT, &cancel).await?;
        before.bind_submission(prepared.submission_intent())?;
        reservation.dispatch_started(SHORT, &cancel).await?;
        prepared.send_once(&mut reservation, SHORT, &cancel).await?;
        prepared.cleanup(&mut reservation, SHORT).await?;
        if case.starts_with("quarantined-") {
            reservation.quarantine(SHORT).await?;
        }
        if (case.ends_with("before-route") && case != "fetch-before-route")
            || case == "retained-before-route-without-header"
            || case.ends_with("detached-competing-route")
        {
            prepared.cleanup_witness(&reservation, true, SHORT).await?;
        }
        page.evaluate_with_arguments(
            r#"(cfg)=>{
            const provisional=['provisional-route','provisional-fetch','quarantined-provisional-route'].includes(cfg.case);
            history.pushState({},'', provisional?'/c/local-chatgpt%3A11111111-2222-4333-8444-555555555555':cfg.case==='unqualified-client-route'?'/c/local-other%3A11111111-2222-4333-8444-555555555555':'/c/PUBLIC-created');
            document.querySelector('header')?.remove();
            if(['fetch-after-route','provisional-fetch'].includes(cfg.case))window.PUBLIC_request();
            return true;
        }"#,
            &json!([{"case":case}]),
            SHORT,
            &cancel,
        )
        .await?;
        assert!(
            require(page, UNKNOWN, &cancel).await.is_err(),
            "Unmounted view proved privacy"
        );
        if case.ends_with("detached-competing-route") {
            page.evaluate_with_arguments("()=>{const record=window.__oracleSubmissionWitness;window.PUBLIC_witnessWrites=0;Object.defineProperty(window,'__oracleSubmissionWitness',{configurable:true,get:()=>record,set:()=>{window.PUBLIC_witnessWrites++;}});return true;}",&json!([]),SHORT,&cancel).await?;
        }
        let mut latch = None;
        let gap = browser_commit::read_receipt(
            page,
            reservation.owner(),
            &before,
            PROMPT,
            SHORT,
            &cancel,
            &mut latch,
        )
        .await
        .with_context(|| format!("{case}: reading unmounted route"))?;
        assert!(
            if case == "unqualified-client-route" {
                matches!(gap, CommitObservation::Ambiguous(_))
            } else {
                matches!(gap, CommitObservation::Pending)
            },
            "{case}: route gap was not pending: {gap:?}"
        );
        if case.ends_with("detached-competing-route") {
            let writes=page.evaluate_with_arguments("()=>{const record=window.__oracleSubmissionWitness;const unchanged=window.PUBLIC_witnessWrites===0&&record.conversationId===null;Object.defineProperty(window,'__oracleSubmissionWitness',{configurable:true,writable:true,value:record});return unchanged;}",&json!([]),SHORT,&cancel).await?;
            assert_eq!(writes, true, "{case}: recovery changed detached evidence");
        }
        if matches!(
            case,
            "retained-gap" | "retained-changed-route" | "quarantined-gap"
        ) {
            prepared.cleanup_witness(&reservation, true, SHORT).await?;
            let detached = page.evaluate_with_arguments(
                "()=>typeof window.__oracleSubmissionWitness.read==='undefined' && window.__oracleSubmissionWitness.result.state==='pending'",
                &json!([]), SHORT, &cancel,
            ).await?;
            assert_eq!(detached, true, "{case}: retained a collector closure");
        }
        let mount_source = r#"(cfg)=>{
            if(['provisional-route','provisional-fetch','quarantined-provisional-route','unqualified-client-route'].includes(cfg.case))history.pushState({},'', '/c/PUBLIC-created');
            if(cfg.case==='server-to-provisional')history.pushState({},'', '/c/local-chatgpt%3A11111111-2222-4333-8444-555555555555');
            if(['changed-route','retained-changed-route'].includes(cfg.case)||cfg.case.endsWith('detached-competing-route'))history.pushState({},'', '/c/PUBLIC-other');
            const root={return:null,stateNode:{}};root.stateNode.current=root;
            document.querySelector('#view').__reactFiber$PUBLIC={return:root,memoizedProps:{scrollStateConversationId:location.pathname.split('/').pop(),isChatConversation:true,isTemporaryChat:cfg.case!=='ordinary-view',isWorkConversation:false,isSharedConversation:false}};
            const id=cfg.case==='wrong-message'?'99999999-2222-4333-8444-555555555555':cfg.messageId;
            const turn=document.createElement('article');turn.setAttribute('data-turn-key','PUBLIC-user-turn');
            turn.innerHTML='<div><div data-message-author-role="user" data-message-id="'+id+'">PUBLIC rendered source</div></div>';
            turn.querySelector('[data-message-author-role]').parentElement.__reactProps$PUBLIC={children:[null,null,{props:{children:[null,{props:{item:{type:'user-message',messageId:id,message:cfg.prompt}}}]}}]};
            document.querySelector('main').append(turn);return true;
        }"#;
        page.evaluate_with_arguments(
            mount_source,
            &json!([{"case":case,"messageId":MESSAGE,"prompt":PROMPT}]),
            SHORT,
            &cancel,
        )
        .await?;
        let settled = browser_commit::read_receipt(
            page,
            reservation.owner(),
            &before,
            PROMPT,
            SHORT,
            &cancel,
            &mut latch,
        )
        .await?;
        if matches!(
            case,
            "fetch-before-route"
                | "fetch-before-route-without-header"
                | "retained-before-route-without-header"
                | "fetch-after-route"
                | "retained-gap"
                | "retained-before-route"
                | "quarantined-gap"
                | "quarantined-before-route"
                | "detached-competing-route"
                | "quarantined-detached-competing-route"
                | "provisional-route"
                | "provisional-fetch"
                | "quarantined-provisional-route"
        ) {
            let CommitObservation::Committed(receipt) = settled else {
                anyhow::bail!("{case}: mounted exact source did not commit: {settled:?}");
            };
            assert_eq!(receipt.message_id, MESSAGE);
            assert_eq!(
                receipt.conversation.conversation_id,
                if case.ends_with("detached-competing-route") {
                    "PUBLIC-other"
                } else {
                    "PUBLIC-created"
                }
            );
            before.seal_witness(&receipt)?;
        } else if case == "no-fetch" {
            assert!(
                matches!(settled, CommitObservation::Pending),
                "Accepted source without a provider request: {settled:?}"
            );
        } else {
            assert!(
                matches!(settled, CommitObservation::Ambiguous(_)),
                "{case}: unsafe receipt: {settled:?}"
            );
        }
        let counts = page
            .evaluate_with_arguments(
                "()=>({send:window.PUBLIC_sendCount,fetch:window.PUBLIC_fetchCount})",
                &json!([]),
                SHORT,
                &cancel,
            )
            .await?;
        assert_eq!(
            counts,
            json!({"send":1,"fetch":if case=="no-fetch" {0} else {1}}),
            "{case}: replayed dispatch"
        );
        prepared.cleanup_witness(&reservation, false, SHORT).await?;
        if case == "fetch-after-route" {
            // Round-trip the durable snapshot and use a fresh latch, as a new
            // Rust recovery process does. Collector methods have been removed.
            let saved = serde_json::from_value(serde_json::to_value(&before)?)?;
            let original = browser_commit::read_receipt(
                page,
                reservation.owner(),
                &saved,
                PROMPT,
                SHORT,
                &cancel,
                &mut None,
            )
            .await?;
            assert!(
                matches!(original, CommitObservation::Committed(_)),
                "Original document lost saved receipt: {original:?}"
            );
            page.call("Page.reload", json!({}), SHORT, &cancel).await?;
            let deadline = tokio::time::Instant::now() + SHORT;
            loop {
                let loaded = page
                    .evaluate_with_arguments(
                        "()=>document.readyState==='complete'&&!window.__oracleSubmissionDocument",
                        &json!([]),
                        SHORT,
                        &cancel,
                    )
                    .await?;
                if loaded == true {
                    break;
                }
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "Replacement document did not load"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // The same target/sessionStorage claim, route, UUID and complete
            // source are insufficient when the original Document has gone.
            mount(page, ACTIVE, "/c/PUBLIC-created", "").await?;
            page.evaluate_with_arguments(
                mount_source,
                &json!([{"case":"replacement","messageId":MESSAGE,"prompt":PROMPT}]),
                SHORT,
                &cancel,
            )
            .await?;
            require(page, SHORT, &cancel).await?;
            let replaced = browser_commit::read_receipt(
                page,
                reservation.owner(),
                &saved,
                PROMPT,
                SHORT,
                &cancel,
                &mut None,
            )
            .await?;
            assert!(
                matches!(replaced, CommitObservation::Ambiguous(_)),
                "Replacement document re-authorised a saved witness: {replaced:?}"
            );
        }
        page.evaluate_with_arguments(
            "()=>{if(window.PUBLIC_nativeFetch)window.fetch=window.PUBLIC_nativeFetch;delete window.PUBLIC_request;sessionStorage.removeItem('oracle:target-claim');return true;}",
            &json!([]), SHORT, &cancel,
        ).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "Requires installed Chrome; executes intercepted public DOM fixtures in a disposable profile"]
async fn native_temporary_chat_predicate_and_retained_send_guard() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let environment = [
        "CHROME_PATH",
        "PATH",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "LOCALAPPDATA",
        "SystemRoot",
    ]
    .into_iter()
    .filter_map(|key| std::env::var(key).ok().map(|value| (key.to_owned(), value)))
    // Without HOME, Chrome's Fontconfig finds no writable cache and fills stderr with errors.
    .chain([("HOME".to_owned(), temp.path().display().to_string())])
    .collect();
    let executable = crate::browser_detect::chrome(&environment)
        .context("Install Chrome to run native privacy fixtures")?;
    let profile = ProfileRegistry::open(&temp.path().join("PUBLIC-profile"))?;
    let cancel = CancellationToken::new();
    let mut chrome = ChromeConnection::launch_or_reuse(
        profile,
        ChromeLaunch {
            executable,
            cwd: temp.path().into(),
            environment,
            debug_port: None,
            // CI runners have taken more than 15 s to start headless Chrome whilst it still
            // logged progress, failing this test 4 times on 16 November 2026.
            timeout: Duration::from_secs(60),
            keep_browser: false,
            headless: true,
            hide_window: true,
            keep_window_behind: false,
            borrow_profile_owner: false,
        },
        &cancel,
    )
    .await?;
    let result = async {
        crate::browser_runner::native_grok_runner_cases(&chrome.browser,&chrome.endpoint)
            .await.context("Native Grok owned runner lifecycle")?;
        crate::browser_runner::native_gemini_runner_cases(&chrome.browser,&chrome.endpoint)
            .await.context("Native Gemini owned runner lifecycle")?;
        crate::browser_runner::gemini_recover_tests::native_cases(&chrome.browser,&chrome.endpoint)
            .await.context("Native Gemini recovery")?;
        let rows=chrome.browser.call("Target.getTargets",json!({}),SHORT,&cancel).await?;
        let id=rows["targetInfos"].as_array().context("No targets")?.iter().find(|row|row["type"]=="page").and_then(|row|row["targetId"].as_str()).context("No startup page")?;
        let attached=chrome.browser.call("Target.attachToTarget",json!({"targetId":id,"flatten":true}),SHORT,&cancel).await?;
        let page=chrome.browser.with_session(attached["sessionId"].as_str().context("No page session")?.into());
        let mut events=chrome.browser.events();
        page.call("Fetch.enable",json!({"patterns":[{"urlPattern":"*"}]}),SHORT,&cancel).await?;
        let browser=chrome.browser.clone();
        let interceptor=tokio::spawn(async move {
            while let Ok(event)=events.recv().await {
                if event["method"]!="Fetch.requestPaused" {continue;}
                let session=event["sessionId"].as_str().context("Unscoped request")?;
                let body="<!doctype html><meta http-equiv='Content-Security-Policy' content=\"default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'none'; form-action 'none'\"><style>button,textarea,input,#view{min-width:40px;min-height:24px}</style><body></body>";
                browser.with_session(session.into()).call("Fetch.fulfillRequest",json!({"requestId":event["params"]["requestId"],"responseCode":200,"responseHeaders":[{"name":"Content-Type","value":"text/html"}],"body":STANDARD.encode(body)}),SHORT,&CancellationToken::new()).await?;
            }
            Ok::<_,anyhow::Error>(())
        });
        let checked=std::panic::AssertUnwindSafe(async {
            for url in ["https://PUBLIC.invalid/","https://grok.com/","https://gemini.google.com/app","https://chatgpt.com/?temporary-chat=true"] {
            let origin=reqwest::Url::parse(url)?.origin().ascii_serialization();
            page.call("Page.navigate",json!({"url":url}),SHORT,&cancel).await?;
            let deadline=tokio::time::Instant::now()+SHORT;
            loop {
                let loaded=page.evaluate_with_arguments("(cfg)=>({origin:location.origin,ready:document.readyState,body:Boolean(document.body)})",&json!([{}]),SHORT,&cancel).await?;
                if loaded["origin"]==origin&&loaded["ready"]=="complete"&&loaded["body"]==true {break;}
                anyhow::ensure!(tokio::time::Instant::now()<deadline,"Fixture navigation timed out");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if origin!="https://chatgpt.com" {
                let path=reqwest::Url::parse(url)?.path().to_owned();
                mount(&page,ACTIVE,&path,"").await?;
                refuses(&page,SHORT,"Page is not on chatgpt.com").await.context("Non-ChatGPT origin proved Temporary Chat")?;
            }
            if origin=="https://grok.com" {
                crate::browser_grok::tests::native_cases(&page, &chrome.endpoint).await.context("Native Grok Private/witness regression")?;
            }
            if origin=="https://gemini.google.com" {
                crate::browser_gemini::native_case(&page).await.context("Native Gemini Temporary Chat fixture")?;
            }
            }
            let file=temp.path().join("PUBLIC-context.txt");
            std::fs::write(&file,"PUBLIC synthetic attachment")?;
            // Only a hang guard: the cases took 32 s on a 2-worker Linux host (26 October).
            tokio::time::timeout(Duration::from_secs(120),cases(&page,&file)).await.context("Privacy fixture deadline reached")?
        }).catch_unwind().await.unwrap_or_else(|_| Err(anyhow::anyhow!("PUBLIC privacy fixture panicked")));
        interceptor.abort();
        let _=interceptor.await;
        checked
    }.await;
    // This profile and every page in this browser were created by this fixture.
    let cleanup = async {
        let rows = chrome
            .browser
            .call(
                "Target.getTargets",
                json!({}),
                SHORT,
                &CancellationToken::new(),
            )
            .await?;
        for row in rows["targetInfos"]
            .as_array()
            .context("Missing fixture target list")?
        {
            let target = row["targetId"]
                .as_str()
                .context("Fixture target has no identity")?;
            match chrome
                .browser
                .close_owned_target(target, SHORT, &CancellationToken::new())
                .await
            {
                Ok(closed) => anyhow::ensure!(
                    closed["success"] == true,
                    "Fixture target close was not acknowledged: {}",
                    row["type"]
                ),
                Err(error) => {
                    // Chrome may retire another fixture target after the page closes.
                    // Absence is sufficient cleanup evidence; a present target is not.
                    let remaining = chrome
                        .browser
                        .call(
                            "Target.getTargets",
                            json!({}),
                            SHORT,
                            &CancellationToken::new(),
                        )
                        .await?;
                    anyhow::ensure!(
                        remaining["targetInfos"]
                            .as_array()
                            .context("Missing fixture targets after close")?
                            .iter()
                            .all(|row| row["targetId"] != target),
                        "Fixture target remains after close refusal: {error:#}"
                    );
                }
            }
        }
        let deadline = tokio::time::Instant::now() + SHORT;
        loop {
            match chrome.terminate_owned(Duration::from_secs(1)).await {
                Ok(()) => break Ok(()),
                Err(error) if tokio::time::Instant::now() >= deadline => {
                    let remaining = chrome
                        .browser
                        .call(
                            "Target.getTargets",
                            json!({}),
                            SHORT,
                            &CancellationToken::new(),
                        )
                        .await?;
                    let kinds: Vec<_> = remaining["targetInfos"]
                        .as_array()
                        .context("Missing remaining fixture targets")?
                        .iter()
                        .map(|row| row["type"].clone())
                        .collect();
                    break Err(error.context(format!("Remaining fixture target kinds: {kinds:?}")));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    }
    .await;
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("Fixture cleanup also failed: {cleanup:#}")))
        }
        (Err(error), _) => Err(error),
        (Ok(()), cleanup) => cleanup,
    }
}
