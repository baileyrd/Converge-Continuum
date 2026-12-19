//! Journal-backed integration operations: intent, attempts and observations.

use continuum_authority::{Authority, GrantId, Permit, Target};
use continuum_git::{ObjectReader, read_commit};
use continuum_journal::{
    Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, NewEvent, RecordedEvent,
    ReplayError, StreamId,
};
use continuum_ports::{AuthContext, EvidenceRef};
use continuum_validation::{Artifacts, Evidence, Inputs, gate};
use std::collections::BTreeMap;

use crate::{
    PromotionError,
    codec::{self, Event, Outcome},
    model::{Intent, Observed, Operation, OperationId, Phase, RetryPolicy},
    remote::{Cas, Remote, RemoteError},
};

const SCHEMA: u16 = 1;

/// Everything `prepare` checks before it records an intent.
pub struct Preparation<'a, A: Artifacts> {
    pub target: Target,
    pub grant: GrantId,
    /// The validation inputs the candidate was built and checked under.
    pub inputs: &'a Inputs,
    pub evidence: Option<&'a Evidence>,
    pub artifacts: &'a A,
}

/// Every integration operation in one journal, as a projection of its
/// `promotion.*` events. Each call first catches up from the last cursor.
#[derive(Debug)]
pub struct Promotions {
    cursor: Cursor,
    operations: BTreeMap<OperationId, Operation>,
    pub(crate) retry: RetryPolicy,
    /// Sequence numbers of `promotion.*` events that are not legal transitions.
    rejected: Vec<u64>,
}

impl Promotions {
    /// Rebuild every operation from the whole journal. `retry` bounds the
    /// conditional updates any one operation may send.
    pub fn load(journal: &Journal, retry: RetryPolicy) -> Result<Self, PromotionError> {
        let mut promotions = Self {
            cursor: Cursor::START,
            operations: BTreeMap::new(),
            retry,
            rejected: Vec::new(),
        };
        promotions.sync(journal)?;
        Ok(promotions)
    }

    pub fn get(&self, id: &OperationId) -> Option<&Operation> {
        self.operations.get(id)
    }

    /// Operations not in a final phase: what recovery must look at after a restart.
    pub fn pending(&self) -> impl Iterator<Item = &Operation> {
        self.operations.values().filter(|op| !op.phase.is_final())
    }

    /// Journal positions of `promotion.*` events refused on replay.
    pub fn rejected(&self) -> &[u64] {
        &self.rejected
    }

    /// Gate readiness, check the candidate commit, authorize, and durably record
    /// the intent. Nothing is recorded here unless all of that passes; the
    /// authority audits its own decision either way.
    ///
    /// The candidate must be a commit whose tree is the validated tree and whose
    /// first parent is the expected base, so promotion is a fast-forward.
    pub fn prepare<A: Artifacts>(
        &mut self,
        journal: &mut Journal,
        authority: &mut Authority,
        auth: &AuthContext,
        objects: &mut dyn ObjectReader,
        preparation: Preparation<'_, A>,
    ) -> Result<(OperationId, Permit), PromotionError> {
        let Preparation {
            target,
            grant,
            inputs,
            evidence,
            artifacts,
        } = preparation;
        let ready = gate(inputs, evidence, artifacts).map_err(PromotionError::NotReady)?;
        check_candidate(&target, inputs, objects)?;
        let intent_request = continuum_authority::Request {
            target,
            evidence: vec![EvidenceRef(*ready.key.digest())],
            grant: Some(grant),
        };
        let (decision, permit) = authority.authorize(journal, auth, intent_request.clone())?;
        let Some(permit) = permit else {
            return Err(PromotionError::Denied(Box::new(decision)));
        };
        let intent = Intent {
            target: intent_request.target,
            validation: intent_request.evidence[0],
            grant,
            authorization: decision.id,
            actor: auth.principal().clone(),
        };
        let id = codec::operation_id(&intent);
        self.sync(journal)?;
        if !self.operations.contains_key(&id) {
            self.commit(journal, id, Event::Intent(Box::new(intent)))?;
        }
        Ok((id, permit))
    }

