use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use crossbeam_channel::{Receiver, Sender, TrySendError};

use anyhow::{Context, Result, anyhow};
use lsp_server::{Connection, Message, Notification, Response};
use lsp_types::{
    Diagnostic, DiagnosticSeverity as LspSeverity, InitializeParams, Position, Range,
    ServerCapabilities, TextDocumentContentChangeEvent, TextDocumentSyncCapability,
    TextDocumentSyncKind, TextDocumentSyncOptions, Url,
    notification::{
        DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
        Notification as LspNotification, PublishDiagnostics,
    },
};
use strata_config::structs::{DiagnosticSeverity, ValidationDiagnostic};
use strata_engine::Engine;

#[derive(Debug, Clone)]
struct OpenDocument {
    version: i32,
    text: String,
}

#[derive(Debug)]
struct ValidationJob {
    generation: u64,
    documents: HashMap<Url, OpenDocument>,
}

struct ValidationWorker {
    sender: Sender<ValidationJob>,
    generation: Arc<AtomicU64>,
    handle: Option<thread::JoinHandle<()>>,
    pending_receiver: Receiver<ValidationJob>,
}

impl ValidationWorker {
    fn new(
        root: PathBuf,
        sender: Sender<Message>,
        published: Arc<Mutex<HashSet<Url>>>,
        closed: Arc<Mutex<HashSet<Url>>>,
    ) -> Self {
        let (job_sender, receiver) = crossbeam_channel::bounded::<ValidationJob>(1);
        let pending_receiver = receiver.clone();
        let generation = Arc::new(AtomicU64::new(0));

        let worker_generation = Arc::clone(&generation);

        let handle = thread::spawn(move || {
            run_validation_loop(root, receiver, worker_generation, sender, published, closed);
        });

        // A second receiver lets the event loop replace an outdated
        // pending job without blocking on a busy validation worker.
        Self {
            sender: job_sender,
            pending_receiver,
            generation,
            handle: Some(handle),
        }
    }

    fn schedule(&self, documents: &Arc<Mutex<HashMap<Url, OpenDocument>>>) {
        let snapshot = lock_unpoisoned(documents).clone();

        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;

        let mut job = ValidationJob {
            generation,
            documents: snapshot,
        };

        loop {
            match self.sender.try_send(job) {
                Ok(()) => break,

                Err(TrySendError::Full(returned)) => {
                    job = returned;

                    match self.pending_receiver.try_recv() {
                        Ok(_) => continue,
                        Err(crossbeam_channel::TryRecvError::Empty) => {
                            thread::yield_now();
                        }
                        Err(crossbeam_channel::TryRecvError::Disconnected) => {
                            break;
                        }
                    }
                }

                Err(TrySendError::Disconnected(_)) => {
                    tracing::warn!("LSP validation worker disconnected");
                    break;
                }
            }
        }
    }

    fn shutdown(self) -> Result<()> {
        let Self {
            sender,
            pending_receiver,
            handle,
            ..
        } = self;

        drop(sender);
        drop(pending_receiver);

        if let Some(handle) = handle {
            handle
                .join()
                .map_err(|_| anyhow!("LSP validation worker panicked"))?;
        }

        Ok(())
    }
}

