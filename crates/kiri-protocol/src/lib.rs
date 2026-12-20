//! The stdio wire protocol: a four-byte big-endian length, followed by a
//! MessagePack map. Each frame is independent and limited to MAX_FRAME_SIZE.

use anyhow::{Context, Result, ensure};
use kiri_core::{CaseSensitivity, LabelSpan, MatchKind, MatcherMode, Preview, Snapshot, SortOrder};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, Visitor},
};
use std::{borrow::Cow, fmt, io::Write};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const VERSION: u32 = 2;
pub const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;
pub const NAMED_SOURCES_CAPABILITY: &str = "named_sources";

/// Action data is a MessagePack string for UTF-8 and binary for native paths
/// that cannot be expressed as UTF-8. Display text is always a string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireValue<'a> {
    Text(Cow<'a, str>),
    Bytes(Cow<'a, [u8]>),
}

impl WireValue<'_> {
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Bytes(bytes) => bytes,
        }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Text(text) => text.into_owned().into_bytes(),
            Self::Bytes(bytes) => bytes.into_owned(),
        }
    }
}

impl From<String> for WireValue<'static> {
    fn from(text: String) -> Self {
        Self::Text(Cow::Owned(text))
    }
}

impl From<&str> for WireValue<'static> {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl Serialize for WireValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serializer.serialize_str(text),
            Self::Bytes(bytes) => serializer.serialize_bytes(bytes),
        }
    }
}

impl<'de> Deserialize<'de> for WireValue<'static> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Action;

        impl Visitor<'_> for Action {
            type Value = WireValue<'static>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string or binary action value")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                text: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(text.into())
            }

            fn visit_string<E: serde::de::Error>(
                self,
                text: String,
            ) -> std::result::Result<Self::Value, E> {
                Ok(text.into())
            }

            fn visit_bytes<E: serde::de::Error>(
                self,
                bytes: &[u8],
            ) -> std::result::Result<Self::Value, E> {
                Ok(WireValue::Bytes(Cow::Owned(bytes.to_vec())))
            }

            fn visit_byte_buf<E: serde::de::Error>(
                self,
                bytes: Vec<u8>,
            ) -> std::result::Result<Self::Value, E> {
                Ok(WireValue::Bytes(Cow::Owned(bytes)))
            }
        }

        deserializer.deserialize_any(Action)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SearchOptions {
    pub matcher: Option<MatcherMode>,
    pub case_sensitive: Option<CaseSensitivity>,
    pub sort: Option<SortOrder>,
    pub empty_query_sort: Option<SortOrder>,
    pub limit: Option<usize>,
    pub history_weight: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct FileOptions {
    pub hidden: Option<bool>,
    pub respect_ignore: Option<bool>,
    /// For files sources, return directories instead of files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub directories: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Item {
    pub text: String,
    pub value: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Source {
    Files {
        root: String,
        #[serde(default)]
        options: FileOptions,
    },
    /// Live grep: each match is a line inside a file under `root`.
    Grep {
        root: String,
        #[serde(default)]
        options: FileOptions,
    },
    Items {
        items: Vec<Item>,
    },
    /// Tracked files in the worktree containing the client's absolute `root`.
    GitFiles {
        root: String,
    },
    /// Resolve a builtin or configured source by name at the client's root.
    Named {
        name: String,
        root: String,
    },
}

/// Stable selection identity across searches; candidate IDs are session-local.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ResumeSelection {
    pub value: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

/// A completed interactive files or grep picker's search state.
#[derive(Debug, Deserialize, Serialize)]
pub struct ResumeState {
    pub source: Source,
    pub query: String,
    #[serde(default)]
    pub options: SearchOptions,
    pub selected: Option<ResumeSelection>,
    pub preview: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Hello {
        request_id: u64,
        version: u32,
    },
    Open {
        request_id: u64,
        session_id: u64,
        revision: u64,
        query: String,
        source: Source,
        #[serde(default)]
        options: SearchOptions,
    },
    Query {
        request_id: u64,
        session_id: u64,
        revision: u64,
        query: String,
    },
    /// Ask for a file window. The answer is an `Event::Preview` with the same
    /// `request_id`; a newer preview request for a session supersedes an older one.
    Preview {
        request_id: u64,
        session_id: u64,
        path: WireValue<'static>,
        line: Option<u32>,
        before: Option<usize>,
        after: Option<usize>,
    },
    Accept {
        request_id: u64,
        session_id: u64,
        values: Vec<WireValue<'static>>,
    },
    Close {
        request_id: u64,
        session_id: u64,
    },
    SaveResume {
        request_id: u64,
        state: ResumeState,
    },
    LoadResume {
        request_id: u64,
    },
    Shutdown {
        request_id: u64,
    },
}

#[derive(Serialize)]
pub struct Match<'a> {
    pub id: u64,
    /// Presentation text; unchanged from the candidate text unless formatted.
    pub text: &'a str,
    pub value: WireValue<'a>,
    /// Explicit absolute file action for a configured source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<WireValue<'a>>,
    pub score: u32,
    pub kind: &'a MatchKind,
    /// Half-open UTF-8 byte ranges in `text`.
    pub ranges: &'a [(usize, usize)],
    /// Optional v2 extension; half-open UTF-8 byte ranges in `text`.
    #[serde(skip_serializing_if = "<[LabelSpan]>::is_empty")]
    pub styles: &'a [LabelSpan],
    /// 1-based line of the first hit (grep only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// 1-based byte column of the first hit (grep only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
}

#[derive(Serialize)]
pub struct SnapshotData<'a> {
    pub query: &'a str,
    pub discovering: bool,
    pub matching: bool,
    pub candidates: usize,
    pub matched: usize,
    pub results: Vec<Match<'a>>,
    pub error: Option<&'a str>,
    /// Optional v2 extension; label failures do not invalidate the search.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<&'a str>,
}

