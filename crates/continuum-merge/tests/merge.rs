//! The review and merge path end to end: a real candidate validated by
//! `continuum-validation`, granted and approved in `continuum-authority`,
//! gated and landed through a scripted provider whose only write is its own
//! native merge.
#[path = "../../continuum-promotion/tests/common/mod.rs"]
mod common;

use common::*;
use continuum_coordinator::JobId;
use continuum_merge::{
    CheckRun, CheckState, Hold, HostedRemote, Hosting, HostingError, Landing, Ledger, Login,
    MergeError, Merges, Prepared, Protection, Pull, PullNumber, PullState, RequiredCheck, Review,
    ReviewState, Rules, review_evidence,
};
use std::collections::BTreeMap;

/// GitHub Actions' App id: the trusted producer of `ci`.
const ACTIONS: u64 = 15368;
const JOB: JobId = JobId([5; 32]);
const PR: PullNumber = PullNumber(7);

/// What the provider does with the next merge request.
#[derive(Clone, Debug)]
enum Merge {
    /// Merge with a merge commit; report it.
    Honest,
    /// Merge, then lose the reply.
    ApplyThenLose,
    /// Refuse (a protection rule fails at merge time).
    Refuse,
    /// Someone pushes this commit to the branch just before the merge.
    RaceTo(GitObjectId),
    /// Squash instead of merging: a commit whose only parent is the branch.
    Squash,
}

/// A scripted provider: one pull request, its checks and reviews, the branch,
/// the commit graph it creates, and its native merge.
struct Forge {
    repository: RepositoryId,
    pull: Pull,
    checks: Vec<CheckRun>,
    reviews: Vec<Review>,
    down: bool,
    branch: Option<GitObjectId>,
    /// Someone sets the branch to this just before each queued branch read.
    before_reads: VecDeque<Option<GitObjectId>>,
    parents: BTreeMap<GitObjectId, Vec<GitObjectId>>,
    merges: VecDeque<Merge>,
    sent: usize,
}

impl Forge {
    /// Open, authored by `bot`, head `head` on `base`, `ci` green and
    /// approved by alice.
    fn ready(base: &GitObjectId, head: &GitObjectId) -> Self {
        Self {
            repository: repo_id(),
            pull: Pull {
                number: PR,
                state: PullState::Open,
                draft: false,
                author: login("bot"),
                base_branch: "main".into(),
                head: head.clone(),
                protection: Protection::Satisfied,
            },
            checks: vec![run(1, head, CheckState::Succeeded)],
            reviews: vec![review(1, "alice", head, ReviewState::Approved)],
            down: false,
            branch: Some(base.clone()),
            before_reads: VecDeque::new(),
            parents: BTreeMap::new(),
            merges: VecDeque::new(),
            sent: 0,
        }
    }

    fn then(mut self, merges: &[Merge]) -> Self {
        self.merges.extend(merges.iter().cloned());
        self
    }

    fn up(&self) -> Result<(), HostingError> {
        if self.down {
            return Err(HostingError("HTTP 502".into()));
        }
        Ok(())
    }

    /// Record a new commit with `parents` and return its id.
    fn commit(&mut self, parents: Vec<GitObjectId>) -> GitObjectId {
        let n = u8::try_from(self.parents.len() + 1).expect("few commits");
        let id = GitObjectId::Sha1([0xe0 | n; 20]);
        self.parents.insert(id.clone(), parents);
        id
    }

    /// The branch as GitHub's merge leaves it, as if merged out of band.
    fn merged_out_of_band(&mut self, base: &GitObjectId, head: &GitObjectId) -> GitObjectId {
        let merge = self.commit(vec![base.clone(), head.clone()]);
        self.branch = Some(merge.clone());
        self.pull.state = PullState::Merged;
        merge
    }
}

