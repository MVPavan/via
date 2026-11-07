//! via-gaz: Codex steer over the scripted server (packet §3 Steer, C2 §2
//! `SteerInput`). `turn/steer` names the running turn and carries a
//! `clientUserMessageId`; the vendor's reply only queues the input, so it
//! is delivered once the vendor records it as that turn's `userMessage`
//! item with the same `clientId`, at its next step. A steer never becomes a
//! new turn, and every steer still waiting when the turn ends is answered.

use via_routes::codex::testing::{TestStdio, WriteState};

use super::super::driver::STEER_SHARE;
use super::*;
use crate::{Observation, SteerDelivery, SteerError, SteerInput, SteerToken, VendorTurnId};

/// The declared partial semantics (C2 §5).
const QUEUED: &str = "queued_after_current_tool";

/// What a delivered Codex steer reports.
fn queued() -> SteerDelivery {
    SteerDelivery::Partial(QUEUED.into())
}

/// Turn 1, accepted as [`TURN_A`] with its command [`EXEC`] running; its
/// observations kept unread, so a test reads what reached the channel.
struct Steering {
    vendor: VendorEnds,
    running: Running,
    driver: Arc<SessionDriver>,
    observations: tokio::sync::mpsc::Receiver<Admitted>,
}

async fn steering(rig: &Rig, wall: Duration) -> Steering {
    steering_over(rig, wall, rig.script()).await
}

/// [`steering`] over a VIA-to-vendor pipe of `capacity` bytes, with its
/// Wire seam: a vendor that stops reading holds VIA's writer.
async fn steering_within(rig: &Rig, capacity: usize) -> (Steering, Arc<TestStdio>) {
    let (vendor, stdio) = rig
        .set
        .codex
        .as_ref()
        .unwrap()
        .servers()
        .script_within(capacity);
    (
        steering_over(rig, Duration::from_secs(600), vendor).await,
        stdio,
    )
}

async fn steering_over(rig: &Rig, wall: Duration, mut vendor: VendorEnds) -> Steering {
    let (driver, observations, _cancel) = rig.session();
    let running = run_timed(
        &driver,
        (1, driver.prepare()),
        (wall, Duration::from_secs(60)),
    );
    vendor.handshake(USER_AGENT, &[model(MODEL)]).await;
    let resume = read_method(&mut vendor, "thread/resume").await;
    vendor.emit(&thread_reply(&resume["id"])).await;
    accept(&mut vendor).await;
    vendor.emit(&tool_started(EXEC)).await;
    Steering {
        vendor,
        running,
        driver,
        observations,
    }
}

/// Reads VIA's `turn/start` and accepts it as [`TURN_A`].
async fn accept(vendor: &mut VendorEnds) {
    let start = read_method(vendor, "turn/start").await;
    vendor
        .emit(
            &json!({"id": start["id"], "result": {"turn": {"id": TURN_A, "status": "inProgress"}}}),
        )
        .await;
}

/// A steer of turn 1 with `token`, naming `expected` (none: the running
/// turn's own), as Core hands it to the driver.
fn steer(
    driver: &Arc<SessionDriver>,
    token: u64,
    expected: Option<&str>,
) -> JoinHandle<Result<SteerDelivery, SteerError>> {
    steer_input(driver, (1, token), (expected, "also"))
}

/// A steer of turn `turn` with `token` and `text`, naming `expected`.
fn steer_input(
    driver: &Arc<SessionDriver>,
    (turn, token): (u32, u64),
    (expected, text): (Option<&str>, &str),
) -> JoinHandle<Result<SteerDelivery, SteerError>> {
    let driver = Arc::clone(driver);
    let input = SteerInput {
        turn: TurnNumber::try_from(turn).unwrap(),
        token: SteerToken::new(token),
        text: text.to_owned(),
        expected_vendor_turn: expected.map(|id| VendorTurnId::try_from(id.to_owned()).unwrap()),
    };
    tokio::spawn(async move { driver.steer(input).await })
}

/// The steer's answer, within 5 s.
async fn answered(
    steering: JoinHandle<Result<SteerDelivery, SteerError>>,
) -> Result<SteerDelivery, SteerError> {
    tokio::time::timeout(Duration::from_secs(5), steering)
        .await
        .expect("the steer is answered")
        .unwrap()
}

/// VIA's `turn/steer` of [`TURN_A`]: its request and its client message
/// ID.
async fn steer_written(vendor: &mut VendorEnds) -> (Value, Value) {
    let line = read_method(vendor, "turn/steer").await;
    assert_eq!(line["params"]["threadId"], THREAD);
    assert_eq!(line["params"]["expectedTurnId"], TURN_A);
    assert_eq!(
        line["params"]["input"],
        json!([{"type": "text", "text": "also"}])
    );
    let client = line["params"]["clientUserMessageId"].clone();
    assert!(client.is_string(), "{line}");
    (line, client)
}

/// The vendor's reply to `line`: the input queued into [`TURN_A`].
fn steer_reply(line: &Value) -> Value {
    json!({"id": line["id"], "result": {"turnId": TURN_A}})
}