    /// Attempt the conditional ref update for a prepared or retry-eligible
    /// operation, and record what happened.
    ///
    /// Reads the remote first: the candidate already there confirms without an
    /// update, anything but the expected base is divergence. Then re-checks the
    /// permit at the promotion boundary, records the attempt, and sends one
    /// compare-and-swap. The reply is never taken as confirmation on its own: the
    /// ref is read back, and an unreadable or ambiguous result is
    /// [`Phase::OutcomeUnknown`].
    pub fn promote(
        &mut self,
        journal: &mut Journal,
        authority: &mut Authority,
        auth: &AuthContext,
        permit: &Permit,
        remote: &mut dyn Remote,
        id: &OperationId,
    ) -> Result<Phase, PromotionError> {
        let op = self.current(journal, id)?;
        if !matches!(op.phase, Phase::Prepared | Phase::RetryEligible { .. }) {
            return Err(wrong(op.phase, "promote"));
        }
        if op.attempts >= self.retry.max_attempts.get() {
            return Err(PromotionError::RetryLimit {
                attempts: op.attempts,
            });
        }
        if *permit.request() != op.intent.request() {
            return Err(PromotionError::PermitMismatch);
        }
        if remote.repository() != &op.intent.target.repository {
            return Err(PromotionError::WrongRemote);
        }
        let target = &op.intent.target;
        match observe(remote, &op.intent).map_err(PromotionError::Remote)? {
            Observed::Candidate => return self.finish(journal, id, Outcome::Confirmed),
            Observed::Other(seen) => return self.finish(journal, id, Outcome::Diverged(seen)),
            Observed::Base => {}
        }
        let decision = authority.recheck(journal, auth, permit)?;
        if !decision.allowed() {
            return Err(PromotionError::Denied(Box::new(decision)));
        }
        let attempt = op.attempts + 1;
        self.commit(
            journal,
            *id,
            Event::Attempt {
                attempt,
                decision: decision.id,
            },
        )?;
        let outcome =
            match remote.compare_and_swap(&target.branch, &target.expected_base, &target.candidate)
            {
                Cas::Updated | Cas::Rejected(_) => read_back(remote, &op.intent),
                Cas::NotSent(why) => Outcome::Failed(codec::reason(&why)),
                Cas::Unknown(why) => Outcome::Unknown(codec::reason(&why)),
            };
        self.finish(journal, id, outcome)
    }

    /// Resolve an attempt whose outcome was not recorded or is unknown, from the
    /// authoritative remote: candidate confirms, expected base makes it retry
    /// eligible, anything else is divergence. A failed read records nothing.
    pub fn reconcile(
        &mut self,
        journal: &mut Journal,
        remote: &mut dyn Remote,
        id: &OperationId,
    ) -> Result<Phase, PromotionError> {
        let op = self.current(journal, id)?;
        if !matches!(
            op.phase,
            Phase::Attempted { .. } | Phase::OutcomeUnknown { .. }
        ) {
            return Err(wrong(op.phase, "reconcile"));
        }
        if remote.repository() != &op.intent.target.repository {
            return Err(PromotionError::WrongRemote);
        }
        let seen = observe(remote, &op.intent).map_err(PromotionError::Remote)?;
        self.finish(journal, id, outcome(seen))
    }

    /// Cancel an operation with no update in flight. Only the intent's actor may.
    pub fn cancel(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        id: &OperationId,
    ) -> Result<Phase, PromotionError> {
        let op = self.current(journal, id)?;
        if auth.principal() != &op.intent.actor {
            return Err(PromotionError::Invalid("canceler: not the intent's actor"));
        }
        self.finish(journal, id, Outcome::Canceled(auth.principal().clone()))
    }

    pub(crate) fn current(
        &mut self,
        journal: &Journal,
        id: &OperationId,
    ) -> Result<Operation, PromotionError> {
        self.sync(journal)?;
        self.operations
            .get(id)
            .cloned()
            .ok_or(PromotionError::UnknownOperation)
    }

