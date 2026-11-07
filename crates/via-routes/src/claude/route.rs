//! The Claude Code route's private per-turn lifecycle (packet §§2, 5–7;
//! adapter design §6): one VIA turn on one private `claude -p` process,
//! over the shared private lifecycle ([`private::turn`]). Route owns the
//! wire order: the one user line, the steer lines and their pairing with
//! Claude's replays (packet §5), an immediate decline of every control
//! request on the control lane, the one interrupt (paired by the ID it
//! allocates), stdin EOF after the result, and the phase rules that need
//! no Claude semantics. Identity, acceptance, the handshake check and the
//! terminal mapping are the Adapter's normalizer.

use std::collections::HashSet;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

use super::messages::{
    Block, ControlRequest, DecodeError, Message, ResultMessage, UserContent, control_decline,
    decode, interrupt_request, user_start, user_steer,
};
use crate::private::{
    self, AfterTerminal, Closed, Failed, Hop, Interrupt, PrivateProtocol, Serving, pending,
    protocol,
};
use crate::steer::{ControlPermit, SteerProgress, SteerRefused, SteerRequest};
use crate::{
    Deadline, PrivateProcessSpec, Retirement, RouteError, RouteFailure, RouteRuntime, SendOutcome,
    StopSources, StopWatch, TurnNumber,
};
use via_wire::{
    ExitReport, OutboundMessage, PendingWrite, WireCleanup, WireCloseReport, WireError,
    WireMessages, WireSender, WriteBounds,
};

/// The packet §6 bound on answering a control request: its decline's
/// first byte, or the turn fails closed.
const DECLINE_WITHIN: Duration = Duration::from_secs(5);

/// How long Claude Code may take to exit after the result and stdin EOF.
/// It normally exits within a second; a background task (a `Bash` call
/// with `run_in_background`) keeps it alive until the task ends, and then
/// it starts a follow-up turn of its own (observed on 2.1.295). The VIA
/// turn ends at its result, so past this grace Host force-closes the group.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// The decoded messages that may wait for room on the hop before Route
/// stops reading (runtime §8: 1,024 messages of route data, with its
/// 4 MiB). Reading ahead keeps the control lane answered while the
/// Adapter's observations are blocked (packet §6).
const READ_AHEAD: usize = 1024;

/// What the hop hands the Adapter, in decode order.
#[derive(Debug)]
pub enum ClaudeItem {
    /// A decoded message, for the normalizer.
    Message(Message),
    /// A control request whose decline was written whole (packet §6, Q9):
    /// only now may it be reported and its call's denial suppressed.
    Declined(ControlRequest),
    /// VIA enqueued its one interrupt under this request ID, before any
    /// later message was read: its receipt pairs with it (packet §7).
    InterruptSent(String),
    /// VIA began writing a steer line, before any later message was read:
    /// until Claude replays it, an interrupt receipt may list it as still
    /// queued (packet §7).
    SteerWritten,
    /// Claude replayed the steer line of the caller with this token before
    /// the turn's result: it took the input into the running turn (packet
    /// §5). The replay itself is never content.
    SteerDelivered(u64),
}

/// The one start of a Claude turn: the prompt as one user line.
#[derive(Debug)]
pub struct ClaudeStart {
    turn: TurnNumber,
    prompt: String,
}

impl ClaudeStart {
    /// Turn `turn`'s start with `prompt`.
    pub fn new(turn: TurnNumber, prompt: String) -> Self {
        Self { turn, prompt }
    }

    /// The start's turn.
    pub fn turn(&self) -> TurnNumber {
        self.turn
    }
}

/// The process facts of a finalized Claude turn.
#[derive(Clone, Copy, Debug)]
pub struct ClaudeRouteResult {
    /// Host-confirmed vendor exit after stdin EOF; both fields `None` when
    /// none was confirmed (the late path).
    pub exit: ExitReport,
    /// Group cleanup certainty.
    pub cleanup: WireCleanup,
    /// A Host journal write in the cleanup had an uncertain outcome.
    pub journal_uncertain: bool,
    /// Host stopped the group while its vendor was live.
    pub forced: bool,
}