/// The vendor's `-32600` refusal of `line`.
fn steer_refusal(line: &Value, message: &str) -> Value {
    json!({"id": line["id"], "error": {"code": -32600, "message": message}})
}

/// Turn A's `userMessage` item recording the steer `client`, as the vendor
/// records a queued input at the turn's next step.
fn user_message(client: &Value) -> Value {
    json!({"method": "item/started", "params": {"threadId": THREAD, "turnId": TURN_A,
        "startedAtMs": 1, "item": {"type": "userMessage", "id": "um-2", "clientId": client,
            "content": [{"type": "text", "text": "also", "text_elements": []}]}}})
}

/// The tokens of the `steer.delivered` observations on the channel now.
fn delivered(observations: &mut tokio::sync::mpsc::Receiver<Admitted>) -> Vec<u64> {
    let mut tokens = Vec::new();
    while let Ok(admitted) = observations.try_recv() {
        if let Observation::SteerDelivered { delivery, token } = admitted.item.observation {
            assert_eq!(delivery, queued());
            tokens.push(token.get());
        }
    }
    tokens
}

/// The detail of the generation's `protocol` failure that ended the turn.
fn protocol_detail(end: &TurnEnd) -> &'static str {
    let Err(AdapterError::Route(failure)) = &end.outcome else {
        panic!("not the generation's failure: {:?}", end.outcome);
    };
    let RouteError::Protocol { detail, .. } = failure.cause else {
        panic!("not a protocol failure: {:?}", failure.cause);
    };
    detail
}

/// via-gaz r3 #10, r4 #10 (X0 item 5): a malformed steer reply's
/// evidence, as the turn's failure reports it: the note names the reply's
/// correlation and the turn's `undecoded.bin`, which holds the first
/// 64 KiB of the line `received`, exactly.
fn kept_malformed_reply(end: &TurnEnd, line: &Value, received: &[u8]) {
    let Err(AdapterError::Route(failure)) = &end.outcome else {
        panic!("not the generation's failure: {:?}", end.outcome);
    };
    let note = failure
        .undecoded
        .as_deref()
        .unwrap_or_else(|| panic!("the reply's evidence is noted: {failure:?}"));
    let expected = &received[..received.len().min(UNDECODED_BYTES)];
    let prefix = format!(
        "the turn/steer reply to request {}; first {} in ",
        line["id"],
        expected.len()
    );
    let path = note
        .strip_prefix(&prefix)
        .unwrap_or_else(|| panic!("{note}"));
    assert!(path.ends_with("undecoded.bin"), "{note}");
    assert_eq!(std::fs::read(path).unwrap(), expected);
}

/// A malformed steer success reply to request line `line` (its result's
/// `turnId` no string), as the vendor might write it: its members
/// reordered and spaced, and `padding` bytes of an extra member.
fn malformed_reply(line: &Value, padding: usize) -> Vec<u8> {
    format!(
        "{{ \"result\" : {{\"turnId\":7,\"pad\":\"{}\"}}, \"id\" : {} }}\n",
        "x".repeat(padding),
        line["id"]
    )
    .into_bytes()
}

/// What of a malformed message is kept (X0 item 5).
const UNDECODED_BYTES: usize = 64 * 1024;

/// The detail of a reply naming another turn.
const CONTRADICTED: &str = "the turn/steer reply names another turn";

/// The detail of a malformed success reply (bounded: no vendor bytes).
const MALFORMED: &str = "the turn/steer reply is malformed";

/// Mid-turn: the reply queues the input and answers nothing; the
/// `userMessage` item with the steer's client ID delivers it. Its
/// `steer.delivered`, carrying the token, is on the channel before `Ok`;
/// the turn completes as the one turn it was.
#[tokio::test]
async fn steer_is_delivered_at_the_next_step() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 7, None);
    let (line, client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&steer_reply(&line)).await;
    assert!(
        turn.vendor.silent(Duration::from_millis(200)).await,
        "nothing more is written"
    );
    assert!(!steered.is_finished(), "a queued input is not delivered");
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&user_message(&client)).await;
    assert_eq!(answered(steered).await, Ok(queued()));
    assert_eq!(delivered(&mut turn.observations), vec![7]);
    turn.vendor.emit(&terminal("completed")).await;
    let end = ended(turn.running).await;
    assert!(end.outcome.is_ok(), "{:?}", end.outcome);
    assert!(
        turn.vendor.silent(Duration::from_millis(200)).await,
        "no second turn/start"
    );
}

/// The vendor records the input before its reply is read: delivered once
/// both are in.
#[tokio::test]
async fn steer_recorded_before_its_reply() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 3, None);
    let (line, client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&user_message(&client)).await;
    turn.vendor.emit(&steer_reply(&line)).await;
    assert_eq!(answered(steered).await, Ok(queued()));
    assert_eq!(delivered(&mut turn.observations), vec![3]);
}

