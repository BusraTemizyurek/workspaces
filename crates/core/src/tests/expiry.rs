use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::store::ExpiryRow;
use crate::types::{
    CreateWorkspace, LifecycleKind, LifecycleTrigger, MessageResult, WorkspaceListQuery,
    WorkspaceState,
};
use crate::ErrorKind;

const HOUR: i64 = 3_600_000;

async fn finish_turn(e: &Env) -> (String, String) {
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    let m = e
        .core
        .messages
        .send(&ctx(), "n", "w", "finish")
        .await
        .unwrap();
    e.core.messages.next(&ctx(), "n", "w", 0).await.unwrap();
    let grant = e
        .core
        .messages
        .finish_capability(&ctx(), "n", "w", &m.id)
        .await
        .unwrap();
    (m.id, grant.token)
}

#[tokio::test]
async fn graceful_finish_waits_for_saved_events_and_success_and_survives_restart() {
    let e = setup();
    let (id, token) = finish_turn(&e).await;
    e.core
        .messages
        .request_finish(&ctx(), "n", "w", &id, Some(&token))
        .await
        .unwrap();
    e.core
        .messages
        .request_finish(&ctx(), "n", "w", &id, Some(&token))
        .await
        .unwrap();
    assert!(e
        .core
        .workspaces
        .sweep_expired(&ctx())
        .await
        .unwrap()
        .terminated
        .is_empty());
    assert!(e.rt.destroyed.lock().unwrap().is_empty());
    // An accepted intent is durable even after its bearer capability expires.
    e.clock.advance(HOUR + 1);
    e.core
        .messages
        .append_events(
            &ctx(),
            "n",
            "w",
            &[json!({"type": "assistant.message", "data": {"content": "saved"}}).to_string()],
        )
        .await
        .unwrap();
    let result = MessageResult::Answer {
        answer: "saved answer".into(),
    };
    e.core
        .messages
        .complete(&ctx(), "n", "w", &id, &result)
        .await
        .unwrap();
    assert!(e
        .core
        .messages
        .request_finish(&ctx(), "n", "w", &id, Some(&token))
        .await
        .is_err());
    // Rebuild core over the same store, including the durable expiry intent.
    let restarted = create_core(CoreDeps {
        store: e.store.clone(),
        now: e.clock.clock(),
        namespaces: vec![ns("n")],
        runtime_for: Some(runtime_for(e.rt.clone())),
        ..Default::default()
    });
    restarted
        .messages
        .complete(&ctx(), "n", "w", &id, &result)
        .await
        .unwrap();
    assert_eq!(
        restarted
            .workspaces
            .sweep_expired(&ctx())
            .await
            .unwrap()
            .terminated
            .len(),
        1
    );
    let m = restarted
        .messages
        .list(&ctx(), "n", "w")
        .await
        .unwrap()
        .items
        .remove(0);
    assert_eq!(m.answer.as_deref(), Some("saved answer"));
    let log = restarted
        .messages
        .session(&ctx(), "n", "w", 0.0)
        .await
        .unwrap();
    assert!(log.lines.iter().any(|line| line.contains("saved")));
}

#[tokio::test]
async fn sweep_recovers_a_saved_result_before_its_activity_update() {
    let e = setup();
    let (id, token) = finish_turn(&e).await;
    e.core
        .messages
        .request_finish(&ctx(), "n", "w", &id, Some(&token))
        .await
        .unwrap();
    // Simulate a crash after the message batch commits but before touch_result.
    let stored = e.store.get_message("n", "w", &id).await.unwrap().unwrap();
    let mut m = stored.value;
    m.status = crate::types::MessageStatus::Done;
    m.answer = Some("already durable".into());
    m.finished_at = m.started_at.clone();
    assert!(e
        .store
        .update_message("n", "w", &m, &stored.etag)
        .await
        .unwrap());
    assert_eq!(
        e.core
            .workspaces
            .sweep_expired(&ctx())
            .await
            .unwrap()
            .terminated
            .len(),
        1
    );
    assert_eq!(
        e.store
            .get_message("n", "w", &id)
            .await
            .unwrap()
            .unwrap()
            .value
            .answer
            .as_deref(),
        Some("already durable")
    );
}

