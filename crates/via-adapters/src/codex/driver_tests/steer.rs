//! via-gaz: Codex steer over the scripted server (packet §3 Steer, C2 §2
//! `SteerInput`). `turn/steer` names the running turn and carries a
//! `clientUserMessageId`; the vendor's reply only queues the input, so it
//! is delivered once the vendor records it as that turn's `userMessage`
//! item with the same `clientId`, at its next step. A steer never becomes a
//! new turn, and every steer still waiting when the turn ends is answered.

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
    let mut vendor = rig.script();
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
    let driver = Arc::clone(driver);
    let input = SteerInput {
        turn: TurnNumber::try_from(1).unwrap(),
        token: SteerToken::new(token),
        text: "also".to_owned(),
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
    match end.outcome {
        Err(AdapterError::Route(failure)) => assert!(
            matches!(failure.cause, RouteError::Protocol { .. }),
            "{:?}",
            failure.cause
        ),
        other => panic!("not the generation's protocol failure: {other:?}"),
    }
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