/// The end race, vendor first: the turn ended at the vendor before the
/// steer arrived; its refusal (`no active turn to steer`) is read before
/// the terminal: `NoActiveTurn`, nothing applied.
#[tokio::test]
async fn steer_refused_as_the_turn_ends() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, _client) = steer_written(&mut turn.vendor).await;
    turn.vendor
        .emit(&steer_refusal(&line, "no active turn to steer"))
        .await;
    assert_eq!(answered(steered).await, Err(SteerError::NoActiveTurn));
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&terminal("completed")).await;
    let end = ended(turn.running).await;
    assert!(end.outcome.is_ok(), "{:?}", end.outcome);
    assert!(delivered(&mut turn.observations).is_empty());
}

/// The end race, terminal first: the turn's terminal comes while the
/// written steer awaits its reply: the turn ends and answers it
/// `NotDelivered` (the vendor may have it), never a later turn's input.
#[tokio::test]
async fn steer_unanswered_at_the_terminal_is_uncertain() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, _client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&terminal("completed")).await;
    let end = ended(turn.running).await;
    assert!(end.outcome.is_ok(), "{:?}", end.outcome);
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
    // The late refusal pairs with its kept record and fails nothing.
    turn.vendor
        .emit(&steer_refusal(&line, "no active turn to steer"))
        .await;
    assert!(delivered(&mut turn.observations).is_empty());
}

/// The end race, queued but never recorded: the reply queued the input,
/// and the turn completed with no `userMessage` item for it:
/// `NotDelivered`, no `steer.delivered`.
#[tokio::test]
async fn steer_queued_but_never_recorded_is_uncertain() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, _client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&steer_reply(&line)).await;
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&terminal("completed")).await;
    let end = ended(turn.running).await;
    assert!(end.outcome.is_ok(), "{:?}", end.outcome);
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
    assert!(delivered(&mut turn.observations).is_empty());
}

/// The end race, recorded as the last step: the input is recorded just
/// before the terminal: delivered within the turn.
#[tokio::test]
async fn steer_recorded_before_the_terminal() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 2, None);
    let (line, client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&steer_reply(&line)).await;
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&user_message(&client)).await;
    turn.vendor.emit(&terminal("completed")).await;
    assert_eq!(answered(steered).await, Ok(queued()));
    let end = ended(turn.running).await;
    assert!(end.outcome.is_ok(), "{:?}", end.outcome);
    assert_eq!(delivered(&mut turn.observations), vec![2]);
}

/// The end race, steer last: once the terminal ended the turn, a steer is
/// `NoActiveTurn` and nothing is written.
#[tokio::test]
async fn steer_after_the_terminal_is_no_active_turn() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&terminal("completed")).await;
    let end = ended(turn.running).await;
    assert!(end.outcome.is_ok(), "{:?}", end.outcome);
    assert_eq!(
        answered(steer(&turn.driver, 1, None)).await,
        Err(SteerError::NoActiveTurn)
    );
    assert!(turn.vendor.silent(Duration::from_millis(200)).await);
}

/// No turn has run: `NoActiveTurn`, with no vendor I/O.
#[tokio::test]
async fn steer_with_no_turn_is_no_active_turn() {
    let rig = Rig::new();
    let (driver, _observations) = rig.driver();
    assert_eq!(
        answered(steer(&driver, 1, None)).await,
        Err(SteerError::NoActiveTurn)
    );
}

/// A steer naming another vendor turn than the running one is
/// `TurnMismatch`, and nothing is written.
#[tokio::test]
async fn steer_naming_another_turn_is_a_mismatch() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    assert_eq!(
        answered(steer(
            &turn.driver,
            1,
            Some("019a0000-0000-7000-8000-000000200009")
        ))
        .await,
        Err(SteerError::TurnMismatch)
    );
    assert!(turn.vendor.silent(Duration::from_millis(200)).await);
}

/// The vendor refuses steer in the turn's phase (a review or compact
/// turn): `NotSteerable`.
#[tokio::test]
async fn steer_refused_in_a_non_steerable_phase() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, _client) = steer_written(&mut turn.vendor).await;
    let mut refusal = steer_refusal(&line, "cannot steer a review turn");
    refusal["error"]["data"] = json!({"message": "cannot steer a review turn",
        "codexErrorInfo": {"activeTurnNotSteerable": {"turnKind": "review"}},
        "additionalDetails": null});
    turn.vendor.emit(&refusal).await;
    assert_eq!(answered(steered).await, Err(SteerError::NotSteerable));
}

/// An error the packet does not map proves nothing about the input:
/// `NotDelivered`.
#[tokio::test]
async fn steer_unknown_refusal_is_uncertain() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, _client) = steer_written(&mut turn.vendor).await;
    turn.vendor
        .emit(&json!({"id": line["id"], "error": {"code": -32603, "message": "failed to steer turn: busy"}}))
        .await;
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
}

/// A reply naming another turn contradicts the precondition: the
/// generation fails `protocol`, the steer is `NotDelivered`, and no
/// `steer.delivered` follows.
#[tokio::test]
async fn steer_reply_naming_another_turn_fails_the_generation() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, client) = steer_written(&mut turn.vendor).await;
    turn.vendor
        .emit(&json!({"id": line["id"], "result": {"turnId": "turn-other"}}))
        .await;
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
    turn.vendor.emit(&user_message(&client)).await;
    let end = ended(turn.running).await;
    assert_eq!(protocol_detail(&end), CONTRADICTED);
    assert!(delivered(&mut turn.observations).is_empty());
}

