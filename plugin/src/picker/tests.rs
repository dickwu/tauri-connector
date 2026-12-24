use std::sync::atomic::{AtomicBool, Ordering};

use super::session::{Page, Question, cancel_again, capture_code, capture_visible, drive, unmoved};
use super::*;
use crate::bridge::BridgeError;
use crate::screenshot::{ProtectedCapture, RectCss};

fn anyone() -> bool {
    true
}

/// A page that answers as the test says: after how many milliseconds, and what.
/// The test also learns how often it was asked the same before.
struct Scripted<F> {
    asked: Mutex<Vec<Question>>,
    answer: F,
}

impl<F: Fn(Question, usize) -> (u64, Answer) + Sync> Scripted<F> {
    fn new(answer: F) -> Self {
        Self {
            asked: Mutex::default(),
            answer,
        }
    }

    fn times(&self, question: Question) -> usize {
        lock(&self.asked).iter().filter(|q| **q == question).count()
    }
}

impl<F: Fn(Question, usize) -> (u64, Answer) + Sync> Page for Scripted<F> {
    async fn ask(&self, question: Question, listen: Duration) -> Answer {
        let before = self.times(question);
        lock(&self.asked).push(question);
        let (after_ms, answer) = (self.answer)(question, before);
        let slow = tokio::time::sleep(Duration::from_millis(after_ms));
        match tokio::time::timeout(listen, slow).await {
            Ok(()) => answer,
            Err(_) => Answer::Silent,
        }
    }
}

/// Longer than anybody listens.
const NEVER: u64 = 60_000;

fn report(e: &Entry, sequence: u64, status: &str, cleanup: &str) -> Value {
    json!({"pickerId":e.id,"nonce":e.nonce,"context":e.context,"sequence":sequence,
        "status":status,"cleanup":{"status":cleanup,"heldInputs":0}})
}

fn says(record: &Record, sequence: u64, status: &str, cleanup: &str) -> Answer {
    Answer::Report(report(&lock(&record.inner), sequence, status, cleanup))
}

/// A picker as the driver gets it: admitted and bound to its page.
fn admitted() -> (PickerService, ResourceArbiter, Arc<Record>) {
    let service = PickerService::default();
    let arbiter = ResourceArbiter::default();
    let (record, _) = service
        .reserve(request("key", "main"), 1, &arbiter)
        .unwrap();
    lock(&record.inner).context = json!({"pageEpoch":"page"});
    (service, arbiter, record)
}

async fn reaches(record: &Record, state: impl Fn(&Entry) -> bool) {
    tokio::time::timeout(Duration::from_secs(20), record.until(&anyone, state))
        .await
        .expect("the picker never got there");
}

/// Cancels as a caller does, with the page's whole time already spent.
fn cancel_out_of_time(record: &Record) {
    record.update(|e| {
        e.terminal("cancelled");
        e.cleanup_deadline = Some(Instant::now());
    });
}

fn window_is_free(arbiter: &ResourceArbiter) -> bool {
    arbiter.try_acquire(vec!["ui/window/main".into()]).is_ok()
}

#[tokio::test]
async fn a_cleanup_the_page_never_confirms_leaves_a_hold_that_can_be_released() {
    let (_service, arbiter, record) = admitted();
    let page = Scripted::new(|question, _| match question {
        Question::Start => (0, says(&record, 1, "awaiting_selection", "pending")),
        _ => (NEVER, Answer::Silent),
    });
    tokio::join!(drive(&record, &page, &anyone, async || ()), async {
        reaches(&record, |e| e.status == "awaiting_selection").await;
        assert_eq!(arbiter.list()["active"].as_array().unwrap().len(), 1);
        cancel_out_of_time(&record);
        reaches(&record, |e| e.complete).await;

        let report = lock(&record.inner).report(false);
        assert_eq!(report["status"], "cancelled");
        assert_eq!(report["cleanup"]["status"], "unconfirmed");
        assert_eq!(report["cleanup"]["leaseReleased"], false);
        let error = &report["cleanup"]["error"];
        assert_eq!(error["code"], "cleanup_unconfirmed");
        assert!(error["message"].as_str().unwrap().contains("reserved"));
        assert_eq!(report["warnings"], json!(["cleanup_unconfirmed"]));
        let expires = report["cleanup"]["holdExpiresInMs"].as_u64().unwrap();
        assert!((1..=60_000).contains(&expires), "{expires}");

        // Not a lease any more, but a hold that is listed and has an end.
        let list = arbiter.list();
        assert_eq!(list["active"], json!([]));
        let hold = &list["quarantined"][0];
        assert_eq!(hold["reason"], "picker_cleanup_unconfirmed");
        assert_eq!(hold["requestId"], report["pickerId"]);
        assert!(!window_is_free(&arbiter));

        let released = arbiter.release(report["pickerId"].as_str());
        assert_eq!(released.len(), 1);
        assert!(window_is_free(&arbiter));
    });
    let cleanup = &lock(&record.inner).report(false)["cleanup"];
    assert_eq!(cleanup["status"], "unconfirmed");
    assert_eq!(cleanup["leaseReleased"], true);
    let message = cleanup["error"]["message"].as_str().unwrap();
    assert!(message.contains("free again"), "{message}");
}

