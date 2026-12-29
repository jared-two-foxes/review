//! review.request/v2 obligations through the production review pipeline:
//! the model sees the context and the obligations, the completion gate holds
//! the review until every obligation is answered exactly once, and a review
//! that stops early names the obligations left unanswered.
use agent_kernel::model::{
    CanonicalModelRequest, CanonicalModelResponse, ConversationMessage, ModelAction, ModelError, ModelProvider,
};
use review_app::{ReviewConfig, run_review_with_provider};
use review_protocol::{Obligation, ReviewRequest, ReviewResult, ReviewStatus};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

/// Plays the scripted actions, recording each turn's context and the
/// feedback the model has been given so far.
struct Script {
    actions: VecDeque<ModelAction>,
    seen: Arc<Mutex<Vec<(Vec<String>, Vec<String>)>>>,
}

impl ModelProvider for Script {
    fn generate(&mut self, request: &CanonicalModelRequest) -> Result<CanonicalModelResponse, ModelError> {
        let feedback = request
            .history
            .iter()
            .filter_map(|m| match m {
                ConversationMessage::User { content } => Some(content.clone()),
                _ => None,
            })
            .collect();
        let context = request.context.iter().map(|b| b.content.clone()).collect();
        self.seen.lock().unwrap().push((context, feedback));
        let action = self.actions.pop_front().unwrap_or_else(|| ModelAction::ToolCall {
            action_id: format!("extra{}", self.seen.lock().unwrap().len()),
            tool: "get_changed_files".into(),
            arguments: json!({}),
        });
        Ok(CanonicalModelResponse { actions: vec![action], usage: None, reasoning: None })
    }

    fn generate_with_deadline(&mut self, r: &CanonicalModelRequest, _: std::time::Instant) -> Result<CanonicalModelResponse, ModelError> {
        self.generate(r)
    }
}

fn git(path: &Path, args: &[&str]) {
    let output = Command::new("git").current_dir(path).args(args).output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["config", "user.email", "t@example.com"]);
    git(dir.path(), &["config", "user.name", "T"]);
    git(dir.path(), &["config", "core.autocrlf", "false"]);
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "base"]);
    std::fs::write(dir.path().join("a.txt"), "greeting\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "change"]);
    dir
}

fn obligation(id: &str, question: &str) -> Obligation {
    serde_json::from_value(json!({"id": id, "question": question})).unwrap()
}

fn request(path: &Path, schema: &str, context: Option<&str>, obligations: Option<Vec<Obligation>>) -> ReviewRequest {
    ReviewRequest {
        schema: schema.into(),
        repository_path: path.to_str().unwrap().into(),
        base_ref: "HEAD~1".into(),
        head_ref: "HEAD".into(),
        requirements: None,
        context: context.map(str::to_owned),
        obligations,
    }
}

const CONTEXT: &str = "Ticket SA-1: rename the greeting.";

fn two_obligations() -> Vec<Obligation> {
    vec![
        obligation("requirement:SA-1.a", "Is the greeting renamed?"),
        obligation("requirement:SA-1.b", "Is the old greeting gone?"),
    ]
}

fn inspect() -> Vec<ModelAction> {
    vec![
        ModelAction::ToolCall { action_id: "summary".into(), tool: "get_change_summary".into(), arguments: json!({}) },
        ModelAction::ToolCall { action_id: "diff".into(), tool: "read_diff".into(), arguments: json!({"path": "a.txt"}) },
    ]
}

fn complete(id: &str, blocking: bool, assessments: &[(&str, &str)]) -> ModelAction {
    let assessments: Vec<Value> = assessments
        .iter()
        .map(|(id, disposition)| json!({"obligation_id": id, "disposition": disposition, "evidence": "a.txt line 1 now reads greeting"}))
        .collect();
    ModelAction::CompletionRequest {
        action_id: id.into(),
        payload: json!({
            "findings": [{"blocking": blocking, "message": "a.txt changes the greeting text, as the ticket asks", "path": "a.txt", "line": 1, "severity": "low"}],
            "requirements_assessment": {"disposition":"verified","path":"a.txt","evidence":"a.txt line 1 reads greeting"},
            "obligation_assessments": assessments,
        }),
    }
}