/// via-gaz r2 #10 (C2 §1 rule 6): a success reply that is no `{turnId}`
/// is a malformed known message: the generation fails `protocol` with a
/// bounded detail, the steer is `NotDelivered` (uncertain), and its later
/// record delivers nothing. Its evidence is the line as received (r4
/// #10), reordered and spaced.
#[tokio::test]
async fn steer_malformed_reply_fails_the_generation() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, client) = steer_written(&mut turn.vendor).await;
    let received = malformed_reply(&line, 0);
    turn.vendor.emit_raw(&received).await;
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
    turn.vendor.emit(&user_message(&client)).await;
    let end = ended(turn.running).await;
    assert_eq!(protocol_detail(&end), MALFORMED);
    kept_malformed_reply(&end, &line, &received);
    assert!(delivered(&mut turn.observations).is_empty());
}

/// A steer while the turn is submitting waits for its acceptance (C1
/// §3.4), writing nothing until the start's reply names the turn.
#[tokio::test]
async fn steer_while_submitting_waits_for_acceptance() {
    let rig = Rig::new();
    let mut vendor = rig.script();
    let (driver, _observations) = rig.driver();
    let running = run(&driver, 1, driver.prepare());
    vendor.handshake(USER_AGENT, &[model(MODEL)]).await;
    let resume = read_method(&mut vendor, "thread/resume").await;
    vendor.emit(&thread_reply(&resume["id"])).await;
    let start = read_method(&mut vendor, "turn/start").await;
    let steered = steer(&driver, 1, None);
    assert!(
        vendor.silent(Duration::from_millis(200)).await,
        "no steer before acceptance"
    );
    vendor
        .emit(
            &json!({"id": start["id"], "result": {"turn": {"id": TURN_A, "status": "inProgress"}}}),
        )
        .await;
    let (line, client) = steer_written(&mut vendor).await;
    vendor.emit(&steer_reply(&line)).await;
    vendor.emit(&user_message(&client)).await;
    assert_eq!(answered(steered).await, Ok(queued()));
    vendor.emit(&terminal("completed")).await;
    assert!(ended(running).await.outcome.is_ok());
}

/// A steer waiting for acceptance when the start is refused: the turn
/// never ran, `NoActiveTurn`, nothing written.
#[tokio::test]
async fn steer_while_submitting_a_refused_start_is_no_active_turn() {
    let rig = Rig::new();
    let mut vendor = rig.script();
    let (driver, _observations) = rig.driver();
    let running = run(&driver, 1, driver.prepare());
    vendor.handshake(USER_AGENT, &[model(MODEL)]).await;
    let resume = read_method(&mut vendor, "thread/resume").await;
    vendor.emit(&thread_reply(&resume["id"])).await;
    let start = read_method(&mut vendor, "turn/start").await;
    let steered = steer(&driver, 1, None);
    assert!(vendor.silent(Duration::from_millis(200)).await);
    vendor
        .emit(&json!({"id": start["id"], "error": {"code": -32600, "message": "refused"}}))
        .await;
    assert!(ended(running).await.outcome.is_err());
    assert_eq!(answered(steered).await, Err(SteerError::NoActiveTurn));
    assert!(vendor.silent(Duration::from_millis(200)).await);
}

/// A cancel ends the turn while the steer, queued by the vendor, waits for
/// its record: the interrupted terminal answers it `NotDelivered`.
#[tokio::test]
async fn steer_waiting_when_a_cancel_ends_the_turn() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, _client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&steer_reply(&line)).await;
    let now = Instant::now();
    turn.running.stop.send_replace(Some(order(
        crate::StopCause::Cancel,
        now + Duration::from_secs(3),
    )));
    let interrupt = read_method(&mut turn.vendor, "turn/interrupt").await;
    turn.vendor
        .emit(&json!({"id": interrupt["id"], "result": {}}))
        .await;
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&terminal("interrupted")).await;
    let end = ended(turn.running).await;
    assert_eq!(
        end.terminal.as_ref().map(|terminal| terminal.status),
        Some(crate::VendorTerminalStatus::Interrupted)
    );
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
    assert!(delivered(&mut turn.observations).is_empty());
}

/// The wall ends the turn while the written steer has no reply: the turn
/// fails at its deadline and answers the steer `NotDelivered`.
#[tokio::test(start_paused = true)]
async fn steer_waiting_at_the_wall() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(30)).await;
    let steered = steer(&turn.driver, 1, None);
    let (_line, _client) = steer_written(&mut turn.vendor).await;
    let end = tokio::time::timeout(Duration::from_secs(600), turn.running.task)
        .await
        .expect("the turn ended")
        .unwrap()
        .0;
    match &end.outcome {
        Err(AdapterError::Route(failure)) => assert!(
            matches!(failure.cause, RouteError::Deadline { .. }),
            "{:?}",
            failure.cause
        ),
        other => panic!("not the wall's deadline: {other:?}"),
    }
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
}

