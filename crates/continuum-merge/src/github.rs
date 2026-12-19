//! [`Hosting`] over GitHub's REST API, through a [`Fetch`] port.
//!
//! Reads are GETs: the pull request, the check runs for one commit, the
//! reviews (paginated with explicit `page=N`), the branch and a commit's
//! parents. The one write is `PUT pulls/{n}/merge` with `sha` pinned to the
//! reviewed head and `merge_method=merge`, so GitHub applies its own
//! protections and lands the head as the merge commit's second parent.
//! Authentication is the fetcher's; [`GhCli`] uses whatever `gh` already holds
//! and handles no credentials.

use continuum_kernel::GitObjectId;
use continuum_ports::RepositoryId;
use continuum_promotion::Cas;
use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Stdio};

use crate::hosting::{Hosting, HostingError};
use crate::model::{
    CheckRun, CheckState, Login, Protection, Pull, PullNumber, PullState, Review, ReviewState,
};

const PER_PAGE: usize = 100;
/// Pages read before a list is refused as unbounded.
const MAX_PAGES: usize = 50;

/// Why a request got no usable answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchError {
    /// The HTTP status, if a response came back. `None`: no response, so a
    /// write may or may not have been applied.
    pub status: Option<u16>,
    pub message: String,
}

/// GitHub REST access; `path` is relative to the API root.
pub trait Fetch {
    fn get(&self, path: &str) -> Result<Vec<u8>, FetchError>;
    /// `PUT` a JSON body; the response body on a 2xx status.
    fn put(&self, path: &str, body: &[u8]) -> Result<Vec<u8>, FetchError>;
}

/// Calls `gh api`.
pub struct GhCli;

impl GhCli {
    fn run(args: &[&str], body: Option<&[u8]>) -> Result<Vec<u8>, FetchError> {
        let none = |message: String| FetchError {
            status: None,
            message,
        };
        let mut child = Command::new("gh")
            .args(["api", "-H", "Accept: application/vnd.github+json"])
            .args(args)
            .stdin(if body.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| none(format!("could not run gh: {e}")))?;
        if let (Some(body), Some(mut stdin)) = (body, child.stdin.take()) {
            stdin
                .write_all(body)
                .map_err(|e| none(format!("could not send the request: {e}")))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| none(format!("gh did not finish: {e}")))?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let message = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(FetchError {
            status: http_status(&message),
            message,
        })
    }
}

/// The status in gh's error text, e.g. `gh: Not Found (HTTP 404)`.
fn http_status(message: &str) -> Option<u16> {
    let (_, rest) = message.rsplit_once("(HTTP ")?;
    rest.get(..3)?.parse().ok()
}

impl Fetch for GhCli {
    fn get(&self, path: &str) -> Result<Vec<u8>, FetchError> {
        Self::run(&["-X", "GET", path], None)
    }

    fn put(&self, path: &str, body: &[u8]) -> Result<Vec<u8>, FetchError> {
        Self::run(&["-X", "PUT", path, "--input", "-"], Some(body))
    }
}

/// One GitHub repository (`owner/name`) serving one Converge repository.
pub struct GitHub<F: Fetch> {
    repository: RepositoryId,
    slug: String,
    fetch: F,
}

impl<F: Fetch> GitHub<F> {
    /// `slug` is `owner/name`; anything else is refused.
    pub fn new(repository: RepositoryId, slug: &str, fetch: F) -> Option<Self> {
        let (owner, name) = slug.split_once('/')?;
        (part(owner) && part(name) && name != "." && name != "..").then(|| Self {
            repository,
            slug: slug.to_owned(),
            fetch,
        })
    }

    fn get(&self, path: &str) -> Result<Value, HostingError> {
        let bytes = self
            .fetch
            .get(path)
            .map_err(|e| HostingError(format!("GET {path}: {}", e.message)))?;
        serde_json::from_slice(&bytes).map_err(|e| HostingError(format!("GET {path}: {e}")))
    }

