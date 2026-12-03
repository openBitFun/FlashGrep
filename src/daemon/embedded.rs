use std::sync::{PoisonError, RwLock};

use super::{
    protocol::{Request, Response},
    service::DaemonService,
};
use crate::Result;

/// Runs the FlashGrep workspace search service in the calling process.
///
/// Open workspaces, build or inspect indexes, query, and close workspaces using
/// the same request and response types as the daemon. Calls block. Async hosts
/// should run them on a blocking thread. Queries can run concurrently, and
/// lifecycle operations wait for outstanding queries.
#[derive(Default)]
pub struct EmbeddedSearch {
    service: RwLock<DaemonService>,
}

impl EmbeddedSearch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Dispatches a typed request without a transport or initialization handshake.
    /// Use [`Self::shutdown`] to close all workspaces.
    pub fn request(&self, request: Request) -> Result<Response> {
        match request {
            Request::Search { .. }
            | Request::SearchGroupedLineMatches { .. }
            | Request::SearchLineMatchesCompact { .. }
            | Request::Glob { .. } => self
                .service
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .handle_request_only(request),
            _ => self
                .service
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .handle_request_only(request),
        }
    }

    /// Stops background work, releases open workspaces, and flushes their indexes.
    /// The service can reopen workspaces afterwards.
    pub fn shutdown(&self) {
        self.service
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .shutdown_all();
    }
}
