//! Takes one admitted picker through its page: open it, wait for the user,
//! clean up and take the picture.
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tauri::Manager;

use super::{Entry, Record, error, error_with, lock};
use crate::{
    bridge::{Bridge, BridgeError},
    handlers::not_dispatched_code,
    screenshot::{CaptureRequest, ProtectedCapture, RectCss, capture_protected},
    state::PluginState,
};

/// How long the host listens for one answer. The page holds an answer back
/// until something happens, but for no more than two thirds of that time.
const START: Duration = Duration::from_millis(5000);
const WATCH: Duration = Duration::from_millis(12_000);
/// Short, so that a lost reply costs little. Each unanswered question gets
/// twice the time of the last, because a covered page is slow, not gone.
const CLEANUP_ASK: Duration = Duration::from_millis(500);
const CLEANUP_ASK_MAX: Duration = Duration::from_millis(2000);
const GEOMETRY: Duration = Duration::from_millis(2000);
const RELEASE: Duration = Duration::from_millis(300);
/// Between two questions when the first brought no news.
const PAUSE: Duration = Duration::from_millis(100);
/// The same for a page that did not answer, and once nobody waits any more.
const LONG_PAUSE: Duration = Duration::from_millis(1000);

pub(super) type Authorized<'a> = &'a (dyn Fn() -> bool + Send + Sync);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Question {
    Start,
    Status,
    /// Ends the picker if it is still open, then answers like `Status`.
    Cancel,
    /// The caller knows that input is still held down and will not wait for it.
    CancelAgain,
    Geometry,
    Release,
}

impl Question {
    pub(super) fn packet(self, e: &Entry, listen: Duration) -> Value {
        let cmd = match self {
            Self::Start => "start",
            Self::Status => "status",
            Self::Cancel | Self::CancelAgain => "cancel",
            Self::Geometry => "geometry",
            Self::Release => "release",
        };
        let mut packet = json!({"cmd":cmd,"pickerId":e.id,"nonce":e.nonce,
            "context":e.context,"timeoutMs":e.left().as_millis() as u64});
        if matches!(self, Self::Status | Self::Cancel) {
            packet["after"] = json!(e.sequence);
            packet["waitMs"] = json!((listen * 2 / 3).as_millis() as u64);
        }
        if self == Self::CancelAgain {
            packet["again"] = json!(true);
        }
        packet
    }
}

/// What came of a question to the page.
#[derive(Debug)]
pub(super) enum Answer {
    /// The picker's own report.
    Report(Value),
    /// The page holds nothing of this picker. Says why it was refused.
    Absent(Value),
    /// The document or its runtime was replaced, and the picker with it.
    Replaced,
    /// The page's script failed, so what it left behind is unknown.
    Failed(Value),
    /// Nothing that says anything about the picker. Asking again may help.
    Silent,
}

impl Answer {
    pub(super) fn read(question: Question, result: Result<Value, BridgeError>) -> Self {
        let start = question == Question::Start;
        let report = match result {
            Ok(report) if report["error"].is_null() => return Self::Report(report),
            Ok(report) => report,
            Err(BridgeError::NotDispatched { reason, .. }) => {
                return if reason.starts_with("target_changed") {
                    Self::Replaced
                } else if start {
                    Self::Absent(refusal(&reason))
                } else {
                    Self::Silent
                };
            }
            Err(BridgeError::ExecutionFailed { .. }) => return Self::Failed(broken(question)),
            Err(BridgeError::DispatchedOutcomeUnknown { .. }) => return Self::lost(question),
        };
        let code = report["error"]["code"].as_str().unwrap_or_default();
        // The runtime refused before the picker's own code saw the question.
        let refused = report["dispatched"] == false;
        match code {
            "stale_context" | "runtime_missing" if refused => Self::Replaced,
            _ if refused && start => Self::Absent(error("picker_install_failed")),
            _ if refused => Self::Silent,
            "picker_not_found" => Self::Absent(error(code)),
            _ if start && report["cleanup"]["status"] == "confirmed" => Self::Absent(error(code)),
            _ => Self::Failed(error(code)),
        }
    }

    /// The page may have got the question, so a start has to be cleaned up after.
    fn lost(question: Question) -> Self {
        if question == Question::Start {
            Self::Failed(broken(question))
        } else {
            Self::Silent
        }
    }
}

fn broken(question: Question) -> Value {
    error(if question == Question::Start {
        "picker_install_failed"
    } else {
        "picker_failed"
    })
}