fn encoded_len(message: &impl Serialize) -> Result<usize> {
    #[derive(Default)]
    struct ByteCount(usize);

    impl Write for ByteCount {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut count = ByteCount::default();
    message
        .serialize(&mut rmp_serde::Serializer::new(&mut count).with_struct_map())
        .context("measuring MessagePack frame")?;
    Ok(count.0)
}

impl<'a> SnapshotData<'a> {
    fn bounded(
        snapshot: &'a Snapshot,
        session_id: u64,
        revision: u64,
        limit: usize,
    ) -> Result<Self> {
        let envelope_size = |query, error, warning| {
            encoded_len(&Event::Snapshot {
                session_id,
                revision,
                snapshot: Self {
                    query,
                    discovering: snapshot.discovering,
                    matching: snapshot.matching,
                    candidates: snapshot.candidates,
                    matched: snapshot.matched,
                    results: Vec::new(),
                    error,
                    warning,
                },
            })
        };

        let mut query = snapshot.query.as_str();
        let mut error = snapshot.error.as_deref();
        let mut warning = snapshot.warning.as_deref();
        let mut size = envelope_size(query, error, None)?;
        if size > limit {
            // Each nonempty string can add up to four bytes to its empty header.
            let mut remaining = limit - envelope_size("", error.map(|_| ""), None)? - 8;
            query = &query[..query.floor_char_boundary(remaining)];
            remaining -= query.len();
            error = error.map(|error| &error[..error.floor_char_boundary(remaining)]);
            size = envelope_size(query, error, None)?;
        }

        let mut results = Vec::new();
        // Reserve the ranked prefix using the smaller representation of each
        // entry before spending any remaining bytes on larger configured labels.
        let mut expansions = Vec::new();
        for result in &snapshot.results {
            let count = results.len() + 1;
            // The envelope already includes the one-byte empty array header.
            let header_growth = match count {
                16 | 65_536 => 2,
                _ => 0,
            };
            let remaining = limit.saturating_sub(size + header_growth);
            let text = result.display_text();
            let original = result.candidate.text.as_str();
            let value_len = result.candidate.value.len();
            let action_len = if result.candidate.file_target {
                value_len
            } else {
                0
            };
            if text.len().min(original.len()) + value_len + action_len > remaining {
                break;
            }
            let bytes = result.candidate.value.as_slice();
            let value = if result.candidate.file_target {
                match std::str::from_utf8(bytes) {
                    Ok(text) => WireValue::Text(Cow::Borrowed(text)),
                    Err(_) => WireValue::Bytes(Cow::Borrowed(bytes)),
                }
            } else {
                WireValue::Text(String::from_utf8_lossy(bytes))
            };
            let mut entry = Match {
                id: result.candidate.id,
                text,
                path: result.candidate.file_target.then(|| value.clone()),
                value,
                score: result.score,
                kind: &result.kind,
                ranges: &result.ranges,
                styles: result.display_styles(),
                line: result.candidate.location.map(|location| location.line),
                column: result.candidate.location.map(|location| location.column),
            };
            let fitting_size = |entry: &Match<'_>| -> Result<Option<usize>> {
                let action_len = entry.path.as_ref().map_or(0, |path| path.as_bytes().len());
                if entry.text.len() + entry.value.as_bytes().len() + action_len > remaining {
                    return Ok(None);
                }
                let len = encoded_len(entry)?;
                Ok((len <= remaining).then_some(len))
            };
            let configured_size = fitting_size(&entry)?;
            let entry_size = if result.label.is_some() || !entry.styles.is_empty() {
                let ranges = entry.ranges;
                let styles = entry.styles;
                entry.text = original;
                // Match ranges can be retained when the styled text is
                // already the original candidate text.
                if result.label.is_some() {
                    entry.ranges = &[];
                }
                entry.styles = &[];
                match (configured_size, fitting_size(&entry)?) {
                    (Some(configured), Some(fallback)) if configured > fallback => {
                        expansions.push((
                            results.len(),
                            configured - fallback,
                            text,
                            ranges,
                            styles,
                        ));
                        fallback
                    }
                    (Some(configured), _) => {
                        entry.text = text;
                        entry.ranges = ranges;
                        entry.styles = styles;
                        configured
                    }
                    (None, Some(fallback)) => fallback,
                    (None, None) => break,
                }
            } else if let Some(len) = configured_size {
                len
            } else {
                break;
            };
            size += header_growth + entry_size;
            results.push(entry);
        }

        for (index, extra, text, ranges, styles) in expansions {
            if extra <= limit - size {
                results[index].text = text;
                results[index].ranges = ranges;
                results[index].styles = styles;
                size += extra;
            }
        }

        if warning.is_some() {
            let extra = envelope_size(query, error, warning)? - envelope_size(query, error, None)?;
            if extra > limit - size {
                warning = None;
            }
        }

        Ok(Self {
            query,
            discovering: snapshot.discovering,
            matching: snapshot.matching,
            candidates: snapshot.candidates,
            matched: snapshot.matched,
            results,
            error,
            warning,
        })
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event<'a> {
    Hello {
        request_id: u64,
        version: u32,
        /// Whether the shared resume store is enabled (optional v2 extension).
        resume: bool,
        /// Whether the `git_files` source is supported (optional v2 extension).
        git_files: bool,
        /// Capability names for other optional v2 extensions.
        #[serde(skip_serializing_if = "<[&str]>::is_empty")]
        capabilities: &'a [&'a str],
    },
    Ack {
        request_id: u64,
        session_id: Option<u64>,
    },
    Error {
        request_id: Option<u64>,
        session_id: Option<u64>,
        message: String,
    },
    Snapshot {
        session_id: u64,
        revision: u64,
        snapshot: SnapshotData<'a>,
    },
    Preview {
        request_id: u64,
        session_id: u64,
        preview: &'a Preview,
    },
    Resume {
        request_id: u64,
        state: Option<ResumeState>,
    },
}

