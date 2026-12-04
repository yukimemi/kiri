use crate::{Candidate, HistoryStats, matcher::MatchInfo};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{cmp::Ordering, collections::BinaryHeap, fmt, str::FromStr, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Score,
    Recency,
    Frequency,
    Frecency,
    Alphabetical,
    Path,
    Length,
    Depth,
    Modified,
    Size,
    Index,
    Weighted,
}

impl Key {
    fn name(self) -> &'static str {
        match self {
            Self::Score => "score",
            Self::Recency => "recency",
            Self::Frequency => "frequency",
            Self::Frecency => "frecency",
            Self::Alphabetical => "alphabetical",
            Self::Path => "path",
            Self::Length => "length",
            Self::Depth => "depth",
            Self::Modified => "modified",
            Self::Size => "size",
            Self::Index => "index",
            Self::Weighted => "weighted",
        }
    }
    fn descending(self) -> bool {
        matches!(
            self,
            Self::Score
                | Self::Recency
                | Self::Frequency
                | Self::Frecency
                | Self::Modified
                | Self::Weighted
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortOrder(Arc<[(Key, bool)]>);

impl SortOrder {
    pub fn needs_metadata(&self) -> bool {
        self.0
            .iter()
            .any(|(key, _)| matches!(key, Key::Modified | Key::Size))
    }
}

impl Default for SortOrder {
    fn default() -> Self {
        "score:desc, frecency:desc, alphabetical:asc"
            .parse()
            .expect("valid default sort")
    }
}

impl FromStr for SortOrder {
    type Err = String;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let keys = input
            .split(',')
            .map(|part| {
                let (name, direction) = part
                    .trim()
                    .split_once(':')
                    .map_or((part.trim(), None), |(k, d)| (k.trim(), Some(d.trim())));
                let key = match name {
                    "score" => Key::Score,
                    "recency" => Key::Recency,
                    "frequency" => Key::Frequency,
                    "frecency" => Key::Frecency,
                    "alphabetical" => Key::Alphabetical,
                    "path" => Key::Path,
                    "length" => Key::Length,
                    "depth" => Key::Depth,
                    "modified" => Key::Modified,
                    "size" => Key::Size,
                    "index" => Key::Index,
                    "weighted" => Key::Weighted,
                    _ => return Err(format!("unknown sort key {name:?}")),
                };
                let desc = match direction {
                    None => key.descending(),
                    Some("desc") => true,
                    Some("asc") => false,
                    Some(other) => return Err(format!("invalid sort direction {other:?}")),
                };
                Ok((key, desc))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self(keys.into()))
    }
}

impl fmt::Display for SortOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, (key, desc)) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{}:{}", key.name(), if *desc { "desc" } else { "asc" })?;
        }
        Ok(())
    }
}

impl Serialize for SortOrder {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for SortOrder {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

pub(crate) struct Ranked {
    pub candidate: Arc<Candidate>,
    pub info: MatchInfo,
    history: Option<HistoryStats>,
    order: SortOrder,
    history_weight: f64,
}

fn direction(order: Ordering, descending: bool) -> Ordering {
    if descending { order.reverse() } else { order }
}
fn optional<T>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    compare: impl FnOnce(T, T) -> Ordering,
) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => direction(compare(a, b), descending),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

impl Ranked {
    fn weighted(&self) -> f64 {
        let score = self.info.score as f64;
        let scale = if self.info.priority > 1 {
            1000.0
        } else {
            100.0
        };
        let quality = (f64::from(self.info.priority) + score / (score + scale)) / 4.0;
        let history = self.history.map_or(0.0, |h| h.frecency.max(0.0));
        quality * (1.0 - self.history_weight) + (history / (history + 1.0)) * self.history_weight
    }
}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        let a = &self.candidate;
        let b = &other.candidate;
        for (key, desc) in self.order.0.iter().copied() {
            let ord = match key {
                Key::Recency => optional(
                    self.history.map(|h| h.last_selected),
                    other.history.map(|h| h.last_selected),
                    desc,
                    |a, b| a.cmp(&b),
                ),
                Key::Frequency => optional(
                    self.history.map(|h| h.frequency),
                    other.history.map(|h| h.frequency),
                    desc,
                    |a, b| a.cmp(&b),
                ),
                Key::Frecency => optional(
                    self.history.map(|h| h.frecency),
                    other.history.map(|h| h.frecency),
                    desc,
                    |a, b| a.total_cmp(&b),
                ),
                Key::Modified => optional(a.modified, b.modified, desc, |a, b| a.cmp(&b)),
                Key::Size => optional(a.size, b.size, desc, |a, b| a.cmp(&b)),
                Key::Score => direction(
                    (self.info.priority, self.info.score)
                        .cmp(&(other.info.priority, other.info.score)),
                    desc,
                ),
                Key::Alphabetical => direction(a.text.cmp(&b.text), desc),
                Key::Path => direction(a.value.cmp(&b.value), desc),
                Key::Length => direction(a.text.chars().count().cmp(&b.text.chars().count()), desc),
                Key::Depth => direction(depth(&a.text).cmp(&depth(&b.text)), desc),
                Key::Index => direction(a.id.cmp(&b.id), desc),
                Key::Weighted => direction(self.weighted().total_cmp(&other.weighted()), desc),
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        a.id.cmp(&b.id)
    }
}
fn depth(text: &str) -> usize {
    text.bytes().filter(|b| matches!(b, b'/' | b'\\')).count()
}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Ranked {}

pub(crate) struct TopResults {
    entries: BinaryHeap<Ranked>,
    limit: Option<usize>,
    order: SortOrder,
    history_weight: f64,
}

impl TopResults {
    pub fn new(limit: Option<usize>, order: SortOrder, history_weight: f64) -> Self {
        Self {
            entries: BinaryHeap::new(),
            limit,
            order,
            history_weight,
        }
    }
    pub fn insert(
        &mut self,
        candidate: &Arc<Candidate>,
        info: MatchInfo,
        history: Option<HistoryStats>,
    ) {
        if self.limit == Some(0) {
            return;
        }
        let item = Ranked {
            candidate: candidate.clone(),
            info,
            history,
            order: self.order.clone(),
            history_weight: self.history_weight,
        };
        if self.limit.is_none_or(|limit| self.entries.len() < limit) {
            self.entries.push(item);
        } else if let Some(mut worst) = self.entries.peek_mut()
            && item < *worst
        {
            *worst = item;
        }
    }
    pub fn sorted(&self) -> Vec<&Ranked> {
        let mut entries: Vec<_> = self.entries.iter().collect();
        entries.sort_unstable();
        entries
    }
}
