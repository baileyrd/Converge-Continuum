//! Shared fixture for the promotion and recovery tests: a real candidate
//! validated by `continuum-validation`, authorized by `continuum-authority`,
//! recorded in the journal, and a scripted remote for fault injection.
// Each test binary uses a different subset.
#![allow(dead_code, unused_imports)]

#[path = "../../../continuum-worktree/tests/support/mod.rs"]
pub mod support;

pub use continuum_application::{Application, Attempt, Report, Strategy};
pub use continuum_authority::{
    Authority, Branch, Clock, Grant, GrantId, Level, Millis, Permit, Policy, Target,
};
pub use continuum_closure::{Closure, resolve};
pub use continuum_git::GitCli;
pub use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion, Journal, NewEvent, StreamId,
};
pub use continuum_kernel::{GitObjectId, PublishedChange};
pub use continuum_ports::{
    AuthContext, EvidenceRef, GroupDefinition, Permission, Principal, RepositoryId, TransactionId,
    Version,
};
pub use continuum_promotion::{
    Cas, GitRemote, OperationId, Phase, Preparation, PromotionError, Promotions, Remote,
    RemoteError, RetryPolicy,
};
pub use continuum_validation::{
    Check, Evidence, FsArtifacts, Inputs, Lock, Policy as CheckPolicy, Requirements, Scope,
    Toolchain, run,
};
pub use continuum_worktree::{CandidateWorktree, prepare};
pub use std::{
    collections::{BTreeSet, VecDeque},
    num::{NonZeroU8, NonZeroU32},
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::Duration,
};
pub use support::{KEY, Memory, Repo, put};

pub const LOCK: &[u8] = b"# lock v1\n";

/// One agent's change on the base: imported, published, applied in a candidate
/// worktree and validated there.
pub struct Agent {
    pub name: &'static str,
    /// The agent's own commit on the base.
    pub commit: String,
    pub change: PublishedChange,
    /// The validated candidate tree.
    pub tree: String,
    pub inputs: Inputs,
    pub evidence: Evidence,
    pub worktree: CandidateWorktree,
}

impl Agent {
    /// `name` writes `marker` to `path` on `main`; one check greps for it.
    pub fn validate(
        repo: &Repo,
        main: &str,
        artifacts: &FsArtifacts,
        name: &'static str,
        path: &str,
        marker: &str,
    ) -> Self {
        let content = format!("{marker}\n");
        let commit = repo.commit(Some(main), &[put("100644", path, content.as_bytes())]);
        let change = repo.change(&commit, &[]);
        let closure: Closure = resolve(
            &Memory::with(&[&change]),
            &repo.target(main),
            &[change.id().clone()],
        )
        .expect("closure");
        let worktree = prepare(&repo.dir(), &repo.scratch(), &closure).expect("worktree");
        let candidate = worktree.candidate().clone();
        let strategy =
            Strategy::new("exact-path", candidate.git_version.as_str()).expect("strategy");
        let application: Application = Attempt::begin(&closure, strategy, who(name))
            .finish(
                &candidate.base_revision,
                Report::Applied {
                    tree: candidate.tree.clone(),
                    evidence: Vec::new(),
                },
            )
            .expect("applied");
        let probe = Check::new(
            "probe",
            &["sh", "-c", "echo tool 1"],
            Duration::from_secs(10),
        )
        .expect("probe");
        let requirements = Requirements {
            toolchain: Toolchain::new(probe, "tool 1").expect("toolchain"),
            tools: Vec::new(),
            environment: vec![("PATH".into(), std::env::var("PATH").expect("PATH"))],
            policy: CheckPolicy::new("default", "1").expect("policy"),
            scope: Scope::Full,
            checks: vec![
                Check::new(
                    marker,
                    &["grep", "-q", marker, path],
                    Duration::from_secs(10),
                )
                .expect("check"),
            ],
            max_log_bytes: 4096,
        };
        let inputs = Inputs::bind(
            &application,
            &candidate,
            Lock::of("Cargo.lock", LOCK).expect("lock"),
            requirements,
        )
        .expect("bind");
        let evidence = run(&worktree, &inputs, artifacts, &AtomicBool::new(false)).expect("run");
        assert!(evidence.passed());
        Self {
            name,
            commit,
            change,
            tree: continuum_git::hex(&candidate.tree),
            inputs,
            evidence,
            worktree,
        }
    }
}

pub fn who(name: &str) -> Principal {
    Principal::new(name).expect("principal")
}

pub fn repo_id() -> RepositoryId {
    RepositoryId::new(KEY).expect("repository")
}

pub fn auth(name: &str, promote: bool) -> AuthContext {
    AuthContext::new(who(name), promote.then(|| (Permission::Promote, repo_id())))
}

pub fn retries(n: u32) -> RetryPolicy {
    RetryPolicy {
        max_attempts: NonZeroU32::new(n).expect("nonzero"),
    }
}

pub struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Millis {
        Millis(1_000)
    }
}

