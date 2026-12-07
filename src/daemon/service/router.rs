use std::{
    path::PathBuf,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    config::QueryConfig,
    error::{AppError, Result},
    path_filter::PathFilterArgs,
    search::SearchMode,
};

use super::DaemonService;
use crate::daemon::{
    convert::{
        convert_compact_line_match_results, convert_grouped_line_match_results,
        convert_query_backend, convert_repo_status, convert_search_results, convert_task_status,
    },
    protocol::{
        ClientCapabilities, EnsureRepoParams, ErrorResponse, QuerySpec, Request, RequestEnvelope,
        Response, SearchProtocolCapabilities, ServerCapabilities, ServerInfo,
    },
    repo::{GlobRequest, OpenRepoRequest, RepoManager, RepoRefreshPolicy, SearchRequest},
};

impl DaemonService {
    pub(super) fn handle_envelope(
        &self,
        envelope: RequestEnvelope,
    ) -> Result<(Response, Option<ClientCapabilities>, bool)> {
        if envelope.jsonrpc != "2.0" {
            return Err(AppError::Protocol(format!(
                "unsupported jsonrpc version: {}",
                envelope.jsonrpc
            )));
        }
        self.handle_request(envelope.request)
    }

    pub(in crate::daemon) fn handle_request_only(&self, request: Request) -> Result<Response> {
        self.handle_request(request)
            .map(|(response, _, _)| response)
    }

