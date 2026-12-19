//! The review and merge path: gate a pull request's exact head on the
//! provider's fresh checks and independent reviews, then land it through the
//! verified conditional promotion protocol, whose only update is the
//! provider's native merge ([`HostedRemote`]), and link the coordinator job
//! to the operation so the merge commit can be traced back to it.

use continuum_authority::{Authority, Branch, GrantId, Permit, Target};
use continuum_coordinator::JobId;
use continuum_git::ObjectReader;
use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion, Journal, NewEvent, StreamId,
};
use continuum_kernel::GitObjectId;
use continuum_ports::{AuthContext, RepositoryId};
use continuum_promotion::{Cas, OperationId, Phase, Preparation, Promotions, Remote, RemoteError};
use continuum_validation::{Artifacts, Evidence, Inputs};

use crate::{
    MergeError,
    gate::{Observation, assess},
    hosting::Hosting,
    model::{Approved, PullNumber, Rules},
};

const LINK_KIND: &str = "merge.link";
const LANDED_KIND: &str = "merge.landed";
const SCHEMA: u16 = 1;

/// The journal and the two projections a merge writes through.
pub struct Ledger<'a> {
    pub journal: &'a mut Journal,
    pub authority: &'a mut Authority,
    pub promotions: &'a mut Promotions,
}

/// One pull request to land: the job that produced it, and everything
/// `Promotions::prepare` needs for its head. `target.candidate` must be the
/// pull request's head.
pub struct Landing<'a, A: Artifacts> {
    pub job: JobId,
    pub pull: PullNumber,
    pub target: Target,
    pub grant: GrantId,
    pub inputs: &'a Inputs,
    pub evidence: Option<&'a Evidence>,
    pub artifacts: &'a A,
}

/// A prepared merge: the promotion operation, its permit, and the approvals
/// the gate counted.
#[derive(Debug)]
pub struct Prepared {
    pub operation: OperationId,
    pub permit: Permit,
    pub approved: Approved,
}

/// From agent job to Git commit: which job's pull request became which
/// operation, and the merge commit that landed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trace {
    pub job: JobId,
    pub pull: PullNumber,
    pub operation: OperationId,
    /// The reviewed head: the merge commit's second parent.
    pub head: GitObjectId,
    pub phase: Phase,
    /// The commit that landed the head (parents: expected base, head). Set
    /// once the landing is confirmed and recorded.
    pub merged: Option<GitObjectId>,
}

/// The merge path under one set of [`Rules`].
#[derive(Clone, Debug)]
pub struct Merges {
    rules: Rules,
}

impl Merges {
    pub fn new(rules: Rules) -> Self {
        Self { rules }
    }

    /// Read the provider for one decision. Nothing is written.
    pub fn observe(
        hosting: &mut dyn Hosting,
        target: &Target,
        pull: PullNumber,
    ) -> Result<Observation, MergeError> {
        if hosting.repository() != &target.repository {
            return Err(MergeError::WrongRepository);
        }
        let pull = hosting.pull(pull)?;
        let checks = hosting.checks(&target.candidate)?;
        let reviews = hosting.reviews(pull.number)?;
        let branch_head = hosting.branch(target.branch.as_str())?;
        Ok(Observation {
            pull,
            checks,
            reviews,
            branch_head,
        })
    }

