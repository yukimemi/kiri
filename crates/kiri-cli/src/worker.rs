use std::{collections::HashMap, path::PathBuf, sync::Arc};

use anyhow::{Result, ensure};
use kiri_core::{
    CandidateInput, GrepSession, HistoryMap, Preview, PreviewOptions, ProviderEvent, Session,
    SessionOptions, Snapshot, preview, spawn_files,
};
use kiri_protocol::{
    Event, Request, SearchOptions, SnapshotData, Source, VERSION, read_frame, write_frame,
};
use tokio::{
    io::{self, AsyncWrite, AsyncWriteExt},
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
};

use crate::{
    config::{Config, HistoryConfig},
    history,
};

/// Largest window a client may request on either side of the focused line.
const MAX_PREVIEW_LINES: usize = 200;

enum Engine {
    Files(Session),
    Items(Session),
    Grep(GrepSession),
}

impl Engine {
    fn set_query(&self, query: String) -> u64 {
        match self {
            Self::Files(session) | Self::Items(session) => session.set_query(query),
            Self::Grep(grep) => grep.set_query(query),
        }
    }

    fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        match self {
            Self::Files(session) | Self::Items(session) => session.subscribe(),
            Self::Grep(grep) => grep.subscribe(),
        }
    }

    /// Only the files picker ranks by, and records into, selection history.
    fn files(&self) -> Option<&Session> {
        match self {
            Self::Files(session) => Some(session),
            Self::Items(_) | Self::Grep(_) => None,
        }
    }
}

struct PreviewJob {
    request_id: u64,
    task: JoinHandle<()>,
}

struct ActiveSession {
    engine: Engine,
    snapshots: watch::Receiver<Arc<Snapshot>>,
    monitor: JoinHandle<()>,
    preview: Option<PreviewJob>,
    core_revision: u64,
    revision: u64,
    published: bool,
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
        self.monitor.abort();
        if let Some(job) = self.preview.take() {
            job.task.abort();
        }
    }
}

struct PreviewReply {
    request_id: u64,
    session_id: u64,
    preview: Preview,
}

struct Record {
    request_id: u64,
    session_id: u64,
    values: Vec<Vec<u8>>,
}

enum HistoryReply {
    Loaded(Arc<HistoryMap>),
    Error {
        request_id: Option<u64>,
        session_id: Option<u64>,
        message: String,
    },
}

// One history task serializes writes and refreshes all active file pickers.
// Neither reading the database nor recording a selection blocks search startup.
async fn history_task(
    config: HistoryConfig,
    mut records: mpsc::Receiver<Record>,
    replies: mpsc::Sender<HistoryReply>,
) {
    async fn refresh(config: &HistoryConfig, replies: &mpsc::Sender<HistoryReply>) {
        let reply = match history::load(config).await {
            Ok(map) => HistoryReply::Loaded(map),
            Err(error) => HistoryReply::Error {
                request_id: None,
                session_id: None,
                message: format!("loading history: {error:#}"),
            },
        };
        let _ = replies.send(reply).await;
    }
    refresh(&config, &replies).await;
    while let Some(record) = records.recv().await {
        match history::record(&config, record.values).await {
            Ok(()) => refresh(&config, &replies).await,
            Err(error) => {
                let _ = replies
                    .send(HistoryReply::Error {
                        request_id: Some(record.request_id),
                        session_id: Some(record.session_id),
                        message: format!("recording history: {error:#}"),
                    })
                    .await;
            }
        }
    }
}

struct Worker {
    config: Config,
    sessions: HashMap<u64, ActiveSession>,
    notify: Arc<Notify>,
    history: Option<Arc<HistoryMap>>,
    records: Option<mpsc::Sender<Record>>,
    previews: mpsc::Sender<PreviewReply>,
}

