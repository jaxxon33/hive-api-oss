//! The agent desktop live view: a client for the browser-broker desktop
//! daemon (watch role, reached over SSH) and a fenced frame cache.

mod service;
mod settings;
mod transport;
mod wire;

pub use service::{
    DesktopError, DesktopService, FrameOutcome, FrameView, ResumeOutcome, StateView, StopOutcome, Tuning,
};
pub use settings::DesktopSettings;
pub use transport::{ssh_args, CallFuture, DesktopTransport, SshTransport, TransportError, SSH_PROGRAM};
pub use wire::{valid_epoch, DeskState, Display};
