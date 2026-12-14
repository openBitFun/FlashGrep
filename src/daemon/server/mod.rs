use std::{
    fs,
    io::{BufReader, BufWriter},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{
    daemon::{
        protocol::{Request, RequestEnvelope, ServerMessage},
        service::DaemonService,
    },
    error::{AppError, Result},
};

mod codec;
mod connection;

pub(crate) use codec::{read_content_length_request, write_content_length_message};
use connection::handle_connection;

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub bind_addr: String,
    pub state_file: Option<PathBuf>,
    pub stdio: bool,
}

pub fn serve(options: ServerOptions) -> Result<()> {
    if options.stdio {
        return serve_stdio();
    }
    let listener = TcpListener::bind(&options.bind_addr)?;
    let local_addr = listener.local_addr()?;
    if let Some(path) = options.state_file.as_deref() {
        write_state_file(path, &local_addr.to_string())?;
    }
    let state_guard = StateFileGuard {
        path: options.state_file.clone(),
        addr: local_addr.to_string(),
        pid: std::process::id(),
    };
    println!("flashgrep daemon listening on {local_addr}");

    let running = Arc::new(AtomicBool::new(true));
    let service = DaemonService::new();

    // Accept blocks. A poll loop cannot answer a connection faster than its sleep, and the
    // 50 ms it used to sleep was the price of every new connection: a client that opens one
    // per request paid it per request. Shutdown wakes the loop by connecting to it, so the
    // loop still notices `running` without polling.
    while running.load(Ordering::Relaxed) {
        let (stream, _) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        if !running.load(Ordering::Relaxed) {
            break;
        }
        stream.set_nodelay(true)?;
        let service = service.clone();
        let running = Arc::clone(&running);
        thread::spawn(move || {
            if let Err(error) = handle_connection(stream, &service, &running, local_addr) {
                eprintln!("daemon connection error: {error}");
            }
        });
    }

    service.shutdown_all();
    drop(state_guard);
    Ok(())
}

pub fn serve_stdio() -> Result<()> {
    let service = DaemonService::new();
    let (out_tx, out_rx) = mpsc::channel::<ServerMessage>();
    let active_requests = Arc::new(AtomicUsize::new(0));
    let connection_id = service.register_connection(out_tx.clone());
    let writer_handle = thread::spawn(move || -> Result<()> {
        let stdout = std::io::stdout();
        let mut writer = BufWriter::new(stdout.lock());
        while let Ok(message) = out_rx.recv() {
            write_content_length_message(&mut writer, &message)?;
        }
        Ok(())
    });

    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut explicit_shutdown = false;
    while let Some(request) = read_content_length_request(&mut reader)? {
        let is_shutdown = matches!(request.request, Request::Shutdown | Request::Exit);
        if is_concurrent_request(&request) {
            spawn_request_worker(
                service.clone(),
                Some(connection_id),
                request,
                out_tx.clone(),
                active_requests.clone(),
            );
        } else {
            wait_for_request_workers(&active_requests);
            if let Some(response) = service.handle_for_connection(Some(connection_id), request) {
                out_tx
                    .send(ServerMessage::Response(response))
                    .map_err(|error| {
                        AppError::Protocol(format!("failed to send response: {error}"))
                    })?;
            }
        }
        if is_shutdown {
            explicit_shutdown = true;
            break;
        }
    }

    wait_for_request_workers(&active_requests);
    service.unregister_connection(connection_id);
    drop(out_tx);
    writer_handle
        .join()
        .map_err(|_| AppError::Protocol("daemon stdio writer thread panicked".into()))??;
    if !explicit_shutdown {
        service.wait_for_tasks_idle();
    }
    service.shutdown_all();
    Ok(())
}

pub(super) fn is_concurrent_request(request: &RequestEnvelope) -> bool {
    // Keep stateful protocol operations ordered; only read-only query requests run concurrently.
    matches!(
        request.request,
        Request::Search { .. }
            | Request::SearchGroupedLineMatches { .. }
            | Request::SearchLineMatchesCompact { .. }
            | Request::Glob { .. }
    )
}

pub(super) fn spawn_request_worker(
    service: DaemonService,
    connection_id: Option<u64>,
    request: RequestEnvelope,
    out_tx: mpsc::Sender<ServerMessage>,
    active_requests: Arc<AtomicUsize>,
) {
    active_requests.fetch_add(1, Ordering::Relaxed);
    thread::spawn(move || {
        let _guard = ActiveRequestGuard {
            active_requests: active_requests.clone(),
        };
        if let Some(response) = service.handle_for_connection(connection_id, request) {
            let _ = out_tx.send(ServerMessage::Response(response));
        }
    });
}

pub(super) fn wait_for_request_workers(active_requests: &AtomicUsize) {
    while active_requests.load(Ordering::Relaxed) > 0 {
        thread::sleep(Duration::from_millis(1));
    }
}

struct ActiveRequestGuard {
    active_requests: Arc<AtomicUsize>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.active_requests.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStateFile {
    pub version: u32,
    pub addr: String,
    pub pid: u32,
    pub updated_unix_secs: u64,
}

struct StateFileGuard {
    path: Option<PathBuf>,
    addr: String,
    pid: u32,
}

impl Drop for StateFileGuard {
    fn drop(&mut self) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let is_owned = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<DaemonStateFile>(&bytes).ok())
            .is_some_and(|state| state.pid == self.pid && state.addr == self.addr);
        if is_owned {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn read_state_file(path: &Path) -> Result<DaemonStateFile> {
    let contents = fs::read_to_string(path)?;
    serde_json::from_str(&contents)
        .map_err(|error| AppError::Protocol(format!("invalid daemon state file: {error}")))
}

fn write_state_file(path: &Path, addr: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    fs::create_dir_all(parent)?;
    let record = DaemonStateFile {
        version: 1,
        addr: addr.to_string(),
        pid: std::process::id(),
        updated_unix_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    };
    let json = serde_json::to_vec_pretty(&record).map_err(|error| {
        AppError::Protocol(format!("failed to encode daemon state file: {error}"))
    })?;
    // Clients treat the state file's first appearance as a readiness signal.
    let staging = tempfile::tempdir_in(parent)?;
    let staged = staging.path().join("state.json");
    fs::write(&staged, json)?;
    crate::fs_atomic::replace_file(&staged, path)?;
    Ok(())
}

#[cfg(test)]
mod tests;
