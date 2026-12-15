//! What an action changed: navigations, dialogs, new tabs, a challenge page (the "aftermath" of
//! cli/src/execute/code-runner.ts), reported compactly in every action result.

use std::sync::Arc;
use std::time::{Duration, Instant};

use browse_core::{TabId, ToolContext};
use serde_json::{Map, Value, json};

use crate::challenge;
use crate::page::{TabEvent, TabPage};

pub struct Before {
    seq: u64,
    url: String,
    tabs: Vec<TabId>,
    started: Instant,
    /// The main document's generation: a navigation that really replaced the document changes it.
    generation: Option<u64>,
}

fn generation(page: &TabPage) -> Option<u64> {
    page.frame(&page.main_frame()).map(|f| f.generation)
}

/// The tabs this tab's page opened (its popups), which become agent tabs too.
async fn popups_of(ctx: &ToolContext, tab: TabId) -> anyhow::Result<Vec<browse_core::TabInfo>> {
    Ok(ctx.browser.tabs().await?.into_iter().filter(|t| t.opener == Some(tab)).collect())
}

pub async fn before(ctx: &ToolContext, page: &Arc<TabPage>) -> Before {
    let tabs = popups_of(ctx, page.tab()).await.map(|tabs| tabs.into_iter().map(|t| t.tab).collect()).unwrap_or_default();
    Before { seq: page.event_seq(), url: page.main_url(), tabs, started: Instant::now(), generation: generation(page) }
}

#[derive(Clone, Copy)]
pub struct AfterOptions {
    /// Give the action a moment to start a navigation, and wait for one that started to commit.
    pub expect_navigation: bool,
    pub navigation_timeout: Duration,
    pub detect_challenge: bool,
}

impl Default for AfterOptions {
    fn default() -> Self {
        AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_secs(10), detect_challenge: true }
    }
}

fn started_navigation(events: &[TabEvent]) -> (bool, bool) {
    let mut started = false;
    let mut committed = false;
    for event in events {
        match event {
            TabEvent::NavigationStarted { .. } => {
                started = true;
                committed = false;
            }
            TabEvent::Navigated { same_document: false, .. } => committed = true,
            _ => {}
        }
    }
    (started, committed)
}

pub async fn after(ctx: &ToolContext, page: &Arc<TabPage>, before: &Before, options: AfterOptions) -> Map<String, Value> {
    let seq = before.seq;
    let mut dcl_timed_out = false;
    if options.expect_navigation && page.dialog().is_none() {
        // A navigation the input started synchronously is announced before Chrome answers the input event, so it
        // is already queued; this short wait catches it and ones started a frame later.
        page.wait_until(Duration::from_millis(75), Duration::from_millis(50), |page| {
            let (started, _) = started_navigation(&page.events_since(seq));
            started || page.dialog().is_some()
        })
        .await;
        let (started, committed) = started_navigation(&page.events_since(seq));
        if started && !committed {
            page.wait_until(options.navigation_timeout, Duration::from_millis(100), |page| {
                started_navigation(&page.events_since(seq)).1 || page.dialog().is_some()
            })
            .await;
        }
        let (_, committed) = started_navigation(&page.events_since(seq));
        if committed {
            let main = page.main_frame();
            let remaining = options
                .navigation_timeout
                .saturating_sub(before.started.elapsed())
                .max(options.navigation_timeout.min(Duration::from_millis(500)));
            let dcl_ready = page
                .wait_until(remaining, Duration::from_millis(100), |page| {
                    page.lifecycle_has(&main, browse_core::LoadState::DomContentLoaded) || page.dialog().is_some()
                })
                .await;
            dcl_timed_out = !dcl_ready && page.dialog().is_none();
        }
    }
    describe_aftermath(ctx, page, before, options, dcl_timed_out).await
}

pub async fn describe(ctx: &ToolContext, page: &Arc<TabPage>, before: &Before, options: AfterOptions) -> Map<String, Value> {
    describe_aftermath(ctx, page, before, options, false).await
}