#[tokio::test]
async fn a_late_confirmation_releases_the_window() {
    let (_service, arbiter, record) = admitted();
    let awake = AtomicBool::new(false);
    let page = Scripted::new(|question, _| match question {
        Question::Start => (0, says(&record, 1, "awaiting_selection", "pending")),
        _ if awake.load(Ordering::SeqCst) => (0, says(&record, 3, "cancelled", "confirmed")),
        _ => (NEVER, Answer::Silent),
    });
    tokio::join!(drive(&record, &page, &anyone, async || ()), async {
        reaches(&record, |e| e.status == "awaiting_selection").await;
        cancel_out_of_time(&record);
        reaches(&record, |e| e.complete).await;
        assert!(!window_is_free(&arbiter));
        awake.store(true, Ordering::SeqCst);
        reaches(&record, |e| e.cleanup == "confirmed").await;
        assert!(window_is_free(&arbiter));
    });
    let report = lock(&record.inner).report(false);
    assert_eq!(
        report["cleanup"],
        json!({"status":"confirmed","leaseReleased":true})
    );
    assert_eq!(report["warnings"], json!([]));
    let late = &arbiter.list()["lateSettlements"][0];
    assert_eq!(late["requestId"], report["pickerId"]);
    assert_eq!(late["releasedQuarantine"], true);
}

#[tokio::test]
async fn a_reload_or_a_closed_window_ends_the_hold() {
    let (service, arbiter, record) = admitted();
    let page = Scripted::new(|question, _| match question {
        Question::Start => (0, says(&record, 1, "awaiting_selection", "pending")),
        _ => (NEVER, Answer::Silent),
    });
    tokio::join!(drive(&record, &page, &anyone, async || ()), async {
        reaches(&record, |e| e.status == "awaiting_selection").await;
        cancel_out_of_time(&record);
        reaches(&record, |e| e.complete).await;
        assert!(!window_is_free(&arbiter));
        service.page_changed("main");
        assert!(window_is_free(&arbiter));
    });
    let e = lock(&record.inner);
    assert_eq!(e.status, "cancelled");
    assert_eq!(e.cleanup, "context_destroyed");
}

#[tokio::test]
async fn a_page_that_hears_of_the_cancel_late_still_gets_its_cleanup_time() {
    let (_service, arbiter, record) = admitted();
    let cancelled = Mutex::new(None::<Instant>);
    let page = Scripted::new(|question, _| match question {
        Question::Start => (0, says(&record, 1, "awaiting_selection", "pending")),
        Question::Cancel => {
            // The page is busy for 2.5 s, and only then starts to swallow the
            // rest of the gesture, which takes half a second.
            let since = lock(&cancelled).get_or_insert_with(Instant::now).elapsed();
            match since.as_millis() as u64 {
                busy @ ..2500 => (2500 - busy, says(&record, 2, "cancelled", "pending")),
                2500..3000 => (0, says(&record, 2, "cancelled", "pending")),
                _ => (0, says(&record, 3, "cancelled", "confirmed")),
            }
        }
        _ => (NEVER, Answer::Silent),
    });
    tokio::join!(drive(&record, &page, &anyone, async || ()), async {
        reaches(&record, |e| e.status == "awaiting_selection").await;
        record.update(|e| e.terminal("cancelled"));
        reaches(&record, |e| e.complete).await;
        // Later a late confirmation would hide that the time was too short.
        assert_eq!(lock(&record.inner).cleanup, "confirmed");
        assert!(window_is_free(&arbiter));
    });
}

