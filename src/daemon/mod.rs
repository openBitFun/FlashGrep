mod bridge;
mod client;
mod convert;
mod embedded;
mod managed;
pub mod protocol;
mod repo;
mod rg_backend;
mod server;
mod service;
mod workspace_location;

pub use bridge::serve_managed_stdio_bridge;
pub use client::DaemonClient;
pub use embedded::EmbeddedSearch;
pub use managed::{
    daemon_state_file_path, daemon_state_file_path_from_open, EnsuredRepo, ManagedDaemonClient,
    OpenedRepo,
};
pub use server::{serve, serve_stdio, ServerOptions};
