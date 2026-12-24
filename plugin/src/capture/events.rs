//! What `ipc_listen` records. The host does the listening, so an event is heard
//! whichever page or Rust code emitted it, across page reloads, and the app
//! needs neither `withGlobalTauri` nor an event permission.
use super::{CaptureService, log_queue::LogQueue, monitor::cut, now_ms};
use crate::{identity, state::PluginState};
use serde::{Serialize, Serializer};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tauri::{AppHandle, Event, EventId, Listener, Manager, Runtime};

/// Longest payload in the log, as for the arguments of a call.
const PAYLOAD_CHARS: usize = 4096;

/// Tauri's own rule. It panics when asked to listen to any other name.
pub(crate) fn is_event_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '/' | ':' | '_'))
}

/// One received event. Its payload is parsed when the line is written, not on
/// the thread that emitted it.
pub(super) struct ReceivedEvent {
    name: Arc<str>,
    window: Option<Arc<str>>,
    timestamp: u64,
    event: Event,
}

impl Serialize for ReceivedEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let text = self.event.payload();
        let end = text.char_indices().nth(PAYLOAD_CHARS).map(|(end, _)| end);
        let payload = match end {
            Some(end) => text[..end].into(),
            None => serde_json::from_str(text).unwrap_or_else(|_| Value::from(text)),
        };
        let mut line = json!({
            "event": &*self.name,
            "payload": payload,
            "timestamp": self.timestamp,
            // An app-wide listener is not told which window the event was for.
            "window_id": self.window.as_deref(),
        });
        cut(
            &mut line,
            "payload",
            end.map(|_| text.chars().count() as u64),
        );
        line.serialize(serializer)
    }
}

struct Listening {
    event: String,
    /// The window this is limited to and that window's identity: Tauri drops
    /// the listener with the window, and a new window can reuse the label.
    window: Option<(String, String)>,
    id: EventId,
    /// Off once stopped. Tauri may call a listener once more before it goes.
    active: Arc<AtomicBool>,
}

#[derive(Default)]
pub(super) struct Listeners(Vec<Listening>);

impl Listeners {
    fn forget_closed_windows(&mut self) {
        self.0.retain(|listening| {
            listening
                .window
                .as_ref()
                .is_none_or(|(label, identity)| identity::window_instance_id(label) == *identity)
        });
    }

    /// Stops the chosen ones and returns how many that were.
    fn stop<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        chosen: impl Fn(&Listening) -> bool,
    ) -> usize {
        let before = self.0.len();
        self.0.retain(|listening| {
            let stop = chosen(listening);
            if stop {
                listening.active.store(false, Ordering::Release);
                app.unlisten(listening.id);
            }
            !stop
        });
        before - self.0.len()
    }

    fn names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for listening in &self.0 {
            if !names.contains(&listening.event.as_str()) {
                names.push(&listening.event);
            }
        }
        names
    }

    fn report(&self) -> Value {
        let listeners: Vec<Value> = self
            .0
            .iter()
            .map(|l| json!({"event": l.event, "windowId": l.window.as_ref().map(|(label, _)| label)}))
            .collect();
        json!({ "listening": self.names(), "listeners": listeners })
    }
}

impl CaptureService {
    fn listeners(&self) -> std::sync::MutexGuard<'_, Listeners> {
        let mut listeners = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        listeners.forget_closed_windows();
        listeners
    }

    /// The events being recorded now.
    pub(crate) fn listening(&self) -> Vec<String> {
        self.listeners()
            .names()
            .into_iter()
            .map(Into::into)
            .collect()
    }

    /// Record `events`, which are legal names, from the whole app or from one
    /// window. An event that is already recorded there is not recorded twice.
    pub(crate) fn listen<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        events: &[String],
        window: Option<&str>,
        state: &PluginState,
    ) -> Result<Value, String> {
        let target = window
            .map(|label| {
                app.get_webview_window(label)
                    .ok_or_else(|| format!("window_not_ready: No window '{label}' is open"))
            })
            .transpose()?;
        let log = self
            .event_log
            .get_or_init(|| LogQueue::new(state.event_writer.clone()));
        let mut listeners = self.listeners();
        let mut added = 0;
        for event in events {
            let recorded = |l: &Listening| {
                l.event == *event
                    && l.window
                        .as_ref()
                        .is_none_or(|(label, _)| Some(label.as_str()) == window)
            };
            if listeners.0.iter().any(recorded) {
                continue;
            }
            if window.is_none() {
                listeners.stop(app, |l| l.event == *event);
            }
            let active = Arc::new(AtomicBool::new(true));
            let handler = {
                let (log, active) = (log.clone(), active.clone());
                let (name, window) = (Arc::from(event.as_str()), window.map(Arc::from));
                move |event: Event| {
                    if active.load(Ordering::Acquire) {
                        log.push([ReceivedEvent {
                            name: Arc::clone(&name),
                            window: window.clone(),
                            timestamp: now_ms(),
                            event,
                        }]);
                    }
                }
            };
            let id = match &target {
                Some(window) => window.listen(event.as_str(), handler),
                None => app.listen_any(event.as_str(), handler),
            };
            listeners.0.push(Listening {
                event: event.clone(),
                window: window.map(|label| (label.into(), identity::window_instance_id(label))),
                id,
                active,
            });
            added += 1;
        }
        let mut report = listeners.report();
        report["added"] = json!(added);
        if window.is_some() {
            report["note"] = json!(
                "Records events emitted to every window or to this window's label, until the window closes. It misses one that Rust emits only to EventTarget::Window or EventTarget::Webview: start without a windowId to record those as well"
            );
        }
        Ok(report)
    }

    /// Stop recording: all of it, or only the given events or window.
    pub(crate) fn unlisten<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        events: Option<&[String]>,
        window: Option<&str>,
    ) -> Value {
        let mut listeners = self.listeners();
        let removed = listeners.stop(app, |l| {
            events.is_none_or(|events| events.contains(&l.event))
                && (window.is_none()
                    || l.window.as_ref().map(|(label, _)| label.as_str()) == window)
        });
        let mut report = listeners.report();
        report["removed"] = json!(removed);
        report["stopped"] = json!(true);
        report
    }
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
