//! Thread triage: every thread root derives one status from relay facts plus
//! the owner's settle/snooze marks (port of `triage.ts`, `triage-store.ts`).

pub mod cards;
pub mod derive;
pub mod model;
pub mod snooze;
pub mod store;
pub mod store_io;
pub mod text;

pub use model::*;

#[cfg(test)]
mod tests_cards;
#[cfg(test)]
mod tests_derive;
#[cfg(test)]
mod tests_store;
