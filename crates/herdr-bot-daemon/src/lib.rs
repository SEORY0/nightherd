//! Bot daemon library: the bot registry, the durable message queue, its
//! delivery into herdr-core terminals, rooms, and local JSON IPC.
//!
//! The desktop app stays a thin client. `nightherd-botd` is the persistent process
//! that owns all of this, meant to run in a herdr-core (`hc`) terminal.

pub mod audit;
pub mod autostart;
pub mod awake;
pub mod blobs;
pub mod browser;
pub mod cards;
pub mod changes;
pub mod channels;
pub mod config;
pub mod connectors;
pub mod cloud;
pub mod compact;
pub mod context;
pub mod core;
pub mod daemon;
pub mod doctor;
pub mod drafts;
pub mod events;
pub mod files;
pub mod gateway;
pub mod guard;
pub mod harness;
pub mod ipc;
pub mod library;
pub mod memory;
pub mod mentions;
pub mod metrics;
pub mod notify;
pub mod paths;
pub mod peer;
pub mod process;
pub mod prompt;
pub mod random;
pub mod reactions;
pub mod registry;
pub mod replies;
pub mod review;
pub mod rooms;
pub mod routines;
pub mod schedule;
pub mod search;
pub mod service;
pub mod settings;
pub mod shell;
pub mod since;
pub mod skills;
pub mod store;
pub mod summaries;
pub mod tasks;
pub mod time;
pub mod timeline;
pub mod tools;
pub mod triggers;
pub mod vault;
pub mod work;

pub use config::{BotConfig, BotManifest};
pub use ipc::{Endpoint, Request, Response};
pub use paths::{BotHome, BotPaths};
pub use service::{Service, ServiceOptions};

/// Crate version reported by `nightherd-botd version` and IPC `status`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