impl Hosting for Forge {
    fn repository(&self) -> &RepositoryId {
        &self.repository
    }
    fn pull(&mut self, _: PullNumber) -> Result<Pull, HostingError> {
        self.up()?;
        Ok(self.pull.clone())
    }
    fn checks(&mut self, commit: &GitObjectId) -> Result<Vec<CheckRun>, HostingError> {
        self.up()?;
        Ok(self
            .checks
            .iter()
            .filter(|r| &r.head == commit)
            .cloned()
            .collect())
    }
    fn reviews(&mut self, _: PullNumber) -> Result<Vec<Review>, HostingError> {
        self.up()?;
        Ok(self.reviews.clone())
    }
    fn branch(&mut self, _: &str) -> Result<Option<GitObjectId>, HostingError> {
        self.up()?;
        if let Some(value) = self.before_reads.pop_front() {
            self.branch = value;
        }
        Ok(self.branch.clone())
    }
    fn parents(&mut self, commit: &GitObjectId) -> Result<Vec<GitObjectId>, HostingError> {
        self.up()?;
        self.parents
            .get(commit)
            .cloned()
            .ok_or_else(|| HostingError("HTTP 404".into()))
    }
    fn merge(&mut self, _: PullNumber, head: &GitObjectId) -> Cas {
        let step = self.merges.pop_front().unwrap_or(Merge::Honest);
        if matches!(step, Merge::Refuse) {
            return Cas::Rejected("HTTP 405: required status check failing".into());
        }
        if &self.pull.head != head {
            return Cas::Rejected("HTTP 409: head branch was modified".into());
        }
        self.sent += 1;
        if let Merge::RaceTo(moved) = &step {
            self.branch = Some(moved.clone());
        }
        let on = self.branch.clone().expect("branch");
        let parents = match step {
            Merge::Squash => vec![on],
            _ => vec![on, head.clone()],
        };
        let merge = self.commit(parents);
        self.branch = Some(merge);
        self.pull.state = PullState::Merged;
        match step {
            Merge::ApplyThenLose => Cas::Unknown("connection reset".into()),
            _ => Cas::Updated,
        }
    }
}

fn login(name: &str) -> Login {
    Login::new(name).expect("login")
}

fn run(id: u64, head: &GitObjectId, state: CheckState) -> CheckRun {
    CheckRun {
        id,
        name: "ci".into(),
        app: ACTIONS,
        head: head.clone(),
        state,
    }
}

fn review(id: u64, who: &str, commit: &GitObjectId, state: ReviewState) -> Review {
    Review {
        id,
        reviewer: login(who),
        commit: commit.clone(),
        state,
    }
}

fn merges() -> Merges {
    let ci = RequiredCheck {
        name: "ci".into(),
        app: ACTIONS,
    };
    Merges::new(Rules::new([ci].into(), NonZeroU8::MIN).expect("rules"))
}

fn ledger(f: &mut Fixture) -> Ledger<'_> {
    Ledger {
        journal: &mut f.journal,
        authority: &mut f.authority,
        promotions: &mut f.promotions,
    }
}

/// Gate and prepare `candidate` for PR #7 under a fresh grant to `bot`.
fn land(
    f: &mut Fixture,
    forge: &mut Forge,
    candidate: &GitObjectId,
) -> Result<Prepared, MergeError> {
    let target = f.target(candidate);
    let grant = f.grant(&target);
    land_with(f, forge, target, grant, PR)
}

fn land_with(
    f: &mut Fixture,
    forge: &mut Forge,
    target: Target,
    grant: GrantId,
    pull: PullNumber,
) -> Result<Prepared, MergeError> {
    let mut objects = GitCli::open(&f.repo.dir()).expect("open");
    merges().prepare(
        &mut Ledger {
            journal: &mut f.journal,
            authority: &mut f.authority,
            promotions: &mut f.promotions,
        },
        &auth("bot", true),
        forge,
        &mut objects,
        Landing {
            job: JOB,
            pull,
            target,
            grant,
            inputs: &f.inputs,
            evidence: Some(&f.evidence),
            artifacts: &f.artifacts,
        },
    )
}

fn push(f: &mut Fixture, forge: &mut Forge, prepared: &Prepared) -> Result<Phase, MergeError> {
    merges().promote(
        &mut ledger(f),
        &auth("bot", true),
        &prepared.permit,
        forge,
        &prepared.operation,
    )
}

fn trace(f: &Fixture, prepared: &Prepared) -> continuum_merge::Trace {
    Merges::trace(&f.journal, &f.promotions, &prepared.operation)
        .expect("trace")
        .expect("linked")
}

fn held(result: Result<impl std::fmt::Debug, MergeError>) -> Vec<Hold> {
    match result {
        Err(MergeError::Held(holds)) => holds,
        other => panic!("expected a hold, got {other:?}"),
    }
}