    pub(crate) fn finish(
        &mut self,
        journal: &mut Journal,
        id: &OperationId,
        outcome: Outcome,
    ) -> Result<Phase, PromotionError> {
        self.commit(journal, *id, Event::Outcome(outcome))?;
        self.operations
            .get(id)
            .map(|op| op.phase.clone())
            .ok_or(PromotionError::UnknownOperation)
    }

    /// Check `event` against the operation's phase, then append it at the next
    /// stream position. A concurrent writer makes the append fail; either way
    /// state catches up.
    fn commit(
        &mut self,
        journal: &mut Journal,
        id: OperationId,
        event: Event,
    ) -> Result<(), PromotionError> {
        let phase = self.operations.get(&id).map(|op| (&op.phase, op.attempts));
        if let Err(why) = next(phase, &event) {
            return Err(match phase {
                Some((phase, _)) => wrong(phase.clone(), why),
                None => PromotionError::UnknownOperation,
            });
        }
        let stream = stream(&id)?;
        let position = journal.stream_version(&stream);
        let expected = match position {
            0 => ExpectedVersion::NoStream,
            n => ExpectedVersion::Exact(n),
        };
        let key = CommandKey::new(format!("promotion/{}/{}", id.hex(), position + 1))
            .map_err(|_| PromotionError::Invalid("command key"))?;
        let command = Command {
            key,
            stream,
            expected,
            events: vec![NewEvent {
                kind: EventKind::new(event.kind()).map_err(|_| PromotionError::Invalid("kind"))?,
                schema: SCHEMA,
                artifacts: Vec::new(),
                payload: event.encode(),
            }],
        };
        let appended = journal.append(command);
        self.sync(journal)?;
        appended.map(|_| ()).map_err(PromotionError::Journal)
    }

    /// Apply events after the cursor; keep the result only if replay completes.
    pub(crate) fn sync(&mut self, journal: &Journal) -> Result<(), PromotionError> {
        let mut operations = self.operations.clone();
        let mut rejected = self.rejected.clone();
        let cursor = journal
            .replay(self.cursor, |recorded| {
                apply(&mut operations, &mut rejected, recorded);
                Ok::<(), std::convert::Infallible>(())
            })
            .map_err(|e| match e {
                ReplayError::Journal(e) => PromotionError::Journal(e),
                ReplayError::Apply(never) => match never {},
            })?;
        self.operations = operations;
        self.rejected = rejected;
        self.cursor = cursor;
        Ok(())
    }
}

fn wrong(phase: Phase, command: &'static str) -> PromotionError {
    PromotionError::WrongPhase { phase, command }
}

fn stream(id: &OperationId) -> Result<StreamId, PromotionError> {
    StreamId::new(format!("promotion/{}", id.hex())).map_err(|_| PromotionError::Invalid("stream"))
}

fn check_candidate(
    target: &Target,
    inputs: &Inputs,
    objects: &mut dyn ObjectReader,
) -> Result<(), PromotionError> {
    if inputs.repository() != target.repository.as_str() {
        return Err(PromotionError::Mismatch("validated repository"));
    }
    if inputs.base() != &target.expected_base {
        return Err(PromotionError::Mismatch("validated base"));
    }
    let commit = read_commit(objects, &target.candidate).map_err(PromotionError::Git)?;
    if &commit.tree != inputs.tree() {
        return Err(PromotionError::Mismatch("candidate tree"));
    }
    if commit.parents.first() != Some(&target.expected_base) {
        return Err(PromotionError::Mismatch("candidate first parent"));
    }
    Ok(())
}

/// Read the branch and classify it against `intent`. A head that is neither
/// base nor candidate is the candidate landing if the remote says it lands it
/// ([`Remote::lands`], e.g. a provider's merge commit of exactly base and
/// candidate).
pub(crate) fn observe(remote: &mut dyn Remote, intent: &Intent) -> Result<Observed, RemoteError> {
    let target = &intent.target;
    let seen = remote.read(&target.branch)?;
    Ok(match Observed::of(intent, seen) {
        Observed::Other(Some(head))
            if remote.lands(&head, &target.expected_base, &target.candidate)? =>
        {
            Observed::Candidate
        }
        observed => observed,
    })
}

