use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
};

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
use strata_config::{DiagnosticSeverity, ValidationDiagnostic};
use strata_engine::Engine;

#[derive(Debug, Clone)]
struct OpenDocument {
    version: i32,
    text: String,
}

pub fn run(root: PathBuf) -> Result<()> {
    let root = std::fs::canonicalize(&root)
        .with_context(|| format!("failed to resolve LSP project root `{}`", root.display()))?;
    let (connection, io_threads) = Connection::stdio();
    run_connection(connection, root)?;
    io_threads.join()?;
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
    let latest_versions = Arc::new(Mutex::new(HashMap::<Url, i32>::new()));
    let published = Arc::new(Mutex::new(HashSet::<Url>::new()));
    let closed = Arc::new(Mutex::new(HashSet::<Url>::new()));
    for message in &connection.receiver {
        match message {
            Message::Request(request) if request.method == "shutdown" => {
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
            Message::Notification(notification) if notification.method == "exit" => break,
            Message::Notification(notification)
                if notification.method == DidOpenTextDocument::METHOD =>
            {
                let params: lsp_types::DidOpenTextDocumentParams =
                    serde_json::from_value(notification.params)?;
                let uri = params.text_document.uri;
                let version = params.text_document.version;
                documents.lock().unwrap().insert(
                    uri.clone(),
                    OpenDocument {
                        version,
                        text: params.text_document.text,
                    },
                );
                closed.lock().unwrap().remove(&uri);
                latest_versions.lock().unwrap().insert(uri, version);
                schedule_validation(
                    &connection.sender,
                    &root,
                    &documents,
                    &latest_versions,
                    &published,
                    &closed,
                    version,
                );
            }
            Message::Notification(notification)
                if notification.method == DidChangeTextDocument::METHOD =>
            {
                let params: lsp_types::DidChangeTextDocumentParams =
                    serde_json::from_value(notification.params)?;
                let uri = params.text_document.uri;
                let version = params.text_document.version;
                let mut documents_guard = documents.lock().unwrap();
                if let Some(document) = documents_guard.get_mut(&uri)
                    && version >= document.version
                {
                    let mut text = document.text.clone();
                    if apply_content_changes(&mut text, &params.content_changes).is_ok() {
                        document.text = text;
                        document.version = version;
                        latest_versions.lock().unwrap().insert(uri, version);
                    }
                }
                drop(documents_guard);
                schedule_validation(
                    &connection.sender,
                    &root,
                    &documents,
                    &latest_versions,
                    &published,
                    &closed,
                    version,
                );
            }
            Message::Notification(notification)
                if notification.method == DidSaveTextDocument::METHOD =>
            {
                let params: lsp_types::DidSaveTextDocumentParams =
                    serde_json::from_value(notification.params)?;
                if let Some(text) = params.text {
                    if let Some(document) =
                        documents.lock().unwrap().get_mut(&params.text_document.uri)
                    {
                        document.text = text;
                    }
                }
                schedule_validation(
                    &connection.sender,
                    &root,
                    &documents,
                    &latest_versions,
                    &published,
                    &closed,
                    0,
                );
            }
            Message::Notification(notification)
                if notification.method == DidCloseTextDocument::METHOD =>
            {
                let params: lsp_types::DidCloseTextDocumentParams =
                    serde_json::from_value(notification.params)?;
                let uri = params.text_document.uri;
                documents.lock().unwrap().remove(&uri);
                closed.lock().unwrap().insert(uri.clone());
                latest_versions.lock().unwrap().remove(&uri);
                publish_empty(&connection.sender, &uri, &published)?;
                schedule_validation(
                    &connection.sender,
                    &root,
                    &documents,
                    &latest_versions,
                    &published,
                    &closed,
                    0,
                );
            }
            Message::Notification(_) => {}
            Message::Response(_) => {}
        }
    }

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

fn schedule_validation(
    sender: &crossbeam_channel::Sender<Message>,
    root: &Path,
    documents: &Arc<Mutex<HashMap<Url, OpenDocument>>>,
    latest_versions: &Arc<Mutex<HashMap<Url, i32>>>,
    published: &Arc<Mutex<HashSet<Url>>>,
    closed: &Arc<Mutex<HashSet<Url>>>,
    _version: i32,
) {
    let root = root.to_path_buf();
    let opened = documents.lock().unwrap().clone();
    let expected_versions = opened
        .iter()
        .map(|(uri, document)| (uri.clone(), document.version))
        .collect::<HashMap<_, _>>();
    let latest_versions = Arc::clone(latest_versions);
    let published = Arc::clone(published);
    let closed = Arc::clone(closed);
    let sender = sender.clone();
    thread::spawn(move || {
        let sources = opened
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
            vec![ValidationDiagnostic {
                file: PathBuf::from("main.strata"),
                range: Default::default(),
                severity: DiagnosticSeverity::Error,
                message: format!("configuration analysis failed: {error:#}"),
            }]
        });

        if *latest_versions.lock().unwrap() != expected_versions {
            return;
        }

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
        let mut published_guard = published.lock().unwrap();
        let clear = take_cleared_diagnostics(&mut published_guard, &active);
        for uri in clear {
            if send_diagnostics(&sender, &uri, Vec::new()).is_err() {
                return;
            }
        }
        for (uri, diagnostics) in grouped {
            let entry_is_closed = closed.lock().unwrap().contains(&uri);
            if expected_versions.contains_key(&uri) || !entry_is_closed {
                let version = expected_versions.get(&uri).copied();
                if send_diagnostics_with_version(&sender, &uri, version, diagnostics).is_err() {
                    return;
                }
                published_guard.insert(uri);
            }
        }
    });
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
                diagnostic.range.start.line as u32,
                diagnostic.range.start.column as u32,
            ),
            Position::new(
                diagnostic.range.end.line as u32,
                diagnostic.range.end.column as u32,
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
    published.lock().unwrap().remove(uri);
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