/// Why the page was never asked. The bridge's reasons start with their code
/// and go on with what to do.
pub(super) fn refusal(reason: &str) -> Value {
    match not_dispatched_code(reason) {
        "execution_failed" => error_with("picker_install_failed", reason),
        code => error_with(
            code,
            reason.split_once(": ").map_or(reason, |(_, text)| text),
        ),
    }
}

/// The code of a failed capture, which its text starts with. The text itself
/// may quote a backend, so it is not passed on.
pub(super) fn capture_code(failure: &str) -> &'static str {
    const KNOWN: [&str; 11] = [
        "cancelled",
        "unauthorized",
        "capture_context_changed",
        "capture_timeout",
        "capture_budget_exceeded",
        "capture_not_ready",
        "capture_backend_unavailable",
        "capture_target_ambiguous",
        "redaction_unavailable",
        "geometry_unknown",
        "geometry_timeout",
    ];
    let head = failure.split(':').next().unwrap_or_default();
    if let Some(code) = KNOWN.into_iter().find(|code| *code == head) {
        return code;
    }
    match head {
        // The page was asked for its geometry and the answer was lost.
        "outcome_unknown" => "geometry_timeout",
        // The user has just seen the element, so it was scrolled away since.
        "not_actionable" => "capture_context_changed",
        _ => match not_dispatched_code(failure.strip_prefix("not_dispatched: ").unwrap_or(head)) {
            "target_changed" => "capture_context_changed",
            "execution_failed" => "capture_failed",
            code => code,
        },
    }
}

/// The page side of one picker.
pub(super) trait Page: Sync {
    /// Asks one thing and listens for at most this long.
    fn ask(&self, question: Question, listen: Duration) -> impl Future<Output = Answer> + Send;
}

pub(super) struct LivePage<'a> {
    pub bridge: &'a Bridge,
    pub app: Option<&'a tauri::AppHandle>,
    pub record: &'a Record,
    pub authorized: Authorized<'a>,
}

impl Page for LivePage<'_> {
    async fn ask(&self, question: Question, listen: Duration) -> Answer {
        let (window, instance, args, pin) = {
            let e = lock(&self.record.inner);
            (
                e.request.window_id.clone(),
                e.context["windowInstanceId"].clone(),
                question.packet(&e, listen),
                e.connection_pin.clone(),
            )
        };
        // Only a start opens anything. Cleaning up needs no permission.
        let permitted = || {
            question != Question::Start
                || (self.authorized)()
                    && pin.as_ref().is_some_and(|pin| pin.is_current())
                    && lock(&self.record.inner).open()
        };
        let request_id = uuid::Uuid::new_v4().to_string();
        let call = self.bridge.execute_runtime_authorized(
            &window,
            "picker",
            args,
            // The bridge files a question that outlives its own limit under late
            // results. This one is of no interest once it is not listened for.
            (listen + Duration::from_secs(1)).as_millis() as u64,
            &request_id,
            &permitted,
        );
        let answer = match tokio::time::timeout(listen, call).await {
            Ok(result) => Answer::read(question, result),
            Err(_) => Answer::lost(question),
        };
        let gone = || {
            self.app
                .is_some_and(|app| app.get_webview_window(&window).is_none())
                || crate::identity::window_instance_id(&window) != instance
        };
        match answer {
            Answer::Silent if gone() => Answer::Replaced,
            answer => answer,
        }
    }
}

/// A session that its task has not finished yet. If the task ends early, by a
/// panic for example, nobody else would ever give the window back.
pub(super) struct Unfinished(pub Arc<Record>);

impl Drop for Unfinished {
    fn drop(&mut self) {
        self.0.update(|e| {
            if !e.complete {
                e.fail(error("picker_failed"));
                e.lose_image("capture_failed");
                e.give_up();
                e.complete = true;
                e.revision += 1;
            }
        });
    }
}

pub(super) async fn run(
    session: Unfinished,
    bridge: Bridge,
    app: tauri::AppHandle,
    state: PluginState,
) {
    let record: &Record = &session.0;
    let generation = lock(&record.inner).generation;
    let authorized = || state.workflow.inspection_authorized(generation);
    prepare(record, &bridge, &authorized).await;
    let page = LivePage {
        bridge: &bridge,
        app: Some(&app),
        record,
        authorized: &authorized,
    };
    drive(record, &page, &authorized, || {
        capture(record, &page, &bridge, &app, &state)
    })
    .await;
}

