use crate::CandidateInput;
use ignore::{WalkBuilder, WalkState};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::UNIX_EPOCH};
use tokio::sync::mpsc;

#[derive(Debug)]
pub enum ProviderEvent {
    Candidate(CandidateInput),
    Error(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FilesOptions {
    /// Include hidden entries when true.
    pub hidden: bool,
    pub respect_ignore: bool,
    /// Collect sizes and modification times only when requested.
    pub metadata: bool,
}

impl Default for FilesOptions {
    fn default() -> Self {
        Self {
            hidden: false,
            respect_ignore: true,
            metadata: false,
        }
    }
}

pub fn spawn_files(root: PathBuf, options: FilesOptions, input: mpsc::Sender<ProviderEvent>) {
    spawn_entries(root, options, input, false);
}

pub fn spawn_dirs(root: PathBuf, options: FilesOptions, input: mpsc::Sender<ProviderEvent>) {
    spawn_entries(root, options, input, true);
}

fn spawn_entries(
    root: PathBuf,
    options: FilesOptions,
    input: mpsc::Sender<ProviderEvent>,
    directories: bool,
) {
    tokio::task::spawn_blocking(move || {
        let root = match std::path::absolute(root) {
            Ok(root) => root,
            Err(error) => {
                let _ = input.blocking_send(ProviderEvent::Error(error.to_string()));
                return;
            }
        };
        let mut walker = WalkBuilder::new(&root);
        walker
            .hidden(!options.hidden)
            .ignore(options.respect_ignore)
            .git_ignore(options.respect_ignore)
            .git_global(options.respect_ignore)
            .git_exclude(options.respect_ignore)
            .threads(std::thread::available_parallelism().map_or(2, |n| n.get().min(4)))
            .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git");
        walker.build_parallel().run(|| {
            let root = &root;
            let input = &input;
            Box::new(move |entry| {
                if input.is_closed() {
                    return WalkState::Quit;
                }
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        return if input
                            .blocking_send(ProviderEvent::Error(error.to_string()))
                            .is_ok()
                        {
                            WalkState::Continue
                        } else {
                            WalkState::Quit
                        };
                    }
                };
                if !entry.file_type().is_some_and(|kind| {
                    if directories {
                        entry.depth() > 0 && kind.is_dir()
                    } else {
                        kind.is_file()
                    }
                }) {
                    return WalkState::Continue;
                }
                let path = entry.path();
                let text = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
                let text = if text.is_empty() {
                    path.to_string_lossy()
                } else {
                    text
                };
                let mut candidate = CandidateInput::new(
                    text.into_owned(),
                    path.as_os_str().as_encoded_bytes().to_vec(),
                );
                if options.metadata
                    && let Ok(metadata) = entry.metadata()
                {
                    candidate.size = Some(metadata.len());
                    candidate.modified = metadata.modified().ok().and_then(|time| {
                        time.duration_since(UNIX_EPOCH)
                            .ok()
                            .and_then(|duration| i64::try_from(duration.as_secs()).ok())
                    });
                }
                if input
                    .blocking_send(ProviderEvent::Candidate(candidate))
                    .is_err()
                {
                    WalkState::Quit
                } else {
                    WalkState::Continue
                }
            })
        });
    });
}