#[tokio::test]
async fn forced_teardown_of_a_requested_finish_still_retries_after_failure() {
    let e = setup();
    let (id, token) = finish_turn(&e).await;
    e.core
        .messages
        .request_finish(&ctx(), "n", "w", &id, Some(&token))
        .await
        .unwrap();
    *e.rt.fail_destroy.lock().unwrap() = Some("unavailable".into());
    assert!(e.core.workspaces.terminate(&ctx(), "n", "w").await.is_err());
    *e.rt.fail_destroy.lock().unwrap() = None;
    e.clock.advance(5 * 60_000);
    assert_eq!(
        e.core
            .workspaces
            .sweep_expired(&ctx())
            .await
            .unwrap()
            .terminated
            .len(),
        1
    );
}

#[tokio::test]
async fn finish_capability_is_scoped_rotated_and_expires() {
    let e = setup();
    let (id, old) = finish_turn(&e).await;
    let token = e
        .core
        .messages
        .finish_capability(&ctx(), "n", "w", &id)
        .await
        .unwrap()
        .token;
    assert_ne!(token, old);
    for (ns, key, message, bearer) in [
        ("n", "w", id.as_str(), old.as_str()),
        ("other", "w", id.as_str(), token.as_str()),
        ("n", "other", id.as_str(), token.as_str()),
        ("n", "w", "other-turn", token.as_str()),
    ] {
        assert_eq!(
            e.core
                .messages
                .request_finish(&ctx(), ns, key, message, Some(bearer))
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Unauthorized
        );
    }
    assert_eq!(
        e.core
            .messages
            .authorize(&ctx(), "n", "w", Some(&token))
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unauthorized
    );
    let stored = e.store.get_workspace("n", "w").await.unwrap().unwrap();
    assert!(!serde_json::to_string(&stored.value)
        .unwrap()
        .contains(&token));
    assert!(serde_json::to_value(stored.value.wire())
        .unwrap()
        .get("finish")
        .is_none());
    e.clock.advance(HOUR);
    assert_eq!(
        e.core
            .messages
            .request_finish(&ctx(), "n", "w", &id, Some(&token))
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unauthorized
    );
}

#[tokio::test]
async fn failed_and_lost_turns_cancel_finish_requests() {
    for lost in [false, true] {
        let e = setup();
        let (id, token) = finish_turn(&e).await;
        e.core
            .messages
            .request_finish(&ctx(), "n", "w", &id, Some(&token))
            .await
            .unwrap();
        if lost {
            e.clock.advance(180_000);
            assert_eq!(
                e.core
                    .messages
                    .sweep_lost(&ctx(), &["n".into()])
                    .await
                    .unwrap(),
                1
            );
        } else {
            e.core
                .messages
                .complete(
                    &ctx(),
                    "n",
                    "w",
                    &id,
                    &MessageResult::Error {
                        error: "failed".into(),
                    },
                )
                .await
                .unwrap();
        }
        assert!(e
            .core
            .workspaces
            .sweep_expired(&ctx())
            .await
            .unwrap()
            .terminated
            .is_empty());
        assert!(e
            .store
            .get_workspace("n", "w")
            .await
            .unwrap()
            .unwrap()
            .value
            .finish
            .is_none());
        assert!(e
            .core
            .messages
            .request_finish(&ctx(), "n", "w", &id, Some(&token))
            .await
            .is_err());
        assert_eq!(
            e.core.workspaces.get(&ctx(), "n", "w").await.unwrap().state,
            WorkspaceState::Ready
        );
    }
}