type Seen = Vec<(Vec<String>, Vec<String>)>;

fn run(request: &ReviewRequest, actions: Vec<ModelAction>, config: ReviewConfig) -> (ReviewResult, usize, Seen) {
    let seen = Arc::new(Mutex::new(vec![]));
    let script = Script { actions: actions.into(), seen: seen.clone() };
    let (result, events) = run_review_with_provider(request, &config, script, None).unwrap();
    let rejected = events.iter().filter(|e| e.event_type == "kernel.completion_rejected").count();
    let seen = seen.lock().unwrap().clone();
    (result, rejected, seen)
}

#[test]
fn a_v2_checkpoint_resumes_only_with_the_same_obligations_and_context() {
    let dir = fixture();
    let artifacts = tempfile::tempdir().unwrap();
    let checkpoint = artifacts.path().join("review.cp");
    let original = request(dir.path(), "review.request/v2", Some(CONTEXT), Some(two_obligations()));
    // Stop after one turn, leaving a checkpoint behind.
    let config = ReviewConfig { max_turns: 1, checkpoint_path: Some(checkpoint.clone()), ..Default::default() };
    let (result, _, _) = run(&original, inspect(), config);
    assert!(matches!(result.status, ReviewStatus::Indeterminate));
    assert!(checkpoint.exists());

    let resume = ReviewConfig { checkpoint_path: Some(checkpoint.clone()), resume: true, ..Default::default() };
    // Changed obligations, or a changed question, are refused, naming `obligations`.
    let mut fewer = original.clone();
    fewer.obligations = Some(vec![obligation("requirement:SA-1.a", "Is the greeting renamed?")]);
    let mut reworded = original.clone();
    reworded.obligations = Some(vec![
        obligation("requirement:SA-1.a", "Is the greeting renamed?"),
        obligation("requirement:SA-1.b", "Is the old greeting removed everywhere?"),
    ]);
    for changed in [&fewer, &reworded] {
        let error = review_app::preflight_resume(changed, &resume).unwrap_err();
        assert!(error.contains("differs in: obligations"), "{error}");
        assert!(!error.contains("context"), "{error}");
    }
    // A changed context is refused, naming `context`.
    let mut other_context = original.clone();
    other_context.context = Some("Ticket SA-2: something else.".into());
    let error = review_app::preflight_resume(&other_context, &resume).unwrap_err();
    assert!(error.contains("differs in: context"), "{error}");

    // The identical request resumes and finishes the review.
    review_app::preflight_resume(&original, &resume).unwrap();
    let mut actions = inspect();
    actions.push(complete("done", false, &[("requirement:SA-1.a", "verified"), ("requirement:SA-1.b", "verified")]));
    let (result, rejected, _) = run(&original, actions, ReviewConfig { max_turns: 20, ..resume });
    assert_eq!(rejected, 0);
    assert!(matches!(result.status, ReviewStatus::Approved));
    assert_eq!(ids(&result), ["requirement:SA-1.a", "requirement:SA-1.b"]);
}


