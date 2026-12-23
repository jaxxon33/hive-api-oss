//! hive-api: the HTTP surface the native Hive apps call, running beside an
//! unmodified Buzz relay. It is a port of the relevant parts of buzz-ui and
//! keeps its JSON shapes, status codes and on-disk state formats.
//!
//! The crate never writes to the relay database. Phones post signed events
//! straight to the relay; the only events hive-api publishes itself are the
//! first-owner membership grants in [`setup`], signed by the installation key.

#![deny(missing_docs)]

pub mod agent_tiles;
pub mod agents;
pub mod auth;
pub mod config;
pub mod db;
pub mod desktop;
pub mod displays;
pub mod drive;
pub mod env_file;
pub mod error;
pub mod exec;
pub mod google;
pub mod gx10;
pub mod hex_id;
pub mod jstime;
pub mod media;
pub mod push;
pub mod routes;
pub mod setup;
pub mod state;
pub mod state_file;
pub mod title_access;
pub mod titles;
pub mod triage;
pub mod units;
pub mod usage;
pub mod version;

pub mod working;

pub mod changes;

/// Recurring agent job inventory and controls.
pub mod jobs;