#[test]
fn up_pk029_cleanup_budget_starts_when_the_page_acknowledges_and_never_refreshes() {
    let (_service, _arbiter, record) = admitted();
    let mut e = lock(&record.inner);
    let page = |e: &mut Entry, sequence, status| {
        let report = report(e, sequence, status, "pending");
        assert!(e.hear(Answer::Report(report), true));
    };
    page(&mut e, 1, "awaiting_selection");
    assert_eq!(e.cleanup_left(), None);
    e.terminal("cancelled");
    let unheard = e.cleanup_left().unwrap();
    assert!(unheard > CLEANUP && unheard <= ACKNOWLEDGE, "{unheard:?}");

    // The page hears of it when the host has nearly given up.
    e.cleanup_deadline = Some(Instant::now() + Duration::from_millis(50));
    page(&mut e, 2, "cancelled");
    let heard = e.cleanup_left().unwrap();
    assert!(
        heard > CLEANUP - Duration::from_secs(1) && heard <= CLEANUP,
        "{heard:?}"
    );

    let deadline = e.cleanup_deadline;
    page(&mut e, 3, "cancelled");
    e.target_changed();
    assert_eq!(e.status, "cancelled");
    assert_eq!(e.cleanup_deadline, deadline);
}

#[tokio::test]
async fn one_lost_reply_does_not_end_the_cleanup() {
    let (_service, arbiter, record) = admitted();
    let page = Scripted::new(|question, before| match (question, before) {
        (Question::Start, _) => (0, says(&record, 1, "awaiting_selection", "pending")),
        (Question::Cancel, 1..) => (0, says(&record, 3, "cancelled", "confirmed")),
        _ => (NEVER, Answer::Silent),
    });
    tokio::join!(drive(&record, &page, &anyone, async || ()), async {
        reaches(&record, |e| e.status == "awaiting_selection").await;
        record.update(|e| e.terminal("cancelled"));
        reaches(&record, |e| e.complete).await;
        assert_eq!(lock(&record.inner).cleanup, "confirmed");
        assert!(window_is_free(&arbiter));
    });
    assert_eq!(page.times(Question::Cancel), 2);
}

#[tokio::test]
async fn waiting_for_the_user_is_one_question_and_a_cancel_interrupts_it() {
    let (_service, _arbiter, record) = admitted();
    let page = Scripted::new(|question, _| match question {
        Question::Start => (0, says(&record, 1, "awaiting_selection", "pending")),
        Question::Cancel => (0, says(&record, 3, "cancelled", "confirmed")),
        _ => (NEVER, Answer::Silent),
    });
    tokio::join!(drive(&record, &page, &anyone, async || ()), async {
        reaches(&record, |e| e.status == "awaiting_selection").await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(page.times(Question::Status), 1);
        let cancelled = Instant::now();
        record.update(|e| e.terminal("cancelled"));
        reaches(&record, |e| e.complete).await;
        let took = cancelled.elapsed();
        assert!(took < Duration::from_secs(2), "{took:?}");
    });
}

#[tokio::test]
async fn a_selection_cleans_up_without_ending_as_cancelled() {
    let (_service, arbiter, record) = admitted();
    let page = Scripted::new(|question, _| match question {
        Question::Start => (0, says(&record, 1, "awaiting_selection", "pending")),
        Question::Status => {
            let mut selected = report(&lock(&record.inner), 2, "selected", "pending");
            selected["selection"] =
                json!({"tag":"button","locatorCandidates":[],"redaction":{"status":"applied"}});
            (20, Answer::Report(selected))
        }
        Question::Cancel => (0, says(&record, 3, "selected", "confirmed")),
        _ => (0, says(&record, 3, "selected", "confirmed")),
    });
    drive(&record, &page, &anyone, async || ()).await;
    let e = lock(&record.inner);
    assert_eq!(e.status, "selected");
    assert_eq!(e.selection.as_ref().unwrap()["tag"], "button");
    assert_eq!(e.cleanup, "confirmed");
    assert!(e.complete);
    drop(e);
    // The page keeps the selected element until it is told to let go.
    assert_eq!(page.times(Question::Release), 1);
    assert!(window_is_free(&arbiter));
}