/// A Claude turn's end, as Route hands it to the Adapter.
#[derive(Debug)]
pub struct ClaudeTurn {
    /// The route's outcome: the finalized process, or the first failure
    /// with Route's evidence.
    pub outcome: Result<ClaudeRouteResult, RouteFailure>,
    /// The first `result` Route read, kept whatever became of its delivery
    /// (AD4): the Adapter normalizes it when the hop never handed it on.
    pub result: Option<Box<ResultMessage>>,
}

/// The private Claude Code route over the daemon's Route runtime.
pub struct ClaudeRoute {
    runtime: Arc<RouteRuntime>,
}

impl ClaudeRoute {
    /// The route over the daemon's Route runtime.
    pub fn new(runtime: Arc<RouteRuntime>) -> Self {
        Self { runtime }
    }

    /// Runs one Claude turn on its own private process, over the shared
    /// private lifecycle (S1 rules 1 to 4, F21): the stop order, the
    /// daemon force and the wall act as on every private route, the stop
    /// order's soft stop being the one interrupt control request. Every
    /// admitted message and the interrupt's ID go on the `hop` in decode
    /// order; up to 1,024 messages (4 MiB) wait for room on it, so a
    /// control request is still read and declined at once while the
    /// Adapter's observations are blocked. `steer` is the turn's steer
    /// lane (packet §5): each input is written once the prompt was and
    /// before the result, and delivered by Claude's replay of it before the
    /// result. The turn's end goes on `end`. Returns the process's
    /// retirement.
    pub async fn turn(
        &self,
        process: PrivateProcessSpec,
        start: ClaudeStart,
        hop: Hop<ClaudeItem>,
        signals: (
            Deadline,
            watch::Receiver<Option<tokio::time::Instant>>,
            (StopWatch, StopSources),
        ),
        (end, steer): (oneshot::Sender<ClaudeTurn>, mpsc::Receiver<SteerRequest>),
    ) -> Retirement {
        private::turn::<ClaudeLane>(&self.runtime, process, start, hop, signals, (end, steer)).await
    }
}

/// The `result` was read: the turn's terminal for the lifecycle.
pub(crate) struct ResultRead;

/// One Claude turn's route state.
pub(crate) struct ClaudeLane {
    end: oneshot::Sender<ClaudeTurn>,
    /// The first `result`, kept (AD4).
    result: Option<Box<ResultMessage>>,
    /// The driver's steer requests for this turn; `None` once its lane
    /// closed.
    requests: Option<mpsc::Receiver<SteerRequest>>,
    /// The steer line being written, kept pinned while other waits run:
    /// one at a time.
    writing: Option<PendingWrite>,
    /// The steers written, or being written, that are not answered yet.
    steers: Vec<Steer>,
    /// A steer was still unreplayed at the result: Claude may already
    /// have started a turn of its own for it, so the process stops at once
    /// (packet §5).
    lost: bool,
    /// This turn's tool calls for steer admission (packet §5).
    tools: ToolCalls,
}

/// The most tool calls a turn tracks for steer admission, open and
/// completed together; IDs are short fields (decode bound), so this bounds
/// the memory too.
const TOOL_CALLS_MAX: usize = 1024;

/// A turn's tool calls as the normalizer counts them: a `tool_use` opens a
/// call once, its `tool_result` completes it, and a repeated `tool_use`
/// of an open or completed call opens nothing (critical r1 #4). A steer is
/// taken only while one is open and the record is complete.
#[derive(Default)]
struct ToolCalls {
    open: HashSet<String>,
    completed: HashSet<String>,
    /// A call past [`TOOL_CALLS_MAX`] went untracked: admission is refused
    /// for the rest of the turn.
    incomplete: bool,
}

impl ToolCalls {
    fn started(&mut self, id: &str) {
        if self.open.contains(id) || self.completed.contains(id) {
            return;
        }
        if self.open.len() + self.completed.len() >= TOOL_CALLS_MAX {
            self.incomplete = true;
            return;
        }
        self.open.insert(id.to_owned());
    }

    fn ended(&mut self, id: &str) {
        if let Some(id) = self.open.take(id) {
            self.completed.insert(id);
        }
    }

