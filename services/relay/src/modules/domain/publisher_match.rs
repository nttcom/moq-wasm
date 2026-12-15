/// How a publisher matched the requested track (draft-18 §9.5, draft-14
/// §8.4): its exact namespace or track, or a leading-field prefix of its
/// namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PublisherMatch {
    Exact,
    Prefix,
}