#[tokio::test]
async fn a_held_key_has_its_own_code_and_cancelling_again_ends_it() {
    let (_service, arbiter, record) = admitted();
    let page = Scripted::new(|question, _| match question {
        Question::Start => (0, says(&record, 1, "awaiting_selection", "pending")),
        Question::Cancel => {
            let mut held = report(&lock(&record.inner), 3, "cancelled", "unconfirmed");
            held["cleanup"]["heldInputs"] = json!(1);
            (0, Answer::Report(held))
        }
        Question::CancelAgain => (0, says(&record, 4, "cancelled", "confirmed")),
        _ => (NEVER, Answer::Silent),
    });
    tokio::join!(drive(&record, &page, &anyone, async || ()), async {
        reaches(&record, |e| e.status == "awaiting_selection").await;
        record.update(|e| e.terminal("cancelled"));
        reaches(&record, |e| e.complete).await;
        let blocked = lock(&record.inner).report(false);
        let error = &blocked["cleanup"]["error"];
        assert_eq!(error["code"], "picker_gesture_in_progress");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("cancelling again"), "{message}");
        assert!(!window_is_free(&arbiter));

        cancel_again(&record, &page, &anyone).await;
        assert_eq!(lock(&record.inner).cleanup, "confirmed");
        assert!(window_is_free(&arbiter));
    });
}

#[tokio::test]
async fn a_refused_start_names_the_reason_and_frees_the_window() {
    let (_service, arbiter, record) = admitted();
    let page = Scripted::new(|_, _| {
        let refused = json!({"error":{"code":"picker_gesture_in_progress"},
            "cleanup":{"status":"confirmed"}});
        (0, Answer::read(Question::Start, Ok(refused)))
    });
    drive(&record, &page, &anyone, async || ()).await;
    let report = lock(&record.inner).report(false);
    assert_eq!(report["status"], "failed");
    assert_eq!(report["error"]["code"], "picker_gesture_in_progress");
    assert_eq!(report["resultComplete"], true);
    assert_eq!(report["cleanup"]["status"], "confirmed");
    assert_eq!(page.times(Question::Cancel), 0);
    assert!(window_is_free(&arbiter));
}

#[tokio::test]
async fn a_task_that_ends_early_leaves_a_hold_and_not_a_lease() {
    let (_service, arbiter, record) = admitted();
    let session = Unfinished(record.clone());
    let task = tokio::spawn(async move {
        let page = Scripted::new(|_, _| panic!("a defect in the driver"));
        drive(&session.0, &page, &anyone, async || ()).await;
    });
    assert!(task.await.unwrap_err().is_panic());
    let report = lock(&record.inner).report(false);
    assert_eq!(report["status"], "failed");
    assert_eq!(report["error"]["code"], "picker_failed");
    assert_eq!(report["resultComplete"], true);
    assert_eq!(report["cleanup"]["status"], "unconfirmed");
    assert_eq!(arbiter.list()["active"], json!([]));
    assert_eq!(arbiter.release(report["pickerId"].as_str()).len(), 1);
    assert!(window_is_free(&arbiter));
}

#[tokio::test]
async fn a_page_too_slow_for_its_picture_is_not_taken_for_a_changed_one() {
    let (_service, _arbiter, record) = admitted();
    let page = Scripted::new(|_, before| match before {
        0 => (0, Answer::Silent),
        1 => (0, Answer::Failed(error("capture_context_changed"))),
        _ => (0, Answer::Report(json!({"ready":true}))),
    });
    let look = || unmoved(&record, &page, &anyone);
    assert_eq!(look().await, Err("geometry_timeout".into()));
    assert_eq!(look().await, Err("capture_context_changed".into()));
    assert_eq!(look().await, Ok(()));
    assert_eq!(page.times(Question::Geometry), 3);
}

#[tokio::test]
async fn the_picture_shows_what_the_containers_leave_of_the_element() {
    let whole = RectCss {
        x: 20.0,
        y: 260.0,
        width: 200.0,
        height: 60.0,
    };
    let part = RectCss {
        height: 40.0,
        ..whole
    };
    let page = Scripted::new(|_, before| match before {
        0 => (0, Answer::Report(json!({"ready":true,"visiblePart":part}))),
        1 => (0, Answer::Report(json!({"ready":true,"visiblePart":null}))),
        _ => (0, Answer::Silent),
    });
    for (shown, clipped) in [(part, true), (whole, false), (whole, false)] {
        let taken = capture_visible(&page, whole, |target| async move {
            assert_eq!(target, shown);
            Ok(ProtectedCapture {
                metadata: json!({"geometry":{"clipped":false}}),
                png: Vec::new(),
            })
        });
        assert_eq!(
            taken.await.unwrap().metadata["geometry"]["clipped"],
            clipped
        );
    }
}