    /// Whether a tool call is known to be running.
    fn running(&self) -> bool {
        !self.incomplete && !self.open.is_empty()
    }
}

/// A steer Route started writing, until it is answered.
struct Steer {
    /// The fresh `uuid` its line carries and Claude's replay repeats.
    uuid: String,
    /// Its caller's token, which its delivery report carries.
    token: u64,
    reply: oneshot::Sender<Result<(), SteerRefused>>,
    progress: Arc<SteerProgress>,
    /// Its write answered `Written`.
    written: bool,
    /// Claude replayed it before its write answered.
    replayed: bool,
    /// Its share of the control budget, returned when it is answered.
    _permit: ControlPermit,
}

/// An event of the steer lane.
pub(crate) enum SteerEvent {
    /// The steer line's write answered.
    Written(Result<SendOutcome, WireError>),
    /// A steer request, or `None` once the driver's lane closed.
    Request(Option<SteerRequest>),
}

/// The decline of `request` was not written whole, or cannot be written:
/// the turn fails closed (packet §6), reporting no decline.
const UNANSWERED: &str = "a control request VIA could not decline";

impl ClaudeLane {
    /// The lane's next event: the steer write's answer while one is
    /// pending, else the next steer request. Cancel-safe.
    async fn next_event(&mut self) -> SteerEvent {
        let writing = self.writing.is_some();
        tokio::select! {
            biased;
            written = pending(self.writing.as_mut()), if writing => SteerEvent::Written(written),
            request = recv(self.requests.as_mut()), if !writing => SteerEvent::Request(request),
            else => std::future::pending().await,
        }
    }

    /// The steer line's write answered: one not written whole is refused
    /// at once, one written is answered once Claude replayed it.
    fn steer_written(&mut self, outcome: &Result<SendOutcome, WireError>) {
        self.writing = None;
        // The steer being written is the one whose write never answered;
        // gone when the result answered it first.
        let Some(at) = self.steers.iter().position(|steer| !steer.written) else {
            return;
        };
        if !matches!(outcome, Ok(SendOutcome::Written)) {
            self.steers.remove(at).answer(Err(SteerRefused::NotWritten));
        } else if self.steers[at].replayed {
            self.steers.remove(at).answer(Ok(()));
        } else {
            self.steers[at].written = true;
        }
    }

    /// Claude replayed the user line under `uuid`: the token of the steer
    /// it delivers, if it is one of Route's. The acknowledgement is marked
    /// before the report goes on the hop (critical r5 #1); the steer is
    /// answered once its write answered too.
    fn replayed(&mut self, uuid: Option<&str>) -> Option<u64> {
        let at = self
            .steers
            .iter()
            .position(|steer| uuid == Some(steer.uuid.as_str()))?;
        let steer = &mut self.steers[at];
        steer.progress.mark_acknowledged();
        let token = steer.token;
        if steer.written {
            self.steers.remove(at).answer(Ok(()));
        } else {
            steer.replayed = true;
        }
        Some(token)
    }

    /// The result was read: a steer Claude replayed is delivered; one not
    /// replayed lost the race (packet §5): it is `NotDelivered`, since
    /// Claude may hold it, and the process gets no exit grace.
    fn result_read(&mut self) {
        for steer in self.steers.drain(..) {
            if steer.replayed {
                steer.answer(Ok(()));
            } else {
                self.lost = true;
                steer.answer(Err(SteerRefused::NotWritten));
            }
        }
    }

    /// Packet §5: a `tool_use` opens a call, its `tool_result` completes
    /// it. What the normalizer never counts is skipped: a synthetic
    /// assistant message and a replayed user line.
    fn track_tools(&mut self, message: &Message) {
        match message {
            Message::Assistant(assistant) if !assistant.synthetic => {
                for block in &assistant.content {
                    if let Block::ToolUse { id, .. } = block {
                        self.tools.started(id);
                    }
                }
            }
            Message::User(user) if !user.replay => {
                if let UserContent::Blocks(blocks) = &user.content {
                    for block in blocks {
                        if let Block::ToolResult { tool_use_id, .. } = block {
                            self.tools.ended(tool_use_id);
                        }
                    }
                }
            }
            Message::Assistant(_)
            | Message::User(_)
            | Message::Init(_)
            | Message::PermissionDenied(_)
            | Message::Result(_)
            | Message::ControlRequest(_)
            | Message::ControlResponse(_)
            | Message::Unknown { .. } => {}
        }
    }