/// What the scripted remote does with the next compare-and-swap.
#[derive(Clone, Copy, Debug)]
pub enum Step {
    /// Update if the ref holds `expected`; report honestly.
    Honest,
    /// Apply the update, then lose the response.
    ApplyThenLose,
    /// Lose the request: nothing applied, outcome unknown.
    Lose,
    /// Refuse before sending.
    Unsupported,
    /// Apply the update, then crash the process.
    ApplyThenCrash,
    /// Crash the process before the update leaves it.
    CrashBeforeSend,
}

/// An in-memory remote branch with injected faults.
pub struct Scripted {
    pub repository: RepositoryId,
    pub value: Option<GitObjectId>,
    pub steps: VecDeque<Step>,
    pub sent: usize,
    pub read_fails: bool,
    /// A head this remote says lands the candidate (a provider merge commit).
    pub landing: Option<GitObjectId>,
}

impl Scripted {
    pub fn at(value: &GitObjectId) -> Self {
        Self {
            repository: repo_id(),
            value: Some(value.clone()),
            steps: VecDeque::new(),
            sent: 0,
            read_fails: false,
            landing: None,
        }
    }
    pub fn then(mut self, steps: &[Step]) -> Self {
        self.steps.extend(steps);
        self
    }
}

impl Remote for Scripted {
    fn repository(&self) -> &RepositoryId {
        &self.repository
    }
    fn read(&mut self, _: &Branch) -> Result<Option<GitObjectId>, RemoteError> {
        if self.read_fails {
            return Err(RemoteError("connection refused".into()));
        }
        Ok(self.value.clone())
    }
    fn compare_and_swap(&mut self, _: &Branch, expected: &GitObjectId, new: &GitObjectId) -> Cas {
        let step = self.steps.pop_front().unwrap_or(Step::Honest);
        match step {
            Step::Unsupported => return Cas::NotSent("provider lacks compare-and-swap".into()),
            Step::CrashBeforeSend => panic!("crash before the update was sent"),
            _ => {}
        }
        self.sent += 1;
        let holds = self.value.as_ref() == Some(expected);
        match step {
            Step::Lose => Cas::Unknown("timed out".into()),
            _ if !holds => Cas::Rejected("stale info".into()),
            Step::Honest => {
                self.value = Some(new.clone());
                Cas::Updated
            }
            Step::ApplyThenLose => {
                self.value = Some(new.clone());
                Cas::Unknown("connection reset".into())
            }
            Step::ApplyThenCrash => {
                self.value = Some(new.clone());
                panic!("crash after the remote applied the update");
            }
            Step::Unsupported | Step::CrashBeforeSend => unreachable!("handled above"),
        }
    }
    fn lands(
        &mut self,
        head: &GitObjectId,
        _: &GitObjectId,
        _: &GitObjectId,
    ) -> Result<bool, RemoteError> {
        Ok(self.landing.as_ref() == Some(head))
    }
}

/// A validated candidate commit on `main`, a bare remote at `main`, and an
/// authority with a grant for `bot` approved by `bob`.
pub struct Fixture {
    pub repo: Repo,
    pub remote_dir: PathBuf,
    pub base: GitObjectId,
    pub tree: String,
    pub main: String,
    pub inputs: Inputs,
    pub evidence: Evidence,
    pub artifacts: FsArtifacts,
    pub journal: Journal,
    pub authority: Authority,
    pub promotions: Promotions,
    pub _worktree: CandidateWorktree,
}

impl Fixture {
    pub fn new() -> Self {
        let repo = Repo::new();
        let main = repo.commit(
            None,
            &[
                put("100644", "Cargo.lock", LOCK),
                put("100644", "a.txt", b"a0\n"),
            ],
        );
        repo.set_main(&main);
        let artifacts = FsArtifacts::open(&repo.root.join("artifacts")).expect("artifacts");
        let bot = Agent::validate(&repo, &main, &artifacts, "bot", "a.txt", "a1");
        let Agent {
            tree,
            inputs,
            evidence,
            worktree,
            ..
        } = bot;

        let remote_dir = repo.root.join("remote.git");
        support::run(
            &repo.root,
            &["init", "--quiet", "--bare", "remote.git"],
            b"",
            None,
        )
        .expect("init remote");
        let url = remote_dir.to_string_lossy().into_owned();
        repo.git(&["push", "--quiet", &url, "main:refs/heads/main"], b"");

        let journal = Journal::open(repo.root.join("journal")).expect("journal").0;
        let authority = Authority::load(&journal, Box::new(FixedClock)).expect("authority");
        let promotions = Promotions::load(&journal, retries(3)).expect("promotions");
        let mut f = Self {
            base: repo.oid(&main),
            repo,
            remote_dir,
            tree,
            main,
            inputs,
            evidence,
            artifacts,
            journal,
            authority,
            promotions,
            _worktree: worktree,
        };
        f.install_policy();
        f
    }