    pub(super) fn handle_request(
        &self,
        request: Request,
    ) -> Result<(Response, Option<ClientCapabilities>, bool)> {
        match request {
            Request::Initialize { params } => {
                let caps = params.capabilities.clone();
                Ok((
                    Response::InitializeResult {
                        protocol_version: 1,
                        server_info: ServerInfo {
                            name: "flashgrep".into(),
                            version: env!("CARGO_PKG_VERSION").into(),
                        },
                        capabilities: build_server_capabilities(params.capabilities),
                        search: SearchProtocolCapabilities {
                            search_modes: vec![
                                super::super::protocol::SearchModeConfig::FilesWithMatches,
                                super::super::protocol::SearchModeConfig::LineMatches,
                                super::super::protocol::SearchModeConfig::CountOnly,
                                super::super::protocol::SearchModeConfig::CountMatches,
                            ],
                        },
                    },
                    Some(caps),
                    false,
                ))
            }
            Request::Initialized => Ok((Response::InitializedAck, None, true)),
            Request::Ping => Ok((
                Response::Pong {
                    now_unix_secs: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                },
                None,
                false,
            )),
            Request::BaseSnapshotBuild { params } => Ok((
                Response::TaskStarted {
                    task: convert_task_status(
                        self.repos.start_build_base_snapshot(&params.repo_id)?,
                    ),
                },
                None,
                false,
            )),
            Request::BaseSnapshotRebuild { params } => Ok((
                Response::TaskStarted {
                    task: convert_task_status(
                        self.repos.start_rebuild_base_snapshot(&params.repo_id)?,
                    ),
                },
                None,
                false,
            )),
            Request::TaskStatus { params } => Ok((
                Response::TaskStatus {
                    task: convert_task_status(self.repos.get_task_status(&params.task_id)?),
                },
                None,
                false,
            )),
            Request::TaskCancel { params } => Ok((
                Response::TaskCancelled {
                    task_id: params.task_id.clone(),
                    accepted: self.repos.cancel_task(&params.task_id)?,
                },
                None,
                false,
            )),
            Request::OpenRepo { params } => {
                let resolved = self.repos.resolve_repo_config(
                    params.repo_path,
                    params.storage_root,
                    params.config,
                )?;
                let status = self.repos.open_repo(OpenRepoRequest {
                    build_config: resolved.build_config,
                    refresh_policy: RepoRefreshPolicy {
                        disable_periodic_reconcile: params.refresh.disable_periodic_reconcile,
                        base_delta_max_segments: params.refresh.base_delta_max_segments,
                        base_delta_max_delete_segments: params
                            .refresh
                            .base_delta_max_delete_segments,
                        base_delta_max_bytes_ratio: params.refresh.base_delta_max_bytes_ratio,
                        base_head_cache_entries: params.refresh.base_head_cache_entries,

                        overlay_merge_min_delay_ms: params.refresh.overlay_merge_min_delay_ms,
                        overlay_merge_retry_delay_ms: params.refresh.overlay_merge_retry_delay_ms,
                    },
                })?;
                Ok((
                    Response::RepoOpened {
                        repo_id: status.repo_id.clone(),
                        status: convert_repo_status(status),
                    },
                    None,
                    false,
                ))
            }
            Request::EnsureRepo { params } => self.ensure_repo(params),
            Request::GetRepoStatus { params } => Ok((
                Response::RepoStatus {
                    status: convert_repo_status(self.repos.get_status(&params.repo_id)?),
                },
                None,
                false,
            )),
            Request::RefreshRepo { params } => Ok((
                Response::RepoStatus {
                    status: convert_repo_status(
                        self.repos.refresh_repo(&params.repo_id, params.force)?,
                    ),
                },
                None,
                false,
            )),
            Request::BuildBaseSnapshot { params } => {
                let (indexed_docs, status) = self.repos.build_base_snapshot(&params.repo_id)?;
                Ok((
                    Response::RepoBaseSnapshotBuilt {
                        indexed_docs,
                        status: convert_repo_status(status),
                    },
                    None,
                    false,
                ))
            }
            Request::RebuildBaseSnapshot { params } => {
                let (indexed_docs, status) = self.repos.rebuild_base_snapshot(&params.repo_id)?;
                Ok((
                    Response::RepoBaseSnapshotRebuilt {
                        indexed_docs,
                        status: convert_repo_status(status),
                    },
                    None,
                    false,
                ))
            }
            Request::Search { params } => {
                let (query, scope, repo_id, freshness) = convert_search_params(params)?;
                let response = self.repos.search(SearchRequest {
                    freshness,
                    repo_id,
                    query,
                    path_filter_args: scope,
                })?;
                Ok((
                    Response::SearchCompleted {
                        repo_id: response.repo_id,
                        backend: convert_query_backend(response.backend),
                        status: convert_repo_status(response.status),
                        results: convert_search_results(response.results),
                    },
                    None,
                    false,
                ))
            }
            Request::SearchGroupedLineMatches { params } => {
                let (mut query, scope, repo_id, freshness) = convert_search_params(params)?;
                query.search_mode = SearchMode::LineMatches;
                let global_limit = query.effective_global_max_results();
                let response = self.repos.search(SearchRequest {
                    freshness,
                    repo_id,
                    query,
                    path_filter_args: scope,
                })?;
                Ok((
                    Response::SearchGroupedLineMatchesCompleted {
                        repo_id: response.repo_id,
                        backend: convert_query_backend(response.backend),
                        status: convert_repo_status(response.status),
                        results: convert_grouped_line_match_results(response.results, global_limit),
                    },
                    None,
                    false,
                ))
            }
            Request::SearchLineMatchesCompact { params } => {
                let (mut query, scope, repo_id, freshness) = convert_search_params(params)?;
                query.search_mode = SearchMode::LineMatches;
                let global_limit = query.effective_global_max_results();
                let response = self.repos.search(SearchRequest {
                    freshness,
                    repo_id,
                    query,
                    path_filter_args: scope,
                })?;
                let results = convert_compact_line_match_results(response.results, global_limit);
                Ok((
                    Response::SearchLineMatchesCompactCompleted { results },
                    None,
                    false,
                ))
            }
            Request::Glob { params } => {
                let scope = PathFilterArgs {
                    roots: normalize_scope_roots(params.scope.roots),
                    globs: params.scope.globs,
                    iglobs: params.scope.iglobs,
                    type_add: params.scope.type_add,
                    type_clear: params.scope.type_clear,
                    types: params.scope.types,
                    type_not: params.scope.type_not,
                };
                let response = self.repos.glob(GlobRequest {
                    repo_id: params.repo_id,
                    path_filter_args: scope,
                })?;
                Ok((
                    Response::GlobCompleted {
                        repo_id: response.repo_id,
                        status: convert_repo_status(response.status),
                        paths: response.paths,
                    },
                    None,
                    false,
                ))
            }
            Request::CloseRepo { params } => {
                self.repos.close_repo(&params.repo_id)?;
                Ok((
                    Response::RepoClosed {
                        repo_id: params.repo_id,
                    },
                    None,
                    false,
                ))
            }
            Request::Shutdown => Ok((Response::ShutdownAck, None, false)),
            Request::Exit => Ok((Response::ExitAck, None, false)),
        }
    }

