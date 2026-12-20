mod display;
mod grep;
mod matcher;
mod preview;
mod provider;
mod session;
mod sorter;

use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};

pub use grep::{GrepOptions, GrepSession};
pub use matcher::{CaseSensitivity, MatcherMode};
pub use preview::{Preview, PreviewOptions, preview, preview_blocking};
pub use provider::{FilesOptions, ProviderEvent, spawn_files};
pub use session::{Session, SessionOptions};
pub use sorter::SortOrder;

#[derive(Debug, Clone)]
pub struct CandidateInput {
    pub text: String,
    pub value: Vec<u8>,
    /// The action value is an absolute file path from a configured source.
    pub file_target: bool,
    pub size: Option<u64>,
    pub modified: Option<i64>,
}

impl CandidateInput {
    pub fn new(text: impl Into<String>, value: Vec<u8>) -> Self {
        Self {
            text: text.into(),
            value,
            file_target: false,
            size: None,
            modified: None,
        }
    }
}

/// A position inside a candidate's file (1-based line, 1-based byte column).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Location {
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Serialize)]
pub struct Candidate {
    pub id: u64,
    pub text: String,
    pub value: Vec<u8>,
    /// The action value is an absolute file path from a configured source.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub file_target: bool,
    pub size: Option<u64>,
    pub modified: Option<i64>,
    /// Set by providers whose candidates point into a file (live grep).
    pub location: Option<Location>,
}

impl Candidate {
    fn from_input(id: u64, input: CandidateInput) -> Self {
        Self {
            id,
            text: input.text,
            value: input.value,
            file_target: input.file_target,
            size: input.size,
            modified: input.modified,
            location: None,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    #[default]
    All,
    Fuzzy,
    Exact,
    Migemo,
    Regex,
    Combined,
}

/// A presentation label with optional styles on half-open UTF-8 byte ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledLabel {
    pub text: String,
    pub styles: Vec<LabelSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelSpan {
    /// Start and end are byte offsets into the display text.
    pub start: usize,
    pub end: usize,
    pub style: LabelStyle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelStyle {
    Accent,
    Muted,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchMatch {
    pub candidate: Arc<Candidate>,
    /// Optional presentation text; the candidate keeps its original text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<Arc<String>>,
    /// Styles for the display text, independent of whether `label` is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_styles: Option<Arc<Vec<LabelSpan>>>,
    pub score: u32,
    pub kind: MatchKind,
    /// Half-open UTF-8 byte ranges into [`Self::display_text`].
    pub ranges: Vec<(usize, usize)>,
}

impl SearchMatch {
    pub fn display_text(&self) -> &str {
        self.label
            .as_deref()
            .map_or(self.candidate.text.as_str(), String::as_str)
    }

    /// Styles at sorted, nonoverlapping UTF-8 byte ranges in [`Self::display_text`].
    pub fn display_styles(&self) -> &[LabelSpan] {
        self.label_styles.as_deref().map_or(&[], Vec::as_slice)
    }
}

#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub revision: u64,
    pub history_revision: u64,
    pub query: String,
    pub discovering: bool,
    pub matching: bool,
    pub candidates: usize,
    pub matched: usize,
    pub results: Vec<SearchMatch>,
    /// The query or provider failed; the results may be missing or incomplete.
    pub error: Option<String>,
    /// A result could not be formatted and uses its original label instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct HistoryStats {
    pub last_selected: i64,
    pub frequency: u64,
    pub frecency: f64,
}

pub type HistoryMap = HashMap<Vec<u8>, HistoryStats>;
