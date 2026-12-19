//! What the hosting provider says about one pull request, and the merge rules.

use continuum_kernel::GitObjectId;
use std::{collections::BTreeSet, fmt, num::NonZeroU8};

/// A pull request number on the hosting provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PullNumber(pub u64);

impl fmt::Display for PullNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// A hosting-provider account name. Compared case-insensitively, as GitHub does.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Login(String);

impl Login {
    /// A non-blank login, stored lowercased.
    pub fn new(name: &str) -> Option<Self> {
        let name = name.trim();
        (!name.is_empty()).then(|| Self(name.to_ascii_lowercase()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullState {
    Open,
    Closed,
    Merged,
}

/// The pull request as the provider reports it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pull {
    pub number: PullNumber,
    pub state: PullState,
    pub draft: bool,
    pub author: Login,
    /// The branch it asks to merge into (`base.ref`).
    pub base_branch: String,
    /// The exact head commit (`head.sha`).
    pub head: GitObjectId,
    /// Whether the provider's own merge rules (branch protection, rulesets,
    /// code owners) are satisfied for this head.
    pub protection: Protection,
}

/// The provider's verdict on its own merge rules for the pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Protection {
    Satisfied,
    /// Not satisfied, or not yet computed; the provider's state is kept.
    Unsatisfied(String),
}

/// One check run's state. Only `Succeeded` passes; anything else that
/// completed, including neutral or skipped, fails closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckState {
    Pending,
    Succeeded,
    /// Completed with this conclusion (`failure`, `cancelled`, `skipped`, ...).
    Concluded(String),
}

/// One run of one check against one commit. A re-run has a higher `id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckRun {
    pub id: u64,
    pub name: String,
    /// The integration that produced it (GitHub App id).
    pub app: u64,
    pub head: GitObjectId,
    pub state: CheckState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
}

/// One submitted review. Later reviews have higher ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Review {
    pub id: u64,
    pub reviewer: Login,
    /// The commit the review was made at (`commit_id`).
    pub commit: GitObjectId,
    pub state: ReviewState,
}

/// A required check: its name and the only integration trusted to report it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequiredCheck {
    pub name: String,
    /// GitHub App id of the producer, e.g. GitHub Actions.
    pub app: u64,
}

/// What a pull request needs before Converge will promote its head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rules {
    required_checks: BTreeSet<RequiredCheck>,
    min_approvals: NonZeroU8,
}

impl Rules {
    /// At least one required check: checks on the exact head are mandatory.
    pub fn new(required_checks: BTreeSet<RequiredCheck>, min_approvals: NonZeroU8) -> Option<Self> {
        let blank = required_checks.iter().any(|c| c.name.trim().is_empty());
        (!required_checks.is_empty() && !blank).then_some(Self {
            required_checks,
            min_approvals,
        })
    }

    pub fn required_checks(&self) -> &BTreeSet<RequiredCheck> {
        &self.required_checks
    }

    pub fn min_approvals(&self) -> NonZeroU8 {
        self.min_approvals
    }
}

/// Why a pull request may not be promoted now. Every hold found is reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hold {
    NotOpen(PullState),
    Draft,
    /// The pull request targets another branch.
    WrongBase(String),
    /// The pull request's head is not the candidate; this is the head the
    /// provider reports.
    StaleHead(GitObjectId),
    /// The authoritative branch no longer holds the expected base.
    BaseMoved(Option<GitObjectId>),
    /// The provider reports its own merge rules unsatisfied (its state).
    Protected(String),
    /// Two records with one id disagree (`check <id>` or `review <id>`).
    Contradictory(String),
    /// No run of this required check, by its producer, on the exact head.
    CheckMissing(String),
    CheckPending(String),
    CheckFailed {
        name: String,
        conclusion: String,
    },
    /// This reviewer's latest review requests changes.
    ChangesRequested(Login),
    /// Too few independent approvals of the exact head.
    Approvals {
        have: usize,
        need: u8,
    },
}

/// The independent approvals of the exact head that the gate counted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approved {
    pub reviews: Vec<Review>,
}
