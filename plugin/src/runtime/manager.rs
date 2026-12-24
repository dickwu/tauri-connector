use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::manifest;
use crate::bridge::{Bridge, BridgeError};
use crate::handlers::now_ms;
use crate::identity::{self, ExecutionContext};

#[derive(Default)]
struct InstallationFlight {
    failed_for: Option<String>,
}

#[derive(Default)]
pub struct RuntimeManager {
    flights: StdMutex<HashMap<String, Arc<Mutex<InstallationFlight>>>>,
    /// The runtime each window last proved ready, with the host key of the
    /// document that has it. Every navigation rotates that key.
    ready: StdMutex<HashMap<String, (String, ExecutionContext)>>,
    install_attempts: AtomicU64,
    install_successes: AtomicU64,
    bundle_bytes_sent: AtomicU64,
    command_bytes_sent: AtomicU64,
    runtime_reuses: AtomicU64,
    stale_context_rejects: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct RuntimeTarget {
    pub app_id: String,
    pub window_id: String,
    pub window_instance_id: String,
    pub origin: String,
    pub url: String,
}

/// A reason that starts with a code from `handlers::not_dispatched_code` says
/// what the caller can do about it; `target_changed` means that this page or
/// runtime was replaced, so the same request can never succeed again.
fn not_dispatched(request_id: &str, reason: impl Into<String>) -> BridgeError {
    BridgeError::NotDispatched {
        request_id: request_id.into(),
        reason: reason.into(),
    }
}

/// Preparation failed, so the request itself was never sent. The bridge's own
/// refusal keeps its reason, code first.
fn unprepared(request_id: &str, what: &str, error: BridgeError) -> BridgeError {
    match error {
        BridgeError::NotDispatched { reason, .. } => not_dispatched(request_id, reason),
        error => not_dispatched(request_id, format!("{what}: {error}")),
    }
}

pub fn remaining(deadline: Instant, request_id: &str) -> Result<u64, BridgeError> {
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_millis() as u64;
    if remaining == 0 {
        Err(not_dispatched(
            request_id,
            "Runtime preparation deadline expired",
        ))
    } else {
        Ok(remaining)
    }
}

/// Whether every identity the request names is this runtime's.
fn bound_to(args: &Value, context: &ExecutionContext) -> bool {
    let actual = serde_json::to_value(context).expect("context serializes");
    ["expectedContext", "context"].iter().all(|field| {
        args.get(*field)
            .filter(|value| !value.is_null())
            .is_none_or(|expected| {
                expected.as_object().is_some_and(|fields| {
                    fields
                        .iter()
                        .all(|(key, value)| actual.get(key) == Some(value))
                })
            })
    })
}

/// The page's own refusal: it has no such runtime, so the request did not run.
fn refused_by_page(result: &Value) -> bool {
    result["ok"] == false
        && result["dispatched"] == false
        && result["phase"] == "pre_dispatch"
        && matches!(
            result["error"]["code"].as_str(),
            Some("runtime_missing" | "stale_context")
        )
}

fn same_site(left: &str, right: &str) -> bool {
    match (tauri::Url::parse(left), tauri::Url::parse(right)) {
        (Ok(left), Ok(right)) => {
            left.scheme() == right.scheme()
                && left.host_str() == right.host_str()
                && left.port_or_known_default() == right.port_or_known_default()
        }
        _ => false,
    }
}

impl RuntimeManager {
    pub fn window_destroyed(&self, window_id: &str) {
        self.flights
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(window_id);
        self.forget(window_id);
    }

    fn remember(&self, document: &str, context: &ExecutionContext) {
        self.ready.lock().unwrap_or_else(|p| p.into_inner()).insert(
            context.window_id.clone(),
            (document.into(), context.clone()),
        );
    }

    fn forget(&self, window_id: &str) {
        self.ready
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(window_id);
    }

    fn known(&self, window_id: &str, document: &str) -> Option<ExecutionContext> {
        self.ready
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(window_id)
            .filter(|(proved, _)| proved == document)
            .map(|(_, context)| context.clone())
    }

