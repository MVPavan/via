//! Ownership O3 through the Engine over a real Store (ownership §2, §3.4,
//! §4, §8.1): session parents and their bounds. One refusal per bound
//! dimension naming the refusing ancestor; transitivity across levels; an
//! omitted bound on each route; a frozen `vendor_args` child; the version
//! guard's one re-check; ancestor authority over a subtree only; key
//! replay before the bound checks; and plain `close` racing a spawn.

use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use serde_json::{Value, json};
use via_store::{Bounds, ResumeRecord, TreeGuard};

use super::{child, dispatch_closing, run, turn};
use crate::api::{Event, EventBody, rfc3339};
use crate::engine::{Engine, Receipted};
use crate::{AdapterConfig, ApiError, BootstrapEnv, SessionId};

const ROOT_HANDLE: &str = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";
const P_HANDLE: &str = "h_PPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPA";
const C_HANDLE: &str = "h_CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCA";
const S_HANDLE: &str = "h_SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSA";
const G_HANDLE: &str = "h_GGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGA";

/// The fake route with every bound mode and network control.
fn bounded_profile() -> Value {
    let unsupported = json!({"support":"unsupported","reason":"no"});
    json!({"capabilities": {
        "verbs": {"spawn":{"support":"native"},"resume":{"support":"native"},
                  "steer":unsupported,"cancel":{"support":"native"},
                  "close":{"support":"native"}},
        "params": {"instructions":unsupported,"output_schema":unsupported,
                   "effort":unsupported,"max_steps":unsupported},
        "bounds": ["read_only","workspace_write","full"], "network_control": true,
        "recover": unsupported, "usage": {"tokens":"turn","cost":"unavailable"}
    }})
}

/// An Engine on `root` whose fake route takes every bound.
fn open_bounded(root: &Path) -> std::sync::Arc<Engine> {
    fs::write(
        root.join("scenario.json"),
        json!({"profile":bounded_profile(),"scripts":[]}).to_string(),
    )
    .unwrap();
    super::open(root)
}

fn full() -> Value {
    json!({"mode":"full","extra_write_dirs":[],"network":true})
}

fn read_only() -> Value {
    json!({"mode":"read_only","extra_write_dirs":[],"network":false})
}

fn write(dirs: &[&Path], network: bool) -> Value {
    json!({"mode":"workspace_write","extra_write_dirs":dirs,"network":network})
}

/// `root/open` with `extra` members; the root id.
async fn open_root(engine: &Engine, extra: &Value) -> String {
    let mut raw = json!({"handle":ROOT_HANDLE});
    for (member, value) in extra.as_object().unwrap() {
        raw[member] = value.clone();
    }
    let params = serde_json::from_value(raw.clone()).unwrap();
    let receipt = engine.root_open(params, &raw.to_string()).await.unwrap();
    receipt["root_id"].as_str().unwrap().to_owned()
}

/// A spawn of a fake child of `parent` authorized by `parent_handle`, with
/// `extra` members (`bound`, `cwd`, a key).
async fn spawn(
    engine: &Engine,
    (parent, parent_handle): (&str, &str),
    handle: &str,
    extra: &Value,
) -> Result<Receipted, ApiError> {
    let mut raw = json!({"harness":"fake","model":"fake","prompt":"p","handle":handle,
        "parent":parent,"parent_handle":parent_handle});
    for (member, value) in extra.as_object().unwrap() {
        raw[member] = value.clone();
    }
    let params = serde_json::from_value(raw.clone()).unwrap();
    engine.spawn(params, &raw.to_string()).await
}

/// The new session of a spawn that must succeed.
async fn spawned(engine: &Engine, parent: (&str, &str), handle: &str, extra: &Value) -> SessionId {
    spawn(engine, parent, handle, extra)
        .await
        .unwrap()
        .enqueued
        .unwrap()
        .0
}

/// A resume of `session` under `handle` with `extra` members.
async fn resume(
    engine: &Engine,
    session: &SessionId,
    handle: &str,
    extra: &Value,
) -> Result<Receipted, ApiError> {
    let mut raw = json!({"session":session.as_str(),"handle":handle,"prompt":"q"});
    for (member, value) in extra.as_object().unwrap() {
        raw[member] = value.clone();
    }
    let params = serde_json::from_value(raw.clone()).unwrap();
    engine.resume(params, &raw.to_string()).await
}