    fn send(self, outcome: Result<ClaudeRouteResult, RouteFailure>) {
        // The driver's turn was dropped: nobody reads the end.
        let _unread = self.end.send(ClaudeTurn {
            outcome,
            result: self.result,
        });
    }

    /// Declines `request` on the control lane at once: its first byte by
    /// [`DECLINE_WITHIN`] or the turn's deadline, whichever is first.
    async fn decline(
        serving: &mut Serving<'_, Self>,
        request: ControlRequest,
    ) -> Result<Option<ClaudeItem>, Failed> {
        let turn = serving.turn;
        // Test builds: `fail_io` stands for a decline that wrote no byte
        // (Q9: nothing is reported for it).
        #[cfg(feature = "test-failpoints")]
        let unwritten = crate::failpoint::hit_async("routes.claude.decline")
            .await
            .is_err();
        #[cfg(not(feature = "test-failpoints"))]
        let unwritten = false;
        let by = Deadline::at(
            serving
                .deadline
                .instant()
                .min(tokio::time::Instant::now() + DECLINE_WITHIN),
        );
        let written = if unwritten {
            Ok(SendOutcome::NotWritten)
        } else {
            let write = serving.sender.write(
                OutboundMessage::Control(control_decline(&request.request_id)),
                WriteBounds::CutAt(by),
            );
            serving.serve(write).await?
        };
        match written {
            Ok(SendOutcome::Written) => Ok(Some(ClaudeItem::Declined(request))),
            Ok(_) | Err(_) => Err(protocol(turn, UNANSWERED).into()),
        }
    }

    /// Starts one steer line's write (packet §5), or answers why not,
    /// nothing written. Before the prompt was written whole there is no
    /// running turn. Claude's turn has no vendor turn ID, so a steer naming
    /// one names another turn. Otherwise a steer is taken only while a tool
    /// call is open: Claude reads queued input at the step boundary after a
    /// tool, so input written with none open would miss this turn (and
    /// start one of its own). Without one, once the result was read, after
    /// the interrupt or the Adapter's stall it is `NotSteerable`.
    fn steer(serving: &mut Serving<'_, Self>, request: SteerRequest) {
        let SteerRequest {
            text,
            expected_vendor_turn,
            token,
            reply,
            progress,
            permit,
        } = request;
        let refused = if !serving.written {
            Some(SteerRefused::NotActive)
        } else if expected_vendor_turn.is_some() {
            Some(SteerRefused::TurnMismatch)
        } else if serving.lane.result.is_some()
            || serving.interrupt != Interrupt::NotSent
            || serving.stall.is_some()
            || !serving.lane.tools.running()
        {
            Some(SteerRefused::NotSteerable)
        } else {
            None
        };
        if let Some(refused) = refused {
            // The steer caller went away: nobody waits for the answer.
            let _ = reply.send(Err(refused));
            return;
        }
        let uuid = fresh_uuid(serving.turn, token);
        progress.mark_write_started();
        let written = serving.hop.made(ClaudeItem::SteerWritten);
        serving.hold((written, 0));
        serving.lane.writing = Some(serving.sender.write(
            user_steer(text, &uuid),
            WriteBounds::CutAt(serving.deadline),
        ));
        serving.lane.steers.push(Steer {
            uuid,
            token,
            reply,
            progress,
            written: false,
            replayed: false,
            _permit: permit,
        });
    }
}

impl Steer {
    /// Answers its caller and returns its control budget.
    fn answer(self, answer: Result<(), SteerRefused>) {
        // The steer caller went away: nobody waits for the answer.
        let _ = self.reply.send(answer);
    }
}

/// The next steer request, or `None` once the lane closed; never without
/// a lane.
async fn recv(requests: Option<&mut mpsc::Receiver<SteerRequest>>) -> Option<SteerRequest> {
    match requests {
        Some(requests) => requests.recv().await,
        None => std::future::pending().await,
    }
}