    /// Accounting occurs at bridge transport enqueue/eval, not source creation.
    pub fn record_transmission(&self, script: &str, bytes: usize) {
        if script.starts_with("/*__CONNECTOR_INSTALL_BUNDLE__*/") {
            self.bundle_bytes_sent
                .fetch_add(bytes as u64, Ordering::Relaxed);
        } else if script.starts_with("/*__CONNECTOR_RUNTIME_COMMAND__*/") {
            self.command_bytes_sent
                .fetch_add(bytes as u64, Ordering::Relaxed);
        }
    }
    pub fn diagnostics(&self) -> Value {
        json!({"installAttempts":self.install_attempts.load(Ordering::Relaxed),"installSuccesses":self.install_successes.load(Ordering::Relaxed),"bundleBytesSent":self.bundle_bytes_sent.load(Ordering::Relaxed),"commandBytesSent":self.command_bytes_sent.load(Ordering::Relaxed),"runtimeReuses":self.runtime_reuses.load(Ordering::Relaxed),"staleContextRejects":self.stale_context_rejects.load(Ordering::Relaxed)})
    }

    /// `document` is the window's host key, read before anything is asked.
    async fn observe(
        &self,
        bridge: &Bridge,
        target: &RuntimeTarget,
        document: &str,
        deadline: Instant,
        request_id: &str,
    ) -> Result<Value, BridgeError> {
        let probe = bridge
            .execute_js_for_window_with_request_id(
                super::PROBE,
                remaining(deadline, request_id)?,
                &target.window_id,
                &format!("{request_id}:probe"),
            )
            .await
            .map_err(|error| unprepared(request_id, "Runtime context probe failed", error))?;
        if probe["available"] != true
            || probe["suspended"] == true
            || (target.origin != "null" && probe["origin"].as_str() != Some(target.origin.as_str()))
        {
            return Err(not_dispatched(
                request_id,
                "Trusted bootstrap or allowed origin unavailable",
            ));
        }
        // The host and the page read the URL at different times. A route change
        // in between stays in the document; a navigation rotates its host key.
        let url = probe["url"].as_str().unwrap_or_default();
        if url != target.url
            && (!same_site(url, &target.url) || identity::bridge_key(&target.window_id) != document)
        {
            return Err(not_dispatched(
                request_id,
                "target_changed: The window shows another document now",
            ));
        }
        Ok(probe)
    }

    fn expected_context(
        &self,
        target: &RuntimeTarget,
        probe: &Value,
        request_id: &str,
    ) -> Result<ExecutionContext, BridgeError> {
        let page_epoch = probe["pageEpoch"]
            .as_str()
            .filter(|epoch| !epoch.is_empty() && epoch.len() <= 256)
            .ok_or_else(|| not_dispatched(request_id, "Missing page lifecycle identity"))?;
        Ok(ExecutionContext {
            app_id: target.app_id.clone(),
            app_instance_id: identity::app_instance_id().into(),
            window_id: target.window_id.clone(),
            window_instance_id: target.window_instance_id.clone(),
            page_epoch: page_epoch.into(),
            runtime_id: String::new(),
            runtime_version: manifest::RUNTIME_VERSION.into(),
            semantic_version: manifest::SEMANTIC_VERSION.into(),
            bundle_hash: manifest::bundle_hash(),
            origin: probe["origin"].as_str().unwrap_or_default().into(),
        })
    }