#[tokio::test]
async fn a_window_that_closed_takes_its_silent_page_along() {
    let window = format!("closing-{}", uuid::Uuid::new_v4());
    let service = PickerService::default();
    let arbiter = ResourceArbiter::default();
    let (record, _) = service
        .reserve(request("key", &window), 1, &arbiter)
        .unwrap();
    lock(&record.inner).context =
        json!({"windowInstanceId":crate::identity::window_instance_id(&window)});
    let bridge = Bridge::start().unwrap();
    let page = LivePage {
        bridge: &bridge,
        app: None,
        record: &record,
        authorized: &anyone,
    };
    let listen = Duration::from_secs(5);
    let answer = page.ask(Question::Cancel, listen).await;
    assert!(matches!(answer, Answer::Silent), "{answer:?}");
    crate::identity::window_destroyed(&window);
    let answer = page.ask(Question::Cancel, listen).await;
    assert!(matches!(answer, Answer::Replaced), "{answer:?}");
}

#[test]
fn a_page_without_the_pickers_runtime_was_replaced() {
    let refused = |question, code: &str| {
        let report = json!({"ok":false,"dispatched":false,"error":{"code":code}});
        Answer::read(question, Ok(report))
    };
    for code in ["stale_context", "runtime_missing"] {
        for question in [Question::Start, Question::Status, Question::Cancel] {
            let answer = refused(question, code);
            assert!(matches!(answer, Answer::Replaced), "{code}: {answer:?}");
        }
    }
    // Any other refusal leaves the page and what is in it as they were.
    let answer = refused(Question::Cancel, "deadline_expired");
    assert!(matches!(answer, Answer::Silent), "{answer:?}");
    let answer = refused(Question::Start, "deadline_expired");
    assert!(matches!(answer, Answer::Absent(_)), "{answer:?}");
}

fn not_dispatched(reason: &str) -> BridgeError {
    BridgeError::NotDispatched {
        request_id: "test".into(),
        reason: reason.into(),
    }
}

#[test]
fn up_pk030_slow_read_on_same_connection_does_not_cancel_or_refresh_picker() {
    let (_service, _arbiter, record) = admitted();
    let mut e = lock(&record.inner);
    e.status = "awaiting_selection".into();
    let before = e.report(false);
    let deadline = e.deadline;
    let unknown = |reason: &str| BridgeError::DispatchedOutcomeUnknown {
        request_id: "test".into(),
        reason: reason.into(),
    };
    for failure in [
        unknown("WS bridge timeout"),
        unknown("Script execution timeout (eval path)"),
        not_dispatched("window_not_visible: the page did not answer a liveness probe"),
        not_dispatched("Host target lookup deadline expired"),
    ] {
        assert!(!e.hear(Answer::read(Question::Status, Err(failure)), true));
    }
    assert_eq!(e.report(false), before);
    assert_eq!(e.deadline, deadline);
    assert!(e.lease.is_some());

    // What the page's script or its replacement says is final.
    let gone = not_dispatched("target_changed: The window shows another document now");
    assert!(matches!(
        Answer::read(Question::Status, Err(gone)),
        Answer::Replaced
    ));
    let broken = BridgeError::ExecutionFailed {
        request_id: "test".into(),
        error: "page error".into(),
        effect: connector_client::outcome::EffectStatus::Possible,
    };
    assert!(e.hear(Answer::read(Question::Status, Err(broken)), true));
    let failed = e.report(false);
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["error"]["code"], "picker_failed");
    assert_eq!(e.cleanup, "pending");
    assert!(e.lease.is_some());
}

#[test]
fn up_pk013_only_a_never_dispatched_start_proves_no_guard_needs_cleanup() {
    let reason = "window_not_visible: the page did not answer. Focus the window first";
    let Answer::Absent(why) = Answer::read(Question::Start, Err(not_dispatched(reason))) else {
        panic!("a start that was never sent left nothing in the page")
    };
    assert_eq!(why["code"], "window_not_visible");
    assert_eq!(
        why["message"],
        "the page did not answer. Focus the window first"
    );
    assert!(matches!(
        Answer::read(Question::Cancel, Err(not_dispatched(reason))),
        Answer::Silent
    ));
    for failure in [
        BridgeError::ExecutionFailed {
            request_id: "test".into(),
            error: "not_dispatched is just business text".into(),
            effect: connector_client::outcome::EffectStatus::Possible,
        },
        BridgeError::DispatchedOutcomeUnknown {
            request_id: "test".into(),
            reason: "lost reply".into(),
        },
    ] {
        let (_service, _arbiter, record) = admitted();
        let answer = Answer::read(Question::Start, Err(failure));
        let Answer::Failed(why) = answer else {
            panic!("the page may have started: {answer:?}")
        };
        assert_eq!(why["code"], "picker_install_failed");
        let mut e = lock(&record.inner);
        e.hear(Answer::Failed(why), true);
        assert_eq!(e.status, "failed");
        assert_eq!(e.cleanup, "pending");
        assert!(e.lease.is_some());
    }
}

