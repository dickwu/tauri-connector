//! The runtime manager against a simulated page behind the real transport.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use super::{PROBE, RuntimeManager, RuntimeTarget};
use crate::bridge::{Bridge, BridgeError, test_page_message, test_queued_bridge};
use crate::identity;

const INSTALL: &str = "/*__CONNECTOR_INSTALL_BUNDLE__*/";

type Then = Box<dyn FnOnce() + Send>;

struct PageState {
    url: String,
    origin: String,
    epoch: String,
    /// `status()` of the installed runtime, or null.
    runtime: Value,
    /// What the page was sent: "probe", "install" or "command".
    asked: Vec<&'static str>,
    /// How many commands got past the runtime's own identity check.
    ran: usize,
    /// The last command's packet.
    packet: Value,
    /// Runs as soon as the next probe is answered, before the host sees it.
    after_probe: Option<Then>,
    /// The page's answer to the next installation, instead of installing.
    next_install: Option<Option<Value>>,
}

struct Page {
    bridge: Bridge,
    target: RuntimeTarget,
    state: Arc<Mutex<PageState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Page {
    fn drop(&mut self) {
        self.task.abort();
        identity::window_destroyed(&self.target.window_id);
    }
}

/// The JSON value a script embeds between two pieces of its source.
fn embedded(script: &str, before: &str, after: &str) -> Value {
    let encoded = script
        .split(before)
        .nth(1)
        .and_then(|rest| rest.split(after).next())
        .unwrap();
    serde_json::from_str(&serde_json::from_str::<String>(encoded).unwrap()).unwrap()
}

impl PageState {
    fn answer(&mut self, script: &str) -> Option<Value> {
        if script == PROBE {
            self.asked.push("probe");
            return Some(
                json!({"result":{"available":true,"suspended":false,"origin":self.origin,
                "url":self.url,"pageEpoch":self.epoch,"runtime":self.runtime}}),
            );
        }
        if script.starts_with(INSTALL) {
            self.asked.push("install");
            if let Some(answer) = self.next_install.take() {
                return answer;
            }
            self.runtime = json!({"ready":true,"runtimeProtocolVersion":1,
                "context":embedded(script, "const c=JSON.parse(", "); const b=")["context"]});
            return Some(json!({"result":self.runtime}));
        }
        self.asked.push("command");
        self.packet = embedded(script, ".dispatch(JSON.parse(", ")):(");
        Some(json!({"result":if self.runtime.is_null() {
            json!({"ok":false,"dispatched":false,"phase":"pre_dispatch","error":{"code":"runtime_missing"}})
        } else {
            self.ran += 1;
            json!({"ok":true})
        }}))
    }
}

impl Page {
    /// Each page gets its own window label, so navigating one leaves the
    /// bridge keys of concurrently running tests alone.
    async fn open(url: &str, origin: &str) -> Self {
        let label = format!("runtime-{}", uuid::Uuid::new_v4());
        let (bridge, mut commands) = test_queued_bridge().await;
        test_page_message(
            &bridge,
            json!({"type":"hello","windowId":label,"bridgeKey":identity::bridge_key(&label)}),
        )
        .await;
        let state = Arc::new(Mutex::new(PageState {
            url: url.into(),
            origin: origin.into(),
            epoch: "page-a".into(),
            runtime: Value::Null,
            asked: vec![],
            ran: 0,
            packet: Value::Null,
            after_probe: None,
            next_install: None,
        }));
        let (page, transport) = (state.clone(), bridge.clone());
        let task = tokio::spawn(async move {
            while let Some(message) = commands.recv().await {
                let command: Value = serde_json::from_str(&message).unwrap();
                let (answer, then) = {
                    let mut page = page.lock().unwrap();
                    let script = command["script"].as_str().unwrap();
                    let answer = page.answer(script);
                    let then = (script == PROBE).then(|| page.after_probe.take()).flatten();
                    (answer, then)
                };
                if let Some(mut answer) = answer {
                    answer["id"] = command["id"].clone();
                    test_page_message(&transport, answer).await;
                }
                if let Some(then) = then {
                    then();
                }
            }
        });
        let target = RuntimeTarget {
            app_id: "fixture".into(),
            window_instance_id: identity::window_instance_id(&label),
            window_id: label,
            origin: tauri::Url::parse(url)
                .unwrap()
                .origin()
                .ascii_serialization(),
            url: url.into(),
        };
        Self {
            bridge,
            target,
            state,
            task,
        }
    }

