use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

const INVALID_REQUEST_EXIT_CODE: i32 = 2;

fn unique_path(name: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock should be after the Unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!("review-validation-{name}-{unique}"))
}

fn request_file(name: &str, contents: &str) -> PathBuf {
    let path = unique_path(name).with_extension("json");
    fs::write(&path, contents).expect("request fixture should be writable");
    path
}

#[test]
fn malformed_requests_are_rejected_as_typed_validation_errors() {
    let repository = unique_path("repository");
    fs::create_dir(&repository).expect("repository fixture directory should be creatable");
    let repository_json = serde_json::to_string(&repository.to_string_lossy().to_string())
        .expect("repository path should be JSON-encodable");

    let cases = [
        (
            "unknown-field",
            format!(
                r#"{{"schema":"review.request/v1","repository_path":{repository_json},"unexpected":true}}"#
            ),
        ),
        (
            "unsupported-version",
            format!(r#"{{"schema":"review.request/v3","repository_path":{repository_json}}}"#),
        ),
        (
            "invalid-repository",
            format!(
                r#"{{"schema":"review.request/v1","repository_path":{}}}"#,
                serde_json::to_string(
                    &unique_path("definitely-not-a-real-repository")
                        .to_string_lossy()
                        .to_string()
                )
                .expect("repository path should be JSON-encodable")
            ),
        ),
        (
            "duplicate-key",
            format!(
                r#"{{"schema":"review.request/v1","schema":"review.request/v1","repository_path":{repository_json}}}"#
            ),
        ),
    ];

    for (name, contents) in cases {
        let path = request_file(name, &contents);
        let output = Command::new(env!("CARGO_BIN_EXE_review-cli"))
            .args([
                "run",
                "--request",
                path.to_str()
                    .expect("temporary request path should be valid UTF-8"),
                "--format",
                "json",
            ])
            .output()
            .expect("review CLI should be executable");
        fs::remove_file(&path).expect("temporary request should be removable");

        let exit_code = output.status.code().expect("CLI should exit normally");
        assert_eq!(
            exit_code, INVALID_REQUEST_EXIT_CODE,
            "{name} must use the invalid-request exit code"
        );

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let error: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{name} must emit a JSON error envelope"));
        assert_eq!(error["schema_version"], "agent.error/v1", "{name}");
        assert_eq!(error["category"], "validation", "{name}");
        assert_eq!(error["retryable"], false, "{name}");
        let code = error["code"]
            .as_str()
            .unwrap_or_else(|| panic!("{name} must provide a typed error code"));
        assert!(
            !code.is_empty(),
            "{name} must provide a non-empty typed error code"
        );
        let message = error["message"]
            .as_str()
            .unwrap_or_else(|| panic!("{name} must provide a safe error message"));

        for (location, text) in [
            ("JSON error output", stdout.as_ref()),
            ("stderr", stderr.as_ref()),
        ] {
            for leaked_detail in ["panicked at", "stack backtrace", "serde_json::"] {
                assert!(
                    !text.contains(leaked_detail),
                    "{name} must not expose {leaked_detail} in {location}"
                );
            }
        }
        for leaked_detail in ["panicked at", "stack backtrace", "serde_json::"] {
            assert!(
                !message.contains(leaked_detail),
                "{name} must not expose {leaked_detail} in its error message"
            );
        }
    }

    fs::remove_dir(&repository).expect("repository fixture directory should be removable");
}

fn run_request(name: &str, contents: &str) -> (i32, Value) {
    let path = request_file(name, contents);
    let output = Command::new(env!("CARGO_BIN_EXE_review-cli"))
        .args([
            "run",
            "--request",
            path.to_str()
                .expect("temporary request path should be valid UTF-8"),
            "--format",
            "json",
        ])
        .output()
        .expect("review CLI should be executable");
    fs::remove_file(&path).expect("temporary request should be removable");
    let exit_code = output.status.code().expect("CLI should exit normally");
    let stdout: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{name} must emit JSON on stdout"));
    (exit_code, stdout)
}

#[test]
fn invalid_v2_requests_are_rejected_with_validation_errors_naming_the_problem() {
    let repository = unique_path("v2-repository");
    fs::create_dir(&repository).expect("repository fixture directory should be creatable");
    let repository_json = serde_json::to_string(&repository.to_string_lossy().to_string())
        .expect("repository path should be JSON-encodable");
    let request = |extra: &str| {
        format!(
            r#"{{"schema":"review.request/v2","repository_path":{repository_json},"base_ref":"HEAD~1","head_ref":"HEAD"{extra}}}"#
        )
    };
    let cases = [
        (
            "v2-duplicate-id",
            request(r#","obligations":[{"id":"requirement:SA-1.a","question":"q1?"},{"id":"requirement:SA-1.a","question":"q2?"}]"#),
            "duplicate obligation id: requirement:SA-1.a",
        ),
        (
            "v2-empty-id",
            request(r#","obligations":[{"id":" ","question":"q?"}]"#),
            "obligations[0].id must not be empty",
        ),
        (
            "v2-empty-question",
            request(r#","obligations":[{"id":"requirement:SA-1.a","question":""}]"#),
            "question for obligation requirement:SA-1.a must not be empty",
        ),
        (
            "v2-empty-context",
            request(r#","context":"""#),
            "context must not be empty",
        ),
        (
            "v2-requirements",
            request(r#","requirements":"requirements.md""#),
            "requirements is not part of review.request/v2; use context",
        ),
        (
            "v2-null-requirements",
            request(r#","requirements":null"#),
            "requirements is not part of review.request/v2; use context",
        ),
        (
            "v2-null-context",
            request(r#","context":null"#),
            "context must not be null",
        ),
        (
            "v2-null-obligations",
            request(r#","obligations":null"#),
            "obligations must not be null",
        ),
        (
            "v2-missing-question",
            request(r#","obligations":[{"id":"requirement:SA-1.a"}]"#),
            "missing field `question`",
        ),
        (
            "v2-unknown-obligation-field",
            request(r#","obligations":[{"id":"requirement:SA-1.a","question":"q?","extra":true}]"#),
            "unknown field `extra`",
        ),
        (
            "v2-repeated-question",
            request(r#","obligations":[{"id":"requirement:SA-1.a","question":"","question":"Is it covered?"}]"#),
            "duplicate field `question`",
        ),
        (
            "v2-repeated-id",
            request(r#","obligations":[{"id":"a","id":"requirement:SA-1.a","question":"Is it covered?"}]"#),
            "duplicate field `id`",
        ),
        (
            "v2-positional-obligation",
            request(r#","obligations":[["requirement:SA-1.a","Is it covered?"]]"#),
            "expected an obligation object",
        ),
        (
            "v2-wrong-type-requirements-after-schema",
            request(r#","requirements":42"#),
            "requirements is not part of review.request/v2; use context",
        ),
        (
            "v2-wrong-type-requirements-before-schema",
            format!(
                r#"{{"requirements":42,"schema":"review.request/v2","repository_path":{repository_json},"base_ref":"HEAD~1","head_ref":"HEAD"}}"#
            ),
            "requirements is not part of review.request/v2; use context",
        ),
        (
            "v2-out-of-range-requirements",
            request(r#","requirements":1e400"#),
            "requirements is not part of review.request/v2; use context",
        ),
        (
            "v2-wrong-type-obligation-id",
            request(r#","obligations":[{"id":"a","question":"q?"},{"id":7,"question":"q?"}]"#),
            "expected a string for `id` in obligations[1]",
        ),
        (
            "v2-wrong-type-obligation-question",
            request(r#","obligations":[{"id":"a","question":7}]"#),
            "expected a string for `question` in obligations[0]",
        ),
        (
            "v2-out-of-range-obligation-question",
            request(r#","obligations":[{"id":"a","question":1e400}]"#),
            "number out of range for `question` in obligations[0]",
        ),
        (
            "v2-out-of-range-obligations",
            request(r#","obligations":1e400"#),
            "number out of range for `obligations`",
        ),
        (
            "v2-out-of-range-obligation-entry",
            request(r#","obligations":[{"id":"a","question":"q?"},1e400]"#),
            "number out of range for entry in obligations[1]",
        ),
        (
            "v2-bom-only-context",
            request(r#","context":"\uFEFF""#),
            "context must not be empty",
        ),
    ];
    for (name, contents, expected) in cases {
        let (exit_code, error) = run_request(name, &contents);
        assert_eq!(exit_code, INVALID_REQUEST_EXIT_CODE, "{name}");
        assert_eq!(error["schema_version"], "agent.error/v1", "{name}");
        assert_eq!(error["code"], "REQUEST_VALIDATION_FAILED", "{name}");
        let message = error["message"].as_str().unwrap_or_else(|| panic!("{name} must carry a message"));
        assert!(message.contains(expected), "{name}: {message}");
        assert!(!message.contains("serde_json::"), "{name} must not leak internals: {message}");
    }
    fs::remove_dir(&repository).expect("repository fixture directory should be removable");
}

#[test]
fn v1_requests_with_v2_keys_keep_the_original_parse_error() {
    let repository = unique_path("v1-v2-keys-repository");
    fs::create_dir(&repository).expect("repository fixture directory should be creatable");
    let repository_json = serde_json::to_string(&repository.to_string_lossy().to_string())
        .expect("repository path should be JSON-encodable");
    for (name, extra) in [
        ("v1-null-context", r#","context":null"#),
        ("v1-null-obligations", r#","obligations":null"#),
        ("v1-context", r#","context":"background""#),
        ("v1-context-then-malformed", r#","context":"background","base_ref":}"#),
        ("v1-unknown-key-then-malformed", r#","zzz":1,"context":}"#),
    ] {
        let contents = format!(
            r#"{{"schema":"review.request/v1","repository_path":{repository_json},"base_ref":"HEAD~1","head_ref":"HEAD"{extra}}}"#
        );
        let (exit_code, error) = run_request(name, &contents);
        assert_eq!(exit_code, INVALID_REQUEST_EXIT_CODE, "{name}");
        assert_eq!(error["code"], "REQUEST_PARSE_FAILED", "{name}");
        assert_eq!(error["message"], "request is not valid JSON", "{name}");
    }
    fs::remove_dir(&repository).expect("repository fixture directory should be removable");
}

#[test]
fn a_repeated_schema_key_is_a_parse_error_in_either_order() {
    let repository = unique_path("repeated-schema-repository");
    fs::create_dir(&repository).expect("repository fixture directory should be creatable");
    let repository_json = serde_json::to_string(&repository.to_string_lossy().to_string())
        .expect("repository path should be JSON-encodable");
    for (name, first, second) in [
        ("schema-v1-then-v2", "review.request/v1", "review.request/v2"),
        ("schema-v2-then-v1", "review.request/v2", "review.request/v1"),
    ] {
        let contents = format!(
            r#"{{"schema":"{first}","repository_path":{repository_json},"base_ref":"HEAD~1","head_ref":"HEAD","schema":"{second}"}}"#
        );
        let (exit_code, error) = run_request(name, &contents);
        assert_eq!(exit_code, INVALID_REQUEST_EXIT_CODE, "{name}");
        assert_eq!(error["code"], "REQUEST_PARSE_FAILED", "{name}");
    }
    fs::remove_dir(&repository).expect("repository fixture directory should be removable");
}

#[test]
fn a_positional_v2_request_is_rejected() {
    let repository = unique_path("positional-v2-repository");
    fs::create_dir(&repository).expect("repository fixture directory should be creatable");
    let repository_json = serde_json::to_string(&repository.to_string_lossy().to_string())
        .expect("repository path should be JSON-encodable");
    let contents = format!(r#"["review.request/v2",{repository_json},"HEAD~1","HEAD"]"#);
    let (exit_code, error) = run_request("positional-v2", &contents);
    // An array is not an object declaring v2, so it is not a well-formed request.
    assert_eq!(exit_code, INVALID_REQUEST_EXIT_CODE, "{error}");
    assert_eq!(error["schema_version"], "agent.error/v1", "{error}");
    assert_eq!(error["code"], "REQUEST_PARSE_FAILED", "{error}");
    fs::remove_dir(&repository).expect("repository fixture directory should be removable");
}

#[test]
fn valid_v2_request_passes_request_validation() {
    let repository = unique_path("v2-valid-repository");
    fs::create_dir(&repository).expect("repository fixture directory should be creatable");
    let repository_json = serde_json::to_string(&repository.to_string_lossy().to_string())
        .expect("repository path should be JSON-encodable");
    let contents = format!(
        r#"{{"schema":"review.request/v2","repository_path":{repository_json},"base_ref":"HEAD~1","head_ref":"HEAD","context":"Ticket text","obligations":[{{"id":"requirement:SA-1.a","question":"Is it covered?"}}]}}"#
    );
    let (exit_code, output) = run_request("v2-valid", &contents);
    // The fixture is not a Git repository: the request passes parsing and
    // validation, then review setup fails before any model request is made.
    assert_eq!(exit_code, 3, "setup failure is INDETERMINATE: {output}");
    assert_eq!(output["schema"], "review.result/v1", "{output}");
    assert_eq!(output["status"], "INDETERMINATE", "{output}");
    assert_eq!(output["reason"], "REVIEW_ENGINE_NOT_AVAILABLE", "{output}");
    fs::remove_dir(&repository).expect("repository fixture directory should be removable");
}
