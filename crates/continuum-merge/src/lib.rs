//! The Git review and merge path for Converge Continuum. See `docs/merge-v1.md`.
//!
//! A pull request's exact head is gated ([`assess`]) on fresh required checks
//! from their trusted producers, independent approvals of that head, an
//! unchanged base and the provider's own verdict on its protections. [`Merges`]
//! then prepares the head through the conditional promotion protocol (which
//! authorizes it with `continuum-authority`) and lands it through
//! [`HostedRemote`], whose only update is the provider's native merge with the
//! head pinned, so the provider enforces its protections at the merge. The
//! coordinator job is linked to the operation, and [`Merges::trace`] answers
//! which job's pull request became which merge commit.
#![forbid(unsafe_code)]

mod gate;
mod github;
mod hosting;
mod merge;
mod model;

pub use gate::{Observation, assess};
pub use github::{Fetch, FetchError, GhCli, GitHub};
pub use hosting::{Hosting, HostingError};
pub use merge::{HostedRemote, Landing, Ledger, Merges, Prepared, Trace};
pub use model::{
    Approved, CheckRun, CheckState, Hold, Login, Protection, Pull, PullNumber, PullState,
    RequiredCheck, Review, ReviewState, Rules,
};

use continuum_journal::JournalError;
use continuum_ports::{EvidenceRef, RepositoryId};
use continuum_promotion::{PromotionError, RemoteError};
use sha2::{Digest, Sha256};
use std::fmt;

/// Why a merge command did nothing new. A hold or a failed read records
/// nothing; a promotion error says itself what was recorded.
#[derive(Debug)]
pub enum MergeError {
    /// The gate refused; every reason is listed.
    Held(Vec<Hold>),
    Hosting(HostingError),
    Remote(RemoteError),
    /// The provider or remote serves another repository than the target.
    WrongRepository,
    Promotion(PromotionError),
    Journal(JournalError),
    /// The operation is already linked to another job or pull request.
    LinkConflict,
    /// The operation was not prepared through this path.
    Unlinked,
    /// A stored link could not be read back.
    Corrupt(&'static str),
}

impl fmt::Display for MergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Held(holds) => write!(f, "merge: held: {holds:?}"),
            Self::Hosting(e) => write!(f, "merge: {e}"),
            Self::Remote(e) => write!(f, "merge: {e}"),
            Self::WrongRepository => f.write_str("merge: adapter serves another repository"),
            Self::Promotion(e) => write!(f, "merge: {e}"),
            Self::Journal(e) => write!(f, "merge: {e}"),
            Self::LinkConflict => f.write_str("merge: operation linked to another job or pull"),
            Self::Unlinked => f.write_str("merge: operation has no merge link"),
            Self::Corrupt(what) => write!(f, "merge: corrupt {what}"),
        }
    }
}

impl std::error::Error for MergeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Hosting(e) => Some(e),
            Self::Remote(e) => Some(e),
            Self::Promotion(e) => Some(e),
            Self::Journal(e) => Some(e),
            _ => None,
        }
    }
}

impl From<HostingError> for MergeError {
    fn from(e: HostingError) -> Self {
        Self::Hosting(e)
    }
}

impl From<PromotionError> for MergeError {
    fn from(e: PromotionError) -> Self {
        Self::Promotion(e)
    }
}

impl From<JournalError> for MergeError {
    fn from(e: JournalError) -> Self {
        Self::Journal(e)
    }
}

/// The evidence reference an approver records with its `continuum-authority`
/// approval when its approval is a provider review: SHA-256 over the
/// repository, pull request, review id, reviewer and exact commit.
pub fn review_evidence(
    repository: &RepositoryId,
    pull: PullNumber,
    review: &Review,
) -> EvidenceRef {
    let mut h = Sha256::new();
    h.update(b"converge.continuum/merge-review\0");
    for part in [
        repository.as_str().as_bytes(),
        review.reviewer.as_str().as_bytes(),
    ] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    }
    h.update(pull.0.to_be_bytes());
    h.update(review.id.to_be_bytes());
    h.update([review.commit.format()]);
    h.update(review.commit.as_bytes());
    EvidenceRef(h.finalize().into())
}