    /// Gate the pull request, then prepare its head for promotion and link the
    /// job to the operation. A hold or a failed read records nothing; the
    /// authority audits its own decision whenever it is asked.
    pub fn prepare<A: Artifacts>(
        &self,
        ledger: &mut Ledger<'_>,
        auth: &AuthContext,
        hosting: &mut dyn Hosting,
        objects: &mut dyn ObjectReader,
        landing: Landing<'_, A>,
    ) -> Result<Prepared, MergeError> {
        let seen = Self::observe(hosting, &landing.target, landing.pull)?;
        let approved = assess(&self.rules, &landing.target, &seen).map_err(MergeError::Held)?;
        let head = landing.target.candidate.clone();
        let (operation, permit) = ledger.promotions.prepare(
            ledger.journal,
            ledger.authority,
            auth,
            objects,
            Preparation {
                target: landing.target,
                grant: landing.grant,
                inputs: landing.inputs,
                evidence: landing.evidence,
                artifacts: landing.artifacts,
            },
        )?;
        let link = Link {
            job: landing.job,
            pull: landing.pull,
            head,
        };
        write_link(ledger.journal, &operation, &link)?;
        Ok(Prepared {
            operation,
            permit,
            approved,
        })
    }

    /// Re-run the gate on fresh reads, then land the head through the
    /// provider's native merge. A hold sends nothing and leaves the operation
    /// as it was: wait for checks or reviews, or cancel.
    ///
    /// If the branch already holds the landing the gate is skipped, and the
    /// promotion runs over a remote that can never send: it confirms if the
    /// landing is still there, and if the branch went back to the base in
    /// between, the update is refused (`Failed`) unsent.
    pub fn promote(
        &self,
        ledger: &mut Ledger<'_>,
        auth: &AuthContext,
        permit: &Permit,
        hosting: &mut dyn Hosting,
        operation: &OperationId,
    ) -> Result<Phase, MergeError> {
        let link = read_link(ledger.journal, operation)?.ok_or(MergeError::Unlinked)?;
        let target = &permit.request().target;
        let seen = Self::observe(hosting, target, link.pull)?;
        let mut remote = HostedRemote::new(hosting, link.pull);
        let landed = match &seen.branch_head {
            Some(head) => remote
                .lands_on(head, &target.expected_base, &target.candidate)
                .map_err(MergeError::Remote)?,
            None => false,
        };
        if !landed {
            assess(&self.rules, target, &seen).map_err(MergeError::Held)?;
        }
        remote.confirm_only = landed;
        let phase = ledger.promotions.promote(
            ledger.journal,
            ledger.authority,
            auth,
            permit,
            &mut remote,
            operation,
        )?;
        record_landing(ledger.journal, operation, &phase, remote.landed)?;
        Ok(phase)
    }

    /// Resolve an attempt whose outcome is unknown by reading the provider,
    /// and record the merge commit if it landed.
    pub fn reconcile(
        ledger: &mut Ledger<'_>,
        hosting: &mut dyn Hosting,
        operation: &OperationId,
    ) -> Result<Phase, MergeError> {
        let link = read_link(ledger.journal, operation)?.ok_or(MergeError::Unlinked)?;
        let mut remote = HostedRemote::new(hosting, link.pull);
        remote.confirm_only = true;
        let phase = ledger
            .promotions
            .reconcile(ledger.journal, &mut remote, operation)?;
        record_landing(ledger.journal, operation, &phase, remote.landed)?;
        Ok(phase)
    }

    /// The job, pull request and merge commit behind an operation, if it was
    /// prepared through this path.
    pub fn trace(
        journal: &Journal,
        promotions: &Promotions,
        operation: &OperationId,
    ) -> Result<Option<Trace>, MergeError> {
        let Some(link) = read_link(journal, operation)? else {
            return Ok(None);
        };
        let op = promotions
            .get(operation)
            .ok_or(MergeError::Corrupt("link without operation"))?;
        let merged = match op.phase {
            Phase::Confirmed => read_landed(journal, operation)?,
            _ => None,
        };
        Ok(Some(Trace {
            job: link.job,
            pull: link.pull,
            operation: *operation,
            head: link.head,
            phase: op.phase.clone(),
            merged,
        }))
    }
}