#[tokio::test]
async fn new_work_cancels_finish_even_when_no_queue_remains_at_completion() {
    let e = setup();
    let (id, token) = finish_turn(&e).await;
    e.core
        .messages
        .request_finish(&ctx(), "n", "w", &id, Some(&token))
        .await
        .unwrap();
    let later = e
        .core
        .messages
        .send(&ctx(), "n", "w", "new work")
        .await
        .unwrap();
    // Model another worker cancelling the new message before this turn ends.
    crate::messages::cancel_message(&e.store, &e.clock.clock(), "n", "w", &later.id)
        .await
        .unwrap();
    assert!(e
        .core
        .messages
        .request_finish(&ctx(), "n", "w", &id, Some(&token))
        .await
        .is_err());
    e.core
        .messages
        .complete(
            &ctx(),
            "n",
            "w",
            &id,
            &MessageResult::Answer {
                answer: "ok".into(),
            },
        )
        .await
        .unwrap();
    assert!(e
        .core
        .workspaces
        .sweep_expired(&ctx())
        .await
        .unwrap()
        .terminated
        .is_empty());
    // The later turn cannot reuse the previous capability, either.
    e.core
        .messages
        .send(&ctx(), "n", "w", "another")
        .await
        .unwrap();
    let next = e
        .core
        .messages
        .next(&ctx(), "n", "w", 0)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(next.id, id);
    assert!(e
        .core
        .messages
        .request_finish(&ctx(), "n", "w", &next.id, Some(&token))
        .await
        .is_err());
}

#[tokio::test]
async fn finish_cannot_be_requested_while_work_is_queued() {
    let e = setup();
    let (id, _) = finish_turn(&e).await;
    e.core
        .messages
        .send(&ctx(), "n", "w", "pending")
        .await
        .unwrap();
    let token = e
        .core
        .messages
        .finish_capability(&ctx(), "n", "w", &id)
        .await
        .unwrap()
        .token;
    assert_eq!(
        e.core
            .messages
            .request_finish(&ctx(), "n", "w", &id, Some(&token))
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
}

struct Env {
    core: Core,
    store: Store,
    backend: Arc<ws_store::MemoryStore>,
    rt: Arc<Flaky>,
    rec: Arc<Recorder>,
    clock: ManualClock,
}

fn setup() -> Env {
    let clock = ManualClock::at("2026-01-01T00:00:00Z");
    let rt = Flaky::new();
    let rec = Arc::new(Recorder::default());
    let backend = Arc::new(ws_store::memory_store());
    let store = Store::new(backend.clone(), Arc::new(ws_store::memory_transcripts()));
    let mut n = ns("n");
    n.default_ttl = "PT1H".into();
    let core = create_core(CoreDeps {
        store: store.clone(),
        now: clock.clock(),
        namespaces: vec![n],
        runtime_for: Some(runtime_for(rt.clone())),
        observer: Some(rec.clone()),
        ..Default::default()
    });
    Env {
        core,
        store,
        backend,
        rt,
        rec,
        clock,
    }
}

fn row(key: &str, at: &str) -> ExpiryRow {
    ExpiryRow {
        key: key.into(),
        expires_at: at.into(),
    }
}

#[tokio::test]
async fn terminates_expired_and_keeps_rest() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "old", Default::default())
        .await
        .unwrap();
    e.core
        .workspaces
        .create(
            &ctx(),
            "n",
            "long",
            CreateWorkspace {
                ttl: Some("PT3H".into()),
                labels: None,
                instructions: None,
            },
        )
        .await
        .unwrap();
    e.clock.advance(HOUR);
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert_eq!(r.terminated.len(), 1);
    assert_eq!(
        (
            r.terminated[0].namespace.as_str(),
            r.terminated[0].key.as_str(),
            r.terminated[0].expires_at.as_str()
        ),
        ("n", "old", "2026-01-01T01:00:00.000Z")
    );
    assert_eq!((r.skipped, r.failed), (0, 0));
    assert_eq!(e.rt.destroyed.lock().unwrap().len(), 1);
    let old = e.core.workspaces.get(&ctx(), "n", "old").await.unwrap();
    assert_eq!(
        (old.state, old.expires_at.as_str()),
        (WorkspaceState::Terminated, "2026-01-31T01:00:00.000Z")
    );
    assert!(e.core.workspaces.get(&ctx(), "n", "long").await.is_ok());
    assert_eq!(e.store.count_workspaces("n").await.unwrap(), 2.0);
    let last = e.rec.events.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (last.kind, last.trigger, last.ok),
        (LifecycleKind::Terminate, LifecycleTrigger::Expiry, true)
    );
}