fn run_validation_loop(
    root: PathBuf,
    receiver: Receiver<ValidationJob>,
    worker_generation: Arc<AtomicU64>,
    sender: Sender<Message>,
    published: Arc<Mutex<HashSet<Url>>>,
    closed: Arc<Mutex<HashSet<Url>>>,
) {
    while let Ok(mut job) = receiver.recv() {
        // Debounce and retain only the newest pending snapshot.
        loop {
            match receiver.recv_timeout(Duration::from_millis(150)) {
                Ok(newer) => job = newer,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => break,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    return;
                }
            }
        }

        if worker_generation.load(Ordering::Acquire) != job.generation {
            continue;
        }

        let sources = job
            .documents
            .iter()
            .filter_map(|(uri, document)| {
                uri.to_file_path()
                    .ok()
                    .and_then(|path| path.strip_prefix(&root).ok().map(Path::to_path_buf))
                    .map(|path| (path, document.text.clone()))
            })
            .collect::<Vec<_>>();

        let result = (|| -> Result<Vec<ValidationDiagnostic>> {
            let mut engine = Engine::from_project_root(&root)?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;

            Ok(runtime.block_on(engine.analyze_configuration(&sources)))
        })();

        let diagnostics = result.unwrap_or_else(|error| {
            tracing::error!(
                error = %error,
                "Strata configuration analysis failed"
            );

            vec![ValidationDiagnostic {
                file: PathBuf::from("main.strata"),
                range: Default::default(),
                severity: DiagnosticSeverity::Error,
                message: format!("configuration analysis failed: {error:#}"),
            }]
        });

        tracing::debug!(
            generation = job.generation,
            documents = job.documents.len(),
            diagnostics = diagnostics.len(),
            "Completed LSP validation run"
        );

        // Never publish results from an outdated document snapshot.
        if worker_generation.load(Ordering::Acquire) != job.generation {
            tracing::trace!(
                generation = job.generation,
                "Discarding stale LSP validation results"
            );
            continue;
        }

        publish_validation_diagnostics(
            &root,
            &job,
            diagnostics,
            &worker_generation,
            &sender,
            &published,
            &closed,
        );
    }

    tracing::debug!("LSP validation worker stopped");
}

fn publish_validation_diagnostics(
    root: &Path,
    job: &ValidationJob,
    diagnostics: Vec<ValidationDiagnostic>,
    worker_generation: &Arc<AtomicU64>,
    sender: &Sender<Message>,
    published: &Arc<Mutex<HashSet<Url>>>,
    closed: &Arc<Mutex<HashSet<Url>>>,
) {
    let mut grouped = HashMap::<Url, Vec<Diagnostic>>::new();

    for diagnostic in diagnostics {
        let path = if diagnostic.file.is_absolute() {
            diagnostic.file.clone()
        } else {
            root.join(&diagnostic.file)
        };

        if let Ok(uri) = Url::from_file_path(path) {
            grouped
                .entry(uri)
                .or_default()
                .push(to_lsp_diagnostic(diagnostic));
        }
    }

    let active = grouped.keys().cloned().collect::<HashSet<_>>();
    let mut published_guard = lock_unpoisoned(published);

    // Check again immediately before publishing.
    if worker_generation.load(Ordering::Acquire) != job.generation {
        return;
    }

    let clear = take_cleared_diagnostics(&mut published_guard, &active);

    for uri in clear {
        if let Err(error) = send_diagnostics(sender, &uri, Vec::new()) {
            tracing::error!(
                %uri,
                %error,
                "Failed to clear LSP diagnostics"
            );
            break;
        }
    }

    for (uri, diagnostics) in grouped {
        if worker_generation.load(Ordering::Acquire) != job.generation {
            break;
        }

        let entry_is_closed = lock_unpoisoned(closed).contains(&uri);

        if job.documents.contains_key(&uri) || !entry_is_closed {
            let version = job.documents.get(&uri).map(|document| document.version);

            if let Err(error) = send_diagnostics_with_version(sender, &uri, version, diagnostics) {
                tracing::error!(
                    %uri,
                    %error,
                    "Failed to publish LSP diagnostics"
                );
                break;
            }

            published_guard.insert(uri);
        }
    }
}

/// Runs the Strata Language Server over stdio for the workspace at `root`, publishing Starlark and schema diagnostics.
pub fn run(root: PathBuf) -> Result<()> {
    let root = std::fs::canonicalize(&root)
        .with_context(|| format!("failed to resolve LSP project root `{}`", root.display()))?;
    tracing::info!(project_root = %root.display(), "Starting Strata LSP server");
    let (connection, io_threads) = Connection::stdio();
    run_connection(connection, root)?;
    io_threads.join()?;
    tracing::info!("Strata LSP server stopped");
    Ok(())
}