/// Binds the picker to the page's runtime. Nothing of it is in the page yet.
async fn prepare(record: &Record, bridge: &Bridge, authorized: Authorized<'_>) {
    let (window, budget) = record.update(|e| {
        e.enforce(authorized());
        if e.active() {
            e.status = "installing".into();
            e.revision += 1;
        }
        (e.request.window_id.clone(), e.left().min(START))
    });
    let prepared = tokio::select! {
        prepared = bridge.runtime_context(&window, budget.as_millis() as u64) => prepared,
        () = record.until(authorized, |e| !e.active()) => return,
    };
    // A page that is still starting connects its bridge during the preparation.
    // Only what happens to that connection from here on ends the picker.
    let pin = bridge.pin_connection(&window).await;
    record.update(|e| {
        e.connection_pin = Some(pin);
        match prepared {
            Ok(context) => e.context = serde_json::to_value(context).unwrap_or(Value::Null),
            Err(BridgeError::NotDispatched { reason, .. }) => e.fail(refusal(&reason)),
            Err(failure) => e.fail(refusal(&failure.to_string())),
        }
    });
}

/// From the page's start to the end of its cleanup. The session is complete
/// before this returns if the page never confirms that it cleaned up.
pub(super) async fn drive<P: Page, F: Future<Output = ()> + Send>(
    record: &Record,
    page: &P,
    authorized: Authorized<'_>,
    picture: impl FnOnce() -> F + Send,
) {
    open(record, page, authorized).await;
    watch(record, page, authorized).await;
    let image = async {
        let (selected, wanted) = {
            let e = lock(&record.inner);
            let selected = e.status == "selected" && e.cleanup != "context_destroyed";
            (selected, selected && e.screenshot["status"] == "pending")
        };
        if wanted {
            picture().await;
        }
        if selected {
            // The page keeps the selected node for its picture only.
            page.ask(Question::Release, RELEASE).await;
        }
    };
    tokio::join!(clean_up(record, page, authorized), image);
    record.update(|e| {
        e.enforce(authorized());
        e.complete = true;
        e.revision += 1;
    });
    keep_asking(record, page, authorized).await;
}

async fn open<P: Page>(record: &Record, page: &P, authorized: Authorized<'_>) {
    let budget = record.update(|e| {
        e.enforce(authorized());
        if e.active() {
            return Some(e.left().min(START));
        }
        e.cleaned("confirmed");
        None
    });
    let Some(budget) = budget else {
        return;
    };
    tokio::select! {
        answer = page.ask(Question::Start, budget) => record.update(|e| {
            e.enforce(authorized());
            match answer {
                Answer::Report(report) => {
                    e.accept(&report);
                }
                Answer::Absent(why) => {
                    e.fail(why);
                    e.cleaned("confirmed");
                }
                Answer::Failed(why) => e.fail(why),
                Answer::Silent => e.fail(error("picker_install_failed")),
                Answer::Replaced => {
                    e.target_changed();
                    e.cleaned("context_destroyed");
                }
            }
        }),
        // The start may be under way, so the page has to be asked all the same.
        () = record.until(authorized, |e| !e.active()) => {}
    }
}

/// Waits for the user. A decision taken on this side interrupts the question.
async fn watch<P: Page>(record: &Record, page: &P, authorized: Authorized<'_>) {
    while lock(&record.inner).active() {
        let question = async {
            let answer = page.ask(Question::Status, WATCH).await;
            let pause = match answer {
                Answer::Silent => LONG_PAUSE,
                _ => PAUSE,
            };
            if !record.update(|e| e.hear(answer, authorized())) {
                tokio::time::sleep(pause).await;
            }
        };
        tokio::select! {
            () = question => {}
            () = record.until(authorized, |e| !e.active()) => {}
        }
    }
}

async fn clean_up<P: Page>(record: &Record, page: &P, authorized: Authorized<'_>) {
    let mut listen = CLEANUP_ASK;
    loop {
        let left = lock(&record.inner).cleanup_left();
        let Some(left) = left else {
            return;
        };
        if left.is_zero() {
            record.update(Entry::give_up);
            return;
        }
        let question = async {
            let answer = page.ask(Question::Cancel, listen.min(left)).await;
            let silent = matches!(answer, Answer::Silent);
            if !record.update(|e| e.hear(answer, authorized())) {
                tokio::time::sleep(PAUSE).await;
            }
            silent
        };
        tokio::select! {
            silent = question => if silent {
                listen = (listen * 2).min(CLEANUP_ASK_MAX);
            },
            () = record.until(authorized, |e| e.cleanup != "pending") => {}
        }
    }
}

