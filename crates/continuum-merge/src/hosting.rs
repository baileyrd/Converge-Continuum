//! The port to the hosting provider: pull requests, checks, reviews, the
//! branch, and the provider's own merge.
//!
//! The provider's native merge is the only write. It runs the provider's
//! protections (branch protection, rulesets, code owners) at the moment of
//! the merge, which a direct ref update could bypass.

use continuum_kernel::GitObjectId;
use continuum_ports::RepositoryId;
use continuum_promotion::Cas;
use std::fmt;

use crate::model::{CheckRun, Pull, PullNumber, Review};

/// A provider read failed. Reads have no side effects, so nothing is
/// ambiguous: retry or give up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostingError(pub String);

impl fmt::Display for HostingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "hosting: {}", self.0)
    }
}

impl std::error::Error for HostingError {}

/// One repository on a hosting provider.
pub trait Hosting {
    /// The repository this adapter serves.
    fn repository(&self) -> &RepositoryId;
    fn pull(&mut self, number: PullNumber) -> Result<Pull, HostingError>;
    /// Every check run reported for exactly `commit`.
    fn checks(&mut self, commit: &GitObjectId) -> Result<Vec<CheckRun>, HostingError>;
    /// Every submitted review of the pull request, in any order.
    fn reviews(&mut self, number: PullNumber) -> Result<Vec<Review>, HostingError>;
    /// The commit `refs/heads/<branch>` holds now, or `None` if it is absent.
    fn branch(&mut self, branch: &str) -> Result<Option<GitObjectId>, HostingError>;
    /// The parents of `commit`, in order.
    fn parents(&mut self, commit: &GitObjectId) -> Result<Vec<GitObjectId>, HostingError>;
    /// Ask the provider to merge the pull request with a merge commit, only if
    /// its head is still exactly `head`. `Updated` means the provider reported
    /// the merge; `Rejected` that it refused (protection, stale head, not
    /// mergeable) and nothing changed; `Unknown` that no answer came back.
    fn merge(&mut self, number: PullNumber, head: &GitObjectId) -> Cas;
}
