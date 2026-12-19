//! The port to the authoritative remote: read a branch, and update it only if
//! it still holds the expected revision.

use continuum_authority::Branch;
use continuum_kernel::GitObjectId;
use continuum_ports::RepositoryId;
use std::fmt;

/// What a compare-and-swap ref update reported. Every outcome is explicit,
/// including the one where nobody can say whether the update happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cas {
    /// The remote reported the ref updated from the expected revision.
    Updated,
    /// The remote, or the adapter's precondition check against the remote,
    /// refused the update: the ref was not changed by this request.
    Rejected(String),
    /// Nothing reached the remote: the adapter refused before sending, for
    /// example because the provider cannot guarantee compare-and-swap.
    NotSent(String),
    /// The request may or may not have been applied (timeout, lost response,
    /// unparseable reply). Only a read of the remote can tell.
    Unknown(String),
}

/// A remote read failed. Reads have no side effects, so this is never ambiguous.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteError(pub String);

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "remote: {}", self.0)
    }
}

impl std::error::Error for RemoteError {}

/// One repository's authoritative remote.
///
/// An adapter must implement `compare_and_swap` with the strongest conditional
/// update its provider offers and return [`Cas::NotSent`] where it cannot
/// establish the expected-revision precondition. It never overwrites a ref that
/// does not hold `expected`, and never moves a ref to a non-descendant.
pub trait Remote {
    /// The repository this remote serves.
    fn repository(&self) -> &RepositoryId;
    /// The revision `refs/heads/<branch>` holds now, or `None` if it is absent.
    fn read(&mut self, branch: &Branch) -> Result<Option<GitObjectId>, RemoteError>;
    /// Set `refs/heads/<branch>` to `new` only if it holds `expected`.
    fn compare_and_swap(
        &mut self,
        branch: &Branch,
        expected: &GitObjectId,
        new: &GitObjectId,
    ) -> Cas;
    /// Whether the branch holding `head` means `candidate` landed on `base`.
    /// Asked only when `head` is neither of them. The default, for a remote
    /// that moves the ref to the candidate itself, is no. A provider that lands
    /// through its own merge commit answers yes only for a commit whose parents
    /// are exactly `[base, candidate]`.
    fn lands(
        &mut self,
        _head: &GitObjectId,
        _base: &GitObjectId,
        _candidate: &GitObjectId,
    ) -> Result<bool, RemoteError> {
        Ok(false)
    }
}