#[test]
fn a_question_names_what_the_host_knows_and_how_long_it_listens() {
    let (_service, _arbiter, record) = admitted();
    let mut e = lock(&record.inner);
    let known = report(&e, 7, "awaiting_selection", "pending");
    assert!(e.hear(Answer::Report(known), true));
    let listen = Duration::from_millis(900);
    let status = Question::Status.packet(&e, listen);
    assert_eq!(status["cmd"], "status");
    assert_eq!(status["pickerId"], e.id);
    assert_eq!(status["nonce"], e.nonce);
    assert_eq!(status["after"], 7);
    assert_eq!(status["waitMs"], 600);
    let cancel = Question::Cancel.packet(&e, listen);
    assert_eq!(
        (&cancel["cmd"], &cancel["waitMs"]),
        (&json!("cancel"), &json!(600))
    );
    assert!(cancel["again"].is_null());
    let again = Question::CancelAgain.packet(&e, listen);
    assert_eq!(
        (&again["cmd"], &again["again"]),
        (&json!("cancel"), &json!(true))
    );
    assert!(again["waitMs"].is_null());
}

#[test]
fn capture_failures_keep_their_own_code_without_quoting_a_backend() {
    for (failure, code) in [
        ("geometry_timeout", "geometry_timeout"),
        (
            "outcome_unknown: WS bridge timeout (requestId: x)",
            "geometry_timeout",
        ),
        (
            "capture_context_changed: viewport, page or mask changed",
            "capture_context_changed",
        ),
        (
            "capture_timeout: late native results will be discarded",
            "capture_timeout",
        ),
        (
            "capture_backend_unavailable: capture-codec feature",
            "capture_backend_unavailable",
        ),
        (
            "not_dispatched: window_not_visible: covered (requestId: x)",
            "window_not_visible",
        ),
        (
            "not_dispatched: target_changed: gone (requestId: x)",
            "capture_context_changed",
        ),
        (
            "not_dispatched: Runtime window capacity exceeded",
            "capture_failed",
        ),
        (
            "window_not_visible: The page is hidden",
            "window_not_visible",
        ),
        (
            "not_actionable: the element is outside the viewport",
            "capture_context_changed",
        ),
        (
            "capture_target_ambiguous: 2 windows at the same place",
            "capture_target_ambiguous",
        ),
        (
            "capture_failed: no source delivered an image; window_native: window_not_visible: gone",
            "capture_failed",
        ),
        ("NSError 42: /private/path", "capture_failed"),
    ] {
        assert_eq!(capture_code(failure), code, "{failure}");
        assert_ne!(explain(code), explain("no such code"), "{code}");
    }
}

#[test]
fn a_session_is_dropped_after_its_retention_even_if_its_cleanup_never_ended() {
    let (service, arbiter, record) = admitted();
    let id = {
        let mut e = lock(&record.inner);
        e.terminal("cancelled");
        assert_eq!(e.cleanup, "pending");
        e.id.clone()
    };
    lock(&service.registry).reap();
    assert!(service.get(&id, 1).is_ok());
    assert!(!window_is_free(&arbiter));

    lock(&record.inner).retained_until = Instant::now();
    assert_eq!(service.get(&id, 1).err().unwrap()["code"], "picker_gone");
    lock(&service.registry).reap();
    assert!(lock(&service.registry).records.is_empty());
    assert_eq!(service.get(&id, 1).err().unwrap()["code"], "picker_gone");
    assert!(window_is_free(&arbiter));
}

#[test]
fn a_busy_window_names_the_picker_that_holds_it() {
    let (service, arbiter, record) = admitted();
    let busy = service
        .reserve(request("other", "main"), 1, &arbiter)
        .err()
        .unwrap();
    assert_eq!(busy["code"], "resource_busy");
    let holder = format!("webview_select_element {}", lock(&record.inner).id);
    assert_eq!(busy["holders"][0]["holder"], holder);
}