#[tokio::test]
async fn retention_removes_terminated_record() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    e.core.workspaces.terminate(&ctx(), "n", "w").await.unwrap();
    e.clock.advance(29 * 24 * HOUR);
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert!(r.removed.is_empty());
    assert!(e.core.workspaces.get(&ctx(), "n", "w").await.is_ok());
    e.clock.advance(24 * HOUR);
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert_eq!((r.removed.len(), r.terminated.len()), (1, 0));
    assert!(e.core.workspaces.get(&ctx(), "n", "w").await.is_err());
    assert!(e.store.list_messages("n", "w").await.unwrap().is_empty());
    assert!(e.store.list_lifecycle("n", "w").await.unwrap().is_empty());
    assert_eq!(e.store.count_workspaces("n").await.unwrap(), 0.0);
    assert!(e
        .store
        .expired("n", "2028-01-01T00:00:00.000Z", 10)
        .await
        .unwrap()
        .is_empty());
    let last = e.rec.events.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (last.kind, last.trigger),
        (LifecycleKind::Delete, LifecycleTrigger::Retention)
    );
}

#[tokio::test]
async fn extends_expiry_on_activity() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.clock.advance(HOUR / 2);
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    let m = e
        .core
        .messages
        .next(&ctx(), "n", "w", 0)
        .await
        .unwrap()
        .unwrap();
    e.core
        .messages
        .complete(
            &ctx(),
            "n",
            "w",
            &m.id,
            &MessageResult::Answer {
                answer: "ok".into(),
            },
        )
        .await
        .unwrap();
    e.clock.advance(HOUR / 2);
    assert!(e
        .core
        .workspaces
        .sweep_expired(&ctx())
        .await
        .unwrap()
        .terminated
        .is_empty());
    e.clock.advance(HOUR / 2);
    assert_eq!(
        e.core
            .workspaces
            .sweep_expired(&ctx())
            .await
            .unwrap()
            .terminated
            .len(),
        1
    );
}

#[tokio::test]
async fn skips_busy_workspace() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    e.clock.advance(2 * HOUR);
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert!(r.terminated.is_empty());
    assert_eq!(r.skipped, 1);
    e.core.messages.next(&ctx(), "n", "w", 0).await.unwrap();
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert!(r.terminated.is_empty());
    assert_eq!(r.skipped, 1);
    assert!(e.core.workspaces.get(&ctx(), "n", "w").await.is_ok());
}

#[tokio::test]
async fn overlapping_calls_share_one_pass() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.clock.advance(HOUR);
    let hold = e.rt.gate.write().await;
    let (c1, c2) = (e.core.workspaces.clone(), e.core.workspaces.clone());
    let first = tokio::spawn(async move { c1.sweep_expired(&ctx()).await });
    tokio::task::yield_now().await;
    let second = tokio::spawn(async move { c2.sweep_expired(&ctx()).await });
    tokio::task::yield_now().await;
    drop(hold);
    let (a, b) = (
        first.await.unwrap().unwrap(),
        second.await.unwrap().unwrap(),
    );
    assert_eq!(a, b);
    assert_eq!(e.rt.destroyed.lock().unwrap().len(), 1);
    assert!(e
        .core
        .workspaces
        .sweep_expired(&ctx())
        .await
        .unwrap()
        .terminated
        .is_empty());
}

