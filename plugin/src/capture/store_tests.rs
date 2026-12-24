use super::*;
use serde_json::json;
fn fixture() -> (Store, String, String) {
    fixture_of(
        json!({"windowId":"main","pageEpoch":"p","windowInstanceId":"w","appInstanceId":"a"}),
    )
}
fn fixture_of(context: Value) -> (Store, String, String) {
    let mut store = Store::default();
    let source = store.source("main", context);
    let id = store
        .start(1, "main", CaptureOptions::default(), &source)
        .unwrap();
    (store, id, source)
}
fn packet(source: &str, sequence: u64, id: &str, phase: &str) -> Value {
    json!({"sourceId":source,"events":[{"sourceId":source,"sourceSequence":sequence,"invocationId":id,"phase":phase,"command":"business","wallTimeMs":1,"resultPreview":{"token":"secret"}}]})
}
#[test]
fn capture_sessions_do_not_clear_each_other_and_require_domain() {
    let (mut s, id, source) = fixture();
    let other = s
        .start(2, "main", CaptureOptions::default(), &source)
        .unwrap();
    s.ingest("main", packet(&source, 1, "a", "started"));
    s.stop(&id, 1).unwrap();
    assert!(s.status(&other, 1).is_err());
    assert_eq!(s.status(&other, 2).unwrap()["desired"], true);
    assert_eq!(
        s.query(&id, 1, &json!({})).unwrap()["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
#[test]
fn capture_out_of_order_duplicate_and_interrupted_pending() {
    let (mut s, id, source) = fixture();
    s.ingest("main", packet(&source, 2, "a", "succeeded"));
    s.ingest("main", packet(&source, 1, "a", "started"));
    s.ingest("main", packet(&source, 2, "a", "succeeded"));
    s.ingest("main", packet(&source, 3, "b", "started"));
    let r = s.query(&id, 1, &json!({})).unwrap();
    assert_eq!(r["events"].as_array().unwrap().len(), 3);
    assert_eq!(r["pending"].as_array().unwrap().len(), 1);
    s.stop(&id, 1).unwrap();
    let r = s.query(&id, 1, &json!({})).unwrap();
    assert_eq!(
        r["pending"][0]["observationStatus"],
        "observation_interrupted"
    );
}
#[test]
fn capture_cursor_expired_and_namespace_bound() {
    let (mut s, id, source) = fixture();
    s.max_events = 2;
    s.ingest("main", packet(&source, 1, "a", "started"));
    let cursor = s.query(&id, 1, &json!({})).unwrap()["nextCursor"].clone();
    for i in 2..6 {
        s.ingest("main", packet(&source, i, &format!("id{i}"), "started"));
    }
    let r = s.query(&id, 1, &json!({"cursor":cursor})).unwrap();
    assert_eq!(r["status"], "cursor_expired");
    assert!(r["droppedEvents"].as_u64().unwrap() > 0);
    assert!(s.query(&id, 1, &json!({"cursor":"foreign:1"})).is_err());
}
#[test]
fn capture_preview_is_metadata_default_and_host_redacted_before_storage() {
    let (mut s, id, source) = fixture();
    s.ingest("main", packet(&source, 1, "a", "succeeded"));
    let raw = serde_json::to_string(&s.query(&id, 1, &json!({})).unwrap()).unwrap();
    assert!(!raw.contains("secret"));
    assert!(!raw.contains("\"token\""));
}
#[test]
fn capture_source_window_validation_and_resource_caps() {
    let (mut s, id, source) = fixture();
    s.ingest("other", packet(&source, 1, "a", "started"));
    assert_eq!(
        s.query(&id, 1, &json!({})).unwrap()["events"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    for _ in 0..7 {
        s.start(1, "main", CaptureOptions::default(), &source)
            .unwrap();
    }
    assert!(
        s.start(1, "main", CaptureOptions::default(), &source)
            .is_err()
    );
}

#[test]
fn capture_query_strict_utf8_byte_budget_and_preview_authority() {
    let (mut s, id, source) = fixture();
    s.preview_commands = (0..50)
        .map(|i| format!("{i}-{}", "x".repeat(240)))
        .collect();
    s.preview_commands.push("business".into());
    s.preview_paths = vec!["id".into()];
    let options = CaptureOptions {
        result_policy: "preview".into(),
        ..CaptureOptions::default()
    };
    let preview_id = s.start(1, "main", options, &source).unwrap();
    let mut input = packet(&source, 1, "a", "succeeded");
    input["events"][0]["resultPreview"] =
        json!({"id":"🙂".repeat(2000),"password":"private-sentinel"});
    s.ingest("main", input);
    for max_bytes in [1024, 2048, 32768] {
        let result = s
            .query(&preview_id, 1, &json!({"maxBytes":max_bytes}))
            .unwrap();
        assert!(
            serde_json::to_vec(&result).unwrap().len() <= MIN_ANSWER.max(max_bytes),
            "maxBytes={max_bytes}"
        );
        assert!(!result.to_string().contains("private-sentinel"));
    }
    let metadata = s.query(&id, 1, &json!({})).unwrap();
    assert!(metadata["events"][0].get("resultPreview").is_none());
}

#[test]
fn capture_duplicate_after_eviction_cannot_resurrect_completion() {
    let (mut s, id, source) = fixture();
    s.max_events = 1;
    s.ingest("main", packet(&source, 1, "a", "succeeded"));
    s.ingest("main", packet(&source, 2, "b", "started"));
    let before = s.sequence;
    s.ingest("main", packet(&source, 1, "a", "succeeded"));
    assert_eq!(s.sequence, before);
    assert_eq!(
        s.query(&id, 1, &json!({})).unwrap()["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn capture_reload_interrupts_old_source_and_follows_only_opt_in() {
    let (mut s, id, source) = fixture();
    let follow = s
        .start(
            1,
            "main",
            CaptureOptions {
                follow_pages: true,
                ..CaptureOptions::default()
            },
            &source,
        )
        .unwrap();
    s.ingest("main", packet(&source, 1, "pending", "started"));
    s.interrupt_window("main");
    assert_eq!(s.status(&id, 1).unwrap()["desired"], false);
    assert_eq!(s.status(&follow, 1).unwrap()["desired"], true);
    let fresh = s.source("main", json!({"windowId":"main","pageEpoch":"p2"}));
    s.follow_source("main", &fresh);
    s.ingest("main", packet(&source, 2, "pending", "succeeded"));
    s.ingest("main", packet(&fresh, 1, "new", "started"));
    let result = s.query(&follow, 1, &json!({})).unwrap();
    assert_eq!(result["events"].as_array().unwrap().len(), 2);
    assert!(
        result["pending"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["invocationId"] == "pending"
                && p["observationStatus"] == "observation_interrupted")
    );
}

#[test]
fn capture_stopped_session_does_not_observe_other_sessions_late_completion() {
    let (mut s, id, source) = fixture();
    let other = s
        .start(1, "main", CaptureOptions::default(), &source)
        .unwrap();
    s.ingest("main", packet(&source, 1, "slow", "started"));
    s.stop(&id, 1).unwrap();
    s.ingest("main", packet(&source, 2, "slow", "succeeded"));
    assert_eq!(
        s.query(&id, 1, &json!({})).unwrap()["pending"][0]["observationStatus"],
        "observation_interrupted"
    );
    assert!(
        s.query(&other, 1, &json!({})).unwrap()["pending"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn capture_monotonic_deadline_survives_follow_and_expires_pending() {
    use std::time::{Duration, Instant};
    let base = Instant::now();
    let mut s = Store {
        session_lifetime: Duration::from_millis(100),
        ..Store::default()
    };
    let source = s.source("main", json!({"windowId":"main","pageEpoch":"old"}));
    let id = s
        .start_at(
            1,
            "main",
            CaptureOptions {
                follow_pages: true,
                ..CaptureOptions::default()
            },
            &source,
            base,
        )
        .unwrap();
    s.ingest("main", packet(&source, 1, "slow", "started"));
    let deadline = s.sessions[&id].deadline;
    s.interrupt_window("main");
    let fresh = s.source("main", json!({"windowId":"main","pageEpoch":"new"}));
    s.follow_source("main", &fresh);
    assert_eq!(s.sessions[&id].deadline, deadline);
    s.expire_at(base + Duration::from_millis(101));
    assert_eq!(s.status(&id, 1).unwrap()["status"], "expired");
    assert!(!s.accepts_source("main", &fresh));
    assert_eq!(
        s.query(&id, 1, &json!({})).unwrap()["pending"][0]["observationStatus"],
        "observation_interrupted"
    );
}

#[test]
fn capture_preparation_cannot_restart_expired_lifetime_and_retention_releases_data() {
    use std::time::{Duration, Instant};
    let mut s = Store {
        session_lifetime: Duration::from_millis(5),
        retention: Duration::from_millis(10),
        ..Store::default()
    };
    let source = s.source("main", json!({"windowId":"main","pageEpoch":"p"}));
    assert_eq!(
        s.start_at(
            1,
            "main",
            CaptureOptions::default(),
            &source,
            Instant::now() - Duration::from_millis(10)
        )
        .unwrap_err()["code"],
        "capture_expired"
    );
    let id = s
        .start(1, "main", CaptureOptions::default(), &source)
        .unwrap();
    s.ingest("main", packet(&source, 1, "slow", "started"));
    s.stop(&id, 1).unwrap();
    let stopped = s.sessions[&id].stopped_at.unwrap();
    s.expire_at(stopped + Duration::from_millis(11));
    assert!(s.sessions.is_empty());
    assert!(s.events.is_empty());
    assert!(s.invocations.is_empty());
    assert_eq!(s.bytes, 0);
}

#[test]
fn a_stopped_session_frees_its_slot_and_stays_readable_for_a_while() {
    let (mut s, first, source) = fixture();
    let start = |s: &mut Store| s.start(1, "main", CaptureOptions::default(), &source);
    let mut last = first.clone();
    for _ in 0..MAX_ACTIVE + MAX_ENDED {
        s.stop(&last, 1).unwrap();
        last = start(&mut s).unwrap();
    }
    assert_eq!(s.status(&last, 1).unwrap()["status"], "active");
    let forgotten = s.query(&first, 1, &json!({})).unwrap_err();
    assert_eq!(forgotten["code"], "capture_not_found");
    assert!(s.sessions.len() <= MAX_ENDED + 2);

    let active: Vec<_> = (1..MAX_ACTIVE).map(|_| start(&mut s).unwrap()).collect();
    let full = start(&mut s).unwrap_err();
    assert_eq!(full["code"], "resource_exhausted");
    s.stop(&active[0], 1).unwrap();
    start(&mut s).unwrap();
    assert_eq!(s.status(&active[0], 1).unwrap()["status"], "stopped");
}

#[test]
fn an_event_over_the_byte_limit_is_cut_and_the_cursor_moves_on() {
    let (mut s, _, source) = fixture();
    s.preview_commands = vec!["business".into()];
    s.preview_paths = vec!["text".into()];
    let options = CaptureOptions {
        result_policy: "preview".into(),
        ..CaptureOptions::default()
    };
    let id = s.start(1, "main", options, &source).unwrap();
    let mut large = packet(&source, 1, "large", "succeeded");
    large["events"][0]["resultPreview"] = json!({"text": "x".repeat(1000)});
    s.ingest("main", large);
    s.ingest("main", packet(&source, 2, "small", "started"));

    // Goes on from each answer's cursor, as a client does.
    let read = |max_bytes: usize| {
        let mut args = json!({ "maxBytes": max_bytes });
        let (mut events, mut omitted) = (Vec::new(), 0);
        loop {
            let page = s.query(&id, 1, &args).unwrap();
            assert!(page.to_string().len() <= max_bytes.max(MIN_ANSWER));
            for event in page["events"].as_array().unwrap() {
                events.push(json!([event["invocationId"], event["truncated"] == true]));
            }
            omitted += page["omittedEvents"].as_u64().unwrap();
            if page["hasMore"] == false {
                return (json!(events), omitted);
            }
            assert_ne!(page["nextCursor"], args["cursor"]);
            args["cursor"] = page["nextCursor"].clone();
        }
    };
    let whole = json!([["large", false], ["small", false]]);
    assert_eq!(read(65536), (whole, 0));
    let without_content = json!([["large", true], ["small", false]]);
    assert_eq!(read(2048), (without_content.clone(), 0));
    assert_eq!(read(1024), (without_content, 0));
}

#[test]
fn the_smallest_answer_has_room_for_the_longest_names() {
    let (mut s, id, source) = fixture();
    s.max_events = 2;
    for (seq, phase) in [(1, "started"), (2, "started"), (3, "succeeded")] {
        let call = format!("{seq}{}", "i".repeat(127));
        let mut long = packet(&source, seq, &call, phase);
        long["events"][0]["command"] = "c".repeat(256).into();
        long["events"][0]["startup"] = json!(true);
        long["events"][0]["durationMs"] = json!(123_456.789_012_345_67);
        s.ingest("main", long);
    }
    // The longest frame: something expired, and the page has a problem.
    s.sessions.get_mut(&id).unwrap().problem =
        Some(WorkflowError::new("window_not_ready", "inspection", "why"));
    let mut cursor = json!(s.cursor(&id, 0));
    for status in ["cursor_expired", "ok"] {
        let args = json!({"cursor": cursor, "maxBytes": 1024});
        let answer = s.query(&id, 1, &args).unwrap();
        assert_eq!(answer["status"], status);
        assert_eq!(answer["reason"], "window_not_ready");
        assert_eq!(answer["omittedEvents"], 0, "{answer}");
        assert_eq!(answer["events"][0]["command"], "c".repeat(256));
        assert!(answer.to_string().len() <= MIN_ANSWER);
        cursor = answer["nextCursor"].clone();
    }
}

#[test]
fn pending_calls_are_listed_oldest_first_and_counted_when_cut() {
    let (mut s, id, source) = fixture();
    let ids: Vec<_> = (1..=30).map(|i| format!("call-{i}")).collect();
    for (i, id) in ids.iter().enumerate() {
        s.ingest("main", packet(&source, i as u64 + 1, id, "started"));
    }
    s.ingest("main", packet(&source, 31, "call-1", "succeeded"));
    let pending = |s: &Store, args: Value| {
        let result = s.query(&id, 1, &args).unwrap();
        assert_eq!(result["pendingCount"], 29);
        let pending = result["pending"].as_array().unwrap().iter();
        let ids: Vec<_> = pending.map(|p| p["invocationId"].clone()).collect();
        (ids, result["truncated"].clone())
    };
    assert_eq!(
        pending(&s, json!({})),
        (json!(ids[1..]).as_array().unwrap().clone(), json!(false))
    );
    let (some, truncated) = pending(&s, json!({"limit": 3, "phase": "failed"}));
    assert_eq!(json!(some), json!(ids[1..4]));
    assert_eq!(truncated, true);
}

#[test]
fn a_session_that_saw_nothing_can_be_read_after_its_end() {
    let (mut s, id, source) = fixture();
    s.stop(&id, 1).unwrap();
    s.start(1, "main", CaptureOptions::default(), &source)
        .unwrap();
    s.ingest("main", packet(&source, 1, "a", "started"));
    let result = s.query(&id, 1, &json!({})).unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(result["events"], json!([]));
    assert_eq!(result["pending"], json!([]));
    assert_eq!(result["hasMore"], false);
}

#[test]
fn what_is_kept_about_an_event_goes_when_the_event_does() {
    let (mut s, id, source) = fixture();
    s.max_events = 10;
    let mut sequence = 0;
    let mut send = |s: &mut Store, id: String, phase| {
        sequence += 1;
        s.ingest("main", packet(&source, sequence, &id, phase));
        assert!(s.events.len() <= 10);
        assert_eq!(s.bytes, s.events.iter().map(|e| e.bytes).sum::<usize>());
        assert_eq!(s.seen.len(), s.events.len());
        assert_eq!(s.invocation_seq.len(), s.invocations.len());
        for (first, call) in &s.invocations {
            let key = format!("{}:{}", call.source, call.id);
            assert_eq!(s.invocation_seq[&key], *first);
        }
    };
    send(&mut s, "slow".into(), "started");
    for i in 0..40 {
        send(&mut s, format!("call-{i}"), "started");
        send(&mut s, format!("call-{i}"), "succeeded");
    }
    // Its start is long gone, but it has not ended.
    let result = s.query(&id, 1, &json!({})).unwrap();
    assert_eq!(result["pendingCount"], 1);
    assert_eq!(result["pending"][0]["invocationId"], "slow");
    send(&mut s, "slow".into(), "succeeded");
    assert!(s.invocations.values().all(|call| call.id != "slow"));
    let result = s.query(&id, 1, &json!({})).unwrap();
    assert_eq!(result["pendingCount"], 0);
    assert_eq!(result["events"][9]["invocationId"], "slow");
}

#[test]
fn calls_from_before_the_page_was_ready_are_marked() {
    let (mut s, id, source) = fixture();
    let mut early = packet(&source, 1, "early", "started");
    early["events"][0]["startup"] = json!(true);
    s.ingest("main", early);
    s.ingest("main", packet(&source, 2, "late", "started"));
    let result = s.query(&id, 1, &json!({})).unwrap();
    assert_eq!(result["events"][0]["startup"], true);
    assert!(result["events"][1].get("startup").is_none());
}

#[test]
fn a_failed_return_to_a_new_page_is_shown_until_it_works() {
    let mut s = Store::default();
    let source = s.source("main", json!({"pageEpoch":"old"}));
    let options = CaptureOptions {
        follow_pages: true,
        ..CaptureOptions::default()
    };
    let id = s.start(1, "main", options, &source).unwrap();
    s.acknowledge_source(&source, None);
    assert!(!s.follow_wanted("main"));
    s.interrupt_window("main");
    assert!(s.follow_wanted("main"));
    let fresh = s.source("main", json!({"pageEpoch":"new"}));
    s.follow_source("main", &fresh);
    for (code, again) in [("outcome_unknown", true), ("observation_failed", false)] {
        let problem = WorkflowError::new(code, "inspection", "why");
        s.acknowledge_source(&fresh, Some(problem));
        let status = s.status(&id, 1).unwrap();
        assert_eq!(status["desired"], true);
        assert_eq!(status["applied"], false);
        assert_eq!(status["reason"], code);
        assert_eq!(status["message"], "why");
        assert_eq!(s.follow_wanted("main"), again, "{code}");
    }
    s.acknowledge_source(&fresh, None);
    let status = s.status(&id, 1).unwrap();
    assert_eq!(status["applied"], true);
    assert!(status.get("reason").is_none());
    assert!(!s.follow_wanted("main"));

    // The page after that one may be better, even if that one had no source.
    s.interrupt_window("main");
    let blocked = WorkflowError::new("window_closed", "inspection", "why");
    s.follow_problem("main", &blocked);
    assert!(!s.follow_wanted("main"));
    s.interrupt_window("main");
    assert!(s.follow_wanted("main"));
}

fn hook(applied: Value, reason: Value) -> Value {
    json!({"applied": applied, "reason": reason, "context": {"pageEpoch": "p"}})
}

#[test]
fn what_a_page_says_counts_only_for_that_page() {
    let mut s = Store::default();
    let old = s.source("main", json!({"pageEpoch": "p"}));
    let options = CaptureOptions {
        follow_pages: true,
        ..CaptureOptions::default()
    };
    let id = s.start(1, "main", options, &old).unwrap();
    s.interrupt_window("main");
    // Its answers arrive after it has gone.
    let says = |s: &mut Store, source: &str, hook: Value| {
        let nobody_knows = s.note_check(source, &hook).unwrap_err();
        assert_eq!(nobody_knows.reason.unwrap(), "page_changed");
    };
    s.acknowledge_source(&old, None);
    says(&mut s, &old, hook(json!(true), Value::Null));
    assert_eq!(s.status(&id, 1).unwrap()["applied"], false);
    assert!(s.follow_wanted("main"), "the new page has yet to be told");
    s.acknowledge_source(&old, Some(unobserved(&json!({"reason": "post_message"}))));
    assert!(s.status(&id, 1).unwrap().get("reason").is_none());
    assert!(s.follow_wanted("main"));

    let new = s.source("main", json!({"pageEpoch": "p2"}));
    s.follow_source("main", &new);
    s.acknowledge_source(&new, None);
    says(&mut s, &new, hook(json!(true), Value::Null));
    // The page after that one, which nobody has told to observe.
    let untold = json!({"applied": false, "context": null});
    says(&mut s, &new, untold.clone());
    assert_eq!(s.status(&id, 1).unwrap()["applied"], true);

    // What the last page missed says nothing about it, until telling it fails.
    // Nor do a session that has ended and one of another window, which keep
    // their reasons.
    let ended = s.start(1, "main", CaptureOptions::default(), &new).unwrap();
    let editor = s.source("editor", json!({"pageEpoch": "e"}));
    s.start(1, "editor", CaptureOptions::default(), &editor)
        .unwrap();
    for source in [&new, &editor] {
        s.acknowledge_source(
            source,
            Some(unobserved(&json!({"reason": "hook_bypassed"}))),
        );
    }
    s.stop(&ended, 1).unwrap();
    says(&mut s, &new, untold.clone());
    s.interrupt_window("main");
    says(&mut s, &new, untold.clone());
    s.follow_problem(
        "main",
        &WorkflowError::new("resource_busy", "acquiring", "why"),
    );
    assert!(!s.note_check(&new, &untold).unwrap());
    assert_eq!(s.status(&id, 1).unwrap()["reason"], "resource_busy");
}

#[test]
fn a_new_session_is_not_charged_for_what_an_ended_one_lost() {
    use std::time::{Duration, Instant};
    let (mut s, first, source) = fixture();
    let context = s.sources[&source].context.clone();
    let same = s.source("main", context.clone());
    assert_eq!(same, source, "a page has one source while a session runs");
    s.stop(&first, 1).unwrap();
    let next = s.source("main", context.clone());
    assert_ne!(next, source);
    let second = s
        .start(1, "main", CaptureOptions::default(), &next)
        .unwrap();
    let lost = |source: &str| json!({"sourceId": source, "droppedEvents": 102, "events": []});
    s.ingest("main", lost(&source));
    assert_eq!(s.status(&second, 1).unwrap()["droppedEvents"], 0);
    s.ingest("main", lost(&next));
    assert_eq!(s.status(&second, 1).unwrap()["droppedEvents"], 102);
    s.expire_at(Instant::now() + s.session_lifetime + Duration::from_secs(1));
    assert_ne!(s.source("main", context), next);
}

#[test]
fn a_check_that_fails_shows_in_the_session_until_one_succeeds() {
    let (mut s, id, source) = fixture_of(json!({"pageEpoch": "p"}));
    s.acknowledge_source(&source, None);
    let seen = |s: &Store| {
        let (status, answer) = (
            s.status(&id, 1).unwrap(),
            s.query(&id, 1, &json!({})).unwrap(),
        );
        assert_eq!(status["applied"], answer["applied"]);
        assert_eq!(status["reason"], answer["reason"]);
        assert_eq!(answer["desired"], true);
        json!([status["applied"], status["reason"]])
    };
    assert_eq!(seen(&s), json!([true, null]));
    let bypassed = hook(json!(false), json!("hook_bypassed"));
    assert!(!s.note_check(&source, &bypassed).unwrap());
    assert_eq!(seen(&s), json!([false, "hook_bypassed"]));
    // A busy page says nothing about its calls.
    let busy = hook(Value::Null, json!("self_test_timeout"));
    let unknown = s.note_check(&source, &busy).unwrap_err();
    assert_eq!(unknown.reason.unwrap(), "self_test_timeout");
    assert_eq!(seen(&s), json!([false, "hook_bypassed"]));
    let working = hook(json!(true), Value::Null);
    assert!(s.note_check(&source, &working).unwrap());
    assert_eq!(seen(&s), json!([true, null]));
}

#[test]
fn an_ended_session_misses_nothing_more() {
    let (mut s, first, source) = fixture();
    s.max_events = 2;
    let dropped = |s: &Store, id: &str| s.status(id, 1).unwrap()["droppedEvents"].clone();
    s.ingest("main", packet(&source, 1, "a", "started"));
    s.stop(&first, 1).unwrap();
    let second = s
        .start(1, "main", CaptureOptions::default(), &source)
        .unwrap();
    // The page has lost some, and one is too large.
    s.ingest(
        "main",
        json!({"sourceId": source, "droppedEvents": 3, "events": []}),
    );
    let mut large = packet(&source, 2, "large", "succeeded");
    large["events"][0]["resultPreview"] = "x".repeat(20_000).into();
    s.ingest("main", large);
    assert_eq!(dropped(&s, &first), 0);
    assert_eq!(dropped(&s, &second), 4);
    // The first session's only event has to go, then one of the second's.
    for (seq, lost) in [(3, 4), (4, 4), (5, 5)] {
        s.ingest("main", packet(&source, seq, &format!("id{seq}"), "started"));
        assert_eq!(dropped(&s, &second), lost, "after {seq}");
    }
    assert_eq!(dropped(&s, &first), 1);
}
