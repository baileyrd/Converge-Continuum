//! The promotion protocol end to end: a real candidate validated by
//! `continuum-validation`, authorized by `continuum-authority`, recorded in the
//! journal, and promoted through a scripted remote (fault injection) or a real
//! bare repository.
mod common;

use common::*;

#[test]
fn intent_is_durable_before_the_update_and_the_real_remote_confirms() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let op = f.promotions.get(&id).expect("op").clone();
    assert_eq!(op.phase, Phase::Prepared);
    assert_eq!(op.intent.target.candidate, candidate);
    assert_eq!(op.intent.target.expected_base, f.base);
    assert_eq!(op.intent.validation.0, *f.inputs.key().digest());
    assert_eq!(f.remote_main(), f.main, "preparing touches nothing remote");

    let mut remote = f.git_remote();
    assert_eq!(
        f.promote(&permit, &mut remote, &id).expect("promote"),
        Phase::Confirmed
    );
    assert_eq!(f.remote_main(), continuum_git::hex(&candidate));
    f.restart();
    let op = f.promotions.get(&id).expect("op");
    assert_eq!((op.phase.clone(), op.attempts), (Phase::Confirmed, 1));
    assert!(f.promotions.rejected().is_empty());
}

#[test]
fn concurrent_promotions_on_one_base_let_only_one_win() {
    let mut f = Fixture::new();
    let (c1, c2) = (f.candidate("c1"), f.candidate("c2"));
    let (first, p1) = f.prepare(&c1).expect("prepare 1");
    let (second, p2) = f.prepare(&c2).expect("prepare 2");
    let mut remote = f.git_remote();
    assert_eq!(
        f.promote(&p1, &mut remote, &first).expect("first"),
        Phase::Confirmed
    );
    assert_eq!(
        f.promote(&p2, &mut remote, &second).expect("second"),
        Phase::Diverged {
            observed: Some(c1.clone())
        }
    );
    assert_eq!(f.remote_main(), continuum_git::hex(&c1));
    assert_eq!(
        f.promotions.get(&second).expect("op").attempts,
        0,
        "the loser sent nothing"
    );
}

#[test]
fn the_git_adapter_never_overwrites_and_fails_closed() {
    let f = Fixture::new();
    let branch = Branch::new("main").expect("branch");
    let candidate = f.candidate("c1");
    let mut remote = f.git_remote();
    // Stale expectation: the lease refuses, the ref is untouched.
    let wrong = f.candidate("unrelated-base");
    assert!(matches!(
        remote.compare_and_swap(&branch, &wrong, &candidate),
        Cas::Rejected(_) | Cas::NotSent(_)
    ));
    assert_eq!(f.remote_main(), f.main);
    // Not a fast-forward of the expected base: never sent.
    let orphan = f
        .repo
        .oid(&f.repo.git(&["commit-tree", &f.tree, "-m", "orphan"], b""));
    assert!(matches!(
        remote.compare_and_swap(&branch, &f.base, &orphan),
        Cas::NotSent(_)
    ));
    // Base moved between read and update: rejected by the lease.
    let mut racing = f.git_remote();
    assert_eq!(
        racing.compare_and_swap(&branch, &f.base, &candidate),
        Cas::Updated
    );
    let late = f.candidate("late");
    assert!(matches!(
        remote.compare_and_swap(&branch, &f.base, &late),
        Cas::Rejected(_)
    ));
    assert_eq!(f.remote_main(), continuum_git::hex(&candidate));
    // A transport without a locked old-value check is refused before sending.
    let mut plain = GitRemote::new(
        repo_id(),
        &f.repo.dir(),
        "http://example.invalid/r",
        Duration::from_secs(5),
    );
    assert!(matches!(
        plain.compare_and_swap(&branch, &candidate, &late),
        Cas::NotSent(_)
    ));
    // An unreachable remote cannot be read.
    let mut gone = GitRemote::new(
        repo_id(),
        &f.repo.dir(),
        "/nonexistent/remote.git",
        Duration::from_secs(5),
    );
    assert!(gone.read(&branch).is_err());
}

