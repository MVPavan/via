//! Ownership O2 through the Engine over a real Store (ownership §3.5,
//! §3.6, §5.4, §6.2): a late revision's notice, a repeated revision, an
//! ack racing a revision, an ack on a closed root, and closed-session churn
//! under one root.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use via_adapters::VendorTerminalStatus::Completed;
use via_store::{CloseMode, Node, RootClosure, RootId, TreeOpIntent, TreeOpKind};

use super::{
    HANDLE, child, close, dispatch_closing, end_turn_one, end_unknown, late_terminal, open,
    revised_events, run, turn,
};
use crate::engine::Engine;
use crate::{ApiError, SessionId};

const ROOT_HANDLE: &str = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";

async fn open_root(engine: &Engine, max_children: u32) -> String {
    let raw = json!({"handle":ROOT_HANDLE,"limits":{"max_children":max_children}});
    let params = serde_json::from_value(raw.clone()).unwrap();
    let receipt = engine.root_open(params, &raw.to_string()).await.unwrap();
    receipt["root_id"].as_str().unwrap().to_owned()
}

/// A child of `root` with turn 1 queued; nothing dispatches it.
async fn spawn_child(engine: &Engine, root: &str) -> SessionId {
    let raw = json!({"harness":"fake","model":"fake","prompt":"p","handle":HANDLE,
        "parent":root,"parent_handle":ROOT_HANDLE});
    let params = serde_json::from_value(raw.clone()).unwrap();
    let receipt = engine.spawn(params, &raw.to_string()).await.unwrap();
    receipt.enqueued.unwrap().0
}

/// Closes `session`, whose queued turn its dispatcher cancels.
async fn close_child(engine: &Engine, session: &SessionId) {
    let (closed, ()) = tokio::join!(
        close(engine, session, None),
        dispatch_closing(engine, session)
    );
    assert_eq!(closed.unwrap()["state"], "closed");
}

/// A child of `root` whose turn 1 ended `unknown` with no retained terminal.
async fn unknown_child(engine: &Engine, root: &str) -> SessionId {
    let session = spawn_child(engine, root).await;
    end_turn_one(engine, &session, None).await;
    end_unknown(engine, (&session, 1), (Value::Null, None), json!({})).await;
    session
}

async fn mailbox(engine: &Engine, root: &str, after: Option<u64>) -> Value {
    let mut raw = json!({"parent":root,"limit":1000});
    if let Some(after) = after {
        raw["after"] = json!(after);
    }
    engine
        .mailbox(serde_json::from_value(raw).unwrap())
        .await
        .unwrap()
}

async fn ack(engine: &Engine, root: &str, through: u64) -> Result<Value, ApiError> {
    let params = json!({"parent":root,"handle":ROOT_HANDLE,"through":through});
    engine
        .mailbox_ack(serde_json::from_value(params).unwrap())
        .await
}

/// The page's notices as `(seq, turn, state, revision)`.
fn notices(page: &Value) -> Vec<(u64, String, String, u64)> {
    page["notices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|notice| {
            (
                notice["seq"].as_u64().unwrap(),
                notice["turn"].as_str().unwrap().to_owned(),
                notice["state"].as_str().unwrap().to_owned(),
                notice["revision"].as_u64().unwrap(),
            )
        })
        .collect()
}

/// Roadmap O2: a late revision appends its own notice, `revision: 1`, even
/// after the `unknown` notice was acknowledged; a repeated revision attempt
/// commits nothing, neither a second `turn.revised` nor a notice.
#[test]
fn a_late_revision_appends_its_notice_after_the_unknown_one_was_acked() {
    let Some(root_dir) =
        child("ownership::a_late_revision_appends_its_notice_after_the_unknown_one_was_acked")
    else {
        return;
    };
    run(async {
        let engine = open(&root_dir);
        let root = open_root(&engine, 4).await;
        let session = unknown_child(&engine, &root).await;
        let address = format!("{session}/1");
        let page = mailbox(&engine, &root, None).await;
        assert_eq!(
            notices(&page),
            [(1, address.clone(), "unknown".to_owned(), 0)],
            "{page}"
        );
        assert_eq!(ack(&engine, &root, 1).await.unwrap()["pending"], 0);
        engine
            .revise(&session, turn(1), &late_terminal(Completed, "late"))
            .await;
        let page = mailbox(&engine, &root, None).await;
        assert_eq!(
            notices(&page),
            [(2, address.clone(), "completed".to_owned(), 1)],
            "{page}"
        );
        engine
            .revise(&session, turn(1), &late_terminal(Completed, "again"))
            .await;
        let page = mailbox(&engine, &root, Some(0)).await;
        assert_eq!(page["head"], 2, "{page}");
        assert_eq!(notices(&page).len(), 2, "{page}");
        assert_eq!(revised_events(&engine, &session).await.len(), 1);
        assert!(!engine.store_failed());
    });
}