/// via-gaz r1 #2 (two-fact rule): the vendor records the input, then its
/// reply names another turn. The record alone never delivers it: the
/// generation fails `protocol`, the steer is `NotDelivered`, and no
/// `steer.delivered` goes out.
#[tokio::test]
async fn steer_recorded_then_a_reply_naming_another_turn_is_not_delivered() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&user_message(&client)).await;
    turn.vendor
        .emit(&json!({"id": line["id"], "result": {"turnId": "turn-other"}}))
        .await;
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
    let end = ended(turn.running).await;
    assert_eq!(protocol_detail(&end), CONTRADICTED);
    assert!(delivered(&mut turn.observations).is_empty());
}

/// via-gaz r1 #2, r2 #10: the vendor records the input, then its reply is
/// no `{turnId}`: nothing proves it queued, so `NotDelivered`, no
/// `steer.delivered`; the malformed reply fails the generation
/// `protocol`. Its evidence is the first 64 KiB of the line as received
/// (r4 #10), the line over them.
#[tokio::test]
async fn steer_recorded_then_a_malformed_reply_is_not_delivered() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&user_message(&client)).await;
    let received = malformed_reply(&line, UNDECODED_BYTES);
    turn.vendor.emit_raw(&received).await;
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
    let end = ended(turn.running).await;
    assert_eq!(protocol_detail(&end), MALFORMED);
    kept_malformed_reply(&end, &line, &received);
    assert!(delivered(&mut turn.observations).is_empty());
}

/// via-gaz r1 #2: the vendor records the input, then refuses it: a
/// refusal is no valid reply, so the input is uncertain (`NotDelivered`),
/// never delivered, whatever the refusal says.
#[tokio::test]
async fn steer_recorded_then_refused_is_not_delivered() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&user_message(&client)).await;
    turn.vendor
        .emit(&steer_refusal(&line, "no active turn to steer"))
        .await;
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
    assert!(delivered(&mut turn.observations).is_empty());
}

/// via-gaz r1 #5 (`NotRecorded`): the vendor records the input and its
/// valid reply comes only past the record's wait: the vendor took it, but
/// no `steer.delivered` went out, so `NotRecorded` with the delivery a
/// success would give. The turn goes on.
#[tokio::test(start_paused = true)]
async fn steer_reply_after_the_record_wait_is_not_recorded() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (line, client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&user_message(&client)).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    turn.vendor.emit(&steer_reply(&line)).await;
    assert_eq!(
        answered(steered).await,
        Err(SteerError::NotRecorded { delivery: queued() })
    );
    assert!(delivered(&mut turn.observations).is_empty());
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&terminal("completed")).await;
    assert!(ended(turn.running).await.outcome.is_ok());
}

/// via-gaz r1 #3, #5 (documented limitation): the vendor recorded the
/// input, and the server's stdout ends before its reply. With no valid
/// reply the input is `NotDelivered` (uncertain), never delivered, and no
/// `steer.delivered` goes out.
#[tokio::test]
async fn steer_recorded_when_the_server_dies_is_not_delivered() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (_line, client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&user_message(&client)).await;
    turn.vendor.end_stdout().await;
    let end = tokio::time::timeout(Duration::from_secs(30), turn.running.task)
        .await
        .expect("the turn ended")
        .unwrap()
        .0;
    assert!(end.outcome.is_err(), "{:?}", end.outcome);
    assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
    assert!(delivered(&mut turn.observations).is_empty());
}

/// via-gaz r1 #5: a written steer awaiting its reply when the server's
/// stdout ends: `NotDelivered`.
#[tokio::test]
async fn steer_pending_when_the_server_dies_is_not_delivered() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let steered = steer(&turn.driver, 1, None);
    let (_line, _client) = steer_written(&mut turn.vendor).await;
    turn.vendor.end_stdout().await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), steered)
            .await
            .expect("the steer is answered")
            .unwrap(),
        Err(SteerError::NotDelivered)
    );
}

/// via-gaz r1 #5: two steers with the same text at once are two inputs:
/// distinct client message IDs, each delivered by its own record, in
/// either order, each with its own token.
#[tokio::test]
async fn concurrent_identical_steers_are_delivered_apart() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let first = steer(&turn.driver, 1, None);
    let (first_line, first_client) = steer_written(&mut turn.vendor).await;
    let second = steer(&turn.driver, 2, None);
    let (second_line, second_client) = steer_written(&mut turn.vendor).await;
    assert_ne!(first_client, second_client);
    turn.vendor.emit(&steer_reply(&first_line)).await;
    turn.vendor.emit(&steer_reply(&second_line)).await;
    turn.vendor.emit(&user_message(&second_client)).await;
    assert_eq!(answered(second).await, Ok(queued()));
    assert!(!first.is_finished(), "the other record is not its own");
    turn.vendor.emit(&user_message(&first_client)).await;
    assert_eq!(answered(first).await, Ok(queued()));
    let mut tokens = delivered(&mut turn.observations);
    tokens.sort_unstable();
    assert_eq!(tokens, vec![1, 2]);
}