fn run_connection(connection: Connection, root: PathBuf) -> Result<()> {
    let capabilities = ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::INCREMENTAL),
                save: Some(lsp_types::TextDocumentSyncSaveOptions::SaveOptions(
                    lsp_types::SaveOptions {
                        include_text: Some(true),
                    },
                )),
                ..TextDocumentSyncOptions::default()
            },
        )),
        ..ServerCapabilities::default()
    };
    let initialization = connection.initialize(serde_json::to_value(capabilities)?)?;
    let params: InitializeParams = serde_json::from_value(initialization)?;
    let root = workspace_root(params, root);
    let documents = Arc::new(Mutex::new(HashMap::<Url, OpenDocument>::new()));
    let published = Arc::new(Mutex::new(HashSet::<Url>::new()));
    let closed = Arc::new(Mutex::new(HashSet::<Url>::new()));

    let worker = ValidationWorker::new(
        root.clone(),
        connection.sender.clone(),
        Arc::clone(&published),
        Arc::clone(&closed),
    );

    for message in &connection.receiver {
        match message {
            Message::Request(request) if request.method == "shutdown" => {
                tracing::debug!("LSP shutdown requested");
                connection.sender.send(Message::Response(Response::new_ok(
                    request.id,
                    serde_json::Value::Null,
                )))?;
            }
            Message::Request(request) => {
                if request.method == "workspace/configuration" {
                    connection.sender.send(Message::Response(Response::new_ok(
                        request.id,
                        serde_json::Value::Array(Vec::new()),
                    )))?;
                } else {
                    connection.sender.send(Message::Response(Response::new_err(
                        request.id,
                        lsp_server::ErrorCode::MethodNotFound as i32,
                        format!("unsupported request: {}", request.method),
                    )))?;
                }
            }
            Message::Notification(notification) if notification.method == "exit" => {
                tracing::debug!("LSP exit notification received");
                break;
            }
            Message::Notification(notification)
                if notification.method == DidOpenTextDocument::METHOD =>
            {
                let params: lsp_types::DidOpenTextDocumentParams =
                    serde_json::from_value(notification.params)?;
                let uri = params.text_document.uri;
                let version = params.text_document.version;
                tracing::debug!(%uri, version, "LSP document opened");
                lock_unpoisoned(&documents).insert(
                    uri.clone(),
                    OpenDocument {
                        version,
                        text: params.text_document.text,
                    },
                );
                lock_unpoisoned(&closed).remove(&uri);
                worker.schedule(&documents);
            }
            Message::Notification(notification)
                if notification.method == DidChangeTextDocument::METHOD =>
            {
                let params: lsp_types::DidChangeTextDocumentParams =
                    serde_json::from_value(notification.params)?;
                let uri = params.text_document.uri;
                let version = params.text_document.version;
                tracing::trace!(%uri, version, "LSP document changed");
                let mut documents_guard = lock_unpoisoned(&documents);
                if let Some(document) = documents_guard.get_mut(&uri)
                    && version >= document.version
                {
                    let mut text = document.text.clone();
                    if apply_content_changes(&mut text, &params.content_changes).is_ok() {
                        document.text = text;
                        document.version = version;
                    }
                }
                drop(documents_guard);
                worker.schedule(&documents);
            }
            Message::Notification(notification)
                if notification.method == DidSaveTextDocument::METHOD =>
            {
                let params: lsp_types::DidSaveTextDocumentParams =
                    serde_json::from_value(notification.params)?;
                tracing::debug!(uri = %params.text_document.uri, "LSP document saved");
                if let Some(text) = params.text
                    && let Some(document) =
                        lock_unpoisoned(&documents).get_mut(&params.text_document.uri)
                {
                    document.text = text;
                }
                worker.schedule(&documents);
            }
            Message::Notification(notification)
                if notification.method == DidCloseTextDocument::METHOD =>
            {
                let params: lsp_types::DidCloseTextDocumentParams =
                    serde_json::from_value(notification.params)?;
                let uri = params.text_document.uri;

                tracing::debug!(%uri, "LSP document closed");

                lock_unpoisoned(&documents).remove(&uri);
                lock_unpoisoned(&closed).insert(uri.clone());
                publish_empty(&connection.sender, &uri, &published)?;
                worker.schedule(&documents);
            }
            Message::Notification(_) => {}
            Message::Response(_) => {}
        }
    }

    worker.shutdown()?;
    Ok(())
}