/// Roadmap O2: an ack racing a revision never skips the revision's notice.
/// The ack names the head its caller read before the revision; the Store
/// serializes the two commits, so each order is forced in turn: the ack
/// first, then the revision first. Either way the revision's notice lands
/// after the acknowledged head and stays pending.
#[test]
fn an_ack_racing_a_revision_never_skips_its_notice() {
    let Some(root_dir) = child("ownership::an_ack_racing_a_revision_never_skips_its_notice") else {
        return;
    };
    run(async {
        let engine = open(&root_dir);
        let root = open_root(&engine, 8).await;
        for ack_first in [true, false] {
            let session = unknown_child(&engine, &root).await;
            let read = mailbox(&engine, &root, None).await;
            let head = read["head"].as_u64().unwrap();
            let late = late_terminal(Completed, "late");
            let acked = if ack_first {
                let acked = ack(&engine, &root, head).await;
                engine.revise(&session, turn(1), &late).await;
                acked
            } else {
                engine.revise(&session, turn(1), &late).await;
                ack(&engine, &root, head).await
            };
            let acked = acked.unwrap();
            assert_eq!(acked["acked_through"], head);
            let pending = u64::from(!ack_first);
            assert_eq!(acked["pending"], pending, "ack first: {ack_first}: {acked}");
            let pending = mailbox(&engine, &root, None).await;
            let address = format!("{session}/1");
            assert_eq!(
                notices(&pending),
                [(head + 1, address, "completed".to_owned(), 1)],
                "ack first: {ack_first}: {pending}"
            );
            ack(&engine, &root, head + 1).await.unwrap();
        }
        assert!(!engine.store_failed());
    });
}

/// Roadmap O2: the ack works on a closed parent. The root is closed in the
/// Store as its close operation will (O4); its mailbox stays readable and
/// acknowledgeable.
#[test]
fn an_ack_works_on_a_closed_root() {
    let Some(root_dir) = child("ownership::an_ack_works_on_a_closed_root") else {
        return;
    };
    run(async {
        let engine = open(&root_dir);
        let root = open_root(&engine, 2).await;
        let session = spawn_child(&engine, &root).await;
        close_child(&engine, &session).await;
        let root_id = RootId::try_from(root.as_str()).unwrap();
        let now = 1_700_000_000_000;
        let op = engine
            .store
            .commit_tree_op(TreeOpIntent {
                node: Node::Root(root_id.clone()),
                kind: TreeOpKind::Close(CloseMode::Graceful),
                key: None,
                deadline_ms: now + 60_000,
                created_ms: now,
            })
            .await
            .unwrap();
        engine
            .store
            .commit_root_closed(RootClosure {
                op: op.id,
                close_result: json!({"root_id":root,"state":"closed"}),
                result: json!({"state":"closed"}),
                done_ms: now + 1,
            })
            .await
            .unwrap();
        let page = mailbox(&engine, &root, None).await;
        assert_eq!(
            notices(&page),
            [(1, format!("{session}/1"), "cancelled".to_owned(), 0)],
            "{page}"
        );
        let acked = ack(&engine, &root, 1).await.unwrap();
        assert_eq!(
            (&acked["acked_through"], &acked["pending"]),
            (&json!(1), &json!(0))
        );
    });
}