#[test]
fn a_lost_response_after_success_is_unknown_then_confirmed_without_a_second_update() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.base).then(&[Step::ApplyThenLose]);
    // An unknown reply is recorded as such, never as success or failure.
    let phase = f.promote(&permit, &mut remote, &id).expect("promote");
    assert!(
        matches!(phase, Phase::OutcomeUnknown { attempt: 1, .. }),
        "{phase:?}"
    );
    // Reconciliation reads the candidate and confirms without updating again.
    assert_eq!(
        f.promotions
            .reconcile(&mut f.journal, &mut remote, &id)
            .expect("reconcile"),
        Phase::Confirmed
    );
    assert_eq!(remote.sent, 1);
}

#[test]
fn an_unreadable_remote_after_an_ambiguous_reply_is_outcome_unknown_until_reconciled() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.base).then(&[Step::Lose]);
    let phase = f.promote(&permit, &mut remote, &id).expect("promote");
    assert!(
        matches!(phase, Phase::OutcomeUnknown { attempt: 1, .. }),
        "{phase:?}"
    );
    // Unknown is never retried blind, nor cancelled.
    assert!(matches!(
        f.promote(&permit, &mut remote, &id),
        Err(PromotionError::WrongPhase { .. })
    ));
    assert!(matches!(
        f.promotions.cancel(&mut f.journal, &auth("bot", true), &id),
        Err(PromotionError::WrongPhase { .. })
    ));
    // A failed read records nothing.
    remote.read_fails = true;
    assert!(matches!(
        f.promotions.reconcile(&mut f.journal, &mut remote, &id),
        Err(PromotionError::Remote(_))
    ));
    assert!(matches!(f.phase(&id), Phase::OutcomeUnknown { .. }));
    // Base unchanged: retry is eligible, and the retry confirms.
    remote.read_fails = false;
    assert_eq!(
        f.promotions
            .reconcile(&mut f.journal, &mut remote, &id)
            .expect("reconcile"),
        Phase::RetryEligible { attempts: 1 }
    );
    assert_eq!(
        f.promote(&permit, &mut remote, &id).expect("retry"),
        Phase::Confirmed
    );
    assert_eq!(f.promotions.get(&id).expect("op").attempts, 2);
}

#[test]
fn a_crash_after_intent_resumes_from_prepared_with_a_new_permit() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, _lost) = f.prepare(&candidate).expect("prepare");
    f.restart();
    let pending: Vec<_> = f.promotions.pending().map(|op| op.id).collect();
    assert_eq!(pending, vec![id]);
    let intent = f.promotions.get(&id).expect("op").intent.clone();
    let (_, permit) = f
        .authority
        .authorize(&mut f.journal, &auth("bot", true), intent.request())
        .expect("authorize");
    let permit = permit.expect("allowed");
    let mut remote = Scripted::at(&f.base);
    assert_eq!(
        f.promote(&permit, &mut remote, &id).expect("promote"),
        Phase::Confirmed
    );
}

#[test]
fn a_crash_after_the_remote_applied_reconciles_to_confirmed() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.base).then(&[Step::ApplyThenCrash]);
    let crashed = catch_unwind(AssertUnwindSafe(|| f.promote(&permit, &mut remote, &id)));
    assert!(crashed.is_err());
    f.restart();
    assert_eq!(f.phase(&id), Phase::Attempted { attempt: 1 });
    assert_eq!(
        f.promotions
            .reconcile(&mut f.journal, &mut remote, &id)
            .expect("reconcile"),
        Phase::Confirmed
    );
    assert_eq!(remote.sent, 1, "no duplicate promotion");
}

#[test]
fn an_external_rewrite_is_divergence_and_halts() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.candidate("someone else"));
    let phase = f.promote(&permit, &mut remote, &id).expect("promote");
    assert!(matches!(phase, Phase::Diverged { observed: Some(_) }));
    assert_eq!(remote.sent, 0);
    assert!(matches!(
        f.promote(&permit, &mut remote, &id),
        Err(PromotionError::WrongPhase { .. })
    ));
    // A deleted branch is divergence too.
    let (id2, permit2) = f.prepare(&f.candidate("c2")).expect("prepare 2");
    let mut deleted = Scripted::at(&f.base);
    deleted.value = None;
    assert_eq!(
        f.promote(&permit2, &mut deleted, &id2).expect("promote"),
        Phase::Diverged { observed: None }
    );
}