#[test]
fn up_pk029_transient_cleanup_failure_retains_lease_until_original_page_confirms() {
    let (_service, _arbiter, record) = admitted();
    let mut entry = lock(&record.inner);
    entry.terminal("cancelled");
    let deadline = entry.deadline;
    let cleanup_deadline = entry.cleanup_deadline;
    entry.target_changed();
    assert_eq!(entry.status, "cancelled");
    assert_eq!(entry.cleanup, "pending");
    assert!(entry.lease.is_some());
    assert_eq!(entry.deadline, deadline);
    assert_eq!(entry.cleanup_deadline, cleanup_deadline);
    let report = report(&entry, 1, "cancelled", "confirmed");
    assert!(entry.accept(&report));
    assert_eq!(entry.status, "cancelled");
    assert_eq!(entry.cleanup, "confirmed");
    assert!(entry.lease.is_none());
}

#[test]
fn up_pk031_late_bridge_failure_cannot_downgrade_confirmed_page_destruction() {
    let (service, _arbiter, record) = admitted();
    service.page_changed("main");
    let mut entry = lock(&record.inner);
    assert_eq!(entry.cleanup, "context_destroyed");
    let revision = entry.revision;
    let sequence = entry.sequence;
    for answer in [
        Answer::Silent,
        Answer::Failed(error("picker_failed")),
        Answer::Absent(error("picker_not_found")),
    ] {
        assert!(!entry.hear(answer, true));
    }
    entry.give_up();
    assert_eq!(entry.cleanup, "context_destroyed");
    assert_eq!(entry.status, "target_changed");
    assert!(entry.lease.is_none());
    assert_eq!(entry.revision, revision);
    assert_eq!(entry.sequence, sequence);
    assert!(entry.warnings.is_empty());
}

#[test]
fn up_pk031_late_page_report_cannot_downgrade_confirmed_page_destruction() {
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    let (record, _) = service
        .reserve(request("navigation-report-race", "main"), 1, &arbiter)
        .unwrap();
    service.page_changed("main");
    let mut entry = lock(&record.inner);
    let revision = entry.revision;
    let sequence = entry.sequence;
    let report = json!({"pickerId":entry.id,"nonce":entry.nonce,"context":entry.context,"sequence":1,"status":"cancelled","cleanup":{"status":"unconfirmed"}});
    assert!(!entry.accept(&report));
    assert_eq!(entry.cleanup, "context_destroyed");
    assert!(entry.lease.is_none());
    assert_eq!(entry.revision, revision);
    assert_eq!(entry.sequence, sequence);
}

fn request(key: &str, window: &str) -> PickerRequest {
    PickerRequest::parse(
        &json!({"action":"start","requestKey":key,"windowId":window,"captureScreenshot":false}),
    )
    .unwrap()
}

#[test]
fn up_pk007_dedup_keeps_handle_deadline_and_lease() {
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    let (first, new) = service
        .reserve(request("same", "main"), 1, &arbiter)
        .unwrap();
    assert!(new);
    let deadline = lock(&first.inner).deadline;
    let (second, new) = service
        .reserve(request("same", "main"), 1, &arbiter)
        .unwrap();
    assert!(!new);
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(lock(&second.inner).deadline, deadline);
    assert!(
        service
            .reserve(request("same", "other"), 1, &arbiter)
            .is_err()
    );
}

#[test]
fn up_pk009_quota_and_quarantine_do_not_displace_active_pickers() {
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    for n in 0..4 {
        service
            .reserve(request(&n.to_string(), &n.to_string()), 1, &arbiter)
            .unwrap();
    }
    let fifth = service
        .reserve(request("fifth", "fifth"), 1, &arbiter)
        .err()
        .unwrap();
    assert_eq!(fifth["code"], "picker_limit_reached");
    assert_eq!(fifth["retryableBeforeDispatch"], true);
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    arbiter.restore_quarantine(vec!["ui".into()]);
    let blocked = service
        .reserve(request("blocked", "main"), 1, &arbiter)
        .err()
        .unwrap();
    assert_eq!(blocked["code"], "resource_busy");
    assert_eq!(blocked["quarantined"], true);
    assert_eq!(arbiter.quarantined(), 1);
}

#[test]
fn up_pk032_first_terminal_wins_revision_monotonic() {
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    let (record, _) = service.reserve(request("r", "main"), 1, &arbiter).unwrap();
    let mut entry = lock(&record.inner);
    assert!(entry.terminal("selected"));
    let revision = entry.revision;
    assert!(!entry.terminal("cancelled"));
    assert_eq!(entry.status, "selected");
    assert_eq!(entry.revision, revision);
}

