//! Restart recovery: settle every unfinished operation against the
//! authoritative remote before anything is sent again.

use continuum_git::{ObjectReader, read_commit};
use continuum_journal::Journal;

use crate::{
    PromotionError,
    model::{Observed, Operation, OperationId, Phase},
    promotions::{Promotions, observe, outcome},
    remote::{Remote, RemoteError},
};

/// What recovery found for one unfinished operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovered {
    pub id: OperationId,
    /// The phase the journal held before recovery looked at the remote.
    pub was: Phase,
    pub disposition: Disposition,
}

/// What to do next with a recovered operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// Final and recorded: `Confirmed`, or `Diverged` (halt and replan; the
    /// external change is left as it is).
    Settled(Phase),
    /// The remote holds the expected base and the candidate is present locally.
    /// Re-authorize the intent's request and [`Promotions::promote`] again: the
    /// retry is itself a compare-and-swap, so it cannot apply twice.
    Resume { attempts: u32 },
    /// Nothing can safely happen without a person, or a later run for
    /// [`Blocker::Unreadable`]. Nothing was sent.
    Blocked(Blocker),
}

/// Why a recovered operation cannot resume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blocker {
    /// The remote could not be read; the phase is unchanged. Run recovery again,
    /// and escalate if it persists.
    Unreadable(RemoteError),
    /// The retry policy allows no further attempt: cancel or replan.
    RetryLimit { attempts: u32 },
    /// The candidate commit cannot be read from the local repository, so it
    /// cannot be sent again.
    MissingCandidate(String),
}

impl Promotions {
    /// Rebuild from the journal, then settle every unfinished operation of the
    /// remote's repository from one read of its ref each. Operations of other
    /// repositories are left out of the result.
    ///
    /// An attempt in flight (`Attempted`, `OutcomeUnknown`) is recorded as
    /// confirmed, diverged or retry eligible, exactly as
    /// [`Promotions::reconcile`] does. A settled operation (`Prepared`,
    /// `RetryEligible`) is recorded as confirmed or diverged when the ref left
    /// the expected base, and is otherwise unchanged. Recovery only reads the
    /// remote: it never sends an update, never retries and never rolls back an
    /// external change. Check [`Promotions::rejected`] for events replay refused.
    pub fn recover(
        &mut self,
        journal: &mut Journal,
        remote: &mut dyn Remote,
        objects: &mut dyn ObjectReader,
    ) -> Result<Vec<Recovered>, PromotionError> {
        self.sync(journal)?;
        let ids: Vec<OperationId> = self
            .pending()
            .filter(|op| &op.intent.target.repository == remote.repository())
            .map(|op| op.id)
            .collect();
        ids.iter()
            .map(|id| self.recover_one(journal, remote, objects, id))
            .collect()
    }

    fn recover_one(
        &mut self,
        journal: &mut Journal,
        remote: &mut dyn Remote,
        objects: &mut dyn ObjectReader,
        id: &OperationId,
    ) -> Result<Recovered, PromotionError> {
        let op = self.current(journal, id)?;
        let recovered = |disposition| Recovered {
            id: *id,
            was: op.phase.clone(),
            disposition,
        };
        let seen = match observe(remote, &op.intent) {
            Ok(seen) => seen,
            Err(e) => return Ok(recovered(Disposition::Blocked(Blocker::Unreadable(e)))),
        };
        let settled = matches!(op.phase, Phase::Prepared | Phase::RetryEligible { .. });
        let phase = match seen {
            Observed::Base if settled => op.phase.clone(),
            seen => self.finish(journal, id, outcome(seen))?,
        };
        let disposition = match phase {
            Phase::Prepared | Phase::RetryEligible { .. } => self.resumable(&op, objects),
            phase => Disposition::Settled(phase),
        };
        Ok(recovered(disposition))
    }

    /// Whether another attempt is allowed and could be sent.
    fn resumable(&self, op: &Operation, objects: &mut dyn ObjectReader) -> Disposition {
        if op.attempts >= self.retry.max_attempts.get() {
            return Disposition::Blocked(Blocker::RetryLimit {
                attempts: op.attempts,
            });
        }
        match read_commit(objects, &op.intent.target.candidate) {
            Ok(_) => Disposition::Resume {
                attempts: op.attempts,
            },
            Err(e) => Disposition::Blocked(Blocker::MissingCandidate(e.to_string())),
        }
    }
}