/// Roadmap O2, closed-session churn: 1,000 children spawned and closed one
/// after another under one root (fan-out 2), each close freeing its place.
/// `list` with `root` pages all of them, and the root's `status` counts
/// only what is open (the counts' bounded plans are the Store's
/// `tree_sql` index checks).
#[test]
fn a_thousand_closed_children_page_and_count_bounded() {
    let Some(root_dir) = child("ownership::a_thousand_closed_children_page_and_count_bounded")
    else {
        return;
    };
    run(async {
        let engine = open(&root_dir);
        let root = open_root(&engine, 2).await;
        let started = Instant::now();
        for _ in 0..1000 {
            let session = spawn_child(&engine, &root).await;
            close_child(&engine, &session).await;
        }
        let churn = started.elapsed();
        let mut cursor: Option<String> = None;
        let mut listed = 0;
        loop {
            let mut raw = json!({"root":root,"limit":100});
            if let Some(cursor) = &cursor {
                raw["cursor"] = json!(cursor);
            }
            let page = engine
                .list(serde_json::from_value(raw).unwrap())
                .await
                .unwrap();
            for session in page["sessions"].as_array().unwrap() {
                assert_eq!(
                    (&session["parent"], &session["depth"], &session["state"]),
                    (&json!(root), &json!(1), &json!("closed")),
                    "{session}"
                );
                listed += 1;
            }
            match page["next_cursor"].as_str() {
                Some(next) => cursor = Some(next.to_owned()),
                None => break,
            }
        }
        assert_eq!(listed, 1000);
        let status = engine
            .status(serde_json::from_value(json!({"root":root})).unwrap())
            .await
            .unwrap();
        assert_eq!(status["children"], json!({"open":0,"active":0}), "{status}");
        assert_eq!(
            status["tree"],
            json!({"open_sessions":0,"queued_turns":0,"running_turns":0}),
            "{status}"
        );
        assert_eq!(
            status["mailbox"],
            json!({"head":1000,"acked_through":0}),
            "{status}"
        );
        assert!(churn < Duration::from_secs(60), "churn took {churn:?}");
    });
}

/// Ownership §3.5 long-poll (C1 §3.16), §2 check order, with the failpoint
/// controller: each latency case starts its change only after the poll
/// acknowledged `core.mailbox.registered` (its first read found nothing
/// and it is about to wait), and measures from the change's durable
/// commit. The prompt bound is far below the 5 s recheck, so the recheck
/// cannot mask a broken wake.
#[cfg(feature = "test-failpoints")]
mod long_poll {
    use std::future::Future;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::time::Instant;
    use via_store::SubmissionRecord;

    use super::super::wake::counted;
    use super::super::{FAILPOINT_TOKEN, child, end_turn_one, end_unknown, open, run, turn};
    use super::{ROOT_HANDLE, open_root, spawn_child};
    use crate::api::{Event, EventBody, rfc3339};
    use crate::engine::Engine;
    use crate::{ApiError, SessionId};

    const REGISTERED: &str = "core.mailbox.registered";
    /// Test builds: Store's writer thread hits this before each read it
    /// serves; armed with `pause`, it holds that read, and so every Store
    /// request, until released.
    const READ: &str = "store.read.delay_ms";
    /// Real time a [`Still`] or a marker wait lasts at most: a liveness
    /// cap for a stuck test, never part of what a test measures.
    const CAP: Duration = Duration::from_secs(10);

    /// Runs `body` on a current-thread runtime whose clock starts paused:
    /// the clock moves only when the runtime is idle, and then only to the
    /// next timer, unless a [`Still`] holds it.
    fn paused<T>(body: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(body)
    }

    /// Keeps the paused clock from moving. Store answers on its own thread,
    /// which the runtime cannot see: waiting for a reply looks idle, and an
    /// idle paused runtime advances to the next timer, here the long-poll's
    /// deadline. Tokio does not auto-advance while a blocking task runs
    /// (`tokio::time::pause`, "Preventing auto-advance"), so one runs until
    /// [`Still::release`], or for [`CAP`] at most.
    struct Still {
        stop: mpsc::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Still {
        fn hold() -> Self {
            let (stop, stopped) = mpsc::channel::<()>();
            let task = tokio::task::spawn_blocking(move || {
                let _ = stopped.recv_timeout(CAP);
            });
            Self { stop, task }
        }

        /// Lets the clock advance again once the runtime is idle.
        async fn release(self) {
            drop(self.stop);
            self.task.await.unwrap();
        }
    }