/// `bound_exceeds_parent`'s `data` for `dimension` and `ancestor`.
fn exceeds(field: &str, dimension: &str, ancestor: &str) -> Value {
    json!({"kind":"bound_exceeds_parent","field":field,"dimension":dimension,
           "ancestor":ancestor})
}

/// The error's code and data, for comparison.
fn refusal(result: Result<Receipted, ApiError>) -> (i32, Value) {
    match result {
        Ok(receipted) => panic!("accepted: {}", receipted.receipt),
        Err(error) => (error.code, error.data()),
    }
}

fn dir(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    fs::create_dir_all(&path).unwrap();
    path.canonicalize().unwrap()
}

async fn sessions(engine: &Engine) -> usize {
    let page = engine
        .list(serde_json::from_value(json!({"limit":200})).unwrap())
        .await
        .unwrap();
    page["sessions"].as_array().unwrap().len()
}

/// Ownership §4, roadmap O3: one refusal per dimension (mode, network,
/// write roots including a symlink escape, unstated), each naming the
/// refusing ancestor: a session parent, then a root's ceiling. A refusal
/// writes nothing; a bound within every governing bound commits.
#[test]
fn o3_one_bound_refusal_per_dimension_names_the_ancestor() {
    let Some(root_dir) =
        child("tree_bounds::o3_one_bound_refusal_per_dimension_names_the_ancestor")
    else {
        return;
    };
    run(async {
        let engine = open_bounded(&root_dir);
        let work = dir(&root_dir, "work");
        let inner = dir(&work, "inner");
        let outside = dir(&root_dir, "outside");
        let escape = inner.join("escape");
        std::os::unix::fs::symlink(&outside, &escape).unwrap();
        let root = open_root(&engine, &json!({"limits":{"max_depth":2}})).await;
        let p = spawned(
            &engine,
            (&root, ROOT_HANDLE),
            P_HANDLE,
            &json!({"bound":write(&[], false),"cwd":work}),
        )
        .await;
        let under_p = (p.as_str(), P_HANDLE);
        let before = sessions(&engine).await;
        let cases = [
            (json!({"bound":full(),"cwd":inner}), "mode"),
            (json!({"bound":write(&[], true),"cwd":inner}), "network"),
            (
                json!({"bound":write(&[], false),"cwd":outside}),
                "write_roots",
            ),
            (
                json!({"bound":write(&[&escape], false),"cwd":inner}),
                "write_roots",
            ),
            (json!({"cwd":inner}), "unstated"),
        ];
        for (extra, dimension) in cases {
            assert_eq!(
                refusal(spawn(&engine, under_p, C_HANDLE, &extra).await),
                (-32023, exceeds("bound", dimension, p.as_str())),
                "{extra}"
            );
        }
        assert_eq!(sessions(&engine).await, before, "a refusal wrote nothing");
        let receipt = spawn(
            &engine,
            under_p,
            C_HANDLE,
            &json!({"bound":write(&[&inner], false),"cwd":inner}),
        )
        .await
        .unwrap()
        .receipt;
        assert_eq!(
            (&receipt["parent"], &receipt["root"], &receipt["depth"]),
            (&json!(p), &json!(root), &json!(2)),
            "{receipt}"
        );
        // A ceiling refuses in the root's name.
        let ceiling = json!({"ceiling":write(&[&work], false)});
        let capped = open_root(&engine, &ceiling).await;
        let under_root = (capped.as_str(), ROOT_HANDLE);
        for (extra, dimension) in [
            (json!({"bound":full(),"cwd":work}), "mode"),
            (
                json!({"bound":write(&[], false),"cwd":outside}),
                "write_roots",
            ),
            (json!({"cwd":work}), "unstated"),
        ] {
            assert_eq!(
                refusal(spawn(&engine, under_root, C_HANDLE, &extra).await),
                (-32023, exceeds("bound", dimension, &capped)),
                "{extra}"
            );
        }
        spawned(
            &engine,
            under_root,
            C_HANDLE,
            &json!({"bound":write(&[], false),"cwd":inner}),
        )
        .await;
        assert!(!engine.store_failed());
    });
}