/// The page did not confirm in time. It may still do so for as long as that
/// keeps its window from others.
async fn keep_asking<P: Page>(record: &Record, page: &P, authorized: Authorized<'_>) {
    while lock(&record.inner).hold().is_some() {
        let question = async {
            tokio::time::sleep(LONG_PAUSE).await;
            let answer = page.ask(Question::Cancel, CLEANUP_ASK_MAX).await;
            record.update(|e| e.hear(answer, authorized()));
        };
        tokio::select! {
            () = question => {}
            () = record.until(authorized, |e| e.hold().is_none()) => {
                // The hold expired or was released by hand: news for a waiter.
                record.update(|e| e.revision += 1);
            }
        }
    }
}

/// The caller cancelled a picker whose cleanup the page never confirmed.
pub(super) async fn cancel_again<P: Page>(record: &Record, page: &P, authorized: Authorized<'_>) {
    let answer = page.ask(Question::CancelAgain, CLEANUP_ASK_MAX).await;
    record.update(|e| e.hear(answer, authorized()));
}

/// Whether the element is still where the user has seen it.
pub(super) async fn unmoved<P: Page>(
    record: &Record,
    page: &P,
    authorized: Authorized<'_>,
) -> Result<(), String> {
    if !authorized() {
        return Err("unauthorized".into());
    }
    if lock(&record.inner).cancel_capture {
        return Err("cancelled".into());
    }
    match page.ask(Question::Geometry, GEOMETRY).await {
        Answer::Report(geometry) if geometry["ready"] == true => Ok(()),
        // The page is slow, which says nothing about the element.
        Answer::Silent => Err("geometry_timeout".into()),
        _ => Err("capture_context_changed".into()),
    }
}

/// Has a picture taken of the selected element, or of the part that is left of
/// it where its containers cut it off. Around that part, the `whole` box of the
/// element shows its neighbours.
pub(super) async fn capture_visible<P: Page, F>(
    page: &P,
    whole: RectCss,
    take: impl FnOnce(RectCss) -> F,
) -> Result<ProtectedCapture, String>
where
    F: Future<Output = Result<ProtectedCapture, String>>,
{
    let part = match page.ask(Question::Geometry, GEOMETRY).await {
        Answer::Report(geometry) => serde_json::from_value(geometry["visiblePart"].clone()).ok(),
        // Whether there is a picture at all is decided once its frame is taken.
        _ => None,
    };
    let mut captured = take(part.unwrap_or(whole)).await?;
    if part.is_some() {
        captured.metadata["geometry"]["clipped"] = json!(true);
    }
    Ok(captured)
}

async fn capture<P: Page>(
    record: &Record,
    page: &P,
    bridge: &Bridge,
    app: &tauri::AppHandle,
    state: &PluginState,
) {
    let (window, context, target, source, budget, generation) = {
        let e = lock(&record.inner);
        (
            e.request.window_id.clone(),
            e.context.clone(),
            e.selection
                .as_ref()
                .map(|s| s["rect"].clone())
                .unwrap_or(Value::Null),
            e.request.screenshot_source.clone(),
            e.left().as_millis() as u64,
            e.generation,
        )
    };
    let authorized = || state.workflow.inspection_authorized(generation);
    let capture_work = async {
        let whole =
            serde_json::from_value(target).map_err(|_| "capture_context_changed".to_string())?;
        let source =
            serde_json::from_value(json!(source)).map_err(|_| "invalid_source".to_string())?;
        capture_visible(page, whole, |target| {
            let request = CaptureRequest {
                window_id: window,
                context,
                source,
                target: Some(target),
                timeout_ms: budget,
                max_width: None,
            };
            capture_protected(app, bridge, request, || unmoved(record, page, &authorized))
        })
        .await
    };
    let result = tokio::select! {
        result = capture_work => result,
        // Dropping the wait drops receivers; native work keeps its bounded
        // permit until its callback.
        () = record.until(&authorized, |e| e.cancel_capture) => Err("cancelled".to_string()),
    };
    let lost = match result {
        Ok(captured) if authorized() => {
            let charge = state.workflow.reserve_inspection_memory(captured.png.len());
            let stored = charge.is_ok_and(|charge| {
                lock(&record.inner).image_reservation = Some(charge);
                state
                    .picker
                    .save_image(record, captured.png, captured.metadata)
            });
            (!stored).then_some("capture_budget_exceeded")
        }
        Ok(_) => Some("unauthorized"),
        Err(failure) => Some(capture_code(&failure)),
    };
    record.update(|e| {
        if let Some(code) = lost {
            e.image_reservation.take();
            if e.lose_image(code) {
                e.warnings.push(code.into());
            }
        }
    });
}