/// A fresh version-4 UUID for one steer line: Claude keeps it in its
/// session transcript and repeats it in the replay, so it must not repeat
/// across the session's turns. Two randomly keyed hashers of the turn and
/// token give its 128 bits; it is a correlation ID, not a secret.
fn fresh_uuid(turn: TurnNumber, token: u64) -> String {
    let half = |salt: u8| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u8(salt);
        hasher.write_u32(turn.get());
        hasher.write_u64(token);
        hasher.finish()
    };
    let mut bytes = [0_u8; 16];
    bytes[..8].copy_from_slice(&half(0).to_be_bytes());
    bytes[8..].copy_from_slice(&half(1).to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut uuid = String::with_capacity(36);
    for (at, byte) in bytes.iter().enumerate() {
        if matches!(at, 4 | 6 | 8 | 10) {
            uuid.push('-');
        }
        // Writing to a `String` cannot fail.
        let _ = write!(uuid, "{byte:02x}");
    }
    uuid
}

/// Claude Code's protocol over the private lifecycle.
impl PrivateProtocol for ClaudeLane {
    type Input = (oneshot::Sender<ClaudeTurn>, mpsc::Receiver<SteerRequest>);
    type Start = ClaudeStart;
    type Payload = Message;
    type Message = ClaudeItem;
    type Terminal = ResultRead;
    type Result = ClaudeRouteResult;
    type Kept = Infallible;
    type Keep = Infallible;
    type Event = SteerEvent;

    const READ_AHEAD: usize = READ_AHEAD;
    const UNTERMINATED: &'static str = "vendor stdout ended inside a message";

    fn open((end, requests): Self::Input) -> Self {
        Self {
            end,
            result: None,
            requests: Some(requests),
            writing: None,
            steers: Vec::new(),
            lost: false,
            tools: ToolCalls::default(),
        }
    }

    fn unopened(end: Self::Input, outcome: Result<ClaudeRouteResult, RouteFailure>) {
        Self::open(end).send(outcome);
    }

    fn finish(self, _interrupt: Interrupt, outcome: Result<ClaudeRouteResult, RouteFailure>) {
        self.send(outcome);
    }

    fn evidence(result: &ClaudeRouteResult) -> Closed {
        Closed {
            exit: result.exit,
            cleanup: result.cleanup,
            journal_uncertain: result.journal_uncertain,
            forced: result.forced,
        }
    }

    fn result(
        _terminal: ResultRead,
        exit: ExitReport,
        close: &WireCloseReport,
    ) -> ClaudeRouteResult {
        ClaudeRouteResult {
            exit,
            cleanup: close.cleanup,
            journal_uncertain: close.journal_uncertain,
            forced: close.forced,
        }
    }

    fn turn_of(start: &ClaudeStart) -> TurnNumber {
        start.turn
    }

    /// Packet §5: exactly one user line.
    fn start_message(start: ClaudeStart) -> Result<OutboundMessage, RouteError> {
        Ok(user_start(start.prompt))
    }

    fn submitted(&mut self) {}

    fn decode(bytes: &[u8], turn: TurnNumber) -> Result<Message, RouteError> {
        decode(bytes).map_err(|error| {
            protocol(
                turn,
                match error {
                    DecodeError::NotTyped => "a vendor line that is not a typed message",
                    DecodeError::Malformed(_) => "a malformed vendor message",
                    DecodeError::Limits => "a vendor message past the JSON structure limits",
                },
            )
        })
    }

