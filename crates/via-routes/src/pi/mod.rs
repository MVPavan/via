//! The Pi route (`pi-rpc`; vendor packet `docs/specs/vendors/pi.md`): its
//! typed RPC records and the lines VIA writes (§§2.1, 5–7), the private
//! per-turn process lifecycle that carries them ([`PiRoute`]) with its
//! steer lane (§2.3), and C1
//! `models`' catalog probe ([`PiRoute::available_models`]).

mod catalog;
mod messages;
mod route;
mod steer;

pub use catalog::CatalogError;

pub use messages::{
    AssistantEnd, DecodeError, MessageEnd, Record, Response, Role, SHORT_MAX, Section, StateData,
    SystemPatch, UI_METHOD_PREFIX, UiRequest, Usage, decode, steer_line_len,
};
pub use steer::{SteerFence, SteerFenceOwner, steer_fence};

pub use route::{
    AbortFacts, HandshakeFacts, PiExpect, PiItem, PiRoute, PiRouteResult, PiStart, PiTurn,
    is_marker,
};