/// The promotion protocol's [`Remote`] over the provider: reads the branch
/// through the provider, and updates it only through the provider's native
/// merge of one pull request, with its head pinned. There is no direct ref
/// write, so the provider's protections always run.
///
/// The branch then holds a merge commit, not the head itself:
/// [`Remote::lands`] accepts exactly a commit whose parents are
/// `[expected base, head]`. A merge onto a branch that moved in between has
/// another first parent and is reported as divergence, never as confirmed.
pub struct HostedRemote<'a> {
    hosting: &'a mut dyn Hosting,
    pull: PullNumber,
    /// Refuse every update unsent (the gate did not run).
    confirm_only: bool,
    /// The merge commit last accepted as landing the head.
    landed: Option<GitObjectId>,
}

impl<'a> HostedRemote<'a> {
    /// A remote that may merge `pull`. Use it with `Promotions::recover` after a
    /// restart; it never sends from a read.
    pub fn new(hosting: &'a mut dyn Hosting, pull: PullNumber) -> Self {
        Self {
            hosting,
            pull,
            confirm_only: false,
            landed: None,
        }
    }

    /// The merge commit last accepted as landing the head.
    pub fn landed(&self) -> Option<&GitObjectId> {
        self.landed.as_ref()
    }

    fn lands_on(
        &mut self,
        head: &GitObjectId,
        base: &GitObjectId,
        candidate: &GitObjectId,
    ) -> Result<bool, RemoteError> {
        if head == candidate {
            self.landed = Some(head.clone());
            return Ok(true);
        }
        if head == base {
            return Ok(false);
        }
        self.lands(head, base, candidate)
    }
}

impl Remote for HostedRemote<'_> {
    fn repository(&self) -> &RepositoryId {
        self.hosting.repository()
    }

    fn read(&mut self, branch: &Branch) -> Result<Option<GitObjectId>, RemoteError> {
        self.hosting
            .branch(branch.as_str())
            .map_err(|e| RemoteError(e.to_string()))
    }

    fn compare_and_swap(
        &mut self,
        branch: &Branch,
        expected: &GitObjectId,
        new: &GitObjectId,
    ) -> Cas {
        if self.confirm_only {
            return Cas::NotSent("confirm only: the merge gate did not pass".into());
        }
        match self.read(branch) {
            Ok(Some(head)) if &head == expected => self.hosting.merge(self.pull, new),
            Ok(_) => Cas::Rejected("branch no longer holds the expected base".into()),
            Err(e) => Cas::NotSent(format!("branch unreadable before merging: {e}")),
        }
    }

    fn lands(
        &mut self,
        head: &GitObjectId,
        base: &GitObjectId,
        candidate: &GitObjectId,
    ) -> Result<bool, RemoteError> {
        let parents = self
            .hosting
            .parents(head)
            .map_err(|e| RemoteError(e.to_string()))?;
        let lands = parents.len() == 2 && &parents[0] == base && &parents[1] == candidate;
        if lands {
            self.landed = Some(head.clone());
        }
        Ok(lands)
    }
}

/// After a confirmed landing, record the merge commit once.
fn record_landing(
    journal: &mut Journal,
    operation: &OperationId,
    phase: &Phase,
    landed: Option<GitObjectId>,
) -> Result<(), MergeError> {
    let (Phase::Confirmed, Some(commit)) = (phase, landed) else {
        return Ok(());
    };
    if read_landed(journal, operation)?.is_some() {
        return Ok(());
    }
    append(
        journal,
        operation,
        "landed",
        ExpectedVersion::Exact(1),
        LANDED_KIND,
        encode_oid(&commit),
    )
}

fn read_landed(
    journal: &Journal,
    operation: &OperationId,
) -> Result<Option<GitObjectId>, MergeError> {
    let events = journal.read_stream(&stream(operation)?, 1, 1)?;
    let Some(event) = events.first() else {
        return Ok(None);
    };
    if event.kind.as_str() != LANDED_KIND || event.schema != SCHEMA {
        return Err(MergeError::Corrupt("landed kind or schema"));
    }
    decode_oid(&event.payload)
        .map(Some)
        .ok_or(MergeError::Corrupt("landed payload"))
}