/// via-gaz r1 #5 (C2 `SteerInput.turn`): a steer naming another turn
/// number than the running one is `TurnMismatch`, nothing written.
#[tokio::test]
async fn steer_of_another_turn_number_is_a_mismatch() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    assert_eq!(
        answered(steer_input(&turn.driver, (2, 1), (None, "also"))).await,
        Err(SteerError::TurnMismatch)
    );
    assert!(turn.vendor.silent(Duration::from_millis(200)).await);
}

/// The steers held behind VIA's writer: the vendor stops reading, a first
/// steer with a long text starts writing into the full pipe, and a second
/// one is queued behind it, never handed to Wire.
struct Held {
    first: JoinHandle<Result<SteerDelivery, SteerError>>,
    second: JoinHandle<Result<SteerDelivery, SteerError>>,
}

async fn hold_writer(turn: &Steering, stdio: &TestStdio) -> Held {
    let writes = stdio.writes();
    let first = steer_input(&turn.driver, (1, 1), (None, &"x".repeat(8 * 1024)));
    let by = Instant::now() + Duration::from_secs(5);
    while stdio.write_state(writes + 1) != Some(WriteState::Started) {
        assert!(Instant::now() < by, "the first steer never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let second = steer(&turn.driver, 2, None);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(stdio.writes(), writes + 1, "the second is held unstarted");
    assert!(!second.is_finished());
    Held { first, second }
}

/// Reads every line VIA writes from now until it is silent: the started
/// steer is finished whole, and no other `turn/steer` follows.
async fn no_steer_after_the_started_one(vendor: &mut VendorEnds) -> Vec<Value> {
    let mut lines = Vec::new();
    while let Ok(Some(line)) = tokio::time::timeout(Duration::from_millis(500), vendor.next()).await
    {
        lines.push(line);
    }
    let steers: Vec<_> = lines
        .iter()
        .filter(|line| line["method"] == "turn/steer")
        .collect();
    assert_eq!(steers.len(), 1, "{lines:?}");
    assert_eq!(
        steers[0]["params"]["input"][0]["text"]
            .as_str()
            .map(str::len),
        Some(8 * 1024)
    );
    lines
}

/// Both held steers end unanswered by the vendor, never delivered
/// (via-gaz r2 #11): the started one may have reached the vendor
/// (`NotDelivered`, uncertain); the queued one never had a byte written,
/// and its turn ended (`NoActiveTurn`).
async fn neither_delivered(held: Held) {
    assert_eq!(answered(held.first).await, Err(SteerError::NotDelivered));
    assert_eq!(answered(held.second).await, Err(SteerError::NoActiveTurn));
}

/// via-gaz r1 #1 (C2 §2 withdrawal): the turn completes while a steer is
/// queued behind VIA's held writer; once the writer is free, the started
/// steer is finished whole and the queued one never goes out.
#[tokio::test]
async fn a_queued_steer_is_withdrawn_when_the_turn_completes() {
    let rig = Rig::new();
    let (mut turn, stdio) = steering_within(&rig, 256).await;
    let held = hold_writer(&turn, &stdio).await;
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&terminal("completed")).await;
    let end = ended(turn.running).await;
    assert!(end.outcome.is_ok(), "{:?}", end.outcome);
    neither_delivered(held).await;
    no_steer_after_the_started_one(&mut turn.vendor).await;
}

/// via-gaz r1 #1: a cancel's order withdraws the queued steer before its
/// interrupt is queued; the interrupt still goes out, the steer never.
#[tokio::test]
async fn a_queued_steer_is_withdrawn_when_the_turn_is_cancelled() {
    let rig = Rig::new();
    let (mut turn, stdio) = steering_within(&rig, 256).await;
    let held = hold_writer(&turn, &stdio).await;
    turn.running.stop.send_replace(Some(order(
        crate::StopCause::Cancel,
        Instant::now() + Duration::from_secs(3),
    )));
    tokio::time::sleep(Duration::from_millis(100)).await;
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&terminal("interrupted")).await;
    let end = ended(turn.running).await;
    assert_eq!(
        end.terminal.as_ref().map(|terminal| terminal.status),
        Some(crate::VendorTerminalStatus::Interrupted)
    );
    neither_delivered(held).await;
    let lines = no_steer_after_the_started_one(&mut turn.vendor).await;
    assert!(
        lines.iter().any(|line| line["method"] == "turn/interrupt"),
        "{lines:?}"
    );
}

/// via-gaz r1 #1: a forced stop ends the turn with a steer queued behind
/// the held writer; the queued steer never goes out.
#[tokio::test]
async fn a_queued_steer_is_withdrawn_when_the_turn_is_forced() {
    let rig = Rig::new();
    let (mut turn, stdio) = steering_within(&rig, 256).await;
    let held = hold_writer(&turn, &stdio).await;
    turn.running.force.send_replace(Some(Instant::now()));
    let end = ended(turn.running).await;
    assert!(end.outcome.is_err(), "{:?}", end.outcome);
    neither_delivered(held).await;
    no_steer_after_the_started_one(&mut turn.vendor).await;
}