    /// The phase rules Route keeps: after the result, a second result or a
    /// control request (stdin is closed: it cannot be declined) fails the
    /// turn `protocol`, unless that result names another session than the
    /// result Route kept: that is the Adapter's identity check (C2 §2's
    /// mismatch after a retained terminal), handed on, as is an init of
    /// another session. An init of the same session after the result is
    /// Claude Code's own follow-up turn, begun once a background task
    /// ended: it is not handed on, and the finalization ends now, so the
    /// group is force-closed and the turn keeps its result.
    /// Before the result, a control request is declined at once, and
    /// handed on only once its decline was written whole, and Claude's
    /// replay of a steer line is that steer's delivery (packet §5); any
    /// other replay is handed on as the user line it is, which the
    /// normalizer never takes as content. Before the result, each
    /// `tool_use` and `tool_result` is tracked for steer admission. The
    /// first result answers every steer still waiting; when one lost the
    /// race, the stop is armed as the result is read and nothing after it
    /// is handed on.
    async fn admit(
        serving: &mut Serving<'_, Self>,
        message: Message,
    ) -> Result<Option<ClaudeItem>, Failed> {
        let turn = serving.turn;
        // Claude Code's own turn for a background task's notification (a
        // resumed process runs it before the prompt): its result is not
        // this turn's, which reads on to the prompt's own.
        if matches!(&message, Message::Result(result) if result.task_notification()) {
            return Ok(None);
        }
        let read = serving.lane.result.is_some();
        let foreign = serving
            .lane
            .result
            .as_ref()
            .is_some_and(|kept| match &message {
                Message::Result(result) => result.session_id != kept.session_id,
                Message::Init(init) => init.session_id != kept.session_id,
                Message::PermissionDenied(_)
                | Message::Assistant(_)
                | Message::User(_)
                | Message::ControlRequest(_)
                | Message::ControlResponse(_)
                | Message::Unknown { .. } => false,
            });
        if foreign {
            return Ok(Some(ClaudeItem::Message(message)));
        }
        // A steer lost the race to the result (packet §5): what Claude
        // writes after it is its own turn for that steer, never this one's.
        // The finalization ends at once; what it reads meanwhile is dropped.
        if read && serving.lane.lost {
            return Ok(None);
        }
        if !read {
            serving.lane.track_tools(&message);
        }
        match message {
            Message::Result(_) if read => Err(protocol(turn, "a second result").into()),
            Message::Init(_) if read => {
                serving.deadline = Deadline::at(tokio::time::Instant::now());
                Ok(None)
            }
            Message::ControlRequest(_) if read => Err(protocol(turn, UNANSWERED).into()),
            Message::ControlRequest(request) => Self::decline(serving, request).await,
            Message::User(user) if user.replay && !read => {
                Ok(Some(match serving.lane.replayed(user.uuid.as_deref()) {
                    Some(token) => ClaudeItem::SteerDelivered(token),
                    None => ClaudeItem::Message(Message::User(user)),
                }))
            }
            Message::Result(result) => {
                serving.lane.result = Some(Box::new((*result).clone()));
                serving.lane.result_read();
                // Review r3 R3-A: the lost race's stop is armed here, as
                // the result is read, so no wait for read-ahead room or the
                // hop delays it: the wait for room ends at this deadline
                // and the turn takes the late path with its result.
                if serving.lane.lost {
                    serving.deadline = Deadline::at(tokio::time::Instant::now());
                }
                Ok(Some(ClaudeItem::Message(Message::Result(result))))
            }
            message @ (Message::Init(_)
            | Message::PermissionDenied(_)
            | Message::Assistant(_)
            | Message::User(_)
            | Message::ControlResponse(_)
            | Message::Unknown { .. }) => Ok(Some(ClaudeItem::Message(message))),
        }
    }

    fn terminal(message: &ClaudeItem) -> Option<ResultRead> {
        matches!(message, ClaudeItem::Message(Message::Result(_))).then_some(ResultRead)
    }

