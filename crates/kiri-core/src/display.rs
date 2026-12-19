use crate::{LabelSpan, StyledLabel};
use std::sync::Arc;

impl StyledLabel {
    pub(crate) fn plain(text: String) -> Self {
        Self {
            text,
            styles: Vec::new(),
        }
    }
}

#[derive(Default)]
pub(crate) struct DisplayLabel {
    pub(crate) text: Option<Arc<String>>,
    pub(crate) styles: Option<Arc<Vec<LabelSpan>>>,
}

impl DisplayLabel {
    pub(crate) fn new(label: StyledLabel, original: &str) -> Self {
        let StyledLabel { text, mut styles } = label;
        styles.retain(|span| {
            span.start < span.end
                && text.is_char_boundary(span.start)
                && text.is_char_boundary(span.end)
        });
        styles.sort_unstable_by_key(|span| (span.start, span.end));
        let mut end = 0;
        styles.retain(|span| {
            if span.start < end {
                return false;
            }
            end = span.end;
            true
        });
        Self {
            text: (text != original).then(|| Arc::new(text)),
            styles: (!styles.is_empty()).then(|| Arc::new(styles)),
        }
    }
}

/// Project ranges where either string contains the other in exactly one place.
/// Repeated or rewritten text cannot be highlighted unambiguously.
pub(crate) struct LabelOverlap {
    search_start: usize,
    label_start: usize,
    len: usize,
}

impl LabelOverlap {
    pub(crate) fn new(text: &str, label: &str) -> Option<Self> {
        fn unique_offset(text: &str, fragment: &str) -> Option<usize> {
            let offset = text.find(fragment)?;
            (text.rfind(fragment) == Some(offset)).then_some(offset)
        }

        unique_offset(label, text)
            .map(|label_start| Self {
                search_start: 0,
                label_start,
                len: text.len(),
            })
            .or_else(|| {
                unique_offset(text, label).map(|search_start| Self {
                    search_start,
                    label_start: 0,
                    len: label.len(),
                })
            })
    }

    pub(crate) fn translate_parts(
        original: &str,
        label: &str,
        styles: &[LabelSpan],
        ranges: &[(usize, usize)],
    ) -> Vec<(usize, usize)> {
        let mut projected = Vec::new();
        for span in styles {
            let part = &label[span.start..span.end];
            let fragment = part.trim();
            if fragment.is_empty() {
                continue;
            }
            let Some(search_start) = original.find(fragment) else {
                continue;
            };
            if original.rfind(fragment) != Some(search_start) {
                continue;
            }
            let label_start = span.start + part.len() - part.trim_start().len();
            for &(start, end) in ranges {
                let from = start.max(search_start);
                let to = end.min(search_start + fragment.len());
                if from < to {
                    projected.push((
                        label_start + (from - search_start),
                        label_start + (to - search_start),
                    ));
                }
            }
        }
        projected
    }

    pub(crate) fn translate(&self, ranges: &mut Vec<(usize, usize)>) {
        ranges.retain_mut(|(start, end)| {
            let from = (*start).max(self.search_start);
            let to = (*end).min(self.search_start + self.len);
            if from >= to {
                return false;
            }
            *start = self.label_start + (from - self.search_start);
            *end = self.label_start + (to - self.search_start);
            true
        });
    }
}