#[allow(deprecated)]
fn workspace_root(params: InitializeParams, fallback: PathBuf) -> PathBuf {
    let uri = params
        .workspace_folders
        .and_then(|folders| folders.into_iter().next().map(|folder| folder.uri))
        .or(params.root_uri);
    uri.and_then(|uri| uri.to_file_path().ok())
        .unwrap_or(fallback)
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn take_cleared_diagnostics(
    previously_published: &mut HashSet<Url>,
    active: &HashSet<Url>,
) -> Vec<Url> {
    let cleared = previously_published
        .difference(active)
        .cloned()
        .collect::<Vec<_>>();
    for uri in &cleared {
        previously_published.remove(uri);
    }
    cleared
}

fn to_lsp_diagnostic(diagnostic: ValidationDiagnostic) -> Diagnostic {
    Diagnostic {
        range: Range::new(
            Position::new(
                u32::try_from(diagnostic.range.start.line).unwrap_or(u32::MAX),
                u32::try_from(diagnostic.range.start.column).unwrap_or(u32::MAX),
            ),
            Position::new(
                u32::try_from(diagnostic.range.end.line).unwrap_or(u32::MAX),
                u32::try_from(diagnostic.range.end.column).unwrap_or(u32::MAX),
            ),
        ),
        severity: Some(match diagnostic.severity {
            DiagnosticSeverity::Error => LspSeverity::ERROR,
            DiagnosticSeverity::Warning => LspSeverity::WARNING,
            DiagnosticSeverity::Information => LspSeverity::INFORMATION,
        }),
        source: Some("strata".to_owned()),
        message: diagnostic.message,
        ..Diagnostic::default()
    }
}

fn publish_empty(
    sender: &crossbeam_channel::Sender<Message>,
    uri: &Url,
    published: &Arc<Mutex<HashSet<Url>>>,
) -> Result<()> {
    send_diagnostics(sender, uri, Vec::new())?;
    lock_unpoisoned(published).remove(uri);
    Ok(())
}

fn send_diagnostics(
    sender: &crossbeam_channel::Sender<Message>,
    uri: &Url,
    diagnostics: Vec<Diagnostic>,
) -> Result<()> {
    send_diagnostics_with_version(sender, uri, None, diagnostics)
}

fn send_diagnostics_with_version(
    sender: &crossbeam_channel::Sender<Message>,
    uri: &Url,
    version: Option<i32>,
    diagnostics: Vec<Diagnostic>,
) -> Result<()> {
    sender.send(Message::Notification(Notification {
        method: PublishDiagnostics::METHOD.to_owned(),
        params: serde_json::to_value(lsp_types::PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics,
            version,
        })?,
    }))?;
    Ok(())
}

fn apply_content_changes(
    text: &mut String,
    changes: &[TextDocumentContentChangeEvent],
) -> Result<()> {
    for change in changes {
        let Some(range) = change.range else {
            *text = change.text.clone();
            continue;
        };
        let start = position_to_byte(text, range.start)?;
        let end = position_to_byte(text, range.end)?;
        if start > end {
            return Err(anyhow!("invalid document change range"));
        }
        text.replace_range(start..end, &change.text);
    }
    Ok(())
}