pub(crate) fn outcome(observed: Observed) -> Outcome {
    match observed {
        Observed::Candidate => Outcome::Confirmed,
        Observed::Base => Outcome::BaseUnchanged,
        Observed::Other(seen) => Outcome::Diverged(seen),
    }
}

fn read_back(remote: &mut dyn Remote, intent: &Intent) -> Outcome {
    match observe(remote, intent) {
        Ok(seen) => outcome(seen),
        Err(e) => Outcome::Unknown(codec::reason(&format!("read back failed: {e}"))),
    }
}

/// The phase `event` moves an operation to, or why it is not a legal
/// transition. Commands check this before writing; replay checks it again.
fn next(current: Option<(&Phase, u32)>, event: &Event) -> Result<(Phase, u32), &'static str> {
    let Some((phase, attempts)) = current else {
        return match event {
            Event::Intent(_) => Ok((Phase::Prepared, 0)),
            _ => Err("event before intent"),
        };
    };
    use Phase as P;
    let settled = matches!(phase, P::Prepared | P::RetryEligible { .. });
    let in_flight = matches!(phase, P::Attempted { .. } | P::OutcomeUnknown { .. });
    let to = match event {
        Event::Intent(_) => return Err("intent"),
        Event::Attempt { attempt, .. } if settled && *attempt == attempts + 1 => {
            return Ok((P::Attempted { attempt: *attempt }, *attempt));
        }
        Event::Attempt { .. } => return Err("attempt"),
        Event::Outcome(o) => o,
    };
    let phase = match to {
        Outcome::Confirmed if settled || in_flight => P::Confirmed,
        Outcome::Diverged(seen) if settled || in_flight => P::Diverged {
            observed: seen.clone(),
        },
        Outcome::BaseUnchanged if in_flight => P::RetryEligible { attempts },
        Outcome::Unknown(reason) if matches!(phase, P::Attempted { .. }) => P::OutcomeUnknown {
            attempt: attempts,
            reason: reason.clone(),
        },
        Outcome::Failed(reason) if matches!(phase, P::Attempted { .. }) => P::Failed {
            reason: reason.clone(),
        },
        Outcome::Canceled(_) if settled => P::Canceled,
        Outcome::Canceled(_) => return Err("cancel"),
        _ => return Err("outcome"),
    };
    Ok((phase, attempts))
}

/// Apply one recorded event. A malformed or illegal `promotion.*` event, or one
/// on the wrong stream, confers nothing and is listed as rejected; other kinds
/// are skipped, so the journal is shared.
fn apply(
    operations: &mut BTreeMap<OperationId, Operation>,
    rejected: &mut Vec<u64>,
    recorded: &RecordedEvent,
) {
    let Some(decoded) = Event::decode(recorded.kind.as_str(), &recorded.payload) else {
        return;
    };
    let accepted = decoded
        .ok()
        .filter(|_| recorded.schema == SCHEMA)
        .and_then(|event| {
            let id = match &event {
                Event::Intent(intent) => codec::operation_id(intent),
                _ => recorded
                    .stream
                    .as_str()
                    .strip_prefix("promotion/")
                    .and_then(parse_hex)
                    .map(OperationId)?,
            };
            if recorded.stream.as_str() != format!("promotion/{}", id.hex()) {
                return None;
            }
            let op = operations.get(&id);
            let (phase, attempts) = next(op.map(|op| (&op.phase, op.attempts)), &event).ok()?;
            Some((id, event, phase, attempts))
        });
    let Some((id, event, phase, attempts)) = accepted else {
        rejected.push(recorded.seq);
        return;
    };
    match event {
        Event::Intent(intent) => {
            operations.insert(
                id,
                Operation {
                    id,
                    intent: *intent,
                    phase,
                    attempts,
                },
            );
        }
        _ => {
            if let Some(op) = operations.get_mut(&id) {
                op.phase = phase;
                op.attempts = attempts;
            }
        }
    }
}

fn parse_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in text.as_bytes().chunks(2).enumerate() {
        let s = std::str::from_utf8(pair).ok()?;
        out[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}
