//! The OS layer: every `unsafe` system call pinout makes lives here
//! (NF-2), behind safe functions. Nothing in this module knows about the
//! supervisor.
//!
//! - [`spawn`] starts a child with `std::process` and a `pre_exec` hook.
//! - [`pidfd`] waits for, reaps and signals a child through its pidfd, so a
//!   recycled pid is never signalled (P-10a).
//! - [`sys`] holds the small calls the rest of pinout needs: limits,
//!   `statvfs`, `poll`, liveness probes, the double fork.
#![allow(
    unsafe_code,
    reason = "the one module that makes system calls; each block has a SAFETY comment"
)]

pub mod pidfd;
pub mod spawn;
pub mod sys;
