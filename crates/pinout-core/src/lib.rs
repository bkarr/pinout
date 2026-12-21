//! The pure core of pinout: configuration, variables, validation, and the
//! supervisor state machine ([`Core`]).
//!
//! Nothing here performs I/O, reads a clock or spawns anything. Whatever
//! must come from outside (files, environment, shared objects, shell
//! commands) comes through the [`host::Host`] trait, which the `pinout`
//! binary implements for real and tests implement in memory.
//!
//! The path from text to a running plan:
//!
//! ```text
//! TOML text ──raw──► spanned tree ──validate──► model::App ──plan──► LaunchPlan …
//! ```

//!
//! At run time the supervisor is [`Core`]: the runtime feeds it
//! [`Event`]s with the current time, and carries out the [`Effect`]s it
//! returns (see [`event`]).

pub mod app;
pub mod board;
pub mod conform;
pub mod control;
pub mod critical;
pub mod cron;
pub mod diag;
pub mod docschema;
pub mod event;
pub mod host;
pub mod managed;
pub mod model;
pub mod notify;
pub mod objects;
pub mod plan;
pub mod raw;
pub mod reload;
pub mod schema;
pub mod slot;
pub mod status;
#[cfg(feature = "testing")]
pub mod testing;
pub mod units;
pub mod validate;
pub mod vars;

pub use app::{AppState, Core, Internal};
pub use event::{Effect, Event, SlotId, SlotRef, Time};
pub use validate::{Input, Options, Outcome, OverlayInput, validate};