    pub fn install_policy(&mut self) {
        let admins: BTreeSet<_> = ["admin", "admin2"].iter().map(|n| who(n)).collect();
        let v = self
            .authority
            .install(&mut self.journal, &repo_id(), admins.clone())
            .expect("install");
        let policy = Policy {
            level: Level::Preparation,
            branches: [Branch::new("main").expect("branch")].into(),
            approvers: ["alice", "bob"].iter().map(|n| who(n)).collect(),
            min_approvals: NonZeroU8::MIN,
            admins,
        };
        self.authority
            .change_policy(
                &mut self.journal,
                &auth("admin", false),
                Some(&auth("admin2", false)),
                &repo_id(),
                v,
                policy,
            )
            .expect("policy");
    }

    /// A new candidate commit: the validated tree on `main`.
    pub fn candidate(&self, message: &str) -> GitObjectId {
        let hex = self.repo.git(
            &["commit-tree", &self.tree, "-p", &self.main, "-m", message],
            b"",
        );
        self.repo.oid(&hex)
    }

    pub fn target(&self, candidate: &GitObjectId) -> Target {
        let group = GroupDefinition::new(vec![(
            TransactionId::new("T-1").expect("tx"),
            Version::new(3).expect("version"),
        )])
        .expect("group");
        Target {
            repository: repo_id(),
            branch: Branch::new("main").expect("branch"),
            expected_base: self.base.clone(),
            candidate: candidate.clone(),
            group,
        }
    }

    pub fn grant(&mut self, target: &Target) -> GrantId {
        self.grant_for(target, "bot")
    }

    /// A grant for `actor` to promote `target`, issued by alice, approved by bob.
    pub fn grant_for(&mut self, target: &Target, actor: &str) -> GrantId {
        let version = self.authority.policy(&repo_id()).expect("policy").version;
        let grant = Grant {
            target: target.clone(),
            actor: who(actor),
            policy_version: version,
            not_before: Millis(0),
            expires: Millis(10_000),
        };
        let id = self
            .authority
            .issue(&mut self.journal, &auth("alice", false), grant)
            .expect("issue");
        self.authority
            .approve(
                &mut self.journal,
                &auth("bob", false),
                &id,
                EvidenceRef([9; 32]),
            )
            .expect("approve");
        id
    }

    pub fn prepare(
        &mut self,
        candidate: &GitObjectId,
    ) -> Result<(OperationId, Permit), PromotionError> {
        let target = self.target(candidate);
        let grant = self.grant(&target);
        self.prepare_with(target, grant, Some(&self.evidence.clone()))
    }

    pub fn prepare_with(
        &mut self,
        target: Target,
        grant: GrantId,
        evidence: Option<&Evidence>,
    ) -> Result<(OperationId, Permit), PromotionError> {
        let inputs = self.inputs.clone();
        self.prepare_as("bot", target, grant, &inputs, evidence)
    }

    /// Prepare `target` for `actor` with that actor's validation inputs.
    pub fn prepare_as(
        &mut self,
        actor: &str,
        target: Target,
        grant: GrantId,
        inputs: &Inputs,
        evidence: Option<&Evidence>,
    ) -> Result<(OperationId, Permit), PromotionError> {
        let mut objects = GitCli::open(&self.repo.dir()).expect("open");
        self.promotions.prepare(
            &mut self.journal,
            &mut self.authority,
            &auth(actor, true),
            &mut objects,
            Preparation {
                target,
                grant,
                inputs,
                evidence,
                artifacts: &self.artifacts,
            },
        )
    }

    pub fn promote(
        &mut self,
        permit: &Permit,
        remote: &mut dyn Remote,
        id: &OperationId,
    ) -> Result<Phase, PromotionError> {
        self.promotions.promote(
            &mut self.journal,
            &mut self.authority,
            &auth("bot", true),
            permit,
            remote,
            id,
        )
    }

    pub fn git_remote(&self) -> GitRemote {
        GitRemote::new(
            repo_id(),
            &self.repo.dir(),
            &self.remote_dir.to_string_lossy(),
            Duration::from_secs(30),
        )
    }

    pub fn remote_main(&self) -> String {
        support::run(
            &self.remote_dir,
            &["rev-parse", "refs/heads/main"],
            b"",
            None,
        )
        .expect("rev-parse")
    }

    /// Drop and reopen the journal and both projections, as after a restart.
    pub fn restart(&mut self) {
        let root = self.repo.root.join("journal");
        // Release the journal lock before reopening.
        self.journal = Journal::open(self.repo.root.join("journal-tmp"))
            .expect("tmp")
            .0;
        self.journal = Journal::open(root).expect("reopen").0;
        self.authority = Authority::load(&self.journal, Box::new(FixedClock)).expect("authority");
        self.promotions = Promotions::load(&self.journal, retries(3)).expect("promotions");
    }

    pub fn phase(&self, id: &OperationId) -> Phase {
        self.promotions.get(id).expect("operation").phase.clone()
    }
}