    fn confirm_existing(
        &self,
        probe: &Value,
        expected: &ExecutionContext,
        request_id: &str,
    ) -> Result<ExecutionContext, BridgeError> {
        if probe["runtime"]["ready"] != true {
            self.stale_context_rejects.fetch_add(1, Ordering::Relaxed);
            return Err(not_dispatched(
                request_id,
                "target_changed: Bound runtime is missing or stale; no installation permitted",
            ));
        }
        let existing: ExecutionContext =
            serde_json::from_value(probe["runtime"]["context"].clone())
                .map_err(|_| not_dispatched(request_id, "Invalid runtime identity handshake"))?;
        let mut bound = expected.clone();
        bound.runtime_id = existing.runtime_id.clone();
        if bound != existing
            || existing.runtime_id.is_empty()
            || existing.runtime_id.len() > 256
            || probe["runtime"]["runtimeProtocolVersion"] != manifest::PROTOCOL_VERSION
        {
            self.stale_context_rejects.fetch_add(1, Ordering::Relaxed);
            return Err(not_dispatched(
                request_id,
                "target_changed: Runtime identity/version mismatch; reload required",
            ));
        }
        self.runtime_reuses.fetch_add(1, Ordering::Relaxed);
        Ok(existing)
    }

    pub async fn ensure(
        &self,
        bridge: &Bridge,
        target: &RuntimeTarget,
        deadline: Instant,
        request_id: &str,
    ) -> Result<ExecutionContext, BridgeError> {
        let document = identity::bridge_key(&target.window_id);
        self.ensure_in(bridge, target, &document, deadline, request_id)
            .await
    }

    async fn ensure_in(
        &self,
        bridge: &Bridge,
        target: &RuntimeTarget,
        document: &str,
        deadline: Instant,
        request_id: &str,
    ) -> Result<ExecutionContext, BridgeError> {
        manifest::validate(&manifest::modules())
            .map_err(|reason| not_dispatched(request_id, reason))?;
        let flight = {
            let mut flights = self.flights.lock().unwrap_or_else(|p| p.into_inner());
            // A reused label replaces the retired window's key. This is bounded
            // by host windows, with a hard ceiling for abandoned labels.
            if flights.len() >= 128 && !flights.contains_key(&target.window_id) {
                return Err(not_dispatched(
                    request_id,
                    "Runtime window capacity exceeded",
                ));
            }
            flights.entry(target.window_id.clone()).or_default().clone()
        };
        let mut flight = tokio::time::timeout_at(deadline, flight.lock())
            .await
            .map_err(|_| not_dispatched(request_id, "Runtime installation wait expired"))?;
        let probe = self
            .observe(bridge, target, document, deadline, request_id)
            .await?;
        let mut expected = self.expected_context(target, &probe, request_id)?;
        if probe["runtime"]["ready"] == true {
            let existing = self.confirm_existing(&probe, &expected, request_id)?;
            flight.failed_for = None;
            self.remember(document, &existing);
            return Ok(existing);
        }
        expected.runtime_id = uuid::Uuid::new_v4().to_string();
        let page_epoch = &expected.page_epoch;
        let installation_key = format!(
            "{}:{}:{}",
            target.window_instance_id, page_epoch, expected.bundle_hash
        );
        if flight.failed_for.as_ref() == Some(&installation_key) {
            return Err(not_dispatched(
                request_id,
                "Runtime installation already failed in this document; reload required",
            ));
        }
        let script = super::install_script(
            &json!({"context":expected,"origin":expected.origin,"runtimeVersion":manifest::RUNTIME_VERSION,"semanticVersion":manifest::SEMANTIC_VERSION,"bundleHash":expected.bundle_hash}),
        );
        let budget = remaining(deadline, request_id)?;
        self.install_attempts.fetch_add(1, Ordering::Relaxed);
        let response = bridge
            .execute_js_for_window_with_request_id(
                &script,
                budget,
                &target.window_id,
                &format!("{request_id}:install"),
            )
            .await
            .map_err(|error| {
                // Only the page's own failure rules this document out. A script
                // that was never sent, or whose answer is missing, does not:
                // the next caller asks the page again.
                if matches!(error, BridgeError::ExecutionFailed { .. }) {
                    flight.failed_for = Some(installation_key.clone());
                }
                unprepared(
                    request_id,
                    "Runtime installation failed before business dispatch",
                    error,
                )
            })?;
        let actual = serde_json::from_value::<ExecutionContext>(response["context"].clone()).ok();
        if response["ready"] != true
            || actual.as_ref() != Some(&expected)
            || response["runtimeProtocolVersion"] != manifest::PROTOCOL_VERSION
        {
            // Waiting callers observe the same failed attempt until the document
            // changes or a ready probe proves the installation completed.
            flight.failed_for = Some(installation_key);
            return Err(not_dispatched(
                request_id,
                "Runtime installation handshake rejected",
            ));
        }
        // Host lifecycle may change while the page answers an old connection.
        if identity::window_instance_id(&target.window_id) != target.window_instance_id {
            return Err(not_dispatched(
                request_id,
                "target_changed: Window lifetime changed during runtime installation",
            ));
        }
        flight.failed_for = None;
        self.install_successes.fetch_add(1, Ordering::Relaxed);
        self.remember(document, &expected);
        Ok(expected)
    }