#[test]
fn up_pk011_stale_and_duplicate_page_reports_are_rejected() {
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    let (record, _) = service.reserve(request("r", "main"), 1, &arbiter).unwrap();
    let mut entry = lock(&record.inner);
    entry.context = json!({"pageEpoch":"one"});
    let report = json!({"pickerId":entry.id,"nonce":entry.nonce,"sequence":1,"context":{"pageEpoch":"old"},"status":"selected","selection":{}});
    assert!(!entry.accept(&report));
    assert!(entry.selection.is_none());
}

#[test]
fn up_pk034_retained_results_not_evicted_to_make_room() {
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    for n in 0..MAX_RETAINED {
        let (record, _) = service
            .reserve(request(&n.to_string(), "main"), 1, &arbiter)
            .unwrap();
        let mut entry = lock(&record.inner);
        entry.terminal("cancelled");
        entry.cleanup = "confirmed".into();
        entry.lease.take();
        entry.complete = true;
    }
    assert_eq!(lock(&service.registry).records.len(), MAX_RETAINED);
    let overflow = service
        .reserve(request("overflow", "main"), 1, &arbiter)
        .err()
        .unwrap();
    assert_eq!(overflow["code"], "picker_registry_full");
    assert_eq!(overflow["retryableBeforeDispatch"], true);
}

#[test]
fn up_pk033_late_capture_never_registers_after_monotonic_deadline() {
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    let mut req = request("late", "main");
    req.capture_screenshot = true;
    let (record, _) = service.reserve(req, 1, &arbiter).unwrap();
    {
        let mut e = lock(&record.inner);
        e.terminal("selected");
        e.deadline = Instant::now() - Duration::from_millis(1);
    }
    assert!(!service.save_image(
        &record,
        vec![1, 2, 3],
        json!({"redaction":{"status":"applied"}})
    ));
    assert!(lock(&record.inner).image.is_none());
}

#[test]
fn up_pk013_revocation_discards_capture_and_cannot_accept_late_selection() {
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    let mut req = request("revoke", "main");
    req.capture_screenshot = true;
    let (record, _) = service.reserve(req, 1, &arbiter).unwrap();
    let mut e = lock(&record.inner);
    e.revoke();
    assert_eq!(e.status, "cancelled");
    assert_eq!(e.screenshot["status"], "cancelled");
    let report = json!({"pickerId":e.id,"nonce":e.nonce,"sequence":1,"context":e.context,"status":"selected","selection":{"locatorCandidates":[],"redaction":{"status":"applied"}},"cleanup":{"status":"confirmed"}});
    e.accept(&report);
    assert_eq!(e.status, "cancelled");
    assert!(e.selection.is_none());
    assert!(e.lease.is_none());
}

#[test]
fn up_pk031_navigation_cancels_image_after_input_lease_released() {
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    let mut req = request("nav-after-cleanup", "main");
    req.capture_screenshot = true;
    let (record, _) = service.reserve(req, 1, &arbiter).unwrap();
    {
        let mut e = lock(&record.inner);
        e.terminal("selected");
        e.selection = Some(json!({"selectionId":"historic"}));
        e.cleanup = "confirmed".into();
        e.lease.take();
    }
    service.page_changed("main");
    let e = lock(&record.inner);
    assert_eq!(e.status, "selected");
    assert_eq!(e.selection.as_ref().unwrap()["selectionId"], "historic");
    assert!(e.cancel_capture);
    assert_eq!(e.screenshot["status"], "failed");
    assert_eq!(e.cleanup, "context_destroyed");
}

#[tokio::test]
async fn up_pk033_replaced_connection_rejects_late_image_as_context_change() {
    let service = PickerService::default();
    let arbiter = crate::workflow::resources::ResourceArbiter::default();
    let window = format!("late-picker-{}", uuid::Uuid::new_v4());
    let mut req = request("late-pin", &window);
    req.capture_screenshot = true;
    let (record, _) = service.reserve(req, 1, &arbiter).unwrap();
    let bridge = crate::bridge::Bridge::start().unwrap();
    let pin = bridge.pin_connection(&window).await;
    {
        let mut e = lock(&record.inner);
        e.terminal("selected");
        e.connection_pin = Some(pin);
    }
    crate::identity::page_navigation(&window);
    assert!(!service.save_image(&record, vec![1, 2, 3], json!({})));
    let e = lock(&record.inner);
    assert_eq!(e.status, "selected");
    assert_eq!(e.screenshot["error"]["code"], "capture_context_changed");
    assert!(e.image.is_none());
    crate::identity::window_destroyed(&window);
}
