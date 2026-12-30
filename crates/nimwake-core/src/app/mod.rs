//! Application lifecycle.

mod backoff;
pub mod cidr;
mod command;
pub(crate) mod cron;
mod effect;
mod handle;
mod lease;
mod manager;
pub(crate) mod spec;
mod state;
mod transition;

pub use command::StopReason;
pub use handle::AppHandle;
pub use lease::RequestLease;
pub use manager::{
    spawn, spawn_with_capacity, spawn_with_limits, ACQUIRE_ENQUEUE_TIMEOUT,
    DEFAULT_MAILBOX_CAPACITY,
};
pub use spec::{AppSpec, LifecycleSpec, RuntimeSpec, ServerSpec, DEFAULT_MAX_PENDING_REQUESTS};
pub use state::{AppStateName, AppStatus};
