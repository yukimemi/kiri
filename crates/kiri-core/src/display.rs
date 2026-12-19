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