    /// Every item of a paginated list; `items` picks the array out of a page.
    fn list(
        &self,
        path: &str,
        items: fn(Value) -> Option<Vec<Value>>,
    ) -> Result<Vec<Value>, HostingError> {
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let url = format!("{path}?per_page={PER_PAGE}&page={page}");
            let batch = items(self.get(&url)?).ok_or_else(|| bad(&url, "list"))?;
            let last = batch.len() < PER_PAGE;
            out.extend(batch);
            if last {
                return Ok(out);
            }
        }
        Err(HostingError(format!("{path}: more than {MAX_PAGES} pages")))
    }
}

fn part(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl<F: Fetch> Hosting for GitHub<F> {
    fn repository(&self) -> &RepositoryId {
        &self.repository
    }

    fn pull(&mut self, number: PullNumber) -> Result<Pull, HostingError> {
        let path = format!("repos/{}/pulls/{}", self.slug, number.0);
        let v = self.get(&path)?;
        decode_pull(&v).ok_or_else(|| bad(&path, "pull request"))
    }

    fn checks(&mut self, commit: &GitObjectId) -> Result<Vec<CheckRun>, HostingError> {
        let sha = continuum_git::hex(commit);
        let path = format!("repos/{}/commits/{sha}/check-runs", self.slug);
        let runs = self.list(&path, |mut v| match v.get_mut("check_runs")?.take() {
            Value::Array(a) => Some(a),
            _ => None,
        })?;
        runs.iter()
            .map(|r| decode_check(r).ok_or_else(|| bad(&path, "check run")))
            .collect()
    }

    fn reviews(&mut self, number: PullNumber) -> Result<Vec<Review>, HostingError> {
        let path = format!("repos/{}/pulls/{}/reviews", self.slug, number.0);
        let reviews = self.list(&path, |v| match v {
            Value::Array(a) => Some(a),
            _ => None,
        })?;
        // Pending reviews are drafts nobody submitted: they never count.
        reviews
            .iter()
            .filter(|r| r.get("state").and_then(Value::as_str) != Some("PENDING"))
            .map(|r| decode_review(r).ok_or_else(|| bad(&path, "review")))
            .collect()
    }

    fn branch(&mut self, branch: &str) -> Result<Option<GitObjectId>, HostingError> {
        if !branch.split('/').all(|c| part(c) && c != "." && c != "..") {
            return Err(HostingError(format!("unsupported branch name {branch:?}")));
        }
        let path = format!("repos/{}/git/ref/heads/{branch}", self.slug);
        let bytes = match self.fetch.get(&path) {
            Ok(bytes) => bytes,
            Err(FetchError {
                status: Some(404), ..
            }) => return Ok(None),
            Err(e) => return Err(HostingError(format!("GET {path}: {}", e.message))),
        };
        let v: Value =
            serde_json::from_slice(&bytes).map_err(|e| HostingError(format!("GET {path}: {e}")))?;
        let exact = text(&v, "/ref") == Some(&format!("refs/heads/{branch}"));
        let commit = text(&v, "/object/type") == Some("commit");
        match (exact, commit, text(&v, "/object/sha").and_then(oid)) {
            (true, true, Some(head)) => Ok(Some(head)),
            _ => Err(bad(&path, "ref")),
        }
    }

    fn parents(&mut self, commit: &GitObjectId) -> Result<Vec<GitObjectId>, HostingError> {
        let sha = continuum_git::hex(commit);
        let path = format!("repos/{}/git/commits/{sha}", self.slug);
        let v = self.get(&path)?;
        let parents = v
            .get("parents")
            .and_then(Value::as_array)
            .ok_or_else(|| bad(&path, "commit"))?;
        parents
            .iter()
            .map(|p| {
                text(p, "/sha")
                    .and_then(oid)
                    .ok_or_else(|| bad(&path, "parent"))
            })
            .collect()
    }

    fn merge(&mut self, number: PullNumber, head: &GitObjectId) -> Cas {
        let path = format!("repos/{}/pulls/{}/merge", self.slug, number.0);
        let body = json!({"sha": continuum_git::hex(head), "merge_method": "merge"});
        match self.fetch.put(&path, body.to_string().as_bytes()) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(v) if v.get("merged").and_then(Value::as_bool) == Some(true) => Cas::Updated,
                _ => Cas::Unknown(format!("PUT {path}: unexpected reply")),
            },
            // A refusal: not mergeable or protected (405), head moved (409),
            // invalid (422), forbidden (403) or missing (404).
            Err(FetchError {
                status: Some(status @ 400..=499),
                message,
            }) => Cas::Rejected(format!("PUT {path}: HTTP {status}: {message}")),
            // A server error or no response: GitHub may have merged.
            Err(e) => Cas::Unknown(format!("PUT {path}: {}", e.message)),
        }
    }
}