#[test]
fn an_unsupported_provider_fails_closed_and_sends_nothing() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.base).then(&[Step::Unsupported]);
    let phase = f.promote(&permit, &mut remote, &id).expect("promote");
    assert!(matches!(phase, Phase::Failed { .. }), "{phase:?}");
    assert_eq!(remote.value, Some(f.base.clone()));
}

#[test]
fn a_revoked_grant_is_caught_at_the_boundary_before_any_attempt() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let grant = f.promotions.get(&id).expect("op").intent.grant;
    f.authority
        .revoke(&mut f.journal, &auth("bob", false), &grant)
        .expect("revoke");
    let mut remote = Scripted::at(&f.base);
    assert!(matches!(
        f.promote(&permit, &mut remote, &id),
        Err(PromotionError::Denied(_))
    ));
    assert_eq!((f.phase(&id), remote.sent), (Phase::Prepared, 0));
    assert_eq!(
        f.promotions
            .cancel(&mut f.journal, &auth("bot", true), &id)
            .expect("cancel"),
        Phase::Canceled
    );
}

#[test]
fn nothing_is_recorded_without_readiness_authorization_or_a_matching_candidate() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let target = f.target(&candidate);
    let grant = f.grant(&target);
    assert!(matches!(
        f.prepare_with(target.clone(), grant, None),
        Err(PromotionError::NotReady(_))
    ));
    // A grant for another candidate does not authorize this one.
    let other = f.target(&f.candidate("c2"));
    assert!(matches!(
        f.prepare_with(other, grant, Some(&f.evidence.clone())),
        Err(PromotionError::Denied(_))
    ));
    // The candidate must carry the validated tree on the expected base.
    let wrong_tree = f
        .repo
        .git(&["rev-parse", &format!("{}^{{tree}}", f.main)], b"");
    let bad = f.repo.oid(
        &f.repo
            .git(&["commit-tree", &wrong_tree, "-p", &f.main, "-m", "x"], b""),
    );
    let bad_target = f.target(&bad);
    let bad_grant = f.grant(&bad_target);
    assert!(matches!(
        f.prepare_with(bad_target, bad_grant, Some(&f.evidence.clone())),
        Err(PromotionError::Mismatch("candidate tree"))
    ));
    assert_eq!(f.promotions.pending().count(), 0);
}

#[test]
fn retries_stop_at_the_policy_limit_and_permits_must_match_the_intent() {
    let mut f = Fixture::new();
    let (c1, c2) = (f.candidate("c1"), f.candidate("c2"));
    let (id, permit) = f.prepare(&c1).expect("prepare");
    let (_, other_permit) = f.prepare(&c2).expect("prepare 2");
    let mut remote = Scripted::at(&f.base).then(&[Step::Lose]);
    assert!(matches!(
        f.promote(&other_permit, &mut remote, &id),
        Err(PromotionError::PermitMismatch)
    ));
    f.promote(&permit, &mut remote, &id).expect("attempt 1");
    f.promotions
        .reconcile(&mut f.journal, &mut remote, &id)
        .expect("reconcile");
    f.promotions = Promotions::load(&f.journal, retries(1)).expect("reload");
    assert!(matches!(
        f.promote(&permit, &mut remote, &id),
        Err(PromotionError::RetryLimit { attempts: 1 })
    ));
}