/// A clean EOF between frames returns `None`; a partial or invalid frame is an
/// error. The caller must finish a read before starting the next one.
pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<T>> {
    let mut header = [0; 4];
    if reader.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    reader
        .read_exact(&mut header[1..])
        .await
        .context("truncated frame header")?;
    let size = u32::from_be_bytes(header) as usize;
    ensure!(
        size > 0 && size <= MAX_FRAME_SIZE,
        "invalid frame length {size}"
    );
    let mut payload = vec![0; size];
    reader
        .read_exact(&mut payload)
        .await
        .context("truncated frame payload")?;
    Ok(Some(
        rmp_serde::from_slice(&payload).context("invalid MessagePack frame")?,
    ))
}

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    message: &T,
) -> Result<()> {
    let payload = rmp_serde::to_vec_named(message).context("encoding MessagePack frame")?;
    ensure!(
        !payload.is_empty() && payload.len() <= MAX_FRAME_SIZE,
        "invalid frame length {}",
        payload.len()
    );
    writer
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Write the longest ranked prefix that fits in one snapshot frame, using
/// original text when a configured label would prevent a result from fitting.
pub async fn write_snapshot<W: AsyncWrite + Unpin>(
    writer: &mut W,
    session_id: u64,
    revision: u64,
    snapshot: &Snapshot,
) -> Result<()> {
    write_frame(
        writer,
        &Event::Snapshot {
            session_id,
            revision,
            snapshot: SnapshotData::bounded(snapshot, session_id, revision, MAX_FRAME_SIZE)?,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiri_core::{Candidate, LabelStyle, Location, SearchMatch};
    use std::{collections::HashMap, sync::Arc};

    #[tokio::test]
    async fn fragmented_frames_preserve_boundaries() {
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &Request::Hello {
                request_id: 1,
                version: VERSION,
            },
        )
        .await
        .unwrap();
        write_frame(&mut bytes, &Request::Shutdown { request_id: 2 })
            .await
            .unwrap();
        let (mut writer, mut reader) = tokio::io::duplex(1);
        let sender = tokio::spawn(async move {
            for byte in bytes {
                writer.write_all(&[byte]).await.unwrap();
            }
        });
        assert!(matches!(
            read_frame::<_, Request>(&mut reader).await.unwrap(),
            Some(Request::Hello {
                request_id: 1,
                version: VERSION
            })
        ));
        assert!(matches!(
            read_frame::<_, Request>(&mut reader).await.unwrap(),
            Some(Request::Shutdown { request_id: 2 })
        ));
        assert!(
            read_frame::<_, Request>(&mut reader)
                .await
                .unwrap()
                .is_none()
        );
        sender.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_invalid_and_truncated_frames() {
        for bytes in [
            0u32.to_be_bytes().to_vec(),
            ((MAX_FRAME_SIZE + 1) as u32).to_be_bytes().to_vec(),
            vec![0, 0],
            vec![0, 0, 0, 2, 0x80],
        ] {
            assert!(
                read_frame::<_, Request>(&mut bytes.as_slice())
                    .await
                    .is_err()
            );
        }
    }

    async fn round_trip<I: Serialize, O: DeserializeOwned>(message: &I) -> O {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, message).await.unwrap();
        read_frame(&mut bytes.as_slice()).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn resume_messages_preserve_search_and_selection() {
        let state = ResumeState {
            source: Source::Grep {
                root: "/repo".into(),
                options: FileOptions {
                    hidden: Some(true),
                    ..Default::default()
                },
            },
            query: "needle".into(),
            options: SearchOptions {
                limit: Some(12),
                ..Default::default()
            },
            selected: Some(ResumeSelection {
                value: "/repo/a.txt".into(),
                line: Some(2),
                column: Some(4),
            }),
            preview: Some(false),
        };
        let Request::SaveResume { request_id, state } = round_trip(&Request::SaveResume {
            request_id: 5,
            state,
        })
        .await
        else {
            panic!("expected save_resume");
        };
        assert_eq!(request_id, 5);
        #[derive(Deserialize)]
        struct Reply {
            r#type: String,
            request_id: u64,
            state: Option<ResumeState>,
        }
        let reply: Reply = round_trip(&Event::Resume {
            request_id: 6,
            state: Some(state),
        })
        .await;
        assert_eq!(reply.r#type, "resume");
        assert_eq!(reply.request_id, 6);
        let state = reply.state.unwrap();
        assert_eq!(state.query, "needle");
        assert_eq!(state.options.limit, Some(12));
        assert_eq!(state.preview, Some(false));
        assert_eq!(state.selected.unwrap().column, Some(4));
        assert!(matches!(
            state.source,
            Source::Grep { root, options } if root == "/repo" && options.hidden == Some(true)
        ));
    }

    #[tokio::test]
    async fn grep_open_defaults_its_options() {
        #[derive(Serialize)]
        struct Bare {
            r#type: &'static str,
            request_id: u64,
            session_id: u64,
            revision: u64,
            query: &'static str,
            source: BareSource,
        }
        #[derive(Serialize)]
        struct BareSource {
            r#type: &'static str,
            root: &'static str,
        }
        let Request::Open {
            source, options, ..
        } = round_trip(&Bare {
            r#type: "open",
            request_id: 1,
            session_id: 2,
            revision: 0,
            query: "needle",
            source: BareSource {
                r#type: "grep",
                root: "C:\\src\\repo",
            },
        })
        .await
        else {
            panic!("expected open");
        };
        let Source::Grep {
            root,
            options: files,
        } = source
        else {
            panic!("expected a grep source");
        };
        assert_eq!(root, "C:\\src\\repo");
        assert!(files.hidden.is_none() && files.respect_ignore.is_none());
        assert!(options.limit.is_none());

        let Source::Grep { options: files, .. } = round_trip(&Source::Grep {
            root: "/repo".into(),
            options: FileOptions {
                hidden: Some(true),
                respect_ignore: Some(false),
                ..Default::default()
            },
        })
        .await
        else {
            panic!("expected a grep source");
        };
        assert_eq!(files.hidden, Some(true));
        assert_eq!(files.respect_ignore, Some(false));
    }

    #[tokio::test]
    async fn optional_sources_round_trip_in_v2() {
        #[derive(Deserialize)]
        struct Hello {
            version: u32,
            git_files: bool,
            capabilities: Vec<String>,
        }
        let hello: Hello = round_trip(&Event::Hello {
            request_id: 1,
            version: VERSION,
            resume: false,
            git_files: true,
            capabilities: &[NAMED_SOURCES_CAPABILITY],
        })
        .await;
        assert_eq!(hello.version, 2);
        assert!(hello.git_files);
        assert_eq!(hello.capabilities, ["named_sources"]);

        let cwd = "C:\\src\\repo\\nested";
        let wire: HashMap<String, String> =
            round_trip(&Source::GitFiles { root: cwd.into() }).await;
        assert_eq!(wire["type"], "git_files");
        let source = round_trip(&wire).await;
        assert!(matches!(source, Source::GitFiles { root } if root == cwd));

        let wire: HashMap<String, String> = round_trip(&Source::Named {
            name: "recent".into(),
            root: cwd.into(),
        })
        .await;
        assert_eq!(wire["type"], "named");
        let source = round_trip(&wire).await;
        assert!(matches!(source, Source::Named { name, root } if name == "recent" && root == cwd));
    }

    #[tokio::test]
    async fn preview_request_round_trips_with_optional_window() {
        let Request::Preview {
            request_id,
            session_id,
            path,
            line,
            before,
            after,
        } = round_trip(&Request::Preview {
            request_id: 7,
            session_id: 3,
            path: "C:\\repo\\src\\main.rs".into(),
            line: Some(42),
            before: None,
            after: Some(5),
        })
        .await
        else {
            panic!("expected preview");
        };
        assert_eq!((request_id, session_id, line), (7, 3, Some(42)));
        assert_eq!(path, "C:\\repo\\src\\main.rs".into());
        assert_eq!((before, after), (None, Some(5)));

        // Optional keys may be omitted entirely by the client.
        #[derive(Serialize)]
        struct Bare {
            r#type: &'static str,
            request_id: u64,
            session_id: u64,
            path: &'static str,
        }
        let Request::Preview {
            line,
            before,
            after,
            ..
        } = round_trip(&Bare {
            r#type: "preview",
            request_id: 1,
            session_id: 1,
            path: "a.txt",
        })
        .await
        else {
            panic!("expected preview");
        };
        assert_eq!((line, before, after), (None, None, None));
    }

    #[tokio::test]
    async fn rejects_preview_without_a_path() {
        #[derive(Serialize)]
        struct Bad {
            r#type: &'static str,
            request_id: u64,
            session_id: u64,
        }
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &Bad {
                r#type: "preview",
                request_id: 1,
                session_id: 1,
            },
        )
        .await
        .unwrap();
        assert!(
            read_frame::<_, Request>(&mut bytes.as_slice())
                .await
                .is_err()
        );
    }

    fn candidate(id: u64, location: Option<Location>) -> SearchMatch {
        SearchMatch {
            candidate: Arc::new(Candidate {
                id,
                text: "a.rs:3: hit".into(),
                value: b"/r/a.rs".to_vec(),
                file_target: false,
                size: None,
                modified: None,
                location,
            }),
            label: None,
            label_styles: None,
            score: 0,
            kind: MatchKind::Regex,
            ranges: vec![(8, 11)],
        }
    }

    #[tokio::test]
    async fn snapshot_matches_carry_explicit_location_and_file_actions() {
        let mut grep = candidate(1, Some(Location { line: 3, column: 5 }));
        grep.label = Some(Arc::new("→ hit".into()));
        grep.label_styles = Some(Arc::new(vec![
            LabelSpan {
                start: 0,
                end: 3,
                style: LabelStyle::Accent,
            },
            LabelSpan {
                start: 4,
                end: 7,
                style: LabelStyle::Muted,
            },
        ]));
        grep.ranges = vec![(4, 7)];
        let mut file = candidate(3, None);
        Arc::get_mut(&mut file.candidate).unwrap().file_target = true;
        file.label = Some(Arc::new("named label".into()));
        let snapshot = Snapshot {
            revision: 1,
            history_revision: 0,
            query: "hit".into(),
            discovering: false,
            matching: false,
            candidates: 3,
            matched: 3,
            results: vec![grep, candidate(2, None), file],
            error: None,
            warning: None,
        };
        let mut bytes = Vec::new();
        write_snapshot(&mut bytes, 1, 1, &snapshot).await.unwrap();
        #[derive(Deserialize)]
        struct Wire {
            snapshot: WireSnapshot,
        }
        #[derive(Deserialize)]
        struct WireSnapshot {
            results: Vec<WireMatch>,
        }
        #[derive(Deserialize)]
        struct WireMatch {
            text: String,
            path: Option<String>,
            ranges: Vec<(usize, usize)>,
            styles: Option<Vec<WireStyle>>,
            #[serde(flatten)]
            fields: HashMap<String, serde::de::IgnoredAny>,
        }
        #[derive(Debug, Deserialize, PartialEq)]
        struct WireStyle {
            start: usize,
            end: usize,
            style: String,
        }
        let wire: Wire = read_frame(&mut bytes.as_slice()).await.unwrap().unwrap();
        let grep = &wire.snapshot.results[0];
        assert_eq!(grep.text, "→ hit");
        assert_eq!(grep.ranges, [(4, 7)]);
        assert_eq!(
            grep.styles.as_deref().unwrap(),
            [
                WireStyle {
                    start: 0,
                    end: 3,
                    style: "accent".into(),
                },
                WireStyle {
                    start: 4,
                    end: 7,
                    style: "muted".into(),
                },
            ],
        );
        assert!(grep.fields.contains_key("line"));
        assert!(grep.fields.contains_key("column"));
        assert!(!grep.fields.contains_key("label"));
        assert!(grep.path.is_none());
        let item = &wire.snapshot.results[1];
        assert_eq!(item.text, "a.rs:3: hit");
        assert!(item.styles.is_none());
        assert!(!item.fields.contains_key("line"));
        assert!(!item.fields.contains_key("column"));
        assert!(item.path.is_none());
        let file = &wire.snapshot.results[2];
        assert_eq!(file.text, "named label");
        assert_eq!(file.path.as_deref(), Some("/r/a.rs"));
        assert!(!file.fields.contains_key("line"));
    }

    #[test]
    fn styled_label_fits_at_the_frame_boundary_and_falls_back_one_byte_below_it() {
        let mut first = candidate(1, None);
        first.label_styles = Some(Arc::new(vec![LabelSpan {
            start: 0,
            end: 3,
            style: LabelStyle::Accent,
        }]));
        let mut snapshot = Snapshot {
            revision: 1,
            history_revision: 0,
            query: "hit".into(),
            discovering: false,
            matching: false,
            candidates: 2,
            matched: 2,
            results: vec![first, candidate(2, None)],
            error: None,
            warning: None,
        };
        for (label, ranges) in [
            (Some(Arc::new("→ a.rs:3: hit".into())), vec![(12, 15)]),
            (None, vec![(8, 11)]),
        ] {
            let has_label = label.is_some();
            snapshot.results[0].label = label;
            snapshot.results[0].ranges = ranges;
            let event = |limit| Event::Snapshot {
                session_id: 1,
                revision: 1,
                snapshot: SnapshotData::bounded(&snapshot, 1, 1, limit).unwrap(),
            };
            let exact = rmp_serde::to_vec_named(&event(MAX_FRAME_SIZE))
                .unwrap()
                .len();
            assert_eq!(rmp_serde::to_vec_named(&event(exact)).unwrap().len(), exact);

            let bounded = event(exact - 1);
            assert!(rmp_serde::to_vec_named(&bounded).unwrap().len() < exact);
            let Event::Snapshot { snapshot, .. } = bounded else {
                unreachable!();
            };
            let [first, second] = snapshot.results.as_slice() else {
                panic!("style metadata should not displace a ranked result");
            };
            assert_eq!((first.id, second.id), (1, 2));
            assert_eq!(first.text, "a.rs:3: hit");
            assert!(first.styles.is_empty());
            assert_eq!(first.ranges, if has_label { &[][..] } else { &[(8, 11)] });
        }
    }

    #[tokio::test]
    async fn expanded_configured_label_falls_back_without_hiding_results() {
        #[derive(Deserialize)]
        struct Wire {
            snapshot: WireSnapshot,
        }
        #[derive(Deserialize)]
        struct WireSnapshot {
            results: Vec<WireMatch>,
        }
        #[derive(Deserialize)]
        struct WireMatch {
            id: u64,
            text: String,
            value: String,
            ranges: Vec<(usize, usize)>,
        }
        for label_len in [MAX_FRAME_SIZE, MAX_FRAME_SIZE - 1024] {
            let mut first = candidate(1, None);
            first.label = Some(Arc::new("x".repeat(label_len)));
            first.ranges = vec![(0, 1)];
            let mut second = candidate(2, None);
            let second_value = "b".repeat(2048);
            Arc::get_mut(&mut second.candidate).unwrap().value = second_value.as_bytes().to_vec();
            second.label = Some(Arc::new("› a.rs:3: hit".into()));
            second.ranges = vec![(12, 15)];
            let snapshot = Snapshot {
                revision: 1,
                history_revision: 0,
                query: "x".into(),
                discovering: false,
                matching: false,
                candidates: 2,
                matched: 2,
                results: vec![first, second],
                error: None,
                warning: None,
            };
            let mut bytes = Vec::new();
            write_snapshot(&mut bytes, 1, 1, &snapshot).await.unwrap();

            let wire: Wire = read_frame(&mut bytes.as_slice()).await.unwrap().unwrap();
            let [first, second] = wire.snapshot.results.as_slice() else {
                panic!("expected both ranked results with a {label_len}-byte label");
            };
            assert_eq!((first.id, second.id), (1, 2));
            assert_eq!(first.text, "a.rs:3: hit");
            assert_eq!(first.value, "/r/a.rs");
            assert!(first.ranges.is_empty());
            assert_eq!(second.text, "› a.rs:3: hit");
            assert_eq!(second.value, second_value);
            assert_eq!(second.ranges, [(12, 15)]);
        }
    }

    #[tokio::test]
    async fn snapshot_keeps_all_140000_short_items_that_fit() {
        let count = 140_000;
        let snapshot = Snapshot {
            revision: 1,
            history_revision: 0,
            query: String::new(),
            discovering: false,
            matching: false,
            candidates: count,
            matched: count,
            results: (0..count)
                .map(|id| {
                    let text = id.to_string();
                    SearchMatch {
                        candidate: Arc::new(Candidate {
                            id: id as u64,
                            value: text.as_bytes().to_vec(),
                            text,
                            file_target: false,
                            size: None,
                            modified: None,
                            location: None,
                        }),
                        label: None,
                        label_styles: None,
                        score: 0,
                        kind: MatchKind::All,
                        ranges: Vec::new(),
                    }
                })
                .collect(),
            error: None,
            warning: None,
        };
        let mut bytes = Vec::new();
        write_snapshot(&mut bytes, 1, 1, &snapshot).await.unwrap();

        #[derive(Deserialize)]
        struct Wire {
            snapshot: WireSnapshot,
        }
        #[derive(Deserialize)]
        struct WireSnapshot {
            matched: usize,
            results: Vec<WireMatch>,
        }
        #[derive(Deserialize)]
        struct WireMatch {
            value: String,
        }
        let wire: Wire = read_frame(&mut bytes.as_slice()).await.unwrap().unwrap();
        assert_eq!(wire.snapshot.matched, count);
        assert_eq!(wire.snapshot.results.len(), count);
        assert_eq!(wire.snapshot.results.last().unwrap().value, "139999");
    }

    #[tokio::test]
    async fn oversized_snapshot_keeps_ranked_prefix_and_full_match_count() {
        let mut first = candidate(93, None);
        first.ranges = vec![(8, 11)];
        let mut oversized = candidate(71, None);
        // The text fits on its own; the densely highlighted result does not.
        let repeats = MAX_FRAME_SIZE / 10;
        Arc::get_mut(&mut oversized.candidate).unwrap().text = "a ".repeat(repeats);
        oversized.ranges = (0..repeats).map(|i| (i * 2, i * 2 + 1)).collect();
        let snapshot = Snapshot {
            revision: 1,
            history_revision: 0,
            query: "a".into(),
            discovering: false,
            matching: false,
            candidates: 500_000,
            matched: 100_000,
            results: vec![first, candidate(17, None), oversized, candidate(4, None)],
            error: None,
            warning: None,
        };
        let mut bytes = Vec::new();
        write_snapshot(&mut bytes, u64::MAX, u64::MAX, &snapshot)
            .await
            .unwrap();
        assert!(bytes.len() <= MAX_FRAME_SIZE + 4);

        #[derive(Deserialize)]
        struct Wire {
            snapshot: WireSnapshot,
        }
        #[derive(Deserialize)]
        struct WireSnapshot {
            matched: usize,
            results: Vec<WireMatch>,
        }
        #[derive(Deserialize)]
        struct WireMatch {
            id: u64,
            ranges: Vec<(usize, usize)>,
        }
        let wire: Wire = read_frame(&mut bytes.as_slice()).await.unwrap().unwrap();
        assert_eq!(wire.snapshot.matched, snapshot.matched);
        let [first, second] = wire.snapshot.results.as_slice() else {
            panic!("expected exactly the two highest-ranked results");
        };
        assert_eq!((first.id, second.id), (93, 17));
        assert_eq!(first.ranges, [(8, 11)]);
    }

    #[tokio::test]
    async fn preview_event_serializes_every_field() {
        let preview = Preview {
            path: "C:\\repo\\a.rs".into(),
            start_line: 8,
            lines: vec!["one".into(), "two".into()],
            focus: Some(9),
            truncated: true,
            binary: false,
            error: None,
        };
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &Event::Preview {
                request_id: 4,
                session_id: 2,
                preview: &preview,
            },
        )
        .await
        .unwrap();
        #[derive(Deserialize)]
        struct Wire {
            r#type: String,
            request_id: u64,
            session_id: u64,
            preview: WirePreview,
        }
        #[derive(Deserialize)]
        struct WirePreview {
            path: String,
            start_line: u32,
            lines: Vec<String>,
            focus: Option<u32>,
            truncated: bool,
            binary: bool,
            error: Option<String>,
        }
        let wire: Wire = read_frame(&mut bytes.as_slice()).await.unwrap().unwrap();
        assert_eq!(wire.r#type, "preview");
        assert_eq!((wire.request_id, wire.session_id), (4, 2));
        assert_eq!(wire.preview.path, preview.path);
        assert_eq!(wire.preview.start_line, 8);
        assert_eq!(wire.preview.lines, preview.lines);
        assert_eq!(wire.preview.focus, Some(9));
        assert!(wire.preview.truncated && !wire.preview.binary);
        assert!(wire.preview.error.is_none());
    }
}