#[tokio::test]
async fn keeps_record_when_destroy_fails_and_retries() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.clock.advance(HOUR);
    *e.rt.fail_destroy.lock().unwrap() = Some("boom".into());
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert!(r.terminated.is_empty());
    assert_eq!(r.failed, 1);
    assert_eq!(
        e.core.workspaces.get(&ctx(), "n", "w").await.unwrap().state,
        WorkspaceState::Terminating
    );
    let last = e.rec.events.lock().unwrap().last().cloned().unwrap();
    assert_eq!((last.kind, last.ok), (LifecycleKind::Terminate, false));
    *e.rt.fail_destroy.lock().unwrap() = None;
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert_eq!((r.terminated.len(), r.skipped), (0, 1));
    e.clock.advance(5 * 60_000);
    assert_eq!(
        e.core
            .workspaces
            .sweep_expired(&ctx())
            .await
            .unwrap()
            .terminated
            .len(),
        1
    );
}

#[tokio::test]
async fn expiry_index_follows_writes() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    assert_eq!(
        e.store
            .expired("n", "2026-01-01T01:00:00.000Z", 10)
            .await
            .unwrap(),
        vec![row("w", "2026-01-01T01:00:00.000Z")]
    );
    e.clock.advance(HOUR / 2);
    e.core.messages.send(&ctx(), "n", "w", "hi").await.unwrap();
    assert!(e
        .store
        .expired("n", "2026-01-01T01:00:00.000Z", 10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        e.store
            .expired("n", "2026-01-01T02:00:00.000Z", 10)
            .await
            .unwrap(),
        vec![row("w", "2026-01-01T01:30:00.000Z")]
    );
    e.core.workspaces.terminate(&ctx(), "n", "w").await.unwrap();
    assert_eq!(
        e.store
            .expired("n", "2027-01-01T00:00:00.000Z", 10)
            .await
            .unwrap(),
        vec![row("w", "2026-01-31T00:30:00.000Z")]
    );
    let l = e
        .core
        .workspaces
        .list(
            &ctx(),
            "n",
            WorkspaceListQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(l.items.len(), 1);
}

#[tokio::test]
async fn expiry_index_backfilled_once() {
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    let r = row("w", "2026-01-01T01:00:00.000Z");
    e.store.drop_expiry("n", &r).await.unwrap();
    assert!(e
        .store
        .expired("n", "2027-01-01T00:00:00.000Z", 10)
        .await
        .unwrap()
        .is_empty());
    e.store.backfill_expiry("n").await.unwrap();
    e.store.backfill_expiry("n").await.unwrap();
    assert_eq!(
        e.store
            .expired("n", "2027-01-01T00:00:00.000Z", 10)
            .await
            .unwrap(),
        vec![r]
    );
}

#[tokio::test]
async fn sweep_drops_stale_rows() {
    use ws_store::{Backend, Op};
    let e = setup();
    e.core
        .workspaces
        .create(&ctx(), "n", "w", Default::default())
        .await
        .unwrap();
    e.backend
        .batch(vec![Op::put(
            "workspaces/n",
            "~exp/2026-01-01T00:30:00.000Z/w",
            json!({ "key": "w", "expiresAt": "2026-01-01T00:30:00.000Z" }),
            None,
        )])
        .await
        .unwrap();
    e.clock.advance(HOUR * 3 / 4);
    let r = e.core.workspaces.sweep_expired(&ctx()).await.unwrap();
    assert_eq!((r.terminated.len(), r.skipped, r.failed), (0, 0, 0));
    assert!(e.core.workspaces.get(&ctx(), "n", "w").await.is_ok());
    assert_eq!(
        e.store
            .expired("n", "2027-01-01T00:00:00.000Z", 10)
            .await
            .unwrap(),
        vec![row("w", "2026-01-01T01:00:00.000Z")]
    );
}
