//! Stable, source-neutral facts supplied to Queue by the availability owner.

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CompletionRequirement {
    pub after_completion: i64,
    pub required: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct QueueAvailability {
    pub card: String,
    pub version: String,
    pub generation: i64,
    /// None authoritatively removes any spaced selection requirement.
    pub completion_requirement: Option<CompletionRequirement>,
}