fn bad(path: &str, what: &str) -> HostingError {
    HostingError(format!("GET {path}: unexpected {what} shape"))
}

fn text<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer)?.as_str()
}

fn oid(hex: &str) -> Option<GitObjectId> {
    let format = match hex.len() {
        40 => 1,
        64 => 2,
        _ => return None,
    };
    GitObjectId::from_hex(format, hex).ok()
}

fn decode_pull(v: &Value) -> Option<Pull> {
    let merged = v.get("merged")?.as_bool()?;
    let state = match (text(v, "/state")?, merged) {
        (_, true) => PullState::Merged,
        ("open", false) => PullState::Open,
        ("closed", false) => PullState::Closed,
        _ => return None,
    };
    Some(Pull {
        number: PullNumber(v.get("number")?.as_u64()?),
        state,
        draft: v.get("draft")?.as_bool()?,
        author: Login::new(text(v, "/user/login")?)?,
        base_branch: text(v, "/base/ref")?.to_owned(),
        head: oid(text(v, "/head/sha")?)?,
        protection: protection(v.get("mergeable_state")?),
    })
}

/// GitHub's own evaluation of branch protection and rulesets for the pull
/// request. `clean`, `unstable` (only non-required checks failing) and
/// `has_hooks` mean its merge requirements are met; anything else, including
/// a state not computed yet (`unknown`, null), fails closed.
fn protection(state: &Value) -> Protection {
    match state.as_str() {
        Some("clean" | "unstable" | "has_hooks") => Protection::Satisfied,
        Some(other) => Protection::Unsatisfied(other.to_owned()),
        None => Protection::Unsatisfied("unknown".into()),
    }
}

fn decode_check(v: &Value) -> Option<CheckRun> {
    let state = match (text(v, "/status")?, v.get("conclusion")?) {
        ("completed", Value::String(c)) if c == "success" => CheckState::Succeeded,
        ("completed", Value::String(c)) => CheckState::Concluded(c.clone()),
        ("completed", _) => return None,
        _ => CheckState::Pending,
    };
    Some(CheckRun {
        id: v.get("id")?.as_u64()?,
        name: text(v, "/name")?.to_owned(),
        app: v.pointer("/app/id")?.as_u64()?,
        head: oid(text(v, "/head_sha")?)?,
        state,
    })
}

