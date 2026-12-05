use crate::MatchKind;
use kiri_migemo::migemo::{
    compact_dictionary::CompactDictionary, query::query as migemo_query,
    regex_generator::RegexOperator,
};
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::{str::FromStr, sync::LazyLock};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatcherMode {
    Fuzzy,
    Exact,
    Migemo,
    Regex,
    #[default]
    FuzzyMigemo,
    ExactMigemo,
}
impl MatcherMode {
    pub(crate) fn includes_migemo(self) -> bool {
        matches!(self, Self::Migemo | Self::FuzzyMigemo | Self::ExactMigemo)
    }
    fn includes_fuzzy(self) -> bool {
        matches!(self, Self::Fuzzy | Self::FuzzyMigemo)
    }
    fn includes_exact(self) -> bool {
        matches!(self, Self::Exact | Self::ExactMigemo)
    }
}
impl FromStr for MatcherMode {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "fuzzy" => Ok(Self::Fuzzy),
            "exact" => Ok(Self::Exact),
            "migemo" => Ok(Self::Migemo),
            "regex" => Ok(Self::Regex),
            "fuzzy_migemo" => Ok(Self::FuzzyMigemo),
            "exact_migemo" => Ok(Self::ExactMigemo),
            _ => Err(format!("unknown matcher {value:?}")),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseSensitivity {
    #[default]
    Smart,
    Ignore,
    Respect,
}
impl FromStr for CaseSensitivity {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "smart" => Ok(Self::Smart),
            "ignore" => Ok(Self::Ignore),
            "respect" => Ok(Self::Respect),
            _ => Err(format!("unknown case sensitivity {value:?}")),
        }
    }
}
impl CaseSensitivity {
    fn insensitive(self, text: &str) -> bool {
        self == Self::Ignore || (self == Self::Smart && !text.chars().any(char::is_uppercase))
    }
    fn nucleo(self) -> CaseMatching {
        match self {
            Self::Smart => CaseMatching::Smart,
            Self::Ignore => CaseMatching::Ignore,
            Self::Respect => CaseMatching::Respect,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MatchInfo {
    pub score: u32,
    pub kind: MatchKind,
    pub priority: u8,
}
impl MatchInfo {
    fn all() -> Self {
        Self {
            score: 0,
            kind: MatchKind::All,
            priority: 0,
        }
    }
    fn new(kind: MatchKind, score: u32) -> Self {
        let priority = match kind {
            MatchKind::All => 0,
            MatchKind::Fuzzy => 1,
            MatchKind::Migemo => 2,
            MatchKind::Exact | MatchKind::Regex => 3,
            MatchKind::Combined => 1,
        };
        Self {
            score,
            kind,
            priority,
        }
    }
    fn rank(self) -> (u8, u32) {
        (self.priority, self.score)
    }
    fn and(self, other: Self) -> Self {
        if self.kind == MatchKind::All {
            return other;
        }
        if other.kind == MatchKind::All {
            return self;
        }
        Self {
            score: self.score.saturating_add(other.score),
            kind: if self.kind == other.kind {
                self.kind
            } else {
                MatchKind::Combined
            },
            priority: self.priority.min(other.priority),
        }
    }
}

#[derive(Clone)]
struct Term {
    text: String,
    literal: bool,
    prefix: bool,
    suffix: bool,
    negated: bool,
}

/// Split on unescaped whitespace, treating a standalone | as OR.
fn parse(query: &str) -> Vec<Vec<Term>> {
    let mut words = Vec::new();
    let mut word = Vec::new();
    let mut chars = query.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(next)
                    if next.is_whitespace()
                        || matches!(next, '\\' | '|' | '!' | '\'' | '^' | '$') =>
                {
                    word.push((next, true))
                }
                Some(next) => {
                    word.push(('\\', false));
                    word.push((next, false));
                }
                None => word.push(('\\', false)),
            }
        } else if c.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push((c, false));
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    let mut groups = vec![Vec::new()];
    for word in words {
        if word.as_slice() == [('|', false)] {
            if !groups.last().unwrap().is_empty() {
                groups.push(Vec::new());
            }
            continue;
        }
        let mut start = 0;
        let mut end = word.len();
        let negated = end > 1 && word[start] == ('!', false);
        if negated {
            start += 1;
        }
        let quote = end > start + 1 && word[start] == ('\'', false);
        if quote {
            start += 1;
        }
        let prefix = end > start + 1 && word[start] == ('^', false);
        if prefix {
            start += 1;
        }
        let suffix = end > start + 1 && word[end - 1] == ('$', false);
        if suffix {
            end -= 1;
        }
        groups.last_mut().unwrap().push(Term {
            text: word[start..end].iter().map(|(c, _)| *c).collect(),
            literal: quote || prefix || suffix,
            prefix,
            suffix,
            negated,
        });
    }
    groups.retain(|group| !group.is_empty());
    groups
}

static DICTIONARY: LazyLock<CompactDictionary> = LazyLock::new(|| {
    CompactDictionary::new(&include_bytes!("../assets/migemo-compact-dict.bin").to_vec())
});

/// Regular expression matching the Migemo expansion of `text` (and `text` itself).
pub(crate) fn migemo_pattern(text: &str) -> String {
    migemo_query(text.to_string(), &DICTIONARY, &RegexOperator::Default)
}

pub(crate) fn requires_migemo(query: &str, mode: MatcherMode) -> bool {
    mode.includes_migemo() && parse(query).iter().flatten().any(|term| !term.literal)
}

fn build_regex(pattern: &str, text: &str, case: CaseSensitivity) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(case.insensitive(text))
        .build()
        .map_err(|error| error.to_string())
}

