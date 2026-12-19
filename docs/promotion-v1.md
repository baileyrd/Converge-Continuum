# Integration intent and conditional promotion, version 1

Implementation contract for Mill Board #910. It applies the v1.0 "Consistency
and Recovery Guarantees" (specification pp. 23–24): durable intent, conditional
promotion, outcome reconciliation and an auditable recovery protocol, not
distributed atomicity across Git and Converge metadata. It amends no approved
decision. Provider-specific mechanisms and the retry policy were left to
implementation; the choices are below.

## Crate

`crates/continuum-promotion`, depending on `continuum-authority` (#988),
`continuum-validation` (#909), `continuum-journal` (#985), `continuum-git`,
`continuum-ports` and `continuum-kernel`. Two small additive accessors were
needed elsewhere: `continuum_validation::Inputs::{repository, base}` and a
public `continuum_git::read_commit`.

- `Promotions`: projection of the journal's `promotion.*` events plus the
  commands `prepare`, `promote`, `reconcile` and `cancel`.
- `Remote`: the port to the authoritative remote (`read`, `compare_and_swap`).
- `GitRemote`: the adapter over the `git` executable.

## Protocol

1. **Prepare.** `prepare` runs the validation `gate` itself (evidence is never
   taken on trust), checks the validated repository and base equal the target,
   reads the candidate commit and requires its tree to be the validated tree and
   its first parent the expected base, then calls `Authority::authorize`. Only an
   allowed decision leads to the intent being committed. A denial is audited by
   the authority and records no intent.
2. **Attempt.** `promote` reads the remote ref first: the candidate already
   there records `Confirmed` with no update; anything other than the expected
   base records `Diverged`. Then it calls `Authority::recheck(permit)`; a denial
   returns `Denied` and records nothing here. It records the attempt, then sends
   one compare-and-swap.
3. **Confirm.** An `Updated` or `Rejected` reply is never taken as the result:
   the ref is read back. Candidate → `Confirmed`, expected base →
   `RetryEligible`, anything else → `Diverged`. A failed read-back records
   `OutcomeUnknown`.
4. **Recover.** `reconcile` resolves `Attempted` (a crash after the attempt was
   recorded) and `OutcomeUnknown` by reading the remote, with the same
   classification. A failed read records nothing. After a restart,
   `recover` settles every unfinished operation at once (`recovery-v1.md`, #911).

## Intent

Immutable, stored once as the first event of stream `promotion/<operation id>`:
the authority `Target` (repository, branch, expected base, candidate, and the
group's exact transaction versions), the validation key as an `EvidenceRef`,
the grant id, the allowed `Prepare` decision id and the actor. The operation id
is the SHA-256 of the intent's encoding under the domain tag
`converge.continuum/promotion-intent\0`. `Intent::request()` rebuilds the
authorization request, so after a restart the caller re-authorizes it for a new
permit; `promote` refuses a permit whose request differs (`PermitMismatch`).

## Phases

| Phase | Reached by | Next |
| --- | --- | --- |
| `Prepared` | intent | attempt, `Confirmed`/`Diverged` (pre-read), `Canceled` |
| `Attempted { attempt }` | attempt | any outcome; only seen after a crash |
| `OutcomeUnknown` | timeout, lost reply, failed read-back | `reconcile` only |
| `RetryEligible { attempts }` | read shows the base | attempt, pre-read outcomes, `Canceled` |
| `Confirmed` | read shows the candidate | final |
| `Diverged { observed }` | read shows anything else (`None`: ref gone) | final; replan |
| `Failed { reason }` | adapter refused before sending | final |
| `Canceled` | the intent's actor, with nothing in flight | final |

`OutcomeUnknown` cannot be retried or canceled without a read: the spec's rule
that it is never a safe-to-retry failure. A retry needs a fresh `recheck` and is
bounded by the `RetryPolicy` given to `Promotions::load` (`RetryLimit`). A retry after an unknown
outcome is itself a compare-and-swap against the base, so a delayed first update
makes the retry fail and the read-back confirm: no duplicate promotion.

## Git adapter

`git push --porcelain --no-verify --force-with-lease=refs/heads/<b>:<expected>
<url> <candidate>:refs/heads/<b>`, with no `+` refspec. The lease makes the
client refuse unless the remote advertises exactly `expected`, and sends
`expected` as the old value that `receive-pack` re-checks under the ref lock, so
the update is a compare-and-swap at the server. Before pushing, the adapter
requires the candidate to descend from `expected` (`merge-base --is-ancestor`),
so every update is a fast-forward: the lease is a precondition, never a rewrite.

Only the leased ref moves: the push passes `--no-follow-tags`,
`--recurse-submodules=no`, `-c push.followTags=false` and
`-c push.recurseSubmodules=no`, whatever the configuration says. Reads and the
update must reach one destination, so the adapter refuses (`NotSent`, or a read
error) a URL that is a configured remote name (its `pushurl` can redirect or fan
out a push), that `ls-remote --get-url` rewrites (`insteadOf`), or that a
`pushInsteadOf` prefix redirects for pushes only.

Fail-closed rules: only local paths, `file://`, `ssh://`, scp-like and `https://`
URLs are used; `http://`, remote helpers (`x::y`) and other schemes return
`NotSent`. The porcelain status line for the exact destination ref decides the
reply (` `, `*`, `+` updated; `!`, `=` rejected); no status line, a non-zero
exit without one, or a run past the timeout (the process is killed) is
`Unknown`. Reads use `ls-remote --refs` and keep only the exact ref name. Each
child clears the ambient repository variables (`clear_ambient_env`) and sets
`GIT_TERMINAL_PROMPT=0`. No credential handling changes.

The REST "update a reference" endpoint takes no expected old value, only
`force`, so it cannot establish the precondition and must not be used for
promotion. A provider that lands through its own merge (`merge-v1.md`, #916:
GitHub's pull request merge with the head pinned, so its protections run)
implements `Remote::lands`: the branch then holds a merge commit, which counts
as the candidate only if its parents are exactly `[expected base, candidate]`.
The default is `false`, so `GitRemote` is unchanged.

## Storage

| Stream | Events |
| --- | --- |
| `promotion/<operation id>` | `promotion.intent`, `promotion.attempt`, `promotion.outcome` |

Payload schema 1: big endian, length-prefixed, strict. Every command checks
the transition against the current phase and appends at the exact next stream
version, keyed `promotion/<id>/<version>`. Replay checks each event again; an
illegal transition, malformed payload, wrong schema or wrong stream confers
nothing and is listed by `Promotions::rejected`. Other kinds are skipped. A
written-in intent still needs a `Permit` (only `Authority::authorize` makes
one) and an allowed `recheck` before anything is sent.

## Validation

`crates/continuum-promotion/tests/promotion.rs`, with a real candidate validated
by `continuum-validation` and authorized by `continuum-authority`:

| Spec case | Test |
| --- | --- |
| Crash before durable intent | no intent without readiness, authorization or a matching candidate |
| Crash after intent, before update | restart, re-authorize, promote |
| Network loss after a successful update | `OutcomeUnknown`, reconcile confirms, one update sent |
| Crash after the remote applied | restart in `Attempted`, reconcile confirms, one update sent |
| Concurrent promotions | real bare remote: one confirms, the other diverges and sends nothing |
| External rewrite or deleted ref | `Diverged`, no update, halted |
| Unsupported provider | `Failed`, ref unchanged |
| Ambiguous outcome, base unchanged | read failure records nothing; reconcile → retry eligible → retry confirms |

Also: revocation caught at the boundary before any attempt; retry limit; permit
mismatch; forged transitions rejected on replay; the Git adapter refuses a stale
expectation, a non-fast-forward candidate, a base that moved between read and
update, an unsupported transport, `insteadOf`/`pushInsteadOf` rewrites, a
remote name, and `push.followTags` with an annotated tag, against real bare
repositories.

## Limitations

- The fault injection is at the port: the scripted remote applies, loses or
  crashes around the update. Transport-level faults of a real server (a reset
  after `receive-pack` commits) map to the same `Unknown` reply by design but
  are not reproduced against a real network.
- A grant is not consumed; the expected-base check stops reuse after the branch
  moves.
- The spec's metrics (recovery time, false outcomes, duplicate promotions) are
  asserted per test, not measured as a benchmark.
- Ambiguous outcomes can occur; the protocol records and reconciles them rather
  than excluding them.