/// Roadmap O3, transitivity: P and C accept `full`; P narrows to
/// `read_only`; C's new spawn of G with `full` and C's own inherited resume
/// are refused in P's name; C's turn accepted before the narrowing stays
/// queued; an explicit narrower bound is accepted (nothing changes a bound
/// silently). That a running and a queued turn run to completion with
/// their frozen bound is the CLI test
/// `o3_accepted_turns_keep_their_frozen_bound_across_a_narrowing`.
#[test]
fn o3_bounds_are_transitive_across_levels() {
    let Some(root_dir) = child("tree_bounds::o3_bounds_are_transitive_across_levels") else {
        return;
    };
    run(async {
        let engine = open_bounded(&root_dir);
        let root = open_root(&engine, &json!({"limits":{"max_depth":3}})).await;
        let bound = json!({"bound":full()});
        let p = spawned(&engine, (&root, ROOT_HANDLE), P_HANDLE, &bound).await;
        let c = spawned(&engine, (p.as_str(), P_HANDLE), C_HANDLE, &bound).await;
        resume(&engine, &p, P_HANDLE, &json!({"bound":read_only()}))
            .await
            .unwrap();
        assert_eq!(
            refusal(spawn(&engine, (c.as_str(), C_HANDLE), G_HANDLE, &bound).await),
            (-32023, exceeds("bound", "mode", p.as_str()))
        );
        assert_eq!(
            refusal(resume(&engine, &c, C_HANDLE, &json!({})).await),
            (-32023, exceeds("bound", "mode", p.as_str()))
        );
        let status = engine
            .status(serde_json::from_value(json!({"session":c})).unwrap())
            .await
            .unwrap();
        assert_eq!(status["turns"][0]["state"], "queued", "{status}");
        let receipt = resume(&engine, &c, C_HANDLE, &json!({"bound":read_only()}))
            .await
            .unwrap()
            .receipt;
        assert_eq!(receipt["turn"], format!("{c}/2"));
        let g = spawn(
            &engine,
            (c.as_str(), C_HANDLE),
            G_HANDLE,
            &json!({"bound":read_only()}),
        )
        .await
        .unwrap()
        .receipt;
        assert_eq!(g["depth"], 3, "{g}");
    });
}