fn encode_oid(id: &GitObjectId) -> Vec<u8> {
    let mut out = vec![id.format()];
    out.extend_from_slice(id.as_bytes());
    out
}

fn decode_oid(bytes: &[u8]) -> Option<GitObjectId> {
    let (&format, id) = bytes.split_first()?;
    match (format, id.len()) {
        (1, 20) => Some(GitObjectId::Sha1(id.try_into().ok()?)),
        (2, 32) => Some(GitObjectId::Sha256(id.try_into().ok()?)),
        _ => None,
    }
}

fn append(
    journal: &mut Journal,
    operation: &OperationId,
    what: &str,
    expected: ExpectedVersion,
    kind: &str,
    payload: Vec<u8>,
) -> Result<(), MergeError> {
    let command = Command {
        key: CommandKey::new(format!("merge/{}/{what}", operation.hex()))
            .map_err(|_| MergeError::Corrupt("command key"))?,
        stream: stream(operation)?,
        expected,
        events: vec![NewEvent {
            kind: EventKind::new(kind).map_err(|_| MergeError::Corrupt("kind"))?,
            schema: SCHEMA,
            artifacts: Vec::new(),
            payload,
        }],
    };
    journal.append(command)?;
    Ok(())
}

/// The job and pull request an operation was prepared for. Written once, as
/// the only event of stream `merge/<operation id>`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Link {
    job: JobId,
    pull: PullNumber,
    head: GitObjectId,
}

impl Link {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32 + 8 + 33);
        out.extend_from_slice(&self.job.0);
        out.extend_from_slice(&self.pull.0.to_be_bytes());
        out.extend(encode_oid(&self.head));
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (job, rest) = bytes.split_first_chunk::<32>()?;
        let (pull, rest) = rest.split_first_chunk::<8>()?;
        Some(Self {
            job: JobId(*job),
            pull: PullNumber(u64::from_be_bytes(*pull)),
            head: decode_oid(rest)?,
        })
    }
}

fn stream(operation: &OperationId) -> Result<StreamId, MergeError> {
    StreamId::new(format!("merge/{}", operation.hex())).map_err(|_| MergeError::Corrupt("stream"))
}

/// Append the link once. An identical retry replays; a different job or pull
/// request for the same operation is refused.
fn write_link(
    journal: &mut Journal,
    operation: &OperationId,
    link: &Link,
) -> Result<(), MergeError> {
    if let Some(existing) = read_link(journal, operation)? {
        return if &existing == link {
            Ok(())
        } else {
            Err(MergeError::LinkConflict)
        };
    }
    append(
        journal,
        operation,
        "link",
        ExpectedVersion::NoStream,
        LINK_KIND,
        link.encode(),
    )
}

fn read_link(journal: &Journal, operation: &OperationId) -> Result<Option<Link>, MergeError> {
    let events = journal.read_stream(&stream(operation)?, 0, 1)?;
    let Some(event) = events.first() else {
        return Ok(None);
    };
    if event.kind.as_str() != LINK_KIND || event.schema != SCHEMA {
        return Err(MergeError::Corrupt("link kind or schema"));
    }
    Link::decode(&event.payload)
        .map(Some)
        .ok_or(MergeError::Corrupt("link payload"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_round_trip_and_refuse_bad_bytes() {
        for head in [GitObjectId::Sha1([7; 20]), GitObjectId::Sha256([8; 32])] {
            let link = Link {
                job: JobId([1; 32]),
                pull: PullNumber(42),
                head,
            };
            assert_eq!(Link::decode(&link.encode()), Some(link.clone()));
            let mut bytes = link.encode();
            bytes.push(0);
            assert_eq!(Link::decode(&bytes), None, "trailing byte");
            bytes.truncate(40);
            assert_eq!(Link::decode(&bytes), None, "truncated");
        }
    }
}
