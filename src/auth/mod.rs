//! Who may change triage state (hive phases 3 and 4).
//!
//! - The owner: a session cookie from a one-time NIP-98 sign-in per device, or
//!   (new in hive-api) a per-request NIP-98 `Authorization: Nostr` header.
//!   Cookie writes also need the `x-buzz-triage` header and a same-origin
//!   Origin so another site cannot drive them (CSRF).
//! - Paired devices (Apple TV): `Authorization: Device <token>`, view or
//!   triage scope.
//! - The beekeeper: a bearer token that only the proposals route accepts.

pub mod gate;
pub mod nip98;
pub mod pairing;
pub mod proposal;
pub mod session;
pub mod store;

pub use gate::{authorize_owner_write, WriteAuth, WriteNeed};
pub use store::{AuthStore, DeviceRecord, DeviceScope};

#[cfg(test)]
mod tests;
