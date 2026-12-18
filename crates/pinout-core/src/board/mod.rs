//! Pure helpers for the blackboard features (spec §11, DESIGN §11): seed
//! conversion, the snapshot document, the `pinout map` access guard and
//! the finish condition. Nothing here touches a map; the runtime does the
//! reads and writes.

pub mod access;
pub mod finish;
pub mod seed;
pub mod snapshot;

pub use seed::{SeedError, SeedValue};