fn nothing_recorded(f: &Fixture) {
    assert_eq!(f.promotions.pending().count(), 0, "no intent recorded");
}

#[test]
fn a_job_s_pull_request_lands_by_native_merge_and_traces_to_the_merge_commit() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate);
    let prepared = land(&mut f, &mut forge, &candidate).expect("prepare");
    assert_eq!(prepared.approved.reviews.len(), 1);
    assert_eq!(forge.sent, 0, "preparing merges nothing");

    assert_eq!(
        push(&mut f, &mut forge, &prepared).expect("promote"),
        Phase::Confirmed
    );
    assert_eq!(forge.sent, 1);
    let merge = forge.branch.clone().expect("branch");
    assert_eq!(
        forge.parents[&merge],
        vec![f.base.clone(), candidate.clone()]
    );

    f.restart();
    let trace = trace(&f, &prepared);
    assert_eq!((trace.job, trace.pull), (JOB, PR));
    assert_eq!(trace.head, candidate);
    assert_eq!(trace.phase, Phase::Confirmed);
    assert_eq!(trace.merged, Some(merge));
}

#[test]
fn a_stale_head_holds_before_and_after_preparing() {
    let mut f = Fixture::new();
    let (c1, c2) = (f.candidate("c1"), f.candidate("c2"));

    // The pull request's head is not the candidate: nothing is recorded.
    let mut forge = Forge::ready(&f.base, &c2);
    let holds = held(land(&mut f, &mut forge, &c1));
    assert!(holds.contains(&Hold::StaleHead(c2.clone())), "{holds:?}");
    nothing_recorded(&f);

    // The head moves after preparing: the fresh gate holds and nothing is sent.
    let mut forge = Forge::ready(&f.base, &c1);
    let prepared = land(&mut f, &mut forge, &c1).expect("prepare");
    forge.pull.head = c2.clone();
    assert_eq!(
        held(push(&mut f, &mut forge, &prepared)),
        vec![Hold::StaleHead(c2)]
    );
    assert_eq!(forge.sent, 0);
    assert_eq!(f.phase(&prepared.operation), Phase::Prepared);
}

#[test]
fn a_changed_base_holds_and_sends_nothing() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let moved = f.candidate("someone else");

    let mut forge = Forge::ready(&moved, &candidate);
    assert_eq!(
        held(land(&mut f, &mut forge, &candidate)),
        vec![Hold::BaseMoved(Some(moved.clone()))]
    );
    nothing_recorded(&f);

    let mut forge = Forge::ready(&f.base, &candidate);
    let prepared = land(&mut f, &mut forge, &candidate).expect("prepare");
    forge.branch = Some(moved.clone());
    forge.parents.insert(moved.clone(), vec![f.base.clone()]);
    assert_eq!(
        held(push(&mut f, &mut forge, &prepared)),
        vec![Hold::BaseMoved(Some(moved))]
    );
    assert_eq!(forge.sent, 0);
}

#[test]
fn a_base_moving_during_the_merge_is_divergence_not_confirmation() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let moved = f.candidate("raced");
    let mut forge = Forge::ready(&f.base, &candidate).then(&[Merge::RaceTo(moved.clone())]);
    let prepared = land(&mut f, &mut forge, &candidate).expect("prepare");
    let phase = push(&mut f, &mut forge, &prepared).expect("promote");
    let merge = forge.branch.clone().expect("branch");
    assert_eq!(
        forge.parents[&merge][0], moved,
        "merged onto the moved base"
    );
    assert_eq!(
        phase,
        Phase::Diverged {
            observed: Some(merge)
        }
    );
    assert_eq!(trace(&f, &prepared).merged, None);
}

#[test]
fn only_a_merge_of_exactly_base_and_head_counts_as_landing() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate).then(&[Merge::Squash]);
    let prepared = land(&mut f, &mut forge, &candidate).expect("prepare");
    let phase = push(&mut f, &mut forge, &prepared).expect("promote");
    assert!(matches!(phase, Phase::Diverged { .. }), "{phase:?}");
}

