#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SourceIdentity {
    pub(super) index: i64,
    pub(super) path: u64,
    pub(super) template: Option<String>,
    pub(super) range: (Option<i64>, Option<i64>),
    pub(super) time: Option<i64>,
}

impl SourceIdentity {
    // A recorder cursor only accepts a backwards sequence reset without a
    // clock. A pending request may still be present after either kind of jump.
    pub(super) fn locate(
        &self,
        entries: impl Iterator<Item = impl std::borrow::Borrow<Self>>,
        hls: bool,
        pending: bool,
    ) -> Option<usize> {
        let mut exact = None;
        let mut candidate = None;
        let mut ambiguous = false;
        for (i, entry) in entries.enumerate() {
            let other = entry.borrow();
            if self.path != other.path
                || self.range != other.range
                || self.template != other.template
                || (self.time.is_some() && other.time.is_some() && self.time != other.time)
            {
                continue;
            }
            if (hls || self.template.is_none()) && self.index == other.index {
                if exact.replace(i).is_some() {
                    return None;
                }
            } else if (!hls || self.time == other.time)
                && candidate.replace((i, other.index)).is_some()
            {
                ambiguous = true;
            }
        }
        exact.or_else(|| {
            let (i, index) = candidate?;
            (!ambiguous && (pending || !hls || index < self.index || self.time.is_some()))
                .then_some(i)
        })
    }
}