    async fn fixture() -> Self {
        Self::open("https://fixture.invalid/", "https://fixture.invalid").await
    }

    async fn ensure(
        &self,
        manager: &RuntimeManager,
        budget: Duration,
    ) -> Result<identity::ExecutionContext, BridgeError> {
        let request_id = uuid::Uuid::new_v4().to_string();
        manager
            .ensure(
                &self.bridge,
                &self.target,
                Instant::now() + budget,
                &request_id,
            )
            .await
    }

    async fn run(&self, manager: &RuntimeManager, args: Value) -> Result<Value, BridgeError> {
        let request_id = uuid::Uuid::new_v4().to_string();
        manager
            .execute(
                &self.bridge,
                &self.target,
                "workflow",
                args,
                5000,
                &request_id,
            )
            .await
    }

    fn asked(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.state.lock().unwrap().asked)
    }
}

const PLENTY: Duration = Duration::from_secs(5);

/// Whether the refusal says that the page or its runtime was replaced.
fn replaced(error: BridgeError) -> bool {
    matches!(error, BridgeError::NotDispatched { reason, .. } if reason.starts_with("target_changed: "))
}

#[tokio::test]
async fn a_deadline_that_passes_before_dispatch_leaves_the_document_usable() {
    let page = Page::fixture().await;
    let manager = RuntimeManager::default();
    let budget = Duration::from_secs(1);
    let deadline = Instant::now() + budget;
    // Blocking the only thread holds the caller back until its time is up.
    page.state.lock().unwrap().after_probe = Some(Box::new(move || {
        std::thread::sleep(
            deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(50),
        );
    }));
    let error = page.ensure(&manager, budget).await.unwrap_err();
    assert!(error.to_string().contains("deadline expired"), "{error}");
    assert_eq!(page.asked(), ["probe"], "no installation was sent");
    assert_eq!(manager.diagnostics()["installAttempts"], 0);

    page.ensure(&manager, PLENTY).await.unwrap();
    assert_eq!(page.asked(), ["probe", "install"]);
}

#[tokio::test]
async fn an_installation_the_transport_refused_leaves_the_document_usable() {
    let page = Page::fixture().await;
    let manager = RuntimeManager::default();
    let bridge = page.bridge.clone();
    page.state.lock().unwrap().after_probe =
        Some(Box::new(move || bridge.force_window_missing(Some(true))));
    let error = page.ensure(&manager, PLENTY).await.unwrap_err();
    assert!(error.to_string().contains("window_not_ready"), "{error}");
    assert_eq!(page.asked(), ["probe"], "no installation was sent");

    page.bridge.force_window_missing(None);
    page.ensure(&manager, PLENTY).await.unwrap();
}

#[tokio::test]
async fn a_missing_answer_is_asked_about_and_a_real_failure_is_final() {
    let page = Page::fixture().await;
    let manager = RuntimeManager::default();
    page.state.lock().unwrap().next_install = Some(None);
    let error = page
        .ensure(&manager, Duration::from_millis(500))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("timeout"), "{error}");
    assert_eq!(page.asked(), ["probe", "install"]);
    // The page threw: every later caller in this document gets that failure.
    page.state.lock().unwrap().next_install = Some(Some(json!({"error":"install fault"})));
    let error = page.ensure(&manager, PLENTY).await.unwrap_err();
    assert!(error.to_string().contains("install fault"), "{error}");
    assert_eq!(page.asked(), ["probe", "install"]);
    let error = page.ensure(&manager, PLENTY).await.unwrap_err();
    assert!(error.to_string().contains("already failed"), "{error}");
    assert_eq!(page.asked(), ["probe"]);
    // Another document starts afresh.
    page.state.lock().unwrap().epoch = "page-b".into();
    page.ensure(&manager, PLENTY).await.unwrap();
}

#[tokio::test]
async fn a_route_change_between_two_reads_stays_in_the_document() {
    // A custom scheme has no origin to compare on the host side.
    for (url, origin, route) in [
        (
            "https://fixture.invalid/",
            "https://fixture.invalid",
            "https://fixture.invalid/settings?tab=1#top",
        ),
        (
            "tauri://localhost/",
            "tauri://localhost",
            "tauri://localhost/settings",
        ),
    ] {
        let page = Page::open(url, origin).await;
        let manager = RuntimeManager::default();
        page.state.lock().unwrap().url = route.into();
        let context = page.ensure(&manager, PLENTY).await.unwrap();
        assert_eq!(context.page_epoch, "page-a");
    }
}