#[test]
fn a_protection_refused_at_merge_time_lands_nothing() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate).then(&[Merge::Refuse]);
    let prepared = land(&mut f, &mut forge, &candidate).expect("prepare");
    assert_eq!(
        push(&mut f, &mut forge, &prepared).expect("promote"),
        Phase::RetryEligible { attempts: 1 }
    );
    assert_eq!(forge.branch, Some(f.base.clone()));
    assert_eq!(forge.sent, 0);
}

#[test]
fn approval_is_required_on_the_provider_and_in_the_authority() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");

    // No review, or only the author's own: held.
    let mut forge = Forge::ready(&f.base, &candidate);
    forge.reviews = vec![review(1, "BOT", &candidate, ReviewState::Approved)];
    assert_eq!(
        held(land(&mut f, &mut forge, &candidate)),
        vec![Hold::Approvals { have: 0, need: 1 }]
    );
    // An approval of an earlier head is stale.
    forge.reviews = vec![review(1, "alice", &f.base, ReviewState::Approved)];
    assert_eq!(
        held(land(&mut f, &mut forge, &candidate)),
        vec![Hold::Approvals { have: 0, need: 1 }]
    );
    nothing_recorded(&f);

    // Approved on the provider, but the grant has no authority approval: denied.
    // (A window unlike the fixture's, so this is not the grant bob approved above.)
    let mut forge = Forge::ready(&f.base, &candidate);
    let target = f.target(&candidate);
    let version = f.authority.policy(&repo_id()).expect("policy").version;
    let grant = f
        .authority
        .issue(
            &mut f.journal,
            &auth("alice", false),
            Grant {
                target: target.clone(),
                actor: who("bot"),
                policy_version: version,
                not_before: Millis(0),
                expires: Millis(9_999),
            },
        )
        .expect("issue");
    let err = land_with(&mut f, &mut forge, target, grant, PR).expect_err("denied");
    assert!(
        matches!(err, MergeError::Promotion(PromotionError::Denied(_))),
        "{err:?}"
    );
    nothing_recorded(&f);

    // The provider review is what the approver records in the authority.
    let evidence = review_evidence(&repo_id(), PR, &forge.reviews[0]);
    f.authority
        .approve(&mut f.journal, &auth("bob", false), &grant, evidence)
        .expect("approve");
    let target = f.target(&candidate);
    land_with(&mut f, &mut forge, target, grant, PR).expect("prepare");
}

#[test]
fn failed_or_pending_checks_on_the_exact_head_hold() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate);
    forge
        .checks
        .push(run(2, &candidate, CheckState::Concluded("failure".into())));
    assert_eq!(
        held(land(&mut f, &mut forge, &candidate)),
        vec![Hold::CheckFailed {
            name: "ci".into(),
            conclusion: "failure".into()
        }]
    );
    // Green on another commit does not count for the candidate.
    forge.checks = vec![run(3, &f.base, CheckState::Succeeded)];
    assert_eq!(
        held(land(&mut f, &mut forge, &candidate)),
        vec![Hold::CheckMissing("ci".into())]
    );
    nothing_recorded(&f);

    // Green when prepared, re-run and pending at the promotion boundary.
    forge.checks = vec![run(4, &candidate, CheckState::Succeeded)];
    let prepared = land(&mut f, &mut forge, &candidate).expect("prepare");
    forge.checks.push(run(5, &candidate, CheckState::Pending));
    assert_eq!(
        held(push(&mut f, &mut forge, &prepared)),
        vec![Hold::CheckPending("ci".into())]
    );
    assert_eq!(forge.sent, 0);
}

#[test]
fn ambiguous_provider_outcomes_never_merge_blind() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");

    // The provider cannot be read: nothing is recorded or sent.
    let mut forge = Forge::ready(&f.base, &candidate);
    forge.down = true;
    let err = land(&mut f, &mut forge, &candidate).expect_err("down");
    assert!(matches!(err, MergeError::Hosting(_)), "{err:?}");
    nothing_recorded(&f);

    // The provider merges and the reply is lost: outcome unknown, not merged,
    // until a read of the branch confirms it.
    let mut forge = Forge::ready(&f.base, &candidate).then(&[Merge::ApplyThenLose]);
    let prepared = land(&mut f, &mut forge, &candidate).expect("prepare");
    let phase = push(&mut f, &mut forge, &prepared).expect("promote");
    assert!(matches!(phase, Phase::OutcomeUnknown { .. }), "{phase:?}");
    assert_eq!(trace(&f, &prepared).merged, None);

    let phase =
        Merges::reconcile(&mut ledger(&mut f), &mut forge, &prepared.operation).expect("reconcile");
    assert_eq!(phase, Phase::Confirmed);
    assert_eq!(trace(&f, &prepared).merged, forge.branch.clone());
    assert_eq!(forge.sent, 1, "exactly one merge");
}