/// via-gaz r1 #1: the turn's `run_turn` is dropped with a steer queued
/// behind the held writer; the queued steer never goes out.
#[tokio::test]
async fn a_queued_steer_is_withdrawn_when_the_turn_is_dropped() {
    let rig = Rig::new();
    let (mut turn, stdio) = steering_within(&rig, 256).await;
    let held = hold_writer(&turn, &stdio).await;
    abandon(turn.running).await;
    neither_delivered(held).await;
    no_steer_after_the_started_one(&mut turn.vendor).await;
}

/// The vendor's `turn/steer` line, whatever its text.
async fn any_steer(vendor: &mut VendorEnds) -> Value {
    read_method(vendor, "turn/steer").await
}

/// via-gaz r1 #4 (C2 §2): steers take the control budget less the
/// cleanup's reserved room. Three written and unanswered fill the steer
/// share's bytes (each is charged its line's maximum), so a fourth is
/// `OverCapacity` and nothing is written; one answered frees its share.
#[tokio::test]
async fn steers_past_their_byte_share_are_over_capacity() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let mut lines = Vec::new();
    let mut waiting = Vec::new();
    for token in 1..=3 {
        waiting.push(steer(&turn.driver, token, None));
        lines.push(steer_written(&mut turn.vendor).await.0);
    }
    assert_eq!(
        answered(steer(&turn.driver, 4, None)).await,
        Err(SteerError::OverCapacity)
    );
    assert!(turn.vendor.silent(Duration::from_millis(200)).await);
    turn.vendor
        .emit(&steer_refusal(&lines[0], "no active turn to steer"))
        .await;
    assert_eq!(
        answered(waiting.remove(0)).await,
        Err(SteerError::NoActiveTurn)
    );
    let fifth = steer(&turn.driver, 5, None);
    steer_written(&mut turn.vendor).await;
    drop(fifth);
}

/// via-gaz r1 #4: one steer whose line could take more than the steer
/// share is `OverCapacity` before anything is written; the longest that
/// fits is written.
#[tokio::test]
async fn a_steer_past_the_byte_share_is_over_capacity() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let base = via_routes::codex::turn_steer_len("");
    let fits = "a".repeat(STEER_SHARE.1 - base);
    assert_eq!(via_routes::codex::turn_steer_len(&fits), STEER_SHARE.1);
    let over = format!("{fits}a");
    assert_eq!(
        answered(steer_input(&turn.driver, (1, 1), (None, &over))).await,
        Err(SteerError::OverCapacity)
    );
    assert!(turn.vendor.silent(Duration::from_millis(200)).await);
    let _fitting = steer_input(&turn.driver, (1, 2), (None, &fits));
    let line = any_steer(&mut turn.vendor).await;
    assert_eq!(
        line["params"]["input"][0]["text"].as_str().map(str::len),
        Some(fits.len())
    );
}

/// via-gaz r1 #4: with the steer share full, a cancel still goes out: its
/// interrupt has its own reserved room, and the turn ends interrupted and
/// acknowledged.
#[tokio::test]
async fn a_cancel_goes_out_while_steers_fill_their_share() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    let mut waiting = Vec::new();
    for token in 1..=3 {
        waiting.push(steer(&turn.driver, token, None));
        steer_written(&mut turn.vendor).await;
    }
    assert_eq!(
        answered(steer(&turn.driver, 4, None)).await,
        Err(SteerError::OverCapacity)
    );
    turn.running.stop.send_replace(Some(order(
        crate::StopCause::Cancel,
        Instant::now() + Duration::from_secs(3),
    )));
    let interrupt = read_method(&mut turn.vendor, "turn/interrupt").await;
    turn.vendor
        .emit(&json!({"id": interrupt["id"], "result": {}}))
        .await;
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&terminal("interrupted")).await;
    let acknowledged = turn.running.acknowledged.clone();
    let end = ended(turn.running).await;
    assert_eq!(
        end.terminal.as_ref().map(|terminal| terminal.status),
        Some(crate::VendorTerminalStatus::Interrupted)
    );
    assert!(*acknowledged.borrow(), "the cancel was acknowledged");
    for steered in waiting {
        assert_eq!(answered(steered).await, Err(SteerError::NotDelivered));
    }
}

/// via-gaz r2 #9: a turn's delivered steers retire their bookings once
/// both the driver answered them and the consumer emitted them, so many
/// sequential successes keep the turn's bookkeeping to its open steers.
#[tokio::test]
async fn sequential_delivered_steers_keep_their_bookings_bounded() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    for token in 1..=20 {
        let steered = steer(&turn.driver, token, None);
        let (line, client) = steer_written(&mut turn.vendor).await;
        turn.vendor.emit(&steer_reply(&line)).await;
        turn.vendor.emit(&user_message(&client)).await;
        assert_eq!(answered(steered).await, Ok(queued()));
    }
    assert_eq!(
        delivered(&mut turn.observations),
        (1..=20).collect::<Vec<_>>()
    );
    assert_eq!(super::super::steer::latest_booked(), Some(0));
    turn.vendor.emit(&tool_completed(EXEC)).await;
    turn.vendor.emit(&terminal("completed")).await;
    assert!(ended(turn.running).await.outcome.is_ok());
}