    /// Waits for the failpoint marker `name`; a blocking wait, so the
    /// paused clock stays where it is meanwhile.
    async fn marker(dir: &Path, name: String) {
        let path = dir.join(name);
        tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            while !path.exists() {
                assert!(started.elapsed() < CAP, "{path:?} never came");
                std::thread::sleep(Duration::from_millis(1));
            }
        })
        .await
        .unwrap();
    }

    /// The long-poll has made its first read, found nothing and is about
    /// to wait (`core.mailbox.registered`, counted).
    async fn registered(dir: &Path) {
        marker(dir, format!("{REGISTERED}.1.refused")).await;
    }

    /// Arms Store's next read, the `read`th it serves, to hold until
    /// [`unhold`]; returns once Store holds it. Engine tests start no
    /// task of their own, so it is the long-poll's read.
    async fn held(dir: &Path, read: u64, trigger: impl Future<Output = ()>) {
        let command = json!({"token":FAILPOINT_TOKEN,"occurrence":read,"action":"pause"});
        std::fs::write(dir.join(format!("{READ}.json")), command.to_string()).unwrap();
        trigger.await;
        marker(dir, format!("{READ}.{read}.ack")).await;
    }

    fn unhold(dir: &Path, read: u64) {
        std::fs::write(dir.join(format!("{READ}.{read}.release")), b"").unwrap();
    }

    /// Starts `mailbox` with `params` on its own task; the reply and the
    /// clock reading when it came.
    fn poller(
        engine: &Arc<Engine>,
        params: Value,
    ) -> tokio::task::JoinHandle<(Result<Value, ApiError>, Instant)> {
        let engine = Arc::clone(engine);
        tokio::spawn(async move {
            let reply = engine
                .mailbox(serde_json::from_value(params).unwrap())
                .await;
            (reply, Instant::now())
        })
    }

    /// Commits `session`'s turn 1 `turn.submitted` at seq 2 directly: a
    /// commit that writes no notice, with no Store read.
    async fn submit(engine: &Engine, session: &SessionId) {
        let event = Event {
            seq: 2,
            session_id: session,
            turn: Some(1),
            late: false,
            at: &rfc3339(std::time::SystemTime::now()),
            body: EventBody::TurnSubmitted { attempt: 1 },
        }
        .to_value()
        .unwrap();
        engine
            .store
            .commit_submission(SubmissionRecord {
                session_id: session.clone(),
                turn: turn(1),
                event,
            })
            .await
            .unwrap();
    }

    /// The empty page at the root's start.
    fn empty(root: &str) -> Value {
        json!({"parent":root,"notices":[],"next_after":0,"head":0,"acked_through":0,"more":false})
    }

    /// A tick of the paused clock: a timer fires at its first whole
    /// millisecond at or after its deadline.
    const TICK: Duration = Duration::from_millis(1);

    /// A pending long-poll returns as soon as a child's terminal and its
    /// notice commit. The clock is held still throughout, so no timer, not
    /// the 5 s recheck nor the deadline, can end the poll: only the commit
    /// notification can. Without it the poll waits until the hold's cap
    /// lapses and then ends at a timer, at least 5 s later on the clock.
    #[test]
    fn a_mailbox_long_poll_returns_as_soon_as_a_notice_commits() {
        let Some(root_dir) =
            child("ownership::long_poll::a_mailbox_long_poll_returns_as_soon_as_a_notice_commits")
        else {
            return;
        };
        let points = counted(&root_dir, &[REGISTERED]);
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let root = open_root(&engine, 4).await;
            let session = spawn_child(&engine, &root).await;
            end_turn_one(&engine, &session, None).await;
            let polling = poller(&engine, json!({"parent":root,"wait_ms":20_000}));
            registered(&points).await;
            end_unknown(&engine, (&session, 1), (Value::Null, None), json!({})).await;
            let committed = Instant::now();
            let (page, at) = polling.await.unwrap();
            still.release().await;
            let page = page.unwrap();
            assert_eq!(
                at - committed,
                Duration::ZERO,
                "the poll ended at a timer, not at the commit: {page}"
            );
            assert_eq!(page["notices"][0]["turn"], format!("{session}/1"), "{page}");
            assert_eq!((&page["head"], &page["next_after"]), (&json!(1), &json!(1)));
        });
    }

    /// A long-poll that finds nothing by `wait_ms` returns the empty page
    /// at its bound, not before it and not at the recheck. The clock is
    /// held still until the poll is waiting, so its first read costs no
    /// clock time; then the next timer it can advance to is the bound.
    #[test]
    fn a_mailbox_long_poll_ends_at_its_bound_with_the_empty_page() {
        let Some(root_dir) = child(
            "ownership::long_poll::a_mailbox_long_poll_ends_at_its_bound_with_the_empty_page",
        ) else {
            return;
        };
        let points = counted(&root_dir, &[REGISTERED]);
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let root = open_root(&engine, 4).await;
            let started = Instant::now();
            let polling = poller(&engine, json!({"parent":root,"wait_ms":300}));
            registered(&points).await;
            still.release().await;
            let (page, at) = polling.await.unwrap();
            assert_eq!(page.unwrap(), empty(&root));
            let took = at - started;
            let bound = Duration::from_millis(300);
            assert!(
                took >= bound && took < bound + TICK,
                "a 300 ms long-poll took {took:?}"
            );
        });
    }

    /// Fix round 1 #1: `wait_ms` bounds the long-poll's Store reads. Each
    /// case holds the read in Store (a `pause` barrier on that read, whose
    /// acknowledgement proves Store holds it) and only then lets the clock
    /// move. A re-read held at the bound is cut and the last empty page is
    /// the reply; a first read held at the bound gives the empty page at
    /// `after` with `more: true` and no cursor. The first read stays held
    /// until the clock is past the bound, so a read issued after the cut,
    /// as the unbounded fallback did, would answer with the real cursor.
    #[test]
    fn mailbox_wait_ms_bounds_its_store_reads() {
        let Some(root_dir) = child("ownership::long_poll::mailbox_wait_ms_bounds_its_store_reads")
        else {
            return;
        };
        let points = counted(&root_dir, &[REGISTERED]);
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let root = open_root(&engine, 4).await;
            let session = spawn_child(&engine, &root).await;
            let started = Instant::now();
            let polling = poller(&engine, json!({"parent":root,"wait_ms":400}));
            registered(&points).await;
            // The commit wakes the poll into a re-read, its second read.
            let reread = engine.store.read_count() + 1;
            held(&points, reread, submit(&engine, &session)).await;
            still.release().await;
            let (page, at) = polling.await.unwrap();
            unhold(&points, reread);
            assert_eq!(page.unwrap(), empty(&root));
            let took = at - started;
            let bound = Duration::from_millis(400);
            assert!(
                took >= bound && took < bound + TICK,
                "a 400 ms long-poll whose re-read was held took {took:?}"
            );
            for (params, next_after) in [
                (json!({"parent":root,"wait_ms":100}), Value::Null),
                (json!({"parent":root,"after":0,"wait_ms":100}), json!(0)),
            ] {
                let still = Still::hold();
                let first = engine.store.read_count() + 1;
                let started = Instant::now();
                let bound = Duration::from_millis(100);
                let mut polling = None;
                held(&points, first, async {
                    polling = Some(poller(&engine, params.clone()));
                })
                .await;
                still.release().await;
                // Past the bound, with the first read still held: the poll
                // has met its deadline before anything more is answered.
                tokio::time::sleep_until(started + bound + 10 * TICK).await;
                unhold(&points, first);
                let (page, at) = polling.unwrap().await.unwrap();
                assert_eq!(
                    page.unwrap(),
                    json!({"parent":root,"notices":[],"next_after":next_after,"head":null,
                           "acked_through":null,"more":true}),
                    "{params}"
                );
                let took = at - started;
                assert!(
                    took >= bound && took < bound + TICK,
                    "{params}: a 100 ms long-poll whose first read was held took {took:?}"
                );
            }
        });
    }

    /// Fix round 1 #2 (ownership §2 order): a child spawn whose
    /// `parent_handle` is not the root's is refused `invalid_handle` before
    /// its instructions file is read: an unreadable path does not win, and
    /// a readable one is never copied into a blob.
    #[test]
    fn a_wrong_parent_handle_is_refused_before_the_instructions_file() {
        let Some(root_dir) = child(
            "ownership::long_poll::a_wrong_parent_handle_is_refused_before_the_instructions_file",
        ) else {
            return;
        };
        run(async {
            let engine = open(&root_dir);
            let root = open_root(&engine, 4).await;
            let readable = root_dir.join("instructions.txt");
            std::fs::write(&readable, "be brief").unwrap();
            let unreadable = root_dir.join("absent").join("instructions.txt");
            let wrong = "h_BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBA";
            assert_ne!(wrong, ROOT_HANDLE);
            let before = engine.store.blob_writes();
            for path in [unreadable, readable] {
                let raw = json!({"harness":"fake","model":"fake","prompt":"p",
                    "handle":"h_CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCA",
                    "parent":root,"parent_handle":wrong,
                    "instructions":{"path":path.to_str().unwrap()}});
                let params = serde_json::from_value(raw.clone()).unwrap();
                let error = engine.spawn(params, &raw.to_string()).await.err().unwrap();
                assert_eq!(
                    (error.kind, &error.data()["field"]),
                    ("invalid_handle", &json!("parent_handle")),
                    "{path:?}: {:?}",
                    error.data()
                );
            }
            assert_eq!(
                engine.store.blob_writes(),
                before,
                "a refused spawn wrote a blob"
            );
        });
    }
}