fn position_to_byte(text: &str, position: Position) -> Result<usize> {
    let mut line_start = 0;
    for _ in 0..position.line {
        let newline = text[line_start..]
            .find('\n')
            .context("document change line is outside the document")?;
        line_start += newline + 1;
    }
    let line_end = text[line_start..]
        .find('\n')
        .map_or(text.len(), |offset| line_start + offset);
    let line = &text[line_start..line_end];
    let target_units = position.character as usize;
    let mut units = 0;
    for (byte, character) in line.char_indices() {
        if units == target_units {
            return Ok(line_start + byte);
        }
        units += character.len_utf16();
        if units > target_units {
            return Err(anyhow!("document change splits a UTF-16 surrogate pair"));
        }
    }
    if units == target_units {
        Ok(line_end)
    } else {
        Err(anyhow!("document change column is outside the document"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_server::Request;
    use std::{
        fs,
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    static NEXT_PROJECT: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn applies_incremental_document_changes() {
        let mut text = "resource(\"x\", \"one\", {})\n".to_owned();
        apply_content_changes(
            &mut text,
            &[TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(0, 15), Position::new(0, 18))),
                range_length: Some(3),
                text: "two".to_owned(),
            }],
        )
        .unwrap();
        assert_eq!(text, "resource(\"x\", \"two\", {})\n");
    }

    #[test]
    fn supports_utf16_document_positions() {
        let text = "a😀b".to_owned();
        assert_eq!(position_to_byte(&text, Position::new(0, 3)).unwrap(), 5);
    }

    #[test]
    fn full_document_change_replaces_previous_diagnostics_input() {
        let mut text = "invalid(".to_owned();
        apply_content_changes(
            &mut text,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: String::new(),
            }],
        )
        .unwrap();
        assert!(text.is_empty());
    }

    #[test]
    fn clears_published_diagnostics_when_validation_has_no_errors() {
        let uri = Url::parse("file:///workspace/main.strata").unwrap();
        let mut previously_published = HashSet::from([uri.clone()]);
        let cleared = take_cleared_diagnostics(&mut previously_published, &HashSet::new());

        assert_eq!(cleared, vec![uri]);
        assert!(previously_published.is_empty());
    }

    #[test]
    fn protocol_publishes_and_clears_diagnostics_after_incremental_edit() {
        let id = NEXT_PROJECT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("strata-lsp-test-{}-{id}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let entry = root.join("main.strata");
        fs::write(&entry, "").unwrap();
        let uri = Url::from_file_path(&entry).unwrap();
        let root_uri = Url::from_file_path(&root).unwrap();
        let (server, client) = Connection::memory();
        let server_root = root.clone();
        let server_thread = thread::spawn(move || run_connection(server, server_root));

        client
            .sender
            .send(Message::Request(Request::new(
                1.into(),
                "initialize".to_owned(),
                serde_json::json!({
                    "processId": null,
                    "rootUri": root_uri,
                    "capabilities": {}
                }),
            )))
            .unwrap();
        assert!(matches!(
            client
                .receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap(),
            Message::Response(_)
        ));
        client
            .sender
            .send(Message::Notification(Notification::new(
                "initialized".to_owned(),
                serde_json::json!({}),
            )))
            .unwrap();
        client
            .sender
            .send(Message::Notification(Notification::new(
                "textDocument/didOpen".to_owned(),
                serde_json::json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": "strata",
                        "version": 1,
                        "text": "value = ("
                    }
                }),
            )))
            .unwrap();

        let invalid = receive_diagnostics(&client);
        assert_eq!(invalid.uri, uri);
        assert_eq!(invalid.diagnostics.len(), 1);
        assert_eq!(invalid.diagnostics[0].severity, Some(LspSeverity::ERROR));

        client
            .sender
            .send(Message::Notification(Notification::new(
                "textDocument/didChange".to_owned(),
                serde_json::json!({
                    "textDocument": {"uri": uri, "version": 2},
                    "contentChanges": [{"text": ""}]
                }),
            )))
            .unwrap();
        let fixed = receive_diagnostics(&client);
        assert_eq!(fixed.uri, uri);
        assert!(fixed.diagnostics.is_empty());

        client
            .sender
            .send(Message::Notification(Notification::new(
                "textDocument/didChange".to_owned(),
                serde_json::json!({
                    "textDocument": {"uri": uri, "version": 3},
                    "contentChanges": [{"text": "value = ("}]
                }),
            )))
            .unwrap();
        assert_eq!(receive_diagnostics(&client).diagnostics.len(), 1);
        client
            .sender
            .send(Message::Notification(Notification::new(
                "textDocument/didClose".to_owned(),
                serde_json::json!({"textDocument": {"uri": uri}}),
            )))
            .unwrap();
        assert!(receive_diagnostics(&client).diagnostics.is_empty());

        client
            .sender
            .send(Message::Request(Request::new(
                2.into(),
                "shutdown".to_owned(),
                serde_json::Value::Null,
            )))
            .unwrap();
        assert!(matches!(
            client
                .receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap(),
            Message::Response(_)
        ));
        client
            .sender
            .send(Message::Notification(Notification::new(
                "exit".to_owned(),
                serde_json::Value::Null,
            )))
            .unwrap();
        server_thread.join().unwrap().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    fn receive_diagnostics(connection: &Connection) -> lsp_types::PublishDiagnosticsParams {
        loop {
            let message = connection
                .receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("timed out waiting for diagnostics");
            if let Message::Notification(notification) = message
                && notification.method == PublishDiagnostics::METHOD
            {
                return serde_json::from_value(notification.params).unwrap();
            }
        }
    }
}