#[test]
fn a_resume_identity_replaces_the_context_but_never_the_obligations() {
    let dir = fixture();
    let artifacts = tempfile::tempdir().unwrap();
    let checkpoint = artifacts.path().join("review.cp");
    let original = request(dir.path(), "review.request/v2", Some(CONTEXT), Some(two_obligations()));
    let config = ReviewConfig {
        max_turns: 1,
        checkpoint_path: Some(checkpoint.clone()),
        resume_identity: Some("criteria-v1".into()),
        ..Default::default()
    };
    let (result, _, _) = run(&original, inspect(), config);
    assert!(matches!(result.status, ReviewStatus::Indeterminate));
    assert!(checkpoint.exists());

    let resume = |identity: &str| ReviewConfig {
        checkpoint_path: Some(checkpoint.clone()),
        resume: true,
        resume_identity: Some(identity.into()),
        ..Default::default()
    };
    // The same identity resumes even though the context changed (per-attempt material).
    let mut other_context = original.clone();
    other_context.context = Some("Ticket SA-1: rename the greeting.\nEvidence gathered on attempt 2.".into());
    review_app::preflight_resume(&other_context, &resume("criteria-v1")).unwrap();

    // The obligations stay bound: changing them is refused, naming only `obligations`.
    let mut fewer = original.clone();
    fewer.obligations = Some(vec![obligation("requirement:SA-1.a", "Is the greeting renamed?")]);
    let error = review_app::preflight_resume(&fewer, &resume("criteria-v1")).unwrap_err();
    assert!(error.contains("differs in: obligations"), "{error}");
    assert!(!error.contains("resume_identity") && !error.contains("context"), "{error}");

    // A different identity is refused, naming `resume_identity`.
    let error = review_app::preflight_resume(&original, &resume("criteria-v2")).unwrap_err();
    assert!(error.contains("differs in: resume_identity"), "{error}");
}

fn ids(result: &ReviewResult) -> Vec<&str> {
    result.obligation_assessments.iter().map(|a| a.obligation_id.as_str()).collect()
}