    fn ensure_repo(
        &self,
        params: EnsureRepoParams,
    ) -> Result<(Response, Option<ClientCapabilities>, bool)> {
        let resolved =
            self.repos
                .resolve_repo_config(params.repo_path, params.storage_root, params.config)?;
        let repo_id = resolved.repo_id();
        let mut status = self.repos.open_repo(OpenRepoRequest {
            build_config: resolved.build_config,
            refresh_policy: RepoRefreshPolicy {
                disable_periodic_reconcile: params.refresh.disable_periodic_reconcile,
                base_delta_max_segments: params.refresh.base_delta_max_segments,
                base_delta_max_delete_segments: params.refresh.base_delta_max_delete_segments,
                base_delta_max_bytes_ratio: params.refresh.base_delta_max_bytes_ratio,
                base_head_cache_entries: params.refresh.base_head_cache_entries,

                overlay_merge_min_delay_ms: params.refresh.overlay_merge_min_delay_ms,
                overlay_merge_retry_delay_ms: params.refresh.overlay_merge_retry_delay_ms,
            },
        })?;
        if matches!(status.phase, crate::daemon::repo::RepoPhase::Opening) {
            status = wait_for_repo_open(&self.repos, &repo_id)?;
        }

        let (indexed_docs, status) = if repo_needs_base_snapshot_build(&status) {
            let (indexed_docs, status) = self.repos.build_base_snapshot(&repo_id)?;
            (Some(indexed_docs), status)
        } else {
            (None, status)
        };

        Ok((
            Response::RepoEnsured {
                repo_id,
                status: convert_repo_status(status),
                indexed_docs,
            },
            None,
            false,
        ))
    }
}

/// A repo needs a base snapshot build when it has none, and also when it is
/// reported as building one with no task behind it. The latter means an earlier
/// build ended without handing the phase back, and nothing else will restart it.
fn repo_needs_base_snapshot_build(status: &crate::daemon::repo::RepoStatus) -> bool {
    use crate::daemon::repo::RepoPhase;
    match status.phase {
        RepoPhase::MissingBaseSnapshot => true,
        RepoPhase::BuildingBaseSnapshot | RepoPhase::RebuildingBaseSnapshot => {
            status.active_task_id.is_none()
        }
        _ => false,
    }
}

fn wait_for_repo_open(
    repos: &RepoManager,
    repo_id: &str,
) -> Result<crate::daemon::repo::RepoStatus> {
    for _ in 0..400 {
        let status = repos.get_status(repo_id)?;
        if !matches!(status.phase, crate::daemon::repo::RepoPhase::Opening) {
            return Ok(status);
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err(AppError::Protocol(format!(
        "timed out waiting for repo {repo_id} to finish opening"
    )))
}

fn convert_query_spec(query: QuerySpec) -> Result<QueryConfig> {
    if query.pattern.trim().is_empty() {
        return Err(AppError::InvalidPattern(
            "query pattern cannot be empty".into(),
        ));
    }
    let patterns = if query.patterns.is_empty() {
        vec![query.pattern.clone()]
    } else {
        query.patterns
    };
    Ok(QueryConfig {
        regex_pattern: query.pattern,
        patterns,
        case_insensitive: query.case_insensitive,
        multiline: query.multiline,
        dot_matches_new_line: query.dot_matches_new_line,
        fixed_strings: query.fixed_strings,
        word_regexp: query.word_regexp,
        line_regexp: query.line_regexp,
        top_k_tokens: query.top_k_tokens,
        max_count: query.max_count,
        global_max_results: query.global_max_results,
        search_mode: match query.search_mode {
            super::super::protocol::SearchModeConfig::FilesWithMatches => {
                SearchMode::FilesWithMatches
            }
            super::super::protocol::SearchModeConfig::LineMatches => SearchMode::LineMatches,
            super::super::protocol::SearchModeConfig::CountOnly => SearchMode::CountOnly,
            super::super::protocol::SearchModeConfig::CountMatches => SearchMode::CountMatches,
        },
    })
}

fn convert_search_params(
    params: super::super::protocol::SearchParams,
) -> Result<(
    QueryConfig,
    PathFilterArgs,
    String,
    crate::config::QueryFreshness,
)> {
    let freshness = params.query.freshness;
    let query = convert_query_spec(params.query)?;
    let scope = PathFilterArgs {
        roots: normalize_scope_roots(params.scope.roots),
        globs: params.scope.globs,
        iglobs: params.scope.iglobs,
        type_add: params.scope.type_add,
        type_clear: params.scope.type_clear,
        types: params.scope.types,
        type_not: params.scope.type_not,
    };
    Ok((query, scope, params.repo_id, freshness))
}

fn normalize_scope_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots
}

fn build_server_capabilities(_client: ClientCapabilities) -> ServerCapabilities {
    ServerCapabilities {
        workspace_open: true,
        workspace_ensure: true,
        workspace_list: false,
        workspace_refresh: true,
        base_snapshot_build: true,
        base_snapshot_rebuild: true,
        task_status: true,
        task_cancel: true,
        search_query: true,
        glob_query: true,
        progress_notifications: true,
        status_notifications: true,
    }
}

pub(super) fn protocol_error(error: AppError) -> ErrorResponse {
    ErrorResponse {
        code: -32001,
        message: error.to_string(),
        data: None,
    }
}
