//! The steps of an instance's life that take time (spec §7): shell
//! commands, checks, actions and the stop sequence.
//!
//! Each is a function that takes rendered plan types from
//! `pinout_core::plan` and, where it concerns a running instance, the
//! instance's [`crate::os::pidfd::Process`]. Each returns an outcome enum
//! and knows nothing about the supervisor. To cancel one, drop its future:
//! a shell command it started is killed with its whole process group.

pub mod action;
pub mod shell;
pub mod start;
pub mod stop;