impl Worker {
    fn search_options(
        &self,
        picker: &str,
        query: String,
        overrides: &SearchOptions,
    ) -> Result<SessionOptions> {
        let mut options = self.config.session_options(picker, query, overrides.limit);
        if let Some(value) = overrides.matcher {
            options.matcher = value;
        }
        if let Some(value) = overrides.case_sensitive {
            options.case_sensitive = value;
        }
        if let Some(value) = &overrides.sort {
            options.empty_query_sort = value.clone();
            options.sort = value.clone();
        }
        if let Some(value) = &overrides.empty_query_sort {
            options.empty_query_sort = value.clone();
        }
        if let Some(value) = overrides.history_weight {
            ensure!(
                (0.0..=1.0).contains(&value),
                "history_weight must be between 0 and 1"
            );
            options.history_weight = value;
        }
        Ok(options)
    }

    fn open(
        &mut self,
        id: u64,
        revision: u64,
        query: String,
        source: Source,
        overrides: SearchOptions,
    ) -> Result<()> {
        ensure!(
            overrides.limit.is_none_or(|limit| limit > 0),
            "limit must be positive"
        );
        ensure!(
            !self.sessions.contains_key(&id),
            "session {id} already exists"
        );
        let engine = match source {
            Source::Files { root, options } => {
                let search = self.search_options("files", query, &overrides)?;
                let metadata =
                    search.sort.needs_metadata() || search.empty_query_sort.needs_metadata();
                let (session, input) = Session::start(search);
                if let Some(history) = &self.history {
                    session.set_history(history.clone());
                }
                let mut file_options = self.config.files.clone();
                if let Some(hidden) = options.hidden {
                    file_options.hidden = hidden;
                }
                if let Some(respect_ignore) = options.respect_ignore {
                    file_options.respect_ignore = respect_ignore;
                }
                file_options.metadata |= metadata;
                spawn_files(PathBuf::from(root), file_options, input);
                Engine::Files(session)
            }
            Source::Items { items } => {
                let search = self.search_options("items", query, &overrides)?;
                let (session, input) = Session::start(search);
                tokio::spawn(async move {
                    for item in items {
                        if input
                            .send(ProviderEvent::Candidate(CandidateInput::new(
                                item.text,
                                item.value.into_bytes(),
                            )))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
                Engine::Items(session)
            }
            Source::Grep { root, options } => {
                let mut grep =
                    self.config
                        .grep_options(PathBuf::from(root), query, overrides.limit);
                if let Some(value) = overrides.matcher {
                    grep.matcher = value;
                }
                if let Some(value) = overrides.case_sensitive {
                    grep.case_sensitive = value;
                }
                if let Some(hidden) = options.hidden {
                    grep.files.hidden = hidden;
                }
                if let Some(respect_ignore) = options.respect_ignore {
                    grep.files.respect_ignore = respect_ignore;
                }
                Engine::Grep(GrepSession::start(grep))
            }
        };
        let snapshots = engine.subscribe();
        let core_revision = snapshots.borrow().revision;
        let mut monitor_rx = snapshots.clone();
        let notify = self.notify.clone();
        let monitor = tokio::spawn(async move {
            // A notification means one or more sessions changed. The main
            // loop reads their latest watch values, not a queue of snapshots.
            while monitor_rx.changed().await.is_ok() {
                notify.notify_one();
            }
        });
        self.sessions.insert(
            id,
            ActiveSession {
                engine,
                snapshots,
                monitor,
                preview: None,
                core_revision,
                revision,
                published: false,
            },
        );
        self.notify.notify_one();
        Ok(())
    }

    // A newer request for the session supersedes the in-flight one, and the
    // reply is dropped unless it still belongs to the latest request.
    fn preview(
        &mut self,
        request_id: u64,
        session_id: u64,
        path: String,
        line: Option<u32>,
        before: Option<usize>,
        after: Option<usize>,
    ) -> Result<()> {
        let session = self
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| anyhow::anyhow!("unknown session {session_id}"))?;
        ensure!(
            !matches!(session.engine, Engine::Items(_)),
            "items cannot be previewed"
        );
        ensure!(!path.is_empty(), "preview path must not be empty");
        if let Some(job) = session.preview.take() {
            job.task.abort();
        }
        let defaults = PreviewOptions::default();
        let options = PreviewOptions {
            line,
            before: before.unwrap_or(defaults.before).min(MAX_PREVIEW_LINES),
            after: after.unwrap_or(defaults.after).min(MAX_PREVIEW_LINES),
            ..defaults
        };
        let replies = self.previews.clone();
        let task = tokio::spawn(async move {
            let preview = preview(PathBuf::from(path), options).await;
            let _ = replies
                .send(PreviewReply {
                    request_id,
                    session_id,
                    preview,
                })
                .await;
        });
        session.preview = Some(PreviewJob { request_id, task });
        Ok(())
    }

    async fn publish_preview<W: AsyncWrite + Unpin>(
        &mut self,
        reply: PreviewReply,
        output: &mut W,
    ) -> Result<()> {
        let Some(session) = self.sessions.get_mut(&reply.session_id) else {
            return Ok(());
        };
        if session
            .preview
            .as_ref()
            .is_none_or(|job| job.request_id != reply.request_id)
        {
            return Ok(());
        }
        session.preview = None;
        write_frame(
            output,
            &Event::Preview {
                request_id: reply.request_id,
                session_id: reply.session_id,
                preview: &reply.preview,
            },
        )
        .await
    }

    async fn handle<W: AsyncWrite + Unpin>(
        &mut self,
        request: Request,
        output: &mut W,
    ) -> Result<bool> {
        let (request_id, session_id, result) = match request {
            Request::Hello { request_id, .. } => (
                request_id,
                None,
                Err(anyhow::anyhow!("hello already completed")),
            ),
            Request::Open {
                request_id,
                session_id,
                revision,
                query,
                source,
                options,
            } => (
                request_id,
                Some(session_id),
                self.open(session_id, revision, query, source, options),
            ),
            Request::Query {
                request_id,
                session_id,
                revision,
                query,
            } => {
                let result = match self.sessions.get_mut(&session_id) {
                    Some(session) if revision > session.revision => {
                        session.core_revision = session.engine.set_query(query);
                        session.revision = revision;
                        session.published = false;
                        self.notify.notify_one();
                        Ok(())
                    }
                    Some(_) => Err(anyhow::anyhow!("query revision must increase")),
                    None => Err(anyhow::anyhow!("unknown session {session_id}")),
                };
                (request_id, Some(session_id), result)
            }
            Request::Accept {
                request_id,
                session_id,
                values,
            } => {
                let result = match self.sessions.get(&session_id) {
                    Some(session) if session.engine.files().is_some() => {
                        if let Some(records) = &self.records {
                            // Do not await a slow history task while serving
                            // other pickers (including its own reply queue).
                            records
                                .try_send(Record {
                                    request_id,
                                    session_id,
                                    values: values.into_iter().map(String::into_bytes).collect(),
                                })
                                .map_err(|error| {
                                    anyhow::anyhow!("history queue unavailable: {error}")
                                })
                        } else {
                            Ok(())
                        }
                    }
                    Some(_) => Ok(()), // Item and grep selections have no history.
                    None => Err(anyhow::anyhow!("unknown session {session_id}")),
                };
                (request_id, Some(session_id), result)
            }
            Request::Preview {
                request_id,
                session_id,
                path,
                line,
                before,
                after,
            } => match self.preview(request_id, session_id, path, line, before, after) {
                // The preview event itself answers a successful request.
                Ok(()) => return Ok(true),
                Err(error) => (request_id, Some(session_id), Err(error)),
            },
            Request::Close {
                request_id,
                session_id,
            } => {
                self.sessions.remove(&session_id);
                (request_id, Some(session_id), Ok(()))
            }
            Request::Shutdown { request_id } => {
                write_frame(
                    output,
                    &Event::Ack {
                        request_id,
                        session_id: None,
                    },
                )
                .await?;
                return Ok(false);
            }
        };
        match result {
            Ok(()) => {
                write_frame(
                    output,
                    &Event::Ack {
                        request_id,
                        session_id,
                    },
                )
                .await?
            }
            Err(error) => {
                write_frame(
                    output,
                    &Event::Error {
                        request_id: Some(request_id),
                        session_id,
                        message: error.to_string(),
                    },
                )
                .await?
            }
        }
        Ok(true)
    }

    async fn publish<W: AsyncWrite + Unpin>(&mut self, output: &mut W) -> Result<()> {
        for (&session_id, session) in &mut self.sessions {
            if session.published && !session.snapshots.has_changed().unwrap_or(false) {
                continue;
            }
            let snapshot = session.snapshots.borrow_and_update().clone();
            if snapshot.revision != session.core_revision {
                continue;
            }
            session.published = true;
            write_frame(
                output,
                &Event::Snapshot {
                    session_id,
                    revision: session.revision,
                    snapshot: SnapshotData::from(snapshot.as_ref()),
                },
            )
            .await?;
        }
        Ok(())
    }

    async fn update_history<W: AsyncWrite + Unpin>(
        &mut self,
        reply: HistoryReply,
        output: &mut W,
    ) -> Result<()> {
        match reply {
            HistoryReply::Loaded(history) => {
                for session in self.sessions.values() {
                    if let Some(files) = session.engine.files() {
                        files.set_history(history.clone());
                    }
                }
                self.history = Some(history);
            }
            HistoryReply::Error {
                request_id,
                session_id,
                message,
            } => {
                write_frame(
                    output,
                    &Event::Error {
                        request_id,
                        session_id,
                        message,
                    },
                )
                .await?;
            }
        }
        Ok(())
    }
}

pub async fn run(config: Config) -> Result<()> {
    let mut input = io::stdin();
    let mut output = io::stdout();
    let request = match read_frame::<_, Request>(&mut input).await {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        Err(error) => {
            write_frame(
                &mut output,
                &Event::Error {
                    request_id: None,
                    session_id: None,
                    message: format!("reading hello: {error:#}"),
                },
            )
            .await?;
            return Ok(());
        }
    };
    match request {
        Request::Hello {
            request_id,
            version,
        } if version == VERSION => {
            write_frame(
                &mut output,
                &Event::Hello {
                    request_id,
                    version: VERSION,
                },
            )
            .await?;
        }
        Request::Hello {
            request_id,
            version,
        } => {
            write_frame(
                &mut output,
                &Event::Error {
                    request_id: Some(request_id),
                    session_id: None,
                    message: format!("protocol version {version} unsupported; expected {VERSION}"),
                },
            )
            .await?;
            return Ok(());
        }
        _ => {
            write_frame(
                &mut output,
                &Event::Error {
                    request_id: None,
                    session_id: None,
                    message: "hello required before requests".into(),
                },
            )
            .await?;
            return Ok(());
        }
    }
    let (reply_tx, mut reply_rx) = mpsc::channel(16);
    let (preview_tx, mut preview_rx) = mpsc::channel(16);
    let (records, history_handle) = if config.history.enabled {
        let (tx, rx) = mpsc::channel(64);
        (
            Some(tx),
            Some(tokio::spawn(history_task(
                config.history.clone(),
                rx,
                reply_tx,
            ))),
        )
    } else {
        (None, None)
    };
    let mut worker = Worker {
        config,
        sessions: HashMap::new(),
        notify: Arc::new(Notify::new()),
        history: None,
        records,
        previews: preview_tx,
    };
    // Keep one read future alive across snapshot/history notifications. This
    // prevents a select cancellation from losing partially read frames, and
    // avoids starting a blocking stdin read after a shutdown request.
    let result = async {
        loop {
            let frame = {
                let read = read_frame::<_, Request>(&mut input);
                tokio::pin!(read);
                let notify = worker.notify.clone();
                loop {
                    tokio::select! {
                        result = &mut read => break result,
                        _ = notify.notified() => worker.publish(&mut output).await?,
                        Some(reply) = reply_rx.recv() => worker.update_history(reply, &mut output).await?,
                        Some(reply) = preview_rx.recv() => worker.publish_preview(reply, &mut output).await?,
                    }
                }
            };
            match frame {
                Ok(Some(request)) => if !worker.handle(request, &mut output).await? { break; },
                Ok(None) => break,
                Err(error) => {
                    write_frame(&mut output, &Event::Error { request_id: None, session_id: None, message: format!("reading request: {error:#}") }).await?;
                    break;
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    }.await;
    // Cancel discovery on EOF/shutdown. Finish queued history writes even if
    // the client closed its stdout or is no longer interested in replies.
    drop(worker);
    drop(reply_rx);
    if let Some(handle) = history_handle {
        handle.await?;
    }
    output.shutdown().await?;
    result
}