#[tokio::test]
async fn another_document_or_site_is_still_refused() {
    let manager = RuntimeManager::default();
    for other in [
        "https://other.invalid/",
        "http://fixture.invalid/",
        "https://fixture.invalid:8443/",
        "tauri://localhost/",
        "",
    ] {
        let page = Page::fixture().await;
        page.state.lock().unwrap().url = other.into();
        let error = page.ensure(&manager, PLENTY).await.unwrap_err();
        assert!(replaced(error), "{other}");
        assert_eq!(page.asked(), ["probe"], "{other}");
    }
    let page = Page::open("tauri://localhost/", "tauri://localhost").await;
    page.state.lock().unwrap().url = "tauri://elsewhere/".into();
    assert!(replaced(page.ensure(&manager, PLENTY).await.unwrap_err()));

    // The same site, but a navigation replaced the document meanwhile.
    let page = Page::fixture().await;
    let label = page.target.window_id.clone();
    {
        let mut state = page.state.lock().unwrap();
        state.url = "https://fixture.invalid/next".into();
        state.after_probe = Some(Box::new(move || identity::page_navigation(&label)));
    }
    assert!(replaced(page.ensure(&manager, PLENTY).await.unwrap_err()));
    assert_eq!(page.asked(), ["probe"]);
}

#[tokio::test]
async fn a_document_that_proved_its_runtime_is_not_probed_again() {
    let page = Page::fixture().await;
    let manager = RuntimeManager::default();
    page.run(&manager, json!({"cmd":"execute"})).await.unwrap();
    assert_eq!(page.asked(), ["probe", "install", "command"]);
    let before = crate::handlers::now_ms();
    page.run(&manager, json!({"cmd":"execute"})).await.unwrap();
    // Without a probe first, the page itself has to drop a command that comes
    // out of a blocked event loop too late.
    let expires = page.state.lock().unwrap().packet["expiresAtMs"]
        .as_u64()
        .unwrap();
    assert!((before + 1..=before + 10_000).contains(&expires));
    let context = page.state.lock().unwrap().runtime["context"].clone();
    page.run(&manager, json!({"cmd":"execute","context":context}))
        .await
        .unwrap();
    assert_eq!(page.asked(), ["command", "command"]);
    assert_eq!(manager.diagnostics()["runtimeReuses"], 2);

    // Preparing still asks the page: callers use it to check the document.
    page.ensure(&manager, PLENTY).await.unwrap();
    assert_eq!(page.asked(), ["probe"]);
    // An identity from elsewhere is checked against the page, never assumed.
    let mut other = context.clone();
    other["runtimeId"] = json!("another");
    let error = page
        .run(&manager, json!({"cmd":"execute","context":other}))
        .await
        .unwrap_err();
    assert!(replaced(error));
    assert_eq!(page.asked(), ["probe"]);

    manager.window_destroyed(&page.target.window_id);
    page.run(&manager, json!({"cmd":"execute"})).await.unwrap();
    assert_eq!(page.asked(), ["probe", "command"]);
}

#[tokio::test]
async fn a_runtime_the_page_no_longer_has_is_prepared_again_once() {
    let page = Page::fixture().await;
    let manager = RuntimeManager::default();
    page.run(&manager, json!({"cmd":"execute"})).await.unwrap();
    let context = page.state.lock().unwrap().runtime["context"].clone();
    page.asked();
    page.state.lock().unwrap().runtime = Value::Null;
    page.run(&manager, json!({"cmd":"execute"})).await.unwrap();
    assert_eq!(page.asked(), ["command", "probe", "install", "command"]);
    assert_eq!(page.state.lock().unwrap().ran, 2, "each request ran once");

    // A bound request may ask the page, but never installs.
    page.state.lock().unwrap().runtime = Value::Null;
    let error = page
        .run(&manager, json!({"cmd":"cleanup","context":context}))
        .await
        .unwrap_err();
    assert!(replaced(error));
    assert_eq!(page.asked(), ["probe"]);
}
