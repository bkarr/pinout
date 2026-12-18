//! The control plane's I/O (spec §8): reading control queues and writing
//! replies. What a command means is the core's business
//! (`pinout_core::control`).

pub mod reader;
pub mod reply;