    /// Kept at admission, where the message is owned.
    fn retain(_serving: &mut Serving<'_, Self>, _terminal: &ResultRead) {}

    /// Claude's init follows the prompt line (packet §3): the Adapter's
    /// normalizer checks it, so nothing is read before the start.
    fn handshake<'s>(
        _serving: &'s mut Serving<'_, Self>,
        _messages: &'s mut WireMessages,
    ) -> impl Future<Output = Result<(), Failed>> + Send + 's {
        std::future::ready(Ok(()))
    }

    /// Packet §7: the interrupt control request under an ID Route
    /// allocates, handed to the Adapter before any later message.
    fn interrupt(serving: &mut Serving<'_, Self>) -> OutboundMessage {
        let id = format!("via-interrupt-{}", serving.turn.get());
        let bytes = interrupt_request(&id);
        let sent = serving.hop.made(ClaudeItem::InterruptSent(id));
        serving.hold((sent, 0));
        OutboundMessage::Interrupt(bytes)
    }

    fn bounded_exit(&self) -> bool {
        false
    }

    /// C2 A1: the stall interrupts Claude, whose interrupt reaches tools
    /// in its parent tree that the group's stop does not.
    fn interrupts_on_stall(&self) -> bool {
        true
    }

    /// Per turn: stdin EOF after the result, then S1's close (AD19),
    /// within [`EXIT_GRACE`] of the result: past it the finalization takes
    /// the late path, which force-closes the group and keeps the result.
    /// A steer that lost the race to the result leaves no grace: Claude
    /// may start a turn of its own for it, so the late path is taken at
    /// once, and what Claude writes after the result is discarded, never
    /// this turn's (packet §5).
    fn after_terminal<'s>(
        serving: &'s mut Serving<'_, Self>,
        _messages: &'s mut WireMessages,
        terminal: ResultRead,
    ) -> impl Future<Output = Result<AfterTerminal<Self>, Failed>> + Send + 's {
        let now = tokio::time::Instant::now();
        let grace = if serving.lane.lost {
            now
        } else {
            now + EXIT_GRACE
        };
        serving.deadline = Deadline::at(serving.deadline.instant().min(grace));
        std::future::ready(Ok(AfterTerminal::Finalize(terminal)))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "uninhabited: no Claude turn keeps a server, and std::future::ready of it is unreachable code"
    )]
    async fn kept(
        _serving: &mut Serving<'_, Self>,
        _sender: &WireSender,
        _messages: WireMessages,
        kept: Infallible,
    ) -> Result<ClaudeRouteResult, RouteFailure> {
        match kept {}
    }

    fn keeps_server(_serving: &Serving<'_, Self>, _cause: &RouteError) -> Option<Infallible> {
        None
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "uninhabited: no Claude turn keeps a server, and std::future::ready of it is unreachable code"
    )]
    async fn keep(
        _serving: &mut Serving<'_, Self>,
        _connection: (&WireSender, WireMessages),
        keep: Infallible,
        _failure: (Failed, Deadline),
    ) -> RouteFailure {
        match keep {}
    }

    /// The steer lane: a pending write, or requests to take.
    fn has_event(&self) -> bool {
        self.writing.is_some() || self.requests.is_some()
    }

    fn event(&mut self) -> impl Future<Output = SteerEvent> + Send + '_ {
        self.next_event()
    }

    fn on_event(serving: &mut Serving<'_, Self>, event: SteerEvent) -> Result<(), Failed> {
        match event {
            SteerEvent::Written(written) => serving.lane.steer_written(&written),
            SteerEvent::Request(Some(request)) => Self::steer(serving, request),
            SteerEvent::Request(None) => serving.lane.requests = None,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{TOOL_CALLS_MAX, ToolCalls};

    /// Review r2 N1: a repeated `tool_use` of a completed call opens
    /// nothing; parallel calls keep admission open until the last result.
    #[test]
    fn tool_calls_open_once_and_close_on_the_last_result() {
        let mut calls = ToolCalls::default();
        assert!(!calls.running());
        calls.started("a");
        calls.started("b");
        calls.ended("a");
        assert!(calls.running(), "b still runs");
        calls.ended("b");
        assert!(!calls.running());
        calls.started("a");
        calls.started("b");
        assert!(
            !calls.running(),
            "a repeated completed call reopened admission"
        );
        calls.ended("unknown");
        assert!(!calls.running());
    }

    /// Past the cap the record is incomplete: admission is refused for the
    /// rest of the turn, even while a tracked call is open.
    #[test]
    fn tool_calls_past_the_cap_refuse_for_the_turn() {
        let mut calls = ToolCalls::default();
        for n in 0..TOOL_CALLS_MAX {
            calls.started(&format!("t{n}"));
        }
        assert!(calls.running());
        calls.started("extra");
        assert!(!calls.running());
        calls.started("t0");
        assert!(!calls.running());
    }
}
