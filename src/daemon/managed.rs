use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Write,
    net::TcpStream,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use crate::error::{AppError, Result};

use super::{
    client::DaemonClient,
    protocol::{
        EnsureRepoParams, GlobParams, OpenRepoParams, RepoStatus, Request, Response, SearchParams,
    },
    server::read_state_file,
    workspace_location::resolve_repo_config,
};

const DEFAULT_DAEMON_STATE_FILE: &str = "daemon-state.json";
const DEFAULT_DAEMON_START_LOCK_FILE: &str = "daemon-state.lock";
const MIN_STALE_STARTUP_LOCK_AGE: Duration = Duration::from_secs(30);
/// How long to keep retrying a repo open while the managed daemon comes up.
/// Opening a large base snapshot is synchronous and can take tens of seconds, so
/// this budget has to outlast a slow open rather than assume a fast one.
const DEFAULT_DAEMON_START_TIMEOUT: Duration = Duration::from_secs(120);
const DAEMON_START_TIMEOUT_ENV: &str = "FLASHGREP_DAEMON_START_TIMEOUT_MS";

fn configured_daemon_start_timeout() -> Duration {
    std::env::var(DAEMON_START_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map_or(DEFAULT_DAEMON_START_TIMEOUT, Duration::from_millis)
}

#[derive(Debug, Clone)]
pub struct ManagedDaemonClient {
    daemon_program: Option<OsString>,
    start_timeout: Duration,
    retry_interval: Duration,
}

#[derive(Debug, Clone)]
pub struct EnsuredRepo {
    pub addr: String,
    pub repo_id: String,
    pub status: RepoStatus,
    pub indexed_docs: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct OpenedRepo {
    pub addr: String,
    pub repo_id: String,
    pub status: RepoStatus,
}

impl Default for ManagedDaemonClient {
    fn default() -> Self {
        Self {
            daemon_program: None,
            start_timeout: configured_daemon_start_timeout(),
            retry_interval: Duration::from_millis(100),
        }
    }
}

impl ManagedDaemonClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_daemon_program(mut self, program: impl Into<OsString>) -> Self {
        self.daemon_program = Some(program.into());
        self
    }

    pub fn with_start_timeout(mut self, timeout: Duration) -> Self {
        self.start_timeout = timeout;
        self
    }

    pub fn with_retry_interval(mut self, interval: Duration) -> Self {
        self.retry_interval = interval;
        self
    }

    pub fn ensure_repo(&self, params: EnsureRepoParams) -> Result<EnsuredRepo> {
        let params = normalize_ensure_params(params)?;
        let state_file = daemon_state_file_path(&params)?;
        let lock_file = daemon_start_lock_file_path(&state_file);
        if let Some(state) = self.healthy_daemon_state(&state_file) {
            return Self::ensure_repo_on_daemon(state.addr, &params);
        }

        let started = Instant::now();
        loop {
            if let Some(state) = self.healthy_daemon_state(&state_file) {
                return Self::ensure_repo_on_daemon(state.addr, &params);
            }

            if let Some(_guard) =
                Self::try_acquire_startup_lock(&lock_file, MIN_STALE_STARTUP_LOCK_AGE)?
            {
                if let Some(state) = self.healthy_daemon_state(&state_file) {
                    return Self::ensure_repo_on_daemon(state.addr, &params);
                }
                self.spawn_daemon(&state_file)?;
                loop {
                    if let Some(state) = self.healthy_daemon_state(&state_file) {
                        return Self::ensure_repo_on_daemon(state.addr, &params);
                    }
                    self.wait_or_timeout(started, "ensure")?;
                }
            }

            self.wait_or_timeout(started, "ensure")?;
        }
    }

    pub fn open_repo(&self, params: OpenRepoParams) -> Result<OpenedRepo> {
        let params = normalize_open_params(params)?;
        let state_file = daemon_state_file_path_from_open(&params)?;
        let lock_file = daemon_start_lock_file_path(&state_file);
        if let Some(state) = self.healthy_daemon_state(&state_file) {
            return Self::open_repo_on_daemon(state.addr, &params);
        }

        let started = Instant::now();
        loop {
            if let Some(state) = self.healthy_daemon_state(&state_file) {
                return Self::open_repo_on_daemon(state.addr, &params);
            }

            if let Some(_guard) =
                Self::try_acquire_startup_lock(&lock_file, MIN_STALE_STARTUP_LOCK_AGE)?
            {
                if let Some(state) = self.healthy_daemon_state(&state_file) {
                    return Self::open_repo_on_daemon(state.addr, &params);
                }
                self.spawn_daemon(&state_file)?;
                loop {
                    if let Some(state) = self.healthy_daemon_state(&state_file) {
                        return Self::open_repo_on_daemon(state.addr, &params);
                    }
                    self.wait_or_timeout(started, "open")?;
                }
            }

            self.wait_or_timeout(started, "open")?;
        }
    }

    pub fn search(&self, repo: EnsureRepoParams, mut params: SearchParams) -> Result<Response> {
        let ensured = self.ensure_repo(repo)?;
        params.repo_id = ensured.repo_id;
        let client = DaemonClient::new(ensured.addr);
        client.search(params)
    }

    pub fn glob(&self, repo: EnsureRepoParams, mut params: GlobParams) -> Result<Response> {
        let ensured = self.ensure_repo(repo)?;
        params.repo_id = ensured.repo_id;
        let client = DaemonClient::new(ensured.addr);
        client.glob(params)
    }

    fn ensure_repo_on_daemon(addr: String, params: &EnsureRepoParams) -> Result<EnsuredRepo> {
        let client = DaemonClient::new(addr.clone());
        match client.ensure_repo(params.clone())? {
            Response::RepoEnsured {
                repo_id,
                status,
                indexed_docs,
            } => Ok(EnsuredRepo {
                addr,
                repo_id,
                status,
                indexed_docs,
            }),
            other => Err(AppError::Protocol(format!(
                "unexpected ensure_repo response: {other:?}"
            ))),
        }
    }

    fn open_repo_on_daemon(addr: String, params: &OpenRepoParams) -> Result<OpenedRepo> {
        let client = DaemonClient::new(addr.clone());
        match client.open_repo(params.clone())? {
            Response::RepoOpened { repo_id, status } => Ok(OpenedRepo {
                addr,
                repo_id,
                status,
            }),
            other => Err(AppError::Protocol(format!(
                "unexpected open_repo response: {other:?}"
            ))),
        }
    }

    /// A stream to the daemon that owns `params`' storage, spawning one if nothing is
    /// listening.
    ///
    /// The connect is the liveness check: a daemon that is gone cannot accept, and the
    /// caller's first request reports the failure on the connection it already holds. This
    /// exists for the bridge, which pumps a single stream for the life of its process and
    /// would otherwise spend a ping and an `open_repo` on connections it throws away.
    pub fn connect_stream(&self, params: &OpenRepoParams) -> Result<TcpStream> {
        let params = normalize_open_params(params.clone())?;
        let state_file = daemon_state_file_path_from_open(&params)?;
        let lock_file = daemon_start_lock_file_path(&state_file);
        let started = Instant::now();
        loop {
            if let Some(stream) = connect_from_state_file(&state_file) {
                return Ok(stream);
            }
            if let Some(_guard) =
                Self::try_acquire_startup_lock(&lock_file, MIN_STALE_STARTUP_LOCK_AGE)?
            {
                if let Some(stream) = connect_from_state_file(&state_file) {
                    return Ok(stream);
                }
                self.spawn_daemon(&state_file)?;
            }
            self.wait_or_timeout(started, "connect")?;
        }
    }

    fn healthy_daemon_state(&self, state_file: &Path) -> Option<super::server::DaemonStateFile> {
        let state = read_state_file(state_file).ok()?;
        self.ensure_daemon_healthy(&state.addr).ok()?;
        Some(state)
    }

    fn wait_or_timeout(&self, started: Instant, operation: &str) -> Result<()> {
        if started.elapsed() >= self.start_timeout {
            return Err(AppError::Protocol(format!(
                "managed daemon did not become healthy before {operation} timed out after {:?}",
                self.start_timeout
            )));
        }
        std::thread::sleep(self.retry_interval);
        Ok(())
    }

    fn try_acquire_startup_lock(
        lock_file: &Path,
        stale_after: Duration,
    ) -> Result<Option<StartupLockGuard>> {
        if let Some(parent) = lock_file.parent() {
            fs::create_dir_all(parent)?;
        }

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_file)
        {
            Ok(mut file) => {
                let _ = writeln!(file, "pid={}", std::process::id());
                Ok(Some(StartupLockGuard {
                    path: lock_file.to_path_buf(),
                }))
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if startup_lock_is_stale(lock_file, stale_after) {
                    match fs::remove_file(lock_file) {
                        Ok(()) => Self::try_acquire_startup_lock(lock_file, stale_after),
                        Err(remove_error)
                            if remove_error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            Ok(None)
                        }
                        Err(remove_error) => Err(remove_error.into()),
                    }
                } else {
                    Ok(None)
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    fn spawn_daemon(&self, state_file: &Path) -> Result<()> {
        if state_file.exists() {
            fs::remove_file(state_file)?;
        }
        let program = select_daemon_program(
            self.daemon_program.clone(),
            std::env::var_os("FLASHGREP_DAEMON_BIN"),
            std::env::current_exe().ok(),
        );

        let mut command = crate::process::command(program);
        command
            .arg("serve")
            .arg("--bind")
            .arg("127.0.0.1:0")
            .arg("--state-file")
            .arg(state_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.spawn()?;
        Ok(())
    }

    fn ensure_daemon_healthy(&self, addr: &str) -> Result<()> {
        match DaemonClient::new(addr.to_string())
            .with_io_timeout(self.retry_interval.max(Duration::from_secs(1)))
            .send(Request::Ping)?
        {
            Response::Pong { .. } => Ok(()),
            other => Err(AppError::Protocol(format!(
                "unexpected ping response from daemon: {other:?}"
            ))),
        }
    }
}

fn select_daemon_program(
    explicit_program: Option<OsString>,
    env_program: Option<OsString>,
    current_exe: Option<PathBuf>,
) -> OsString {
    explicit_program
        .or(env_program)
        .or_else(|| current_exe.map(PathBuf::into_os_string))
        .unwrap_or_else(|| OsString::from("flashgrep"))
}

struct StartupLockGuard {
    path: PathBuf,
}

impl Drop for StartupLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn daemon_state_file_path(params: &EnsureRepoParams) -> Result<PathBuf> {
    let params = normalize_ensure_params(params.clone())?;
    let storage_root = params.storage_root.ok_or_else(|| {
        AppError::Protocol("normalized ensure params are missing a storage root".into())
    })?;
    Ok(storage_root.join(DEFAULT_DAEMON_STATE_FILE))
}

pub fn daemon_state_file_path_from_open(params: &OpenRepoParams) -> Result<PathBuf> {
    let params = normalize_open_params(params.clone())?;
    let storage_root = params.storage_root.ok_or_else(|| {
        AppError::Protocol("normalized open params are missing a storage root".into())
    })?;
    Ok(storage_root.join(DEFAULT_DAEMON_STATE_FILE))
}

fn daemon_start_lock_file_path(state_file: &Path) -> PathBuf {
    state_file.parent().map_or_else(
        || PathBuf::from(DEFAULT_DAEMON_START_LOCK_FILE),
        |parent| parent.join(DEFAULT_DAEMON_START_LOCK_FILE),
    )
}

fn startup_lock_is_stale(path: &Path, stale_after: Duration) -> bool {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= stale_after)
}

fn normalize_ensure_params(params: EnsureRepoParams) -> Result<EnsureRepoParams> {
    let resolved =
        resolve_repo_config(params.repo_path, params.storage_root, params.config.clone())?;
    Ok(EnsureRepoParams {
        repo_path: resolved.build_config.repo_path,
        storage_root: Some(resolved.build_config.storage_root),
        config: params.config,
        refresh: params.refresh,
    })
}

fn normalize_open_params(params: OpenRepoParams) -> Result<OpenRepoParams> {
    let resolved =
        resolve_repo_config(params.repo_path, params.storage_root, params.config.clone())?;
    Ok(OpenRepoParams {
        repo_path: resolved.build_config.repo_path,
        storage_root: Some(resolved.build_config.storage_root),
        config: params.config,
        refresh: params.refresh,
    })
}

/// A connected stream if the state file names a daemon that accepts right now. A stale
/// state file is not an error here: it means the daemon is gone and the caller may need to
/// spawn one.
fn connect_from_state_file(state_file: &Path) -> Option<TcpStream> {
    let state = read_state_file(state_file).ok()?;
    let stream = TcpStream::connect(&state.addr).ok()?;
    let _ = stream.set_nodelay(true);
    Some(stream)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::{select_daemon_program, ManagedDaemonClient};

    #[test]
    fn select_daemon_program_prefers_explicit_program() {
        let selected = select_daemon_program(
            Some(OsString::from("/tmp/explicit-flashgrep")),
            Some(OsString::from("/tmp/env-flashgrep")),
            Some(PathBuf::from("/tmp/current-flashgrep")),
        );
        assert_eq!(selected, OsString::from("/tmp/explicit-flashgrep"));
    }

    #[test]
    fn select_daemon_program_falls_back_to_env_program() {
        let selected = select_daemon_program(
            None,
            Some(OsString::from("/tmp/env-flashgrep")),
            Some(PathBuf::from("/tmp/current-flashgrep")),
        );
        assert_eq!(selected, OsString::from("/tmp/env-flashgrep"));
    }

    #[test]
    fn select_daemon_program_falls_back_to_current_exe() {
        let selected =
            select_daemon_program(None, None, Some(PathBuf::from("/tmp/current-flashgrep")));
        assert_eq!(selected, OsString::from("/tmp/current-flashgrep"));
    }

    #[cfg(unix)]
    #[test]
    fn healthy_daemon_repo_error_does_not_replace_the_daemon() {
        use crate::daemon::{
            protocol::{EnsureRepoParams, Request},
            server::{read_state_file, ServerOptions},
            DaemonClient,
        };
        use std::{
            fs,
            os::unix::fs::PermissionsExt,
            thread,
            time::{Duration, Instant},
        };

        let temp = tempfile::tempdir().expect("temporary directory should be created");
        let storage_root = temp.path().join("shared-index");
        fs::create_dir_all(&storage_root).expect("storage root should be created");
        let repo_path = temp.path().join("second-workspace");
        fs::create_dir_all(&repo_path).expect("workspace should be created");
        fs::write(storage_root.join("WORKSPACE_IDENTITY"), "first-workspace\n")
            .expect("existing workspace identity should be written");
        let state_file = storage_root.join("daemon-state.json");
        let server = thread::spawn({
            let state_file = state_file.clone();
            move || {
                crate::daemon::serve(ServerOptions {
                    bind_addr: "127.0.0.1:0".into(),
                    state_file: Some(state_file),
                    stdio: false,
                })
                .expect("daemon server should run");
            }
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let state = loop {
            if let Ok(state) = read_state_file(&state_file) {
                break state;
            }
            assert!(Instant::now() < deadline, "daemon state file should appear");
            thread::sleep(Duration::from_millis(5));
        };

        let spawn_marker = temp.path().join("unexpected-spawn");
        let daemon_program = temp.path().join("daemon-starter.sh");
        fs::write(
            &daemon_program,
            format!("#!/bin/sh\nprintf spawned > '{}'\n", spawn_marker.display()),
        )
        .expect("daemon starter should be written");
        let mut permissions = fs::metadata(&daemon_program)
            .expect("daemon starter metadata should be available")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&daemon_program, permissions)
            .expect("daemon starter should be executable");

        let result = ManagedDaemonClient::new()
            .with_daemon_program(daemon_program.into_os_string())
            .with_start_timeout(Duration::from_millis(100))
            .with_retry_interval(Duration::from_millis(5))
            .ensure_repo(EnsureRepoParams {
                repo_path,
                storage_root: Some(storage_root),
                config: Default::default(),
                refresh: Default::default(),
            });
        let state_after_request = read_state_file(&state_file).ok();
        let replacement_was_spawned = spawn_marker.exists();
        let client = DaemonClient::new(state.addr.clone());
        client
            .send(Request::Shutdown)
            .expect("original daemon should still accept shutdown");
        server.join().expect("daemon server should stop");

        let error = result.expect_err("workspace ownership conflict should be returned");
        assert!(error.to_string().contains("already assigned"));
        assert!(!replacement_was_spawned);
        assert!(state_after_request
            .is_some_and(|current| { current.addr == state.addr && current.pid == state.pid }));
    }
}