    #[cfg(test)]
    pub async fn execute(
        &self,
        bridge: &Bridge,
        target: &RuntimeTarget,
        module: &str,
        args: Value,
        timeout_ms: u64,
        request_id: &str,
    ) -> Result<Value, BridgeError> {
        self.execute_authorized(bridge, target, module, args, timeout_ms, request_id, None)
            .await
    }

    // The additional argument is the host revocation check used at the exact
    // transport enqueue boundary; it cannot be part of client-controlled JSON.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_authorized(
        &self,
        bridge: &Bridge,
        target: &RuntimeTarget,
        module: &str,
        args: Value,
        timeout_ms: u64,
        request_id: &str,
        authorize: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<Value, BridgeError> {
        if authorize.is_some_and(|check| !check()) {
            return Err(not_dispatched(request_id, "Host authorization revoked"));
        }
        if !manifest::modules()
            .iter()
            .any(|entry| entry.module_id == module)
            || module == "semantic"
        {
            return Err(not_dispatched(
                request_id,
                "Unsupported trusted runtime module",
            ));
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let fully_bound = ["context", "expectedContext"].iter().any(|field| {
            args.get(*field).is_some_and(|context| {
                context.get("runtimeId").is_some() && context.get("pageEpoch").is_some()
            })
        });
        let document = identity::bridge_key(&target.window_id);
        // The page checks the whole identity again before it runs anything, so
        // a runtime this document already proved needs no probe of its own.
        let mut known = self
            .known(&target.window_id, &document)
            .filter(|context| bound_to(&args, context));
        loop {
            let remembered = known.is_some();
            let context = if let Some(context) = known.take() {
                self.runtime_reuses.fetch_add(1, Ordering::Relaxed);
                context
            } else if fully_bound {
                // A retained operation/cleanup identity cannot authorize installing
                // a new page runtime, even when business dispatch will be rejected.
                let probe = self
                    .observe(bridge, target, &document, deadline, request_id)
                    .await?;
                let expected = self.expected_context(target, &probe, request_id)?;
                let existing = self.confirm_existing(&probe, &expected, request_id)?;
                self.remember(&document, &existing);
                existing
            } else {
                self.ensure_in(bridge, target, &document, deadline, request_id)
                    .await?
            };
            if !bound_to(&args, &context) {
                self.stale_context_rejects.fetch_add(1, Ordering::Relaxed);
                return Err(not_dispatched(
                    request_id,
                    "target_changed: Requested runtime context is stale",
                ));
            }
            let left = remaining(deadline, request_id)?;
            let packet = json!({"runtimeProtocolVersion":manifest::PROTOCOL_VERSION,"requestId":request_id,"expectedContext":context,"module":module,"operation":"dispatch","remainingMs":left,"expiresAtMs":now_ms() + left,"args":args});
            let script = super::dispatch_script(&packet);
            // Never retry this call, including runtime_missing and helper-text
            // errors: repair belongs to preparation of the next authorized
            // operation. The one exception is a remembered runtime that the page
            // itself says it does not have. Nothing ran, and nobody asked first.
            let result = bridge
                .execute_js_authorized(&script, left, &target.window_id, request_id, authorize)
                .await?;
            if !remembered || !refused_by_page(&result) {
                return Ok(result);
            }
            self.forget(&target.window_id);
        }
    }
}