#[test]
fn a_completion_missing_an_obligation_is_returned_to_the_model_until_every_id_is_answered() {
    let dir = fixture();
    let request = request(dir.path(), "review.request/v2", Some(CONTEXT), Some(two_obligations()));
    let mut actions = inspect();
    actions.push(complete("first", false, &[("requirement:SA-1.a", "verified")]));
    actions.push(complete("second", false, &[("requirement:SA-1.a", "verified"), ("SA-1.b", "verified")]));
    actions.push(complete("third", false, &[("requirement:SA-1.b", "unresolved"), ("requirement:SA-1.a", "verified")]));
    let (result, rejected, seen) = run(&request, actions, ReviewConfig::default());

    assert_eq!(rejected, 2);
    // Unresolved obligations do not change the verdict.
    assert_eq!(serde_json::to_value(&result.status).unwrap(), "APPROVED");
    assert_eq!(ids(&result), ["requirement:SA-1.b", "requirement:SA-1.a"]);
    assert!(result.unanswered_obligations.is_empty());

    // The context and the obligation list reach the model.
    let (context, _) = &seen[0];
    assert!(context.iter().any(|c| c.contains(CONTEXT)), "{context:?}");
    let block = context.iter().find(|c| c.contains("[untrusted obligation data")).expect("obligations block");
    assert!(block.contains(r#"{"id":"requirement:SA-1.b","question":"Is the old greeting gone?"}"#), "{block}");
    // Each rejection names the ids.
    let feedback = &seen.last().unwrap().1;
    assert!(feedback.iter().any(|f| f.contains(r#"without an assessment: ["requirement:SA-1.b"]"#)), "{feedback:?}");
    assert!(feedback.iter().any(|f| f.contains(r#"not obligations of this review: ["SA-1.b"]"#)), "{feedback:?}");
}

#[test]
fn a_blocking_finding_still_requests_changes_with_obligations_answered() {
    let dir = fixture();
    let request = request(dir.path(), "review.request/v2", Some(CONTEXT), Some(two_obligations()));
    let mut actions = inspect();
    actions.push(complete("done", true, &[("requirement:SA-1.a", "verified"), ("requirement:SA-1.b", "verified")]));
    let (result, rejected, _) = run(&request, actions, ReviewConfig::default());
    assert_eq!(rejected, 0);
    assert!(matches!(result.status, ReviewStatus::ChangesRequested));
    assert_eq!(result.findings.len(), 1);
    assert_eq!(ids(&result), ["requirement:SA-1.a", "requirement:SA-1.b"]);
}

#[test]
fn findings_and_the_verdict_are_the_same_without_obligations() {
    let dir = fixture();
    for (schema, context, obligations) in [
        ("review.request/v2", Some(CONTEXT), Some(vec![])),
        ("review.request/v2", Some(CONTEXT), None),
        ("review.request/v2", None, None),
        ("review.request/v1", None, None),
    ] {
        let request = request(dir.path(), schema, context, obligations);
        for blocking in [false, true] {
            let mut actions = inspect();
            actions.push(complete("done", blocking, &[]));
            let (result, rejected, seen) = run(&request, actions, ReviewConfig::default());
            assert_eq!(rejected, 0, "{schema} {context:?}");
            let expected = if blocking { "CHANGES_REQUESTED" } else { "APPROVED" };
            assert_eq!(serde_json::to_value(&result.status).unwrap(), expected, "{schema} {context:?}");
            assert_eq!(result.findings.len(), 1);
            assert!(result.unanswered_obligations.is_empty());
            assert!(!seen[0].0.iter().any(|c| c.contains("obligation data")));
        }
    }
}

#[test]
fn a_review_that_stops_early_names_every_unanswered_obligation() {
    let dir = fixture();
    let obligations = vec![obligation("z", "Last?"), obligation("a", "First?"), obligation("m", "Middle?")];
    let request = request(dir.path(), "review.request/v2", Some(CONTEXT), Some(obligations));
    // Tool-call limit, with and without a rejected completion first.
    for actions in [vec![], vec![complete("early", false, &[("z", "verified")])]] {
        let config = ReviewConfig { max_tool_calls: 1, max_turns: 10, ..Default::default() };
        let (result, _, _) = run(&request, actions, config);
        assert!(matches!(result.status, ReviewStatus::Indeterminate));
        assert_eq!(serde_json::to_value(&result.reason).unwrap(), "LIMIT_EXCEEDED");
        assert_eq!(result.unanswered_obligations, ["z", "a", "m"]);
        assert!(result.obligation_assessments.is_empty());
    }
    // Turn limit.
    let config = ReviewConfig { max_turns: 1, ..Default::default() };
    let (result, _, _) = run(&request, inspect(), config);
    assert!(matches!(result.status, ReviewStatus::Indeterminate));
    assert_eq!(result.unanswered_obligations, ["z", "a", "m"]);
    let json = serde_json::to_value(&result).unwrap();
    assert_eq!(json["unanswered_obligations"], json!(["z", "a", "m"]));

    // A v1 review that stops early has none.
    let v1 = self::request(dir.path(), "review.request/v1", None, None);
    let config = ReviewConfig { max_tool_calls: 1, max_turns: 10, ..Default::default() };
    let (result, _, _) = run(&v1, vec![], config);
    assert!(matches!(result.status, ReviewStatus::Indeterminate));
    assert!(serde_json::to_value(&result).unwrap().get("unanswered_obligations").is_none());
}

#[test]
fn a_context_that_names_a_file_is_passed_as_text() {
    let dir = fixture();
    let secret = dir.path().join("notes.md");
    std::fs::write(&secret, "contents that must not reach the model\n").unwrap();
    let path = secret.to_str().unwrap().to_owned();
    let request = request(dir.path(), "review.request/v2", Some(&path), Some(vec![]));
    let mut actions = inspect();
    actions.push(ModelAction::CompletionRequest {
        action_id: "done".into(),
        payload: json!({"requirements_assessment":{"disposition":"verified","path":"a.txt","evidence":"line 1 reads greeting"}, "findings": [{"blocking": false, "message": format!("Checked against {path}"), "path": "a.txt", "severity": "low"}]}),
    });
    let (result, _, seen) = run(&request, actions, ReviewConfig::default());
    assert!(matches!(result.status, ReviewStatus::Approved));
    let context = &seen[0].0;
    assert!(context.iter().any(|c| c.contains(&path)), "{context:?}");
    assert!(!context.iter().any(|c| c.contains("must not reach the model")), "{context:?}");
}

#[test]
fn clean_v2_review_needs_only_diff_and_completion() {
    let dir = fixture();
    let req = request(dir.path(), "review.request/v2", Some(CONTEXT), Some(two_obligations()));
    let actions = vec![
        inspect().pop().unwrap(),
        ModelAction::CompletionRequest {
            action_id: "done".into(),
            payload: json!({
                "findings": [],
                "obligation_assessments": [
                    {"obligation_id":"requirement:SA-1.a","disposition":"verified","evidence":"a.txt:1 reads greeting"},
                    {"obligation_id":"requirement:SA-1.b","disposition":"verified","evidence":"a.txt:1 replaces hello"}
                ]
            }),
        },
    ];
    let (result, rejected, seen) = run(&req, actions, ReviewConfig::default());
    assert!(matches!(result.status, ReviewStatus::Approved));
    assert!(result.findings.is_empty());
    assert_eq!(result.obligation_assessments.len(), 2);
    assert_eq!((rejected, seen.len()), (0, 2));
    assert_eq!(seen[0].0, seen[1].0);
    assert!(seen[0].0.iter().any(|text| text.contains("[untrusted change manifest]")
        && text.contains("a.txt") && text.contains("content_id")));
}

#[test]
fn short_v1_requirements_need_supported_evidence_even_when_clean() {
    let dir = fixture();
    let mut req = request(dir.path(), "review.request/v1", None, None);
    req.requirements = Some("Say hi".into());
    let done = |id: &str, path: &str, evidence: &str, disposition: &str| {
        ModelAction::CompletionRequest {
            action_id: id.into(),
            payload: json!({"findings": [], "requirements_assessment": {
                "disposition": disposition, "path": path, "evidence": evidence
            }}),
        }
    };
    let actions = vec![
        done("unread", "a.txt", "a.txt:1 reads greeting", "verified"),
        inspect().pop().unwrap(),
        done("unknown", "other.txt", "a.txt:1 reads greeting", "verified"),
        done("blank", "a.txt", "  ", "verified"),
        done("unresolved", "a.txt", "cannot confirm", "unresolved"),
        done("ok", "a.txt", "a.txt:1 reads greeting", "verified"),
    ];
    let config = ReviewConfig { max_completion_attempts: 6, ..Default::default() };
    let (result, rejected, _) = run(&req, actions, config);
    assert_eq!(rejected, 4);
    assert!(matches!(result.status, ReviewStatus::Approved));
    assert!(result.findings.is_empty());
}

#[test]
fn only_current_complete_patches_satisfy_remediation_coverage() {
    let dir = fixture();
    let req = request(dir.path(), "review.request/v1", None, None);
    let clean = || ModelAction::CompletionRequest {
        action_id: "done".into(), payload: json!({"findings":[]}),
    };
    let config = |path: &str| ReviewConfig {
        prefetch_diffs: vec![path.into()], max_turns: 1, ..Default::default()
    };
    let (result, rejected, seen) = run(&req, vec![clean()], config("a.txt"));
    assert!(matches!(result.status, ReviewStatus::Approved));
    assert_eq!(rejected, 0);
    assert!(seen[0].0.iter().any(|block| block.contains("+greeting") && block.contains("-hello")));
    for path in ["other.txt", "*.txt"] {
        let (result, rejected, _) = run(&req, vec![clean()], config(path));
        assert!(matches!(result.status, ReviewStatus::Indeterminate));
        assert_eq!(rejected, 1);
    }
    let mut working = req;
    working.head_ref = ":working".into();
    std::fs::write(dir.path().join("a.txt"), "long patch\n".repeat(1000)).unwrap();
    let (result, rejected, _) = run(&working, vec![clean()], config("a.txt"));
    assert!(matches!(result.status, ReviewStatus::Indeterminate));
    assert_eq!(rejected, 1);
}