#[test]
fn recovery_after_a_restart_settles_through_the_provider_without_sending() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate).then(&[Merge::ApplyThenLose]);
    let prepared = land(&mut f, &mut forge, &candidate).expect("prepare");
    push(&mut f, &mut forge, &prepared).expect("promote");
    f.restart();
    let mut objects = GitCli::open(&f.repo.dir()).expect("open");
    let found = f
        .promotions
        .recover(
            &mut f.journal,
            &mut HostedRemote::new(&mut forge, PR),
            &mut objects,
        )
        .expect("recover");
    assert_eq!(found.len(), 1);
    assert_eq!(f.phase(&prepared.operation), Phase::Confirmed);
    assert_eq!(forge.sent, 1);
}

#[test]
fn a_head_already_landed_confirms_without_sending() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate);
    let prepared = land(&mut f, &mut forge, &candidate).expect("prepare");
    // Merged out of band; the provider reports the pull request merged.
    let base = f.base.clone();
    let merge = forge.merged_out_of_band(&base, &candidate);
    assert_eq!(
        push(&mut f, &mut forge, &prepared).expect("promote"),
        Phase::Confirmed
    );
    assert_eq!(forge.sent, 0);
    assert_eq!(trace(&f, &prepared).merged, Some(merge));
}

#[test]
fn a_landing_reverted_before_promoting_is_never_resent() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate);
    let prepared = land(&mut f, &mut forge, &candidate).expect("prepare");
    // The gate sees the head landed (pull request closed, approval gone), then
    // the branch goes back to the base before the promotion's own read:
    // nothing may be sent without a passing gate.
    let base = f.base.clone();
    let merge = forge.merged_out_of_band(&base, &candidate);
    forge.pull.state = PullState::Closed;
    forge.reviews.clear();
    forge.before_reads = [Some(merge), Some(base.clone())].into();
    let phase = push(&mut f, &mut forge, &prepared).expect("promote");
    assert!(matches!(phase, Phase::Failed { .. }), "{phase:?}");
    assert_eq!(forge.sent, 0);
    assert_eq!(forge.branch, Some(base));
}

#[test]
fn unsatisfied_hosting_protection_holds() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate);
    forge.pull.protection = Protection::Unsatisfied("blocked".into());
    assert_eq!(
        held(land(&mut f, &mut forge, &candidate)),
        vec![Hold::Protected("blocked".into())]
    );
    nothing_recorded(&f);
}

#[test]
fn a_provider_saying_merged_with_the_base_unchanged_moves_nothing() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate);
    forge.pull.state = PullState::Merged;
    assert_eq!(
        held(land(&mut f, &mut forge, &candidate)),
        vec![Hold::NotOpen(PullState::Merged)]
    );
    assert_eq!(forge.sent, 0);
}

#[test]
fn a_provider_for_another_repository_is_refused() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate);
    forge.repository = RepositoryId::new("other").expect("repo");
    let err = land(&mut f, &mut forge, &candidate).expect_err("refused");
    assert!(matches!(err, MergeError::WrongRepository), "{err:?}");
}

#[test]
fn an_operation_links_to_one_job_and_pull_request() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&f.base, &candidate);
    let target = f.target(&candidate);
    let grant = f.grant(&target);
    let first = land_with(&mut f, &mut forge, target.clone(), grant, PR).expect("first");
    // An identical retry replays the link.
    let again = land_with(&mut f, &mut forge, target.clone(), grant, PR).expect("again");
    assert_eq!(first.operation, again.operation);
    // The same operation for another pull request is refused.
    forge.pull.number = PullNumber(8);
    let err = land_with(&mut f, &mut forge, target, grant, PullNumber(8)).expect_err("conflict");
    assert!(matches!(err, MergeError::LinkConflict), "{err:?}");
}