#[test]
fn forged_transitions_written_straight_to_the_journal_confer_nothing() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, _) = f.prepare(&candidate).expect("prepare");
    let stream = StreamId::new(format!("promotion/{}", id.hex())).expect("stream");
    // An attempt numbered 5 skips attempts 1 to 4; outcome tag 9 does not exist.
    let forged = [
        (
            1u8,
            vec![0, 0, 0, 5]
                .into_iter()
                .chain([7u8; 32])
                .collect::<Vec<_>>(),
        ),
        (2, vec![9]),
    ];
    for (n, (kind, payload)) in forged.into_iter().enumerate() {
        let kind = ["", "promotion.attempt", "promotion.outcome"][kind as usize];
        let position = f.journal.stream_version(&stream);
        f.journal
            .append(Command {
                key: CommandKey::new(format!("forged/{n}")).expect("key"),
                stream: stream.clone(),
                expected: ExpectedVersion::Exact(position),
                events: vec![NewEvent {
                    kind: EventKind::new(kind).expect("kind"),
                    schema: 1,
                    artifacts: Vec::new(),
                    payload,
                }],
            })
            .expect("append");
    }
    f.restart();
    assert_eq!(f.phase(&id), Phase::Prepared);
    assert_eq!(f.promotions.rejected().len(), 2);
}

#[test]
fn configuration_cannot_redirect_or_widen_the_update() {
    let f = Fixture::new();
    let branch = Branch::new("main").expect("branch");
    let url = f.remote_dir.to_string_lossy().into_owned();
    let decoy = f.repo.root.join("decoy.git");
    support::run(
        &f.repo.root,
        &["init", "--quiet", "--bare", "decoy.git"],
        b"",
        None,
    )
    .expect("init decoy");
    let decoy = decoy.to_string_lossy().into_owned();
    let config = |args: &[&str]| f.repo.git(&[&["config"][..], args].concat(), b"");
    let unset = |key: &str| f.repo.git(&["config", "--unset-all", key], b"");
    let candidate = f.candidate("c1");

    // pushInsteadOf would send the update elsewhere than reads look.
    config(&[&format!("url.{decoy}.pushInsteadOf"), &url]);
    let mut remote = f.git_remote();
    assert!(remote.read(&branch).is_err());
    assert!(matches!(
        remote.compare_and_swap(&branch, &f.base, &candidate),
        Cas::NotSent(_)
    ));
    unset(&format!("url.{decoy}.pushinsteadof"));
    // insteadOf rewrites both, to a destination nobody named.
    config(&[&format!("url.{decoy}.insteadOf"), &url]);
    assert!(f.git_remote().read(&branch).is_err());
    unset(&format!("url.{decoy}.insteadof"));
    // A remote name can carry several push URLs.
    f.repo.git(&["remote", "add", "origin", &url], b"");
    let mut named = GitRemote::new(repo_id(), &f.repo.dir(), "origin", Duration::from_secs(30));
    assert!(matches!(
        named.compare_and_swap(&branch, &f.base, &candidate),
        Cas::NotSent(_)
    ));
    assert_eq!(f.remote_main(), f.main, "nothing was pushed");

    // push.followTags would publish an annotated tag on the candidate.
    f.repo.git(
        &[
            "tag",
            "-a",
            "-m",
            "t",
            "v1",
            &continuum_git::hex(&candidate),
        ],
        b"",
    );
    config(&["push.followTags", "true"]);
    assert_eq!(
        f.git_remote()
            .compare_and_swap(&branch, &f.base, &candidate),
        Cas::Updated
    );
    let tags = support::run(&f.remote_dir, &["tag", "--list"], b"", None).expect("tags");
    assert_eq!(tags, "", "only the leased branch moved");
}

#[test]
fn a_head_the_remote_says_lands_the_candidate_confirms_and_others_diverge() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let merge = f.candidate("provider merge commit");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&merge);
    remote.landing = Some(merge.clone());
    assert_eq!(
        f.promote(&permit, &mut remote, &id).expect("promote"),
        Phase::Confirmed
    );
    assert_eq!(remote.sent, 0);

    let other = f.candidate("c2");
    let (id, permit) = f.prepare(&other).expect("prepare");
    let mut remote = Scripted::at(&merge);
    assert_eq!(
        f.promote(&permit, &mut remote, &id).expect("promote"),
        Phase::Diverged {
            observed: Some(merge)
        }
    );
}