async fn describe_aftermath(
    ctx: &ToolContext,
    page: &Arc<TabPage>,
    before: &Before,
    options: AfterOptions,
    dcl_timed_out: bool,
) -> Map<String, Value> {
    // A dialog browse answers by itself (auto policy, beforeunload) is being handled in the background.
    if page.dialog().is_some() && page.blocking_dialog().is_none() {
        page.wait_until(Duration::from_secs(2), Duration::from_millis(25), |page| page.dialog().is_none()).await;
    }
    let events = page.events_since(before.seq);
    let mut out = Map::new();
    let url = page.main_url();
    out.insert("url".into(), json!(url));
    if let Some(pending) = page.pending_navigation().filter(|p| *p != url) {
        // A navigation that started and is still loading; `url` is what the tab shows until it commits.
        out.insert("pending".into(), json!(pending));
    }
    let navigations: Vec<&str> = events.iter().filter_map(|e| match e { TabEvent::Navigated { url, same_document: false } => Some(url.as_str()), _ => None }).collect();
    // A late commit event of the previous document doesn't count: the document itself must have changed.
    let navigated = !navigations.is_empty() && generation(page) != before.generation;
    if navigated {
        out.insert("navigated".into(), json!(true));
        if before.url != url {
            out.insert("from".into(), json!(before.url));
        }
        if navigations.len() > 1 {
            out.insert("redirects".into(), json!(navigations.len() - 1));
        }
    } else if before.url != url {
        out.insert("urlChanged".into(), json!({ "from": before.url }));
    }
    let mut ready_state_loading = false;
    if navigated && page.dialog().is_none() {
        let main = page.main_frame();
        if let Ok(Ok(info)) = tokio::time::timeout(Duration::from_secs(2), page.call_value(&main, "frameInfo", vec![], false)).await {
            ready_state_loading = info["readyState"].as_str() == Some("loading");
            if let Some(title) = info["title"].as_str() {
                out.insert("title".into(), json!(title));
            }
            if let Some(status) = info["status"].as_u64() {
                out.insert("status".into(), json!(status));
            }
            // Server redirects the navigation timing entry saw (same-origin ones) plus client-side ones.
            let redirects = navigations.len() - 1 + info["redirects"].as_u64().unwrap_or(0) as usize;
            if redirects > 0 {
                out.insert("redirects".into(), json!(redirects));
            }
            if info["errorPage"].as_bool() == Some(true) && info["status"].as_u64().is_none() {
                let error = info["netError"].as_str().unwrap_or("a network error");
                out.insert("warning".into(), json!(format!("The browser could not load {url} ({error}) and shows its error page instead.")));
            }
        }
    }
    let handled: Vec<Value> = events.iter().filter_map(|e| match e { TabEvent::DialogClosed { accepted, auto: true } => Some(json!(if *accepted { "accepted" } else { "dismissed" })), _ => None }).collect();
    let opened: Vec<Value> = events.iter().filter_map(|e| match e { TabEvent::Dialog(d) => Some(json!({ "type": d.kind, "message": d.message })), _ => None }).collect();
    if let Some(dialog) = page.dialog() {
        out.insert("dialog".into(), json!({ "type": dialog.kind, "message": dialog.message, "pending": true, "next": "call dialog with action \"accept\" or \"dismiss\"; the page is paused until then" }));
    } else if !opened.is_empty() {
        out.insert("dialogs".into(), json!(opened.iter().zip(handled.iter().chain(std::iter::repeat(&json!("handled")))).map(|(d, h)| { let mut d = d.clone(); d["handled"] = h.clone(); d }).collect::<Vec<_>>()));
    }
    if events.iter().any(|e| matches!(e, TabEvent::Crashed)) {
        out.insert("crashed".into(), json!(true));
    }
    // A popup the page opened (Page.windowOpen) can take a moment to show up as a tab.
    let popups = events.iter().filter(|e| matches!(e, TabEvent::Popup { .. })).count();
    if popups > 0 {
        let until = Instant::now() + Duration::from_millis(1_500);
        while Instant::now() < until {
            match popups_of(ctx, page.tab()).await {
                Ok(tabs) if tabs.iter().filter(|t| !before.tabs.contains(&t.tab)).count() >= popups => break,
                Ok(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                Err(_) => break,
            }
        }
    }
    if let Ok(tabs) = popups_of(ctx, page.tab()).await {
        let new: Vec<Value> = tabs.iter().filter(|t| !before.tabs.contains(&t.tab)).map(|t| json!({ "tab": t.tab, "url": t.url })).collect();
        if !new.is_empty() {
            out.insert("newTabs".into(), json!(new));
        }
    } else {
        let popups: Vec<Value> = events.iter().filter_map(|e| match e { TabEvent::Popup { url } => Some(json!({ "url": url })), _ => None }).collect();
        if !popups.is_empty() {
            out.insert("newTabs".into(), json!(popups));
        }
    }
    if navigated && options.detect_challenge && page.dialog().is_none()
        && let Some(outcome) = challenge::detect(page, Duration::from_millis(challenge::wait_ms())).await {
            let warning = challenge::warning(&outcome);
            out.insert("challenge".into(), serde_json::to_value(&outcome).unwrap_or(Value::Null));
            if outcome.status == "cleared" {
                out.insert("url".into(), json!(page.main_url()));
                let main = page.main_frame();
                if let Ok(Ok(info)) = tokio::time::timeout(Duration::from_secs(2), page.call_value(&main, "frameInfo", vec![], false)).await {
                    ready_state_loading = info["readyState"].as_str() == Some("loading");
                    if let Some(title) = info["title"].as_str() {
                        out.insert("title".into(), json!(title));
                    }
                }
            }
            if let Some(warning) = warning {
                out.insert("warning".into(), json!(warning));
            }
        }
    if !out.contains_key("crashed") && page.events_since(before.seq).iter().any(|e| matches!(e, TabEvent::Crashed)) {
        out.insert("crashed".into(), json!(true));
    }
    if dcl_timed_out
        && navigated
        && ready_state_loading
        && page.dialog().is_none()
        && !page.lifecycle_has(&page.main_frame(), browse_core::LoadState::DomContentLoaded)
        && !out.contains_key("dialog")
        && !out.contains_key("crashed")
        && !out.contains_key("warning")
    {
        out.insert("warning".into(), json!("Timed out waiting for domcontentloaded after navigation; the page may still be loading."));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use browse_core::testing::SingleTabBrowser;
    use browse_core::{CloseReason, Dialog, DialogKind, DocumentId, DriverError, Frame, FrameId, LoadState, PageEvent, TabDriver};
    use tokio::sync::broadcast;

    use super::*;

    #[derive(Clone, Copy)]
    enum FrameInfoMode {
        Ready(&'static str),
        ErrorPage,
        Fail,
        CrashDuringProbe,
    }

    struct FakeAftermathTab {
        events: broadcast::Sender<PageEvent>,
        doc: AtomicU64,
        frame_info: FrameInfoMode,
    }

    impl FakeAftermathTab {
        fn new(frame_info: FrameInfoMode) -> Arc<Self> {
            Arc::new(Self {
                events: broadcast::channel(32).0,
                doc: AtomicU64::new(1),
                frame_info,
            })
        }

        fn commit(&self, doc: u64, url: &str) {
            self.doc.store(doc, Ordering::SeqCst);
            let _ = self.events.send(PageEvent::NavigationStarted {
                frame: FrameId::from("top"),
                navigation: None,
                url: url.into(),
            });
            let _ = self.events.send(PageEvent::Committed {
                frame: FrameId::from("top"),
                document: DocumentId(doc),
                navigation: None,
                url: url.into(),
                name: String::new(),
            });
        }
    }

    #[async_trait::async_trait]
    impl browse_core::CaptureDriver for FakeAftermathTab {
        async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> {
            Err(browse_core::DriverError::Unsupported("console"))
        }
        async fn network(&self, _: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> {
            Err(browse_core::DriverError::Unsupported("network"))
        }
        async fn body(&self, _: &browse_core::RequestId, _: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl TabDriver for FakeAftermathTab {
        fn events(&self) -> broadcast::Receiver<PageEvent> {
            self.events.subscribe()
        }
        async fn frames(&self) -> browse_core::DriverResult<Vec<Frame>> {
            Ok(vec![Frame {
                id: FrameId::from("top"),
                parent: None,
                url: "https://example.test/form".into(),
                name: String::new(),
                document: DocumentId(self.doc.load(Ordering::SeqCst)),
            }])
        }
        async fn navigate(&self, _: &str, _: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> {
            Err(browse_core::DriverError::Unsupported("navigate"))
        }
        async fn reload(&self, _: bool) -> browse_core::DriverResult<()> {
            Err(browse_core::DriverError::Unsupported("reload"))
        }
        async fn traverse_history(&self, _: i32) -> browse_core::DriverResult<bool> {
            Ok(false)
        }
        async fn evaluate(&self, realm: &browse_core::Realm, _: &str, _: browse_core::CallOptions) -> browse_core::Eval {
            let doc = self.doc.load(Ordering::SeqCst);
            Ok(Ok(browse_core::Evaluated::Object(browse_core::RemoteRef::new(
                realm.frame.clone(),
                realm.world,
                DocumentId(doc),
                format!("helpers-{doc}"),
            ))))
        }
        async fn call(&self, _: &browse_core::Receiver, function: &str, _: &[browse_core::Arg], _: browse_core::CallOptions) -> browse_core::Eval {
            if function.contains("frameInfo") {
                return match self.frame_info {
                    FrameInfoMode::Ready(ready_state) => Ok(Ok(browse_core::Evaluated::Json(json!({
                        "title": "Submitted",
                        "readyState": ready_state,
                    })))),
                    FrameInfoMode::ErrorPage => Ok(Ok(browse_core::Evaluated::Json(json!({
                        "title": "Error",
                        "readyState": "loading",
                        "errorPage": true,
                        "netError": "net::ERR_CONNECTION_REFUSED",
                    })))),
                    FrameInfoMode::Fail => Err(DriverError::Unsupported("frameInfo")),
                    FrameInfoMode::CrashDuringProbe => {
                        let _ = self.events.send(PageEvent::Closed(CloseReason::Crashed));
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Ok(Ok(browse_core::Evaluated::Json(json!({
                            "title": "Submitted",
                            "readyState": "loading",
                        }))))
                    }
                };
            }
            Ok(Ok(browse_core::Evaluated::Json(Value::Null)))
        }
        async fn release(&self, _: Vec<browse_core::RemoteRef>) {}
        async fn adopt(&self, _: &browse_core::RemoteRef, _: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> {
            Err(browse_core::DriverError::Unsupported("adopt"))
        }
        async fn frame_element(&self, _: &FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> {
            Err(browse_core::DriverError::Unsupported("frame_element"))
        }
        async fn content_frame(&self, _: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<FrameId>> {
            Ok(None)
        }
        async fn set_files(&self, _: &browse_core::RemoteRef, _: &[std::path::PathBuf]) -> browse_core::DriverResult<()> {
            Err(browse_core::DriverError::Unsupported("set_files"))
        }
        async fn pointer(&self, _: browse_core::PointerEvent) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn key(&self, _: browse_core::KeyEvent) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn insert_text(&self, _: &str) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn drag(
            &self,
            _: (f64, f64),
            _: (f64, f64),
            _: &[browse_core::PointerStep],
            _: browse_core::Modifiers,
        ) -> browse_core::DriverResult<browse_core::DragOutcome> {
            Ok(browse_core::DragOutcome::NotDraggable)
        }
        async fn answer_dialog(&self, _: bool, _: Option<&str>) -> browse_core::DriverResult<()> {
            Err(browse_core::DriverError::NoDialog)
        }
        async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> {
            Err(browse_core::DriverError::Unsupported("viewport"))
        }
        async fn screenshot(&self, _: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> {
            Err(browse_core::DriverError::Unsupported("screenshot"))
        }
        fn capture(&self) -> &dyn browse_core::CaptureDriver {
            self
        }
    }

    async fn setup_mode(frame_info: FrameInfoMode) -> (ToolContext, Arc<FakeAftermathTab>, Arc<TabPage>, Before) {
        let tab = FakeAftermathTab::new(frame_info);
        let ctx = ToolContext { browser: Arc::new(SingleTabBrowser::new(tab.clone())), file_roots: Vec::new() };
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        let before = before(&ctx, &page).await;
        (ctx, tab, page, before)
    }

    async fn setup(ready_state: &'static str) -> (ToolContext, Arc<FakeAftermathTab>, Arc<TabPage>, Before) {
        setup_mode(FrameInfoMode::Ready(ready_state)).await
    }

    async fn wait_committed(page: &Arc<TabPage>, doc: u64) {
        assert!(
            page.wait_until(Duration::from_secs(2), Duration::from_millis(5), |p| p.frame("top").map(|f| f.generation) == Some(doc))
                .await
        );
    }

    #[tokio::test]
    async fn dcl_timeout_with_loading_ready_state_emits_warning() {
        let (ctx, tab, page, before) = setup("loading").await;
        tab.commit(2, "https://example.test/slow");
        wait_committed(&page, 2).await;

        let out = after(
            &ctx,
            &page,
            &before,
            AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_millis(60), detect_challenge: false },
        )
        .await;

        assert_eq!(out.get("navigated"), Some(&json!(true)));
        assert_eq!(out.get("url"), Some(&json!("https://example.test/slow")));
        assert_eq!(out.get("title"), Some(&json!("Submitted")));
        assert_eq!(
            out.get("warning"),
            Some(&json!("Timed out waiting for domcontentloaded after navigation; the page may still be loading."))
        );
    }

    #[tokio::test]
    async fn dcl_reached_emits_no_warning() {
        let (ctx, tab, page, before) = setup("interactive").await;
        tab.commit(2, "https://example.test/fast");
        tab.events
            .send(PageEvent::Loaded {
                frame: FrameId::from("top"),
                document: DocumentId(2),
                state: LoadState::DomContentLoaded,
            })
            .unwrap();
        assert!(
            page.wait_until(Duration::from_secs(2), Duration::from_millis(5), |p| {
                p.lifecycle_has("top", LoadState::DomContentLoaded)
            })
            .await
        );

        let out = after(
            &ctx,
            &page,
            &before,
            AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_millis(60), detect_challenge: false },
        )
        .await;

        assert_eq!(out.get("navigated"), Some(&json!(true)));
        assert_eq!(out.get("url"), Some(&json!("https://example.test/fast")));
        assert!(!out.contains_key("warning"), "unexpected warning: {out:?}");
    }

    #[tokio::test]
    async fn bfcache_complete_ready_state_without_dcl_event_emits_no_warning() {
        let (ctx, tab, page, before) = setup("complete").await;
        tab.commit(2, "https://example.test/cached");
        wait_committed(&page, 2).await;

        let out = after(
            &ctx,
            &page,
            &before,
            AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_millis(60), detect_challenge: false },
        )
        .await;

        assert_eq!(out.get("navigated"), Some(&json!(true)));
        assert!(!out.contains_key("warning"), "bfcache restore should not warn: {out:?}");
    }

    #[tokio::test]
    async fn dialog_during_dcl_wait_emits_dialog_without_timeout_warning() {
        let (ctx, tab, page, before) = setup("loading").await;
        tab.commit(2, "https://example.test/dialog");
        wait_committed(&page, 2).await;

        let events = tab.events.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = events.send(PageEvent::DialogOpened(Dialog {
                kind: DialogKind::Alert,
                message: "Hold on".into(),
                default_prompt: String::new(),
                url: "https://example.test/dialog".into(),
            }));
        });

        let out = after(
            &ctx,
            &page,
            &before,
            AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_millis(500), detect_challenge: false },
        )
        .await;

        assert_eq!(out.get("navigated"), Some(&json!(true)));
        assert_eq!(out["dialog"]["message"], json!("Hold on"));
        assert_eq!(out["dialog"]["pending"], json!(true));
        assert!(!out.contains_key("warning"), "dialog should not emit timeout warning: {out:?}");
    }

    #[tokio::test]
    async fn interactive_ready_state_without_dcl_event_emits_no_warning() {
        let (ctx, tab, page, before) = setup("interactive").await;
        tab.commit(2, "https://example.test/interactive");
        wait_committed(&page, 2).await;

        let out = after(
            &ctx,
            &page,
            &before,
            AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_millis(60), detect_challenge: false },
        )
        .await;

        assert_eq!(out.get("navigated"), Some(&json!(true)));
        assert!(!out.contains_key("warning"), "interactive document should not warn: {out:?}");
    }

    #[tokio::test]
    async fn failed_frame_info_probe_without_dcl_emits_no_warning() {
        let (ctx, tab, page, before) = setup_mode(FrameInfoMode::Fail).await;
        tab.commit(2, "https://example.test/probe-failed");
        wait_committed(&page, 2).await;

        let out = after(
            &ctx,
            &page,
            &before,
            AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_millis(60), detect_challenge: false },
        )
        .await;

        assert_eq!(out.get("navigated"), Some(&json!(true)));
        assert!(!out.contains_key("warning"), "failed frameInfo probe should not warn: {out:?}");
    }

    #[tokio::test]
    async fn existing_error_page_warning_is_preserved_on_dcl_timeout() {
        let (ctx, tab, page, before) = setup_mode(FrameInfoMode::ErrorPage).await;
        tab.commit(2, "https://example.test/down");
        wait_committed(&page, 2).await;

        let out = after(
            &ctx,
            &page,
            &before,
            AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_millis(60), detect_challenge: false },
        )
        .await;

        assert_eq!(out.get("navigated"), Some(&json!(true)));
        assert_eq!(
            out.get("warning"),
            Some(&json!("The browser could not load https://example.test/down (net::ERR_CONNECTION_REFUSED) and shows its error page instead."))
        );
    }

    #[tokio::test]
    async fn crash_before_describe_sets_crashed_without_timeout_warning() {
        let (ctx, tab, page, before) = setup("loading").await;
        tab.commit(2, "https://example.test/crash-early");
        wait_committed(&page, 2).await;
        let _ = tab.events.send(PageEvent::Closed(CloseReason::Crashed));
        assert!(
            page.wait_until(Duration::from_secs(2), Duration::from_millis(5), |p| {
                p.events_since(before.seq).iter().any(|e| matches!(e, TabEvent::Crashed))
            })
            .await
        );

        let out = after(
            &ctx,
            &page,
            &before,
            AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_millis(60), detect_challenge: false },
        )
        .await;

        assert_eq!(out.get("navigated"), Some(&json!(true)));
        assert_eq!(out.get("crashed"), Some(&json!(true)));
        assert!(!out.contains_key("warning"), "crashed tab should not emit timeout warning: {out:?}");
    }

    #[tokio::test]
    async fn crash_during_async_probe_sets_crashed_without_timeout_warning() {
        let (ctx, tab, page, before) = setup_mode(FrameInfoMode::CrashDuringProbe).await;
        tab.commit(2, "https://example.test/crash-late");
        wait_committed(&page, 2).await;

        let out = after(
            &ctx,
            &page,
            &before,
            AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_millis(60), detect_challenge: false },
        )
        .await;

        assert_eq!(out.get("navigated"), Some(&json!(true)));
        assert_eq!(out.get("crashed"), Some(&json!(true)));
        assert!(!out.contains_key("warning"), "late crash during probe should not emit timeout warning: {out:?}");
    }
}
