use std::{collections::HashMap, path::PathBuf, sync::Arc};

use anyhow::{Result, ensure};
use kiri_core::{
    CandidateInput, GrepSession, HistoryMap, Preview, PreviewOptions, ProviderEvent, Session,
    SessionOptions, Snapshot, preview,
};
use kiri_protocol::{
    Event, NAMED_SOURCES_CAPABILITY, Request, ResumeState, SearchOptions, Source, VERSION,
    WireValue, read_frame, write_frame, write_snapshot,
};
use tokio::{
    io::{self, AsyncWrite, AsyncWriteExt},
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
};

use crate::{
    config::{Config, HistoryConfig, PickerSource},
    history,
    source::BuiltinSource,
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

enum HistoryRequest {
    Record {
        request_id: u64,
        session_id: u64,
        values: Vec<Vec<u8>>,
    },
    SaveResume {
        request_id: u64,
        state: ResumeState,
    },
    LoadResume {
        request_id: u64,
    },
}

enum HistoryReply {
    Loaded(Arc<HistoryMap>),
    Event(Event<'static>),
}

// One history task serializes database operations, including resume saves and
// loads. Neither reading nor writing the database blocks active pickers.
async fn history_task(
    config: HistoryConfig,
    mut requests: mpsc::Receiver<HistoryRequest>,
    replies: mpsc::Sender<HistoryReply>,
) {
    async fn refresh(config: &HistoryConfig, replies: &mpsc::Sender<HistoryReply>) {
        let reply = match history::load(config).await {
            Ok(map) => HistoryReply::Loaded(map),
            Err(error) => HistoryReply::Event(Event::Error {
                request_id: None,
                session_id: None,
                message: format!("loading history: {error:#}"),
            }),
        };
        let _ = replies.send(reply).await;
    }
    if config.enabled {
        refresh(&config, &replies).await;
    }
    while let Some(request) = requests.recv().await {
        let event = match request {
            HistoryRequest::Record {
                request_id,
                session_id,
                values,
            } => match history::record(&config, values).await {
                Ok(()) => {
                    refresh(&config, &replies).await;
                    continue;
                }
                Err(error) => Event::Error {
                    request_id: Some(request_id),
                    session_id: Some(session_id),
                    message: format!("recording history: {error:#}"),
                },
            },
            HistoryRequest::SaveResume { request_id, state } => {
                match history::save_resume(&config, state).await {
                    Ok(()) => Event::Ack {
                        request_id,
                        session_id: None,
                    },
                    Err(error) => Event::Error {
                        request_id: Some(request_id),
                        session_id: None,
                        message: format!("saving resume: {error:#}"),
                    },
                }
            }
            HistoryRequest::LoadResume { request_id } => {
                match history::load_resume(&config).await {
                    Ok(state) => Event::Resume { request_id, state },
                    Err(error) => Event::Error {
                        request_id: Some(request_id),
                        session_id: None,
                        message: format!("loading resume: {error:#}"),
                    },
                }
            }
        };
        // Keep draining requests if the worker stops receiving replies.
        let _ = replies.send(HistoryReply::Event(event)).await;
    }
}

struct Worker {
    config: Config,
    sessions: HashMap<u64, ActiveSession>,
    notify: Arc<Notify>,
    history: Option<Arc<HistoryMap>>,
    history_requests: mpsc::Sender<HistoryRequest>,
    previews: mpsc::Sender<PreviewReply>,
}

impl Worker {
    fn enqueue_history(&self, request: HistoryRequest) -> Result<()> {
        // Do not await a slow history task while serving other pickers
        // (including its own reply queue).
        self.history_requests
            .try_send(request)
            .map_err(|error| anyhow::anyhow!("history queue unavailable: {error}"))
    }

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

    fn start_engine(
        &self,
        query: String,
        source: Source,
        overrides: &SearchOptions,
    ) -> Result<Engine> {
        Ok(match source {
            Source::Files { root, options } => {
                let search = self.search_options("files", query, overrides)?;
                let metadata =
                    search.sort.needs_metadata() || search.empty_query_sort.needs_metadata();
                let mut file_options = self.config.files_options();
                if let Some(hidden) = options.hidden {
                    file_options.hidden = hidden;
                }
                if let Some(respect_ignore) = options.respect_ignore {
                    file_options.respect_ignore = respect_ignore;
                }
                file_options.directories = options.directories;
                file_options.metadata |= metadata;
                let session =
                    self.config
                        .start_files(PathBuf::from(root), file_options, search, true);
                if let Some(history) = &self.history {
                    session.set_history(history.clone());
                }
                Engine::Files(session)
            }
            Source::Items { items } => {
                let search = self.search_options("items", query, overrides)?;
                let (session, input) = self.config.start_candidates(Some("items"), search);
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
            Source::GitFiles { root } => {
                let cwd = PathBuf::from(root);
                ensure!(cwd.is_absolute(), "Git files root must be absolute");
                let search = self.search_options("git_files", query, overrides)?;
                Engine::Items(self.config.start_git_files(cwd, search, true))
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
                Engine::Grep(self.config.start_grep(grep, true))
            }
            Source::Named { name, root } => {
                let builtin = match self.config.source(&name)? {
                    PickerSource::Builtin(builtin) => builtin,
                    PickerSource::Configured(source) => {
                        let search = self.search_options(&name, query, overrides)?;
                        let root = std::path::absolute(root)?;
                        return Ok(Engine::Items(
                            self.config
                                .start_configured(&name, source, root, search, true),
                        ));
                    }
                };
                let legacy = match builtin {
                    BuiltinSource::Files => Source::Files {
                        root,
                        options: Default::default(),
                    },
                    BuiltinSource::Grep => Source::Grep {
                        root,
                        options: Default::default(),
                    },
                    BuiltinSource::GitFiles => Source::GitFiles { root },
                    BuiltinSource::Stdin => anyhow::bail!("the stdin source is CLI-only"),
                };
                return self.start_engine(query, legacy, overrides);
            }
        })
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
        let engine = self.start_engine(query, source, &overrides)?;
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
        path: WireValue<'static>,
        line: Option<u32>,
        before: Option<usize>,
        after: Option<usize>,
    ) -> Result<()> {
        let session = self
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| anyhow::anyhow!("unknown session {session_id}"))?;
        ensure!(
            !path.as_bytes().is_empty(),
            "preview path must not be empty"
        );
        let path = match path {
            WireValue::Text(text) => PathBuf::from(text.into_owned()),
            #[cfg(unix)]
            WireValue::Bytes(bytes) => {
                use std::os::unix::ffi::OsStringExt;
                PathBuf::from(std::ffi::OsString::from_vec(bytes.into_owned()))
            }
            #[cfg(not(unix))]
            WireValue::Bytes(bytes) => PathBuf::from(String::from_utf8(bytes.into_owned())?),
        };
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
            let preview = preview(path, options).await;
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
                        if self.config.history.enabled {
                            self.enqueue_history(HistoryRequest::Record {
                                request_id,
                                session_id,
                                values: values.into_iter().map(WireValue::into_bytes).collect(),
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
            Request::SaveResume { request_id, state } => {
                match self.enqueue_history(HistoryRequest::SaveResume { request_id, state }) {
                    // Acknowledge only after the history task has saved it.
                    Ok(()) => return Ok(true),
                    Err(error) => (request_id, None, Err(error)),
                }
            }
            Request::LoadResume { request_id } => {
                match self.enqueue_history(HistoryRequest::LoadResume { request_id }) {
                    Ok(()) => return Ok(true),
                    Err(error) => (request_id, None, Err(error)),
                }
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
            write_snapshot(output, session_id, session.revision, &snapshot).await?;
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
            HistoryReply::Event(event) => write_frame(output, &event).await?,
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
                    resume: config.history.resume_enabled(),
                    git_files: true,
                    capabilities: &[NAMED_SOURCES_CAPABILITY],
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
    let (history_requests, history_rx) = mpsc::channel(64);
    let history_handle = tokio::spawn(history_task(config.history.clone(), history_rx, reply_tx));
    let mut worker = Worker {
        config,
        sessions: HashMap::new(),
        notify: Arc::new(Notify::new()),
        history: None,
        history_requests,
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
    history_handle.await?;
    output.shutdown().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiri_protocol::{FileOptions, Item};

    #[tokio::test]
    async fn items_session_previews_requested_file_line() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("kiri.toml");
        std::fs::write(&config_path, "[history]\nenabled = false\n")?;
        let path = dir.path().join("preview.txt");
        std::fs::write(&path, "first\nselected line\nlast\n")?;
        let path = path.to_string_lossy().into_owned();
        let (history_requests, _history_rx) = mpsc::channel(1);
        let (previews, mut preview_rx) = mpsc::channel(1);
        let mut worker = Worker {
            config: crate::config::load(Some(&config_path))?,
            sessions: HashMap::new(),
            notify: Arc::new(Notify::new()),
            history: None,
            history_requests,
            previews,
        };
        worker.open(
            1,
            0,
            String::new(),
            Source::Items {
                items: vec![Item {
                    text: "display label".into(),
                    value: "opaque value".into(),
                }],
            },
            SearchOptions::default(),
        )?;

        worker.preview(2, 1, path.clone().into(), Some(2), Some(0), Some(0))?;
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), preview_rx.recv())
            .await?
            .expect("expected preview reply");
        assert_eq!(reply.preview.path, path);
        assert_eq!(reply.preview.start_line, 2);
        assert_eq!(reply.preview.focus, Some(2));
        assert_eq!(reply.preview.lines, ["selected line"]);
        Ok(())
    }

    fn history_config(path: PathBuf) -> HistoryConfig {
        HistoryConfig {
            enabled: true,
            resume: true,
            path: Some(path),
            half_life_days: 1.0,
            max_entries: 100,
        }
    }

    fn state(source: Source, query: &str) -> ResumeState {
        ResumeState {
            source,
            query: query.into(),
            options: SearchOptions::default(),
            selected: None,
            preview: Some(false),
        }
    }

    async fn response(replies: &mut mpsc::Receiver<HistoryReply>) -> Event<'static> {
        match replies.recv().await {
            Some(HistoryReply::Event(event)) => event,
            _ => panic!("expected history response"),
        }
    }

    #[tokio::test]
    async fn resume_requests_are_ordered_and_invalid_saves_preserve_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = history_config(dir.path().join("history.sqlite3"));
        let root = dir.path().to_string_lossy().into_owned();
        let (requests, rx) = mpsc::channel(8);
        let (tx, mut replies) = mpsc::channel(8);
        let task = tokio::spawn(history_task(config.clone(), rx, tx));
        assert!(matches!(
            replies.recv().await,
            Some(HistoryReply::Loaded(_))
        ));

        requests
            .send(HistoryRequest::SaveResume {
                request_id: 1,
                state: state(
                    Source::Files {
                        root: root.clone(),
                        options: FileOptions::default(),
                    },
                    "first",
                ),
            })
            .await?;
        requests
            .send(HistoryRequest::LoadResume { request_id: 2 })
            .await?;
        assert!(matches!(
            response(&mut replies).await,
            Event::Ack {
                request_id: 1,
                session_id: None
            }
        ));
        assert_eq!(history::load_resume(&config).await?.unwrap().query, "first");
        assert!(matches!(
            response(&mut replies).await,
            Event::Resume { request_id: 2, state: Some(state) }
                if state.query == "first" && matches!(state.source, Source::Files { .. })
        ));

        requests
            .send(HistoryRequest::SaveResume {
                request_id: 3,
                state: state(
                    Source::Grep {
                        root,
                        options: FileOptions::default(),
                    },
                    "second",
                ),
            })
            .await?;
        for (request_id, source) in [
            (4, Source::Items { items: vec![] }),
            (
                5,
                Source::Files {
                    root: "relative".into(),
                    options: FileOptions::default(),
                },
            ),
        ] {
            requests
                .send(HistoryRequest::SaveResume {
                    request_id,
                    state: state(source, "invalid"),
                })
                .await?;
        }
        requests
            .send(HistoryRequest::LoadResume { request_id: 6 })
            .await?;
        assert!(matches!(
            response(&mut replies).await,
            Event::Ack {
                request_id: 3,
                session_id: None
            }
        ));
        assert!(matches!(
            response(&mut replies).await,
            Event::Error { request_id: Some(4), session_id: None, message }
                if message.contains("custom items")
        ));
        assert!(matches!(
            response(&mut replies).await,
            Event::Error { request_id: Some(5), session_id: None, message }
                if message.contains("absolute")
        ));
        assert!(matches!(
            response(&mut replies).await,
            Event::Resume { request_id: 6, state: Some(state) }
                if state.query == "second" && matches!(state.source, Source::Grep { .. })
        ));
        drop(requests);
        task.await?;
        Ok(())
    }

    #[tokio::test]
    async fn disabled_resume_is_a_noop() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = history_config(dir.path().join("history.sqlite3"));
        let source = Source::Files {
            root: dir.path().to_string_lossy().into_owned(),
            options: FileOptions::default(),
        };
        history::save_resume(&config, state(source.clone(), "original")).await?;
        for (enabled, resume) in [(false, true), (true, false)] {
            let mut disabled = config.clone();
            disabled.enabled = enabled;
            disabled.resume = resume;
            let (requests, rx) = mpsc::channel(2);
            let (tx, mut replies) = mpsc::channel(3);
            let task = tokio::spawn(history_task(disabled, rx, tx));
            if enabled {
                assert!(matches!(
                    replies.recv().await,
                    Some(HistoryReply::Loaded(_))
                ));
            }
            requests
                .send(HistoryRequest::SaveResume {
                    request_id: 1,
                    state: state(source.clone(), "disabled"),
                })
                .await?;
            requests
                .send(HistoryRequest::LoadResume { request_id: 2 })
                .await?;
            assert!(matches!(
                response(&mut replies).await,
                Event::Ack {
                    request_id: 1,
                    session_id: None
                }
            ));
            assert!(matches!(
                response(&mut replies).await,
                Event::Resume {
                    request_id: 2,
                    state: None
                }
            ));
            drop(requests);
            task.await?;
            assert_eq!(
                history::load_resume(&config).await?.unwrap().query,
                "original"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn queued_resume_saves_survive_dropped_replies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = history_config(dir.path().join("history.sqlite3"));
        let source = Source::Files {
            root: dir.path().to_string_lossy().into_owned(),
            options: FileOptions::default(),
        };
        let (requests, rx) = mpsc::channel(2);
        let (tx, replies) = mpsc::channel(1);
        let task = tokio::spawn(history_task(config.clone(), rx, tx));
        for (request_id, query) in [(1, "first"), (2, "last")] {
            requests
                .send(HistoryRequest::SaveResume {
                    request_id,
                    state: state(source.clone(), query),
                })
                .await?;
        }
        drop(requests);
        drop(replies);
        task.await?;
        assert_eq!(history::load_resume(&config).await?.unwrap().query, "last");
        Ok(())
    }
}
