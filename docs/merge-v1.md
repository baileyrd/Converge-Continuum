# Git review and merge path, version 1

Implementation contract for Mill Board #916 (M4). Code: `crates/continuum-merge`.
It applies the card's acceptance: Git first for branches, PRs, CI and merge
outcomes; independent review and approval enforced; no forced merge. It reuses
#988 (`continuum-authority`) and the #910/#911 conditional promotion and
reconciliation protocol (`continuum-promotion`).

Decision (Nano, 2026-12-19): a pull request lands through the provider's
native merge, never by a direct ref update, so the provider's protections
(branch protection, rulesets, code owners, bypass lists) are enforced by the
provider at the moment of the merge. This amends `promotion-v1.md`'s rule that
a GitHub adapter must use the Git transport; see "Promotion protocol change".

## Ports

`Hosting` is the provider port: pull request, check runs for one exact commit,
reviews, the branch head, a commit's parents, and one write, `merge(pull,
head)`, which merges only if the pull request's head is still exactly `head`.

`HostedRemote` is the promotion protocol's `Remote` over `Hosting`. `read` is
the provider's branch; `compare_and_swap(branch, expected, head)` re-reads the
branch, refuses (`Rejected`) unless it holds `expected`, then calls `merge`.
There is no other write, so a direct push is not reachable from this path.

`GitHub<F: Fetch>` implements `Hosting` over REST (`GhCli` = `gh api`):

| Call | Request |
| --- | --- |
| pull | `GET pulls/{n}` |
| checks | `GET commits/{sha}/check-runs` (`per_page=100&page=N`, ≤ 50 pages) |
| reviews | `GET pulls/{n}/reviews` (same paging; `PENDING` dropped) |
| branch | `GET git/ref/heads/{b}`: exact ref name, commit object; 404 is absent |
| parents | `GET git/commits/{sha}` |
| merge | `PUT pulls/{n}/merge` `{"sha": head, "merge_method": "merge"}` |

Merge replies: 200 with `merged: true` is `Updated`; any 4xx (405 not
mergeable or protected, 409 head moved, 422, 403, 404) is `Rejected`; a 5xx, no
response, or any other reply is `Unknown`, because GitHub may have merged.
Decoding is strict: unknown review states, a completed check without a
conclusion, a check without its app id and missing fields are refused. No
credential handling changes.

## The gate

`assess(rules, target, observation)` is pure. `Rules` name at least one required
check, each bound to the one producer trusted to report it (`RequiredCheck {
name, app }`, the GitHub App id), and a minimum of approvals. The candidate is
ready only if all of these hold; otherwise every failing reason is a `Hold`:

- the pull request is open, not a draft, and targets `target.branch`;
- its head is exactly `target.candidate` (`StaleHead`);
- the branch still holds `target.expected_base` (`BaseMoved`);
- GitHub's `mergeable_state` is `clean`, `unstable` or `has_hooks` (`Protected`
  otherwise, including `blocked`, `behind`, `dirty`, `unknown` and missing): an
  early, read-only view of the protections GitHub enforces again at the merge;
- no two records share an id with different contents (`Contradictory`);
- the latest run (highest id) of each required check, from its producer, on
  the candidate succeeded; pending, failed, cancelled, neutral and skipped all
  hold, and runs on other commits never count;
- no reviewer's latest decisive review requests changes;
- at least `min_approvals` reviewers other than the author approved the
  candidate commit itself. An approval of an earlier head is stale.

The gate is a preflight. It never authorizes skipping the provider's merge: the
merge is the only way the branch moves, and the provider decides it.

## Flow

1. `Merges::prepare` reads the provider (`observe`), runs the gate, then
   `Promotions::prepare` (validation gate, candidate commit check,
   `Authority::authorize`), then writes the link. A hold, a failed read or a
   denial records nothing here; the authority audits its own decision.
2. `Merges::promote` reads again and re-runs the gate, then
   `Promotions::promote` over a `HostedRemote`: authority `recheck`, attempt
   recorded, one pinned-head merge, read back. A pushed head, a moved base, a
   re-run check or a new change request since preparing holds with nothing
   sent. If the branch already holds the landing, the gate is skipped and the
   remote is confirm-only (its update is always `NotSent`): it confirms if the
   landing is still there, and records `Failed` unsent if the branch went back
   to the base in between.
3. An unknown outcome stays `OutcomeUnknown` until `Merges::reconcile` reads the
   branch, or `Promotions::recover` after a restart, given
   `HostedRemote::new(hosting, pull)`, which only reads.

## What counts as landed

The branch holds a merge commit, not the head itself. `HostedRemote::lands`
accepts exactly a commit whose parents are `[expected base, head]`. A merge
onto a branch that moved between the remote's read and the merge (parents
`[other, head]`), a squash or a rebase lands something that was not validated
and is recorded as `Diverged`, never `Confirmed`; it cannot be undone from here,
so halt and replan. GitHub's "require branches to be up to date" protection
makes GitHub refuse that race itself.

## Promotion protocol change

`continuum_promotion::Remote` gains `lands(head, base, candidate)`, default
`false`, asked only when the branch holds neither base nor candidate. Promote's
pre-read, the read-back, reconcile and recover all classify through it, so a
provider merge commit of exactly base and candidate is `Confirmed`. `GitRemote`
keeps the default and is unchanged.

## Traceability

| Stream | Events |
| --- | --- |
| `merge/<operation id>` | 1 `merge.link` (job id, pull request, head); 2 `merge.landed` (merge commit) |

Payload schema 1, strict lengths: job (32 bytes), pull number (u64 big
endian), then an object id as format byte and bytes. The link is written once
(`NoStream`, key `merge/<op>/link`); an identical retry replays, another job or
pull request for the same operation is `LinkConflict`. `merge.landed` is
written after a confirmed `promote` or `reconcile`. `Merges::trace` gives job →
pull request → operation → phase → merge commit. A Mill Board card reaches the
job through the job's subject (`mill-board/card/<uuid>`, #915).

## Validation

`crates/continuum-merge/tests/merge.rs` reuses the promotion fixture (a real
validated candidate and authority grant) with a scripted provider that keeps a
branch and commit graph and merges with merge commits:

| Case | Test |
| --- | --- |
| Traceable PR to merge commit | native merge confirms; parents `[base, head]`; trace survives restart |
| Stale head | held before preparing (nothing recorded) and at promote (nothing sent) |
| Changed base | held before preparing and at promote; moved during the merge is `Diverged` |
| Missing approval | none, author-only, stale-head approval; provider-approved but no authority approval is `Denied` |
| Failed checks | failed, missing on the head, re-run pending at promote |
| Ambiguous provider outcome | provider unreadable records nothing; lost merge reply stays unmerged until reconcile, and recover after restart confirms one merge |
| Provider protection | `mergeable_state` blocked holds; a merge refused at merge time lands nothing |

Also: a squash is not a landing; a head already landed confirms unsent and one
reverted before the protocol's read is refused unsent; adapters for another
repository are refused; one link per operation. Unit tests cover the gate, the
GitHub decoding, paging, branch, parents and merge replies, and the codecs.

## Limitations

- `GitHub` is tested against canned responses, not the live API.
- Only check runs are read; a required check reported only as a legacy status
  reads as missing (fails closed).
- `merge_method=merge` only: a repository that disallows merge commits refuses
  every merge (`Rejected`, then retry eligible until the retry limit).
- The `Fetch`/`GhCli` adapter overlaps `continuum-history`'s read-only one.
- No Level 3: every promotion still needs a manual grant (#988).