struct CompiledTerm {
    negated: bool,
    fuzzy: Option<Atom>,
    exact: Option<(MatchKind, Regex)>,
    migemo: Option<Regex>,
}
impl CompiledTerm {
    fn compile(
        term: Term,
        mode: MatcherMode,
        case: CaseSensitivity,
        with_migemo: bool,
    ) -> Result<Self, String> {
        let fuzzy = (!term.literal && mode.includes_fuzzy()).then(|| {
            Atom::new(
                &term.text,
                case.nucleo(),
                Normalization::Smart,
                AtomKind::Fuzzy,
                false,
            )
        });
        let exact = if term.literal || mode.includes_exact() {
            let expression = format!(
                "{}{}{}",
                if term.prefix { "\\A" } else { "" },
                regex::escape(&term.text),
                if term.suffix { "\\z" } else { "" }
            );
            Some((
                MatchKind::Exact,
                build_regex(&expression, &term.text, case)?,
            ))
        } else {
            None
        };
        let migemo = if !term.literal && mode.includes_migemo() && with_migemo {
            let pattern = migemo_query(term.text.clone(), &DICTIONARY, &RegexOperator::Default);
            Some(build_regex(&pattern, &term.text, case)?)
        } else {
            None
        };
        Ok(Self {
            negated: term.negated,
            fuzzy,
            exact,
            migemo,
        })
    }
    fn best(
        &self,
        text: &str,
        haystack: Option<Utf32Str<'_>>,
        matcher: &mut Matcher,
    ) -> Option<MatchInfo> {
        // A literal hit outranks a Migemo hit, which outranks a fuzzy-only hit.
        if let Some((kind, regex)) = &self.exact
            && let Some(hit) = regex.find(text)
        {
            return Some(MatchInfo::new(*kind, regex_score(hit)));
        }
        if let Some(regex) = &self.migemo
            && let Some(hit) = regex.find(text)
        {
            return Some(MatchInfo::new(MatchKind::Migemo, regex_score(hit)));
        }
        self.fuzzy
            .as_ref()
            .and_then(|atom| atom.score(haystack.unwrap(), matcher))
            .map(|score| MatchInfo::new(MatchKind::Fuzzy, score.into()))
    }
    fn ranges(
        &self,
        kind: MatchKind,
        text: &str,
        haystack: Option<Utf32Str<'_>>,
        matcher: &mut Matcher,
        indices: &mut Vec<u32>,
        output: &mut Vec<(usize, usize)>,
    ) {
        if self.negated {
            return;
        }
        match kind {
            MatchKind::Fuzzy => {
                indices.clear();
                if let Some(atom) = &self.fuzzy
                    && atom.indices(haystack.unwrap(), matcher, indices).is_some()
                {
                    indices.sort_unstable();
                    indices.dedup();
                    if text.is_ascii() {
                        output.extend(
                            indices
                                .iter()
                                .map(|&index| (index as usize, index as usize + 1)),
                        );
                    } else {
                        let mut indices = indices.iter().copied().peekable();
                        for (index, (offset, grapheme)) in text.grapheme_indices(true).enumerate() {
                            if indices.peek() == Some(&(index as u32)) {
                                output.push((offset, offset + grapheme.len()));
                                indices.next();
                            }
                            if indices.peek().is_none() {
                                break;
                            }
                        }
                    }
                }
            }
            MatchKind::Migemo => {
                if let Some(hit) = self.migemo.as_ref().and_then(|regex| regex.find(text)) {
                    output.push((hit.start(), hit.end()));
                }
            }
            MatchKind::Exact | MatchKind::Regex => {
                if let Some(hit) = self.exact.as_ref().and_then(|(_, regex)| regex.find(text)) {
                    output.push((hit.start(), hit.end()));
                }
            }
            _ => {}
        }
    }
}
fn regex_score(hit: regex::Match<'_>) -> u32 {
    // Favor earlier matches within a regex-like matcher; avoid comparing raw scores across kinds.
    1000u32.saturating_sub(hit.start().min(1000) as u32)
        + hit.as_str().chars().count().min(1000) as u32
}