/// Marker executables named for each vendor harness: running one leaves a
/// line in `marker`. Returns their directory, the `PATH` of the Engine.
fn vendor_markers(root: &Path, marker: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for name in ["claude", "codex", "opencode", "pi"] {
        let path = bin.join(name);
        fs::write(
            &path,
            format!("#!/bin/sh\necho \"$0\" >> '{}'\nexit 0\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    bin
}

/// An Engine whose vendor harnesses resolve to the markers on `path` and
/// whose fake route takes every bound. Nothing dispatches here.
fn open_routes(root: &Path, path: &Path) -> std::sync::Arc<Engine> {
    fs::write(
        root.join("scenario.json"),
        json!({"profile":bounded_profile(),"scripts":[]}).to_string(),
    )
    .unwrap();
    let fake = |name: &str| PathBuf::from(env::var_os(name).unwrap());
    let config = AdapterConfig::load(
        BootstrapEnv::from_vars([
            ("PATH", path.to_owned()),
            ("HOME", root.to_owned()),
            ("VIA_FAKE_AGENT_BINARY", fake("VIA_FAKE_AGENT_BINARY")),
            ("VIA_FAKE_SCENARIO", root.join("scenario.json")),
            ("VIA_FAKE_SYNC_DIR", fake("VIA_FAKE_SYNC_DIR")),
        ]),
        None,
    )
    .unwrap();
    Engine::open_with(
        &root.join("state"),
        &root.join("runtime"),
        config,
        root.join("absent-anchor"),
        super::super::DAEMON_QUEUE_LIMIT,
        None,
    )
    .unwrap()
}

/// A spawn on `harness` and `model` with `extra` members.
async fn spawn_on(
    engine: &Engine,
    parent: (&str, &str),
    (harness, model): (&str, &str),
    extra: &Value,
) -> Result<Receipted, ApiError> {
    let mut members = json!({"harness":harness,"model":model});
    for (member, value) in extra.as_object().unwrap() {
        members[member] = value.clone();
    }
    spawn(engine, parent, C_HANDLE, &members).await
}

/// Roadmap O3, the absent-bound rule on every route: a spawn with no bound
/// has no effective bound on `codex-app-server`, `claude-cli`,
/// `opencode-serve`, `pi-rpc` and `fake`; under a restrictive ceiling it is
/// refused `unstated` in the root's name, under an unrestricted root it
/// commits. A child with `vendor_args` needs every governing bound
/// unrestricted (`passthrough`), and its frozen arguments refuse every
/// resume once an ancestor narrows. No vendor ever runs.
#[test]
fn o3_an_omitted_bound_on_each_route_and_frozen_vendor_args() {
    let Some(root_dir) =
        child("tree_bounds::o3_an_omitted_bound_on_each_route_and_frozen_vendor_args")
    else {
        return;
    };
    let marker = root_dir.join("ran.marker");
    let path = vendor_markers(&root_dir, &marker);
    run(async {
        let engine = open_routes(&root_dir, &path);
        let narrow = open_root(&engine, &json!({"ceiling":read_only()})).await;
        let open = open_root(&engine, &json!({"limits":{"max_depth":2}})).await;
        let routes = [
            ("codex", "gpt-6-sol", "codex-app-server"),
            ("claude", "sonnet", "claude-cli"),
            ("opencode", "opencode/big-pickle", "opencode-serve"),
            ("pi", "provider/model", "pi-rpc"),
            ("fake", "fake", "fake"),
        ];
        for (harness, model, route) in routes {
            assert_eq!(
                refusal(
                    spawn_on(
                        &engine,
                        (&narrow, ROOT_HANDLE),
                        (harness, model),
                        &json!({})
                    )
                    .await
                ),
                (-32023, exceeds("bound", "unstated", &narrow)),
                "{route}"
            );
            let receipt = spawn_on(&engine, (&open, ROOT_HANDLE), (harness, model), &json!({}))
                .await
                .unwrap_or_else(|error| panic!("{route}: {:?}", error.data()))
                .receipt;
            assert_eq!(
                (&receipt["route"], &receipt["effective"]["bound"]),
                (&json!(route), &Value::Null),
                "{receipt}"
            );
        }
        // Passthrough: a read-only Codex child with arguments of its own.
        let args = json!({"bound":read_only(),"vendor_args":["--search"]});
        let codex = ("codex", "gpt-6-sol");
        assert_eq!(
            refusal(spawn_on(&engine, (&narrow, ROOT_HANDLE), codex, &args).await),
            (-32023, exceeds("vendor_args", "passthrough", &narrow))
        );
        let p = spawned(
            &engine,
            (&open, ROOT_HANDLE),
            P_HANDLE,
            &json!({"bound":full()}),
        )
        .await;
        let x = spawn_on(&engine, (p.as_str(), P_HANDLE), codex, &args)
            .await
            .unwrap()
            .enqueued
            .unwrap()
            .0;
        resume(&engine, &x, C_HANDLE, &json!({})).await.unwrap();
        resume(&engine, &p, P_HANDLE, &json!({"bound":read_only()}))
            .await
            .unwrap();
        for extra in [json!({}), json!({"bound":read_only()})] {
            assert_eq!(
                refusal(resume(&engine, &x, C_HANDLE, &extra).await),
                (-32023, exceeds("vendor_args", "passthrough", p.as_str())),
                "{extra}"
            );
        }
        assert!(!engine.store_failed());
    });
    assert!(
        !marker.exists(),
        "a vendor ran: {}",
        fs::read_to_string(&marker).unwrap_or_default()
    );
}

/// Commits the next turn of the depth-1 session `session` straight to the
/// Store, with `bound`, as an ancestor resume committed while another
/// receipt holds `admission` would land.
async fn ancestor_turn(engine: &Engine, session: &SessionId, bound: &Value) {
    let slot = engine.slot(session).unwrap();
    let head = slot.head.lock(&engine.store, session).await.unwrap();
    let snapshot = engine
        .store
        .session_snapshot(session)
        .await
        .unwrap()
        .unwrap();
    let number = snapshot.turns + 1;
    let mut effective = snapshot.latest_effective.unwrap();
    effective["bound"] = bound.clone();
    let event = Event {
        seq: head.next(),
        session_id: session,
        turn: Some(number),
        late: false,
        at: &rfc3339(std::time::SystemTime::now()),
        body: EventBody::TurnQueued {
            queue_position: snapshot.queued,
        },
    }
    .to_value()
    .unwrap();
    engine
        .store
        .commit_tree_resume(
            ResumeRecord {
                session_id: session.clone(),
                turn: turn(number),
                prompt: "q".into(),
                effective,
                event,
                operation: None,
            },
            TreeGuard {
                ancestors: Vec::new(),
                bounds: Bounds::Within,
            },
        )
        .await
        .unwrap();
    head.committed(1);
}

/// Holds the next tree receipt after its check and commits `changes`
/// ancestor turns of `p`, one per check, each with `bound`.
async fn change_during_check(engine: &Engine, p: &SessionId, changes: usize, bound: &Value) {
    for change in 0..changes {
        engine.faults.granted.notified().await;
        ancestor_turn(engine, p, bound).await;
        if change + 1 < changes {
            engine
                .faults
                .hold_tree_receipt
                .store(true, Ordering::Release);
        }
        engine.faults.release.notify_one();
    }
}

/// Roadmap O3, ownership §8.1: an ancestor resume committed between a
/// receipt's bound check and its commit makes it re-read and re-check once
/// (here the re-check sees the narrowing and refuses, or commits); a
/// second conflict is `admission_refused`, `parent_changed`. For a spawn
/// and for a resume.
#[test]
fn o3_the_version_guard_rechecks_once_then_parent_changed() {
    let Some(root_dir) =
        child("tree_bounds::o3_the_version_guard_rechecks_once_then_parent_changed")
    else {
        return;
    };
    run(async {
        let engine = open_bounded(&root_dir);
        let root = open_root(&engine, &json!({"limits":{"max_depth":2}})).await;
        let p = spawned(
            &engine,
            (&root, ROOT_HANDLE),
            P_HANDLE,
            &json!({"bound":full()}),
        )
        .await;
        let under_p = (p.as_str(), P_HANDLE);
        let held = |engine: &Engine| {
            engine
                .faults
                .hold_tree_receipt
                .store(true, Ordering::Release);
        };
        let (wide, narrow, inherit) = (
            json!({"bound":full()}),
            json!({"bound":read_only()}),
            json!({}),
        );
        let narrowed = read_only();
        // One change that narrows P: the re-check refuses.
        held(&engine);
        let (spawned_c, ()) = tokio::join!(
            spawn(&engine, under_p, C_HANDLE, &wide),
            change_during_check(&engine, &p, 1, &narrowed)
        );
        assert_eq!(
            refusal(spawned_c),
            (-32023, exceeds("bound", "mode", p.as_str()))
        );
        // One change: the re-check passes and the receipt commits.
        held(&engine);
        let (spawned_c, ()) = tokio::join!(
            spawn(&engine, under_p, C_HANDLE, &narrow),
            change_during_check(&engine, &p, 1, &narrowed)
        );
        let c = spawned_c.unwrap().enqueued.unwrap().0;
        // Two changes: `parent_changed`, with nothing written.
        let before = sessions(&engine).await;
        held(&engine);
        let (twice, ()) = tokio::join!(
            spawn(&engine, under_p, G_HANDLE, &narrow),
            change_during_check(&engine, &p, 2, &narrowed)
        );
        let (code, data) = refusal(twice);
        assert_eq!(
            (code, &data["kind"], &data["reason"]),
            (
                -32012,
                &json!("admission_refused"),
                &json!("parent_changed")
            )
        );
        assert_eq!(sessions(&engine).await, before);
        // A resume of C: once commits, twice is `parent_changed`.
        held(&engine);
        let (resumed, ()) = tokio::join!(
            resume(&engine, &c, C_HANDLE, &inherit),
            change_during_check(&engine, &p, 1, &narrowed)
        );
        assert_eq!(resumed.unwrap().receipt["turn"], format!("{c}/2"));
        held(&engine);
        let (twice, ()) = tokio::join!(
            resume(&engine, &c, C_HANDLE, &inherit),
            change_during_check(&engine, &p, 2, &narrowed)
        );
        assert_eq!(refusal(twice).1["reason"], "parent_changed");
        let status = engine
            .status(serde_json::from_value(json!({"session":c})).unwrap())
            .await
            .unwrap();
        assert_eq!(status["turns"].as_array().unwrap().len(), 2, "{status}");
        // A resume whose re-check sees a narrowing, under a fresh `full`
        // parent Q (P's queue is full): a first wide resume of its child D
        // commits, so the next passes its first check; Q narrows before its
        // commit, and the re-check refuses it in Q's name.
        let q = spawned(&engine, (&root, ROOT_HANDLE), S_HANDLE, &wide).await;
        let d = spawned(&engine, (q.as_str(), S_HANDLE), G_HANDLE, &wide).await;
        resume(&engine, &d, G_HANDLE, &inherit).await.unwrap();
        held(&engine);
        let (resumed, ()) = tokio::join!(
            resume(&engine, &d, G_HANDLE, &inherit),
            change_during_check(&engine, &q, 1, &narrowed)
        );
        assert_eq!(
            refusal(resumed),
            (-32023, exceeds("bound", "mode", q.as_str()))
        );
        assert!(!engine.store_failed());
    });
}

/// The C1 outcome of each mutation of `target` under `handle`: its error
/// kind, or `ok`. Accepted handles reach the checks after authentication:
/// `resume` commits, `steer` finds the fake route unsteerable, `cancel`
/// of an absent turn finds none, a `close` of a session with open
/// children is `children_open`, and `mailbox/ack` of 0 succeeds.
async fn outcomes(engine: &Engine, target: &SessionId, handle: &str) -> [String; 5] {
    let kind = |result: Result<Value, ApiError>| match result {
        Ok(_) => "ok".to_owned(),
        Err(error) => error.kind.to_owned(),
    };
    let session = target.as_str();
    let resumed = resume(engine, target, handle, &json!({}))
        .await
        .map(|receipted| receipted.receipt);
    let raw = json!({"session":session,"handle":handle,"text":"x"});
    let steered = engine
        .steer(
            serde_json::from_value(raw.clone()).unwrap(),
            &raw.to_string(),
        )
        .await;
    let cancelled = engine
        .cancel(
            serde_json::from_value(json!({"session":session,"handle":handle,"turn":99})).unwrap(),
        )
        .await;
    let raw = json!({"session":session,"handle":handle});
    let closed = engine
        .close(
            serde_json::from_value(raw.clone()).unwrap(),
            &raw.to_string(),
        )
        .await;
    let acked = engine
        .mailbox_ack(
            serde_json::from_value(json!({"parent":session,"handle":handle,"through":0})).unwrap(),
        )
        .await;
    [
        kind(resumed),
        kind(steered),
        kind(cancelled),
        kind(closed),
        kind(acked),
    ]
}

/// Closes `session` under `handle`; its dispatcher cancels its queued
/// turns.
async fn close_session(engine: &Engine, session: &SessionId, handle: &str) -> Value {
    let raw = json!({"session":session.as_str(),"handle":handle});
    let text = raw.to_string();
    let (closed, ()) = tokio::join!(
        engine.close(serde_json::from_value(raw).unwrap(), &text),
        dispatch_closing(engine, session)
    );
    closed.unwrap()
}

/// Roadmap O3, authority (ownership §2): the target's own handle and each
/// ancestor's (session and root) authorize `resume`, `steer`, `cancel`,
/// `close` and `mailbox/ack`; a sibling's and a descendant's never do. A
/// closed ancestor's handle still authorizes its (closed) descendant.
#[test]
fn o3_a_handle_covers_its_own_subtree_only() {
    let Some(root_dir) = child("tree_bounds::o3_a_handle_covers_its_own_subtree_only") else {
        return;
    };
    run(async {
        let engine = open_bounded(&root_dir);
        let root = open_root(&engine, &json!({"limits":{"max_depth":3}})).await;
        let none = json!({});
        let p = spawned(&engine, (&root, ROOT_HANDLE), P_HANDLE, &none).await;
        let c = spawned(&engine, (p.as_str(), P_HANDLE), C_HANDLE, &none).await;
        let s = spawned(&engine, (p.as_str(), ROOT_HANDLE), S_HANDLE, &none).await;
        let g = spawned(&engine, (c.as_str(), C_HANDLE), G_HANDLE, &none).await;
        let allowed = [
            "ok",
            "unsupported_verb",
            "turn_not_found",
            "children_open",
            "ok",
        ];
        for handle in [C_HANDLE, P_HANDLE, ROOT_HANDLE] {
            assert_eq!(outcomes(&engine, &c, handle).await, allowed, "{handle}");
        }
        for handle in [S_HANDLE, G_HANDLE] {
            assert_eq!(
                outcomes(&engine, &c, handle).await,
                ["invalid_handle"; 5].map(str::to_owned),
                "{handle}"
            );
        }
        // A descendant's handle never spawns under its ancestor.
        let stolen = spawn(&engine, (c.as_str(), G_HANDLE), S_HANDLE, &none).await;
        let (code, data) = refusal(stolen);
        assert_eq!((code, &data["field"]), (-32002, &json!("parent_handle")));
        // A session outside every tree is no parent, even under its own
        // handle.
        let plain = super::new_session(&engine).await;
        let (code, data) =
            refusal(spawn(&engine, (plain.as_str(), super::HANDLE), S_HANDLE, &none).await);
        assert_eq!((code, &data["field"]), (-32602, &json!("parent")));
        // Closed: G, then C; C's handle still authorizes G.
        close_session(&engine, &g, G_HANDLE).await;
        close_session(&engine, &c, P_HANDLE).await;
        assert_eq!(
            outcomes(&engine, &g, C_HANDLE).await,
            [
                "session_closed",
                "unsupported_verb",
                "turn_not_found",
                "ok",
                "ok"
            ]
        );
        assert_eq!(
            outcomes(&engine, &g, S_HANDLE).await,
            ["invalid_handle"; 5].map(str::to_owned)
        );
        drop(s);
    });
}

/// Roadmap O3, replay precedence (ownership §2): a keyed spawn and a keyed
/// resume replay their original receipts after an ancestor narrowed, where
/// the same request without its key is refused.
#[test]
fn o3_keyed_receipts_replay_after_an_ancestor_narrowed() {
    let Some(root_dir) = child("tree_bounds::o3_keyed_receipts_replay_after_an_ancestor_narrowed")
    else {
        return;
    };
    run(async {
        let engine = open_bounded(&root_dir);
        let root = open_root(&engine, &json!({"limits":{"max_depth":2}})).await;
        let p = spawned(
            &engine,
            (&root, ROOT_HANDLE),
            P_HANDLE,
            &json!({"bound":full()}),
        )
        .await;
        let under_p = (p.as_str(), P_HANDLE);
        let keyed = json!({"bound":full(),"idempotency_key":"k-c"});
        let first = spawn(&engine, under_p, C_HANDLE, &keyed).await.unwrap();
        let c = first.enqueued.unwrap().0;
        let resumed = resume(&engine, &c, C_HANDLE, &json!({"op_key":"r-c"}))
            .await
            .unwrap();
        resume(&engine, &p, P_HANDLE, &json!({"bound":read_only()}))
            .await
            .unwrap();
        let replay = spawn(&engine, under_p, C_HANDLE, &keyed).await.unwrap();
        assert_eq!(replay.receipt, first.receipt);
        assert!(replay.enqueued.is_none());
        let again = resume(&engine, &c, C_HANDLE, &json!({"op_key":"r-c"}))
            .await
            .unwrap();
        assert_eq!(again.receipt, resumed.receipt);
        let unkeyed = json!({"bound":full()});
        assert_eq!(
            refusal(spawn(&engine, under_p, C_HANDLE, &unkeyed).await).1["dimension"],
            "mode"
        );
        assert_eq!(
            refusal(resume(&engine, &c, C_HANDLE, &json!({})).await).1["dimension"],
            "mode"
        );
    });
}

/// Roadmap O3, ownership §3.4: plain `close` racing a spawn under the same
/// parent, in both orders. The spawn committing first makes the close
/// `children_open` with nothing written; the close committing first makes
/// the spawn `session_closed` naming `parent`. A parent's close result
/// carries its mailbox and its open children.
#[test]
fn o3_plain_close_racing_a_spawn_under_the_same_parent() {
    let Some(root_dir) = child("tree_bounds::o3_plain_close_racing_a_spawn_under_the_same_parent")
    else {
        return;
    };
    run(async {
        let engine = open_bounded(&root_dir);
        let root = open_root(&engine, &json!({"limits":{"max_depth":2}})).await;
        let none = json!({});
        let p = spawned(&engine, (&root, ROOT_HANDLE), P_HANDLE, &none).await;
        let engine_ref: &Engine = &engine;
        let close_p = || {
            let raw = json!({"session":p.as_str(),"handle":P_HANDLE});
            async move {
                engine_ref
                    .close(
                        serde_json::from_value(raw.clone()).unwrap(),
                        &raw.to_string(),
                    )
                    .await
            }
        };
        // The spawn first: held past its checks, it holds `admission`
        // through its commit while the close waits for it.
        engine
            .faults
            .hold_tree_receipt
            .store(true, Ordering::Release);
        let (spawned_c, closed) = tokio::join!(
            spawn(&engine, (p.as_str(), P_HANDLE), C_HANDLE, &none),
            async {
                engine.faults.granted.notified().await;
                let (closed, ()) = tokio::join!(close_p(), async {
                    tokio::task::yield_now().await;
                    engine.faults.release.notify_one();
                });
                closed
            }
        );
        let c = spawned_c.unwrap().enqueued.unwrap().0;
        let error = closed.unwrap_err();
        assert_eq!(
            (error.code, error.data()),
            (-32026, json!({"kind":"children_open","open_children":1}))
        );
        let status = engine
            .status(serde_json::from_value(json!({"session":p})).unwrap())
            .await
            .unwrap();
        assert_eq!(status["state"], "active", "nothing written: {status}");
        let closed_c = close_session(&engine, &c, P_HANDLE).await;
        assert_eq!(
            (&closed_c["mailbox"], &closed_c["open_children"]),
            (&json!({"head":0,"acked_through":0,"pending":0}), &json!(0))
        );
        // The close first: `Closing` is committed and it holds `admission`.
        engine
            .faults
            .hold_before_subscribe
            .store(true, Ordering::Release);
        let (closed, spawned_d, ()) = tokio::join!(
            async {
                let (closed, ()) = tokio::join!(close_p(), dispatch_closing(&engine, &p));
                closed
            },
            async {
                engine.faults.granted.notified().await;
                let spawning = spawn(&engine, (p.as_str(), P_HANDLE), G_HANDLE, &none);
                let (spawned, ()) = tokio::join!(spawning, async {
                    tokio::task::yield_now().await;
                    engine.faults.release.notify_one();
                });
                spawned
            },
            async {}
        );
        let (code, data) = refusal(spawned_d);
        assert_eq!(
            (code, &data["kind"], &data["field"]),
            (-32004, &json!("session_closed"), &json!("parent"))
        );
        let closed = closed.unwrap();
        assert_eq!(
            (
                &closed["state"],
                &closed["mailbox"],
                &closed["open_children"]
            ),
            (
                &json!("closed"),
                &json!({"head":1,"acked_through":0,"pending":1}),
                &json!(0)
            ),
            "{closed}"
        );
    });
}

/// Integration of O3 with O5 (ownership §3.3 order, §6.3): under a session
/// parent, a spawn and a resume whose bound exceeds an ancestor's are
/// `bound_exceeds_parent` before the tree's deadline and
/// `tree_deadline_passed`, with the tree's `deadline_at`, after it: the
/// deadline is checked in the receipt transaction before the bound
/// verdict, which comes last. Neither refusal writes.
#[test]
fn o5_a_passed_deadline_comes_before_a_bound_refusal() {
    let Some(root_dir) = child("tree_bounds::o5_a_passed_deadline_comes_before_a_bound_refusal")
    else {
        return;
    };
    super::deadline::paused(async {
        let still = super::deadline::Still::hold();
        let engine = open_bounded(&root_dir);
        let raw = json!({"handle":ROOT_HANDLE,"limits":{"max_depth":3},"deadline_ms":10_000});
        let opened = engine
            .root_open(
                serde_json::from_value(raw.clone()).unwrap(),
                &raw.to_string(),
            )
            .await
            .unwrap();
        let root = opened["root_id"].as_str().unwrap().to_owned();
        let bound = json!({"bound":full()});
        let p = spawned(&engine, (&root, ROOT_HANDLE), P_HANDLE, &bound).await;
        let c = spawned(&engine, (p.as_str(), P_HANDLE), C_HANDLE, &bound).await;
        resume(&engine, &p, P_HANDLE, &json!({"bound":read_only()}))
            .await
            .unwrap();
        let too_wide = (-32023, exceeds("bound", "mode", p.as_str()));
        assert_eq!(
            refusal(spawn(&engine, (c.as_str(), C_HANDLE), G_HANDLE, &bound).await),
            too_wide
        );
        assert_eq!(
            refusal(resume(&engine, &c, C_HANDLE, &json!({})).await),
            too_wide
        );
        let before = sessions(&engine).await;
        tokio::time::advance(std::time::Duration::from_secs(10)).await;
        let passed = (
            -32025,
            json!({"kind":"tree_deadline_passed","deadline_at":opened["deadline_at"]}),
        );
        assert_eq!(
            refusal(spawn(&engine, (c.as_str(), C_HANDLE), G_HANDLE, &bound).await),
            passed
        );
        assert_eq!(
            refusal(resume(&engine, &c, C_HANDLE, &json!({})).await),
            passed
        );
        assert_eq!(sessions(&engine).await, before, "a refusal wrote nothing");
        still.release().await;
    });
}