fn decode_review(v: &Value) -> Option<Review> {
    let state = match text(v, "/state")? {
        "APPROVED" => ReviewState::Approved,
        "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
        "COMMENTED" => ReviewState::Commented,
        "DISMISSED" => ReviewState::Dismissed,
        _ => return None,
    };
    Some(Review {
        id: v.get("id")?.as_u64()?,
        reviewer: Login::new(text(v, "/user/login")?)?,
        commit: oid(text(v, "/commit_id")?)?,
        state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{cell::RefCell, collections::BTreeMap};

    const HEAD: &str = "2222222222222222222222222222222222222222";

    /// Canned responses by exact path; every request is logged. A path with
    /// no page answers with `missing` (`None`: no response at all).
    struct Canned {
        pages: BTreeMap<String, Value>,
        missing: Option<u16>,
        asked: RefCell<Vec<String>>,
        sent: RefCell<Vec<Value>>,
    }

    impl Canned {
        fn answer(&self, path: &str) -> Result<Vec<u8>, FetchError> {
            self.asked.borrow_mut().push(path.to_owned());
            match self.pages.get(path) {
                Some(page) => Ok(page.to_string().into_bytes()),
                None => Err(FetchError {
                    status: self.missing,
                    message: format!("HTTP {:?}", self.missing),
                }),
            }
        }
    }

    impl Fetch for Canned {
        fn get(&self, path: &str) -> Result<Vec<u8>, FetchError> {
            self.answer(path)
        }
        fn put(&self, path: &str, body: &[u8]) -> Result<Vec<u8>, FetchError> {
            let body = serde_json::from_slice(body).map_err(|e| FetchError {
                status: None,
                message: e.to_string(),
            })?;
            self.sent.borrow_mut().push(body);
            self.answer(path)
        }
    }

    fn github(pages: &[(&str, Value)]) -> GitHub<Canned> {
        github_missing(pages, Some(502))
    }

    fn github_missing(pages: &[(&str, Value)], missing: Option<u16>) -> GitHub<Canned> {
        let fetch = Canned {
            pages: pages
                .iter()
                .map(|(p, v)| ((*p).to_owned(), v.clone()))
                .collect(),
            missing,
            asked: RefCell::default(),
            sent: RefCell::default(),
        };
        GitHub::new(RepositoryId::new("repo").expect("repo"), "o/r", fetch).expect("github")
    }

    fn pull_json(state: &str, merged: bool) -> Value {
        json!({"number": 7, "state": state, "merged": merged, "draft": false,
               "user": {"login": "Bot"}, "base": {"ref": "main"}, "head": {"sha": HEAD},
               "mergeable_state": "clean"})
    }

    #[test]
    fn slugs_are_owner_and_name_only() {
        let repo = || RepositoryId::new("repo").expect("repo");
        assert!(GitHub::new(repo(), "o/r", GhCli).is_some());
        for bad in ["o", "o/", "/r", "o/r/x", "o/r?x=1", "o/../r"] {
            assert!(GitHub::new(repo(), bad, GhCli).is_none(), "{bad}");
        }
    }

    #[test]
    fn decodes_a_pull_request_and_its_state() {
        let mut gh = github(&[("repos/o/r/pulls/7", pull_json("open", false))]);
        let pull = gh.pull(PullNumber(7)).expect("pull");
        assert_eq!(pull.state, PullState::Open);
        assert_eq!(pull.author.as_str(), "bot");
        assert_eq!(continuum_git::hex(&pull.head), HEAD);
        assert_eq!(pull.protection, Protection::Satisfied);
        for (state, want) in [
            (json!("blocked"), Protection::Unsatisfied("blocked".into())),
            (json!(null), Protection::Unsatisfied("unknown".into())),
        ] {
            let mut v = pull_json("open", false);
            v["mergeable_state"] = state;
            let mut gh = github(&[("repos/o/r/pulls/7", v)]);
            assert_eq!(gh.pull(PullNumber(7)).expect("pull").protection, want);
        }

        let mut gh = github(&[("repos/o/r/pulls/7", pull_json("closed", true))]);
        assert_eq!(
            gh.pull(PullNumber(7)).expect("pull").state,
            PullState::Merged
        );
        let mut gh = github(&[("repos/o/r/pulls/7", json!({"number": 7}))]);
        assert!(gh.pull(PullNumber(7)).is_err(), "missing fields refuse");
    }

    #[test]
    fn pages_check_runs_until_a_short_page() {
        let run = |id: u64| {
            json!({"id": id, "name": "ci", "head_sha": HEAD, "status": "completed",
                   "conclusion": "success", "app": {"id": 15368}})
        };
        let path = format!("repos/o/r/commits/{HEAD}/check-runs");
        let full: Vec<Value> = (0..100).map(run).collect();
        let p1 = format!("{path}?per_page=100&page=1");
        let p2 = format!("{path}?per_page=100&page=2");
        let mut gh = github(&[
            (&p1, json!({"total_count": 101, "check_runs": full})),
            (
                &p2,
                json!({"total_count": 101, "check_runs": [
                    {"id": 500, "name": "lint", "head_sha": HEAD, "status": "in_progress",
                     "conclusion": null, "app": {"id": 15368}}]}),
            ),
        ]);
        let runs = gh.checks(&oid(HEAD).expect("oid")).expect("checks");
        assert_eq!(runs.len(), 101);
        assert_eq!(runs[100].state, CheckState::Pending);
        assert_eq!(runs[0].app, 15368);
        assert_eq!(gh.fetch.asked.borrow().len(), 2);
    }

    #[test]
    fn reviews_skip_drafts_and_refuse_unknown_states() {
        let review = |id: u64, state: &str| json!({"id": id, "user": {"login": "alice"}, "commit_id": HEAD, "state": state});
        let path = "repos/o/r/pulls/7/reviews?per_page=100&page=1";
        let mut gh = github(&[(
            path,
            json!([
                review(1, "APPROVED"),
                review(2, "PENDING"),
                review(3, "DISMISSED")
            ]),
        )]);
        let reviews = gh.reviews(PullNumber(7)).expect("reviews");
        assert_eq!(
            reviews.iter().map(|r| r.state).collect::<Vec<_>>(),
            vec![ReviewState::Approved, ReviewState::Dismissed]
        );
        let mut gh = github(&[(path, json!([review(1, "SHRUG")]))]);
        assert!(gh.reviews(PullNumber(7)).is_err());
    }

    #[test]
    fn a_failed_fetch_is_a_hosting_error() {
        let mut gh = github(&[]);
        let err = gh.pull(PullNumber(7)).expect_err("fails");
        assert!(err.0.contains("502"), "{err}");
    }

    #[test]
    fn gh_errors_carry_their_http_status() {
        assert_eq!(http_status("gh: Not Found (HTTP 404)"), Some(404));
        assert_eq!(
            http_status("gh: Pull Request is not mergeable (HTTP 405)"),
            Some(405)
        );
        assert_eq!(http_status("connection reset by peer"), None);
    }

    #[test]
    fn reads_the_exact_branch_ref_and_treats_404_as_absent() {
        let path = "repos/o/r/git/ref/heads/main";
        let found = json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": HEAD}});
        let mut gh = github(&[(path, found)]);
        assert_eq!(gh.branch("main").expect("read"), oid(HEAD));
        let mut gh = github_missing(&[], Some(404));
        assert_eq!(gh.branch("main").expect("read"), None);
        // A prefix match (GitHub returns refs/heads/main-x for main) is refused.
        let prefix = json!({"ref": "refs/heads/main-x", "object": {"type": "commit", "sha": HEAD}});
        let mut gh = github(&[(path, prefix)]);
        assert!(gh.branch("main").is_err());
        assert!(gh.branch("../x").is_err());
        let mut gh = github(&[]);
        assert!(gh.branch("main").is_err(), "a 502 is an error, not absence");
    }

    #[test]
    fn reads_parents_in_order() {
        let base = "1111111111111111111111111111111111111111";
        let path = format!("repos/o/r/git/commits/{HEAD}");
        let mut gh = github(&[(
            &path,
            json!({"sha": HEAD, "parents": [{"sha": base}, {"sha": HEAD}]}),
        )]);
        let parents = gh.parents(&oid(HEAD).expect("oid")).expect("parents");
        assert_eq!(
            parents,
            vec![oid(base).expect("oid"), oid(HEAD).expect("oid")]
        );
    }

    #[test]
    fn merges_with_the_head_pinned_and_classifies_the_reply() {
        let path = "repos/o/r/pulls/7/merge";
        let head = oid(HEAD).expect("oid");
        let mut gh = github(&[(path, json!({"merged": true, "sha": HEAD}))]);
        assert_eq!(gh.merge(PullNumber(7), &head), Cas::Updated);
        assert_eq!(
            gh.fetch.sent.borrow()[0],
            json!({"sha": HEAD, "merge_method": "merge"})
        );
        // Refused by GitHub (protection, stale head): nothing changed.
        for status in [405, 409, 422] {
            let mut gh = github_missing(&[], Some(status));
            assert!(
                matches!(gh.merge(PullNumber(7), &head), Cas::Rejected(_)),
                "{status}"
            );
        }
        // A server error, no response, or an odd reply: it may have merged.
        for missing in [Some(502), None] {
            let mut gh = github_missing(&[], missing);
            assert!(
                matches!(gh.merge(PullNumber(7), &head), Cas::Unknown(_)),
                "{missing:?}"
            );
        }
        let mut gh = github(&[(path, json!({"merged": false}))]);
        assert!(matches!(gh.merge(PullNumber(7), &head), Cas::Unknown(_)));
    }
}