pub(crate) struct Prepared {
    groups: Vec<Vec<CompiledTerm>>,
    has_fuzzy: bool,
    pure_migemo_pending: bool,
}
impl Prepared {
    pub fn compile(
        query: &str,
        mode: MatcherMode,
        case: CaseSensitivity,
        with_migemo: bool,
    ) -> Result<Self, String> {
        let groups = if query.is_empty() {
            Vec::new()
        } else if mode == MatcherMode::Regex {
            vec![vec![CompiledTerm {
                negated: false,
                fuzzy: None,
                exact: Some((MatchKind::Regex, build_regex(query, query, case)?)),
                migemo: None,
            }]]
        } else {
            parse(query)
                .into_iter()
                .map(|group| {
                    group
                        .into_iter()
                        .map(|term| CompiledTerm::compile(term, mode, case, with_migemo))
                        .collect()
                })
                .collect::<Result<Vec<Vec<_>>, String>>()?
        };
        let has_fuzzy = groups.iter().flatten().any(|term| term.fuzzy.is_some());
        Ok(Self {
            groups,
            has_fuzzy,
            pure_migemo_pending: !with_migemo
                && mode == MatcherMode::Migemo
                && requires_migemo(query, mode),
        })
    }
    fn best_group(
        &self,
        text: &str,
        haystack: Option<Utf32Str<'_>>,
        matcher: &mut Matcher,
    ) -> Option<(MatchInfo, usize)> {
        if self.pure_migemo_pending {
            return None;
        }
        if self.groups.is_empty() {
            return Some((MatchInfo::all(), 0));
        }
        let mut best: Option<(MatchInfo, usize)> = None;
        for (index, group) in self.groups.iter().enumerate() {
            let mut info = MatchInfo::all();
            let mut matched = true;
            for term in group {
                let hit = term.best(text, haystack, matcher);
                match (term.negated, hit) {
                    (true, Some(_)) | (false, None) => {
                        matched = false;
                        break;
                    }
                    (false, Some(hit)) => info = info.and(hit),
                    (true, None) => {}
                }
            }
            if matched && best.is_none_or(|(old, _)| info.rank() > old.rank()) {
                best = Some((info, index));
            }
        }
        best
    }
}

pub(crate) struct MatcherState {
    matcher: Matcher,
    utf32: Vec<char>,
    indices: Vec<u32>,
}
impl MatcherState {
    pub fn new() -> Self {
        Self {
            matcher: Matcher::new(Config::DEFAULT),
            utf32: Vec::new(),
            indices: Vec::new(),
        }
    }
    pub fn score(&mut self, plan: &Prepared, text: &str) -> Option<MatchInfo> {
        let haystack = plan.has_fuzzy.then(|| Utf32Str::new(text, &mut self.utf32));
        plan.best_group(text, haystack, &mut self.matcher)
            .map(|(info, _)| info)
    }
    pub fn ranges(&mut self, plan: &Prepared, text: &str) -> Vec<(usize, usize)> {
        if plan.groups.is_empty() {
            return Vec::new();
        }
        let haystack = plan.has_fuzzy.then(|| Utf32Str::new(text, &mut self.utf32));
        let Some((_, group)) = plan.best_group(text, haystack, &mut self.matcher) else {
            return Vec::new();
        };
        let mut ranges = Vec::new();
        for term in &plan.groups[group] {
            if !term.negated
                && let Some(info) = term.best(text, haystack, &mut self.matcher)
            {
                term.ranges(
                    info.kind,
                    text,
                    haystack,
                    &mut self.matcher,
                    &mut self.indices,
                    &mut ranges,
                );
            }
        }
        ranges.retain(|(start, end)| start < end);
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        merged
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn syntax_supports_and_or_exclusion_and_escapes() {
        let plan = Prepared::compile(
            "^foo !tmp | 'bar\\ baz$",
            MatcherMode::Fuzzy,
            CaseSensitivity::Smart,
            false,
        )
        .unwrap();
        let mut state = MatcherState::new();
        assert!(state.score(&plan, "foo.rs").is_some());
        assert!(state.score(&plan, "foo.tmp").is_none());
        assert!(state.score(&plan, "prefix bar baz").is_some());
        assert!(state.score(&plan, "prefix bar baz.txt").is_none());
    }
    #[test]
    fn migemo_union_and_utf8_highlight() {
        let plan = Prepared::compile(
            "giji",
            MatcherMode::FuzzyMigemo,
            CaseSensitivity::Smart,
            true,
        )
        .unwrap();
        let mut state = MatcherState::new();
        assert_eq!(
            state.score(&plan, "議事録.md").unwrap().kind,
            MatchKind::Migemo
        );
        let ranges = state.ranges(&plan, "議事録.md");
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].0, 0);
        assert!("議事録.md"[ranges[0].0..ranges[0].1].starts_with("議事"));
        assert_eq!(
            state.score(&plan, "good_item_join_index").unwrap().kind,
            MatchKind::Fuzzy
        );
        assert!(state.score(&plan, "README.md").is_none());
    }
    #[test]
    fn raw_regex_and_smart_case() {
        let plan = Prepared::compile(
            r"^Foo\d+$",
            MatcherMode::Regex,
            CaseSensitivity::Smart,
            false,
        )
        .unwrap();
        let mut state = MatcherState::new();
        assert!(state.score(&plan, "Foo12").is_some());
        assert!(state.score(&plan, "foo12").is_none());
        assert!(Prepared::compile("[", MatcherMode::Regex, CaseSensitivity::Smart, false).is_err());
    }
}