/// via-gaz r1 #5, r2 #5 (observation overflow): the session's observation
/// channel is full when a steer's two facts are in. Its `steer.delivered`
/// cannot be admitted within the stall bound, so the turn fails
/// `overflow` and the steer, which the vendor took, is `NotRecorded` with
/// the delivery a success would give; no `steer.delivered` goes out.
#[tokio::test(start_paused = true)]
async fn steer_delivered_into_a_full_observation_channel_is_not_recorded() {
    let rig = Rig::new();
    let mut turn = steering(&rig, Duration::from_secs(600)).await;
    while turn.observations.try_recv().is_ok() {}
    let steered = steer(&turn.driver, 1, None);
    let (line, client) = steer_written(&mut turn.vendor).await;
    turn.vendor.emit(&steer_reply(&line)).await;
    // Fill the channel, one observation per delta, unread.
    let mut n = 0;
    while turn.observations.capacity() > 0 {
        let queued = turn.observations.len();
        turn.vendor.emit_raw(&stream_delta(THREAD, TURN_A, n)).await;
        n += 1;
        let by = Instant::now() + Duration::from_secs(1);
        while turn.observations.len() == queued {
            assert!(Instant::now() < by, "delta {n} made no observation");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    turn.vendor.emit(&user_message(&client)).await;
    // Past the 10 s stall bound (paused time).
    let answer = tokio::time::timeout(Duration::from_secs(60), steered)
        .await
        .expect("the steer is answered")
        .unwrap();
    assert_eq!(answer, Err(SteerError::NotRecorded { delivery: queued() }));
    let end = tokio::time::timeout(Duration::from_secs(60), turn.running.task)
        .await
        .expect("the turn ended")
        .unwrap()
        .0;
    match &end.outcome {
        Err(AdapterError::Route(failure)) => assert!(
            matches!(failure.cause, RouteError::Overflow { .. }),
            "{:?}",
            failure.cause
        ),
        other => panic!("not the turn's overflow: {other:?}"),
    }
    assert!(delivered(&mut turn.observations).is_empty());
}

/// via-gaz r3 #11: two sessions share one server over a 256-byte pipe the
/// vendor stops reading. Session 2's `turn/start` (data) starts writing
/// and holds Wire's writer; session 1's steer is then handed to Wire
/// behind it, no byte written. The server's stdout ends: the connection
/// fails with the steer's write unanswered. Its ticket proves no byte
/// went out, so it is `NoActiveTurn` (nothing applied), not uncertain.
#[tokio::test]
async fn a_handed_unwritten_steer_at_connection_failure_is_no_active_turn() {
    let rig = Rig::new();
    let (mut vendor, stdio) = rig.set.codex.as_ref().unwrap().servers().script_within(256);
    let (driver, _observations, _cancel) = rig.session();
    let running = run(&driver, 1, driver.prepare());
    vendor.handshake(USER_AGENT, &[model(MODEL)]).await;
    let resume = read_method(&mut vendor, "thread/resume").await;
    vendor.emit(&thread_reply(&resume["id"])).await;
    accept(&mut vendor).await;
    let (other, _other_observations, _other_cancel) =
        rig.session_as("s_000000000002", &thread_of(2));
    let other_running = run(&other, 1, other.prepare());
    let resume = read_method(&mut vendor, "thread/resume").await;
    vendor
        .emit(&thread_reply_of(&resume["id"], &thread_of(2)))
        .await;
    // Session 2's turn/start is the next write; the vendor reads no more.
    let start = stdio.writes() + 1;
    let by = Instant::now() + Duration::from_secs(5);
    while stdio.write_state(start) != Some(WriteState::Started) {
        assert!(Instant::now() < by, "session 2's turn/start never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let steered = steer(&driver, 1, None);
    let by = Instant::now() + Duration::from_secs(5);
    while stdio.writes() < start + 1 {
        assert!(Instant::now() < by, "the steer was never handed to Wire");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        matches!(
            stdio.write_state(start + 1),
            Some(WriteState::Queued | WriteState::Claimed)
        ),
        "{:?}",
        stdio.write_state(start + 1)
    );
    vendor.end_stdout().await;
    assert_eq!(answered(steered).await, Err(SteerError::NoActiveTurn));
    assert!(ended(running).await.outcome.is_err());
    let _other = ended(other_running).await;
}

/// via-gaz r3 (b): the server's stdout ends while a steer waits in the
/// feeder behind a started one, never handed to Wire: the started one is
/// uncertain (`NotDelivered`), the never-handed one `NoActiveTurn`.
#[tokio::test]
async fn a_never_handed_steer_at_server_death_is_no_active_turn() {
    let rig = Rig::new();
    let (mut turn, stdio) = steering_within(&rig, 256).await;
    let held = hold_writer(&turn, &stdio).await;
    turn.vendor.end_stdout().await;
    let end = tokio::time::timeout(Duration::from_secs(30), turn.running.task)
        .await
        .expect("the turn ended")
        .unwrap()
        .0;
    assert!(end.outcome.is_err(), "{:?}", end.outcome);
    neither_delivered(held).await;
    assert!(delivered(&mut turn.observations).is_empty());
}
