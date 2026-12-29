# review

`review` is a standalone Rust workspace for an AI-assisted code review tool and the reusable runtime underneath it.

The project is centered on a `review` CLI that:

- accepts a versioned review request
- compares two repository states
- exposes bounded, read-only repository tools to a model
- returns a structured review result

This repository is also an experiment in building the shared pieces needed for agentic developer tools: a generic agent kernel, a code-oriented runtime, and product-specific review logic.

## What the project does

At a high level, the system is designed to review code changes by combining:

- a **CLI process contract** for callers and automation
- a **review application** that defines review-specific policy
- a **bounded agent loop** that coordinates model turns and tool calls
- **read-only repository tools** for inspecting diffs, files, directories, and text matches
- **typed JSON protocols** for requests, results, errors, and schemas

Today, the codebase already includes a runnable CLI, protocol schemas, deterministic test seams, repository tooling, and an OpenAI-compatible provider adapter. The repository also documents an intentionally narrow V0 boundary and a broader implementation roadmap.

## Architecture

The main crates are:

- `crates/review-cli` — CLI entrypoint and argument parsing
- `crates/review-app` — review-specific behavior, completion rules, and built-in review skills
- `crates/implement-app` — proof-of-concept second consumer for scoped-write implementation flows
- `crates/implement-cli` — CLI entrypoint for implement-app
- `crates/agent-kernel` — generic bounded model/tool orchestration
- `crates/code-agent-runtime` — repository access, diffs, security boundaries, and model provider integration
- `crates/review-protocol` — request/result/error types and JSON Schema generation
- `crates/agent-protocol` — clock and identifier abstractions
- `crates/cli-common` — shared CLI JSON I/O and exit codes

Supporting directories include:

- `schemas/review` — checked-in JSON Schemas
- `tests` — workspace-level golden, schema, and evaluation tests
- `docs/decisions` — architecture decision records
- `src/bin/regenerate-goldens.rs` — helper for regenerating golden fixtures

## Key review capabilities

The review flow is built around bounded, read-only inspection tools such as:

- change summary
- changed file enumeration
- per-file diff reading
- file reading
- directory listing
- text search

The runtime includes explicit safety constraints, including denied sensitive paths, bounded output sizes, and completeness signals for truncated results.

### Review preparation and clean verdicts

Before the first model turn the review engine enumerates changes and resolves review skills.
The untrusted manifest carries the snapshot, file count, paths, statuses and available content
identifiers. The 16 KiB preview drops identifiers first, then directs the reviewer to
`get_changed_files` if the list still does not fit. Coverage uses the complete inventory.
A manifest alone never counts as reading any changed path. The discovery tools remain available.
Changing inspection evidence follows conversation history as a bounded, temporary update.
It is reconstructed from application state on resume.

A clean completion can return `"findings": []`. For nonempty obligation lists, supply the
existing exact set of obligation assessments. With requirements or context but no obligations,
the model must supply a `requirements_assessment` object in its completion, for example

```json
{"findings":[],"requirements_assessment":{"disposition":"verified","path":"src/main.rs","evidence":"The parser rejects empty names at line 42."}}
```

Use `verified`, `not_applicable`, or `unresolved` with concrete evidence. The path must be
an inspected changed file unless the diff is empty. Unresolved free-text requirements require a
blocking finding. This is a model completion field only. CLI request and result schemas are unchanged.

### Remediation diff prefetch

`--prefetch-diffs '["src/unchanged.rs"]'` optionally supplies complete current text patches
for inspection in the opening prompt. The CLI generates patches from the actual review targets.
It accepts up to eight candidate paths, with 8 KiB total patch context for changes of up to
20 files. Denied, missing, ambiguous, incomplete or oversized patches receive no inspection
credit. This option never supplies prior approvals, full-file evidence or obligation answers.

### Resuming a stopped review

A review that stops early (tool-call, turn, budget or stall limit, Ctrl-C, or a crash) can continue from where it stopped instead of starting over:

```bash
review-cli run --request req.json --checkpoint review.cp --max-tool-calls 120
# stopped on the tool-call limit; inspect progress, then continue with more room
review-cli run --request req.json --checkpoint review.cp --resume --max-tool-calls 180
```

- `--checkpoint PATH` saves state after every turn and whenever the run stops early. A review that completes removes the file.
- `--resume` loads that checkpoint. It fails with `RESUME_FAILED` if the file is missing, unreadable, from an unsupported version, or was created for a different request. For a different request the message also lists which inputs differ (`request`, `base`, `head`, `requirements` or `resume_identity`; for a `review.request/v2` request `context` and `obligations` take the place of `requirements`) with the checkpoint's value and this run's value; checkpoints written before this was recorded give only the general message.
- Limits are **cumulative** against the checkpointed counters (turns, tool calls, completion attempts, tokens, cost), so raising `--max-tool-calls` from 120 to 180 grants 60 more calls. The wall-clock budget restarts on every attempt.
- The checkpoint holds the ledger, conversation history and counters. Application state is rebuilt by replaying the ledger, so the ledger stays the source of truth; the earlier attempt's terminal events stay in the audit trail but do not affect the resumed run. Resumed runs add a `kernel.session_resumed` event.
- A tool call that was cut off by the limit is not counted or executed; the model is told it did not run and may issue it again.
- The checkpoint's `progress` block (`tool_calls`, `distinct_tool_calls`, `turns`) is a quick signal for deciding whether another increase is worthwhile: a high `distinct_tool_calls / tool_calls` ratio means the model was still discovering new evidence rather than repeating itself.
- `--resume-identity ID` binds the checkpoint to a caller-chosen identity of the review criteria instead of the requirements content. Use it when the requirements file mixes stable criteria with per-attempt material (for example freshly gathered check evidence), which would otherwise make every attempt look like a different request. Supply the same ID when writing and resuming; a different ID is rejected like different criteria. For a `review.request/v2` request the ID replaces the `context` content in the binding in the same way, but never the `obligations`: changing the obligation ids or questions is still rejected, naming `obligations`.
- A checkpoint is bound to the resolved base/head commit ids (or index tree) and the requirements content, not just the request text, so it is rejected if a branch or `HEAD` moved or the requirements changed since it was written.
- `--checkpoint` must be a different file from `--ledger`, and for `:working` reviews it must live outside the repository (inside it, it would show up as an untracked change and be inspected).
- Resuming with a token or cost limit the checkpoint already exceeds stops immediately, before another model request.
- With `:working` / `:staged` heads, files may change between attempts; the review state tracks content ids, so a re-read of a changed file replaces the earlier evidence.

### Reading file chunks

The model-facing `read_file` tool accepts a required `path` and two optional line-range arguments:

```json
{"path": "src/main.rs", "offset": 100, "limit": 40}
```

This reads lines 100–139 from the selected repository head target. `offset` is a **1-based starting line** (default: 1); `limit` is a **maximum line count** (default: all remaining lines). Either argument can be used alone. Both must be positive integers no larger than `u64::MAX`; zero, negative values, nulls, and unknown arguments are rejected. Existing calls with only `path` keep their behavior.

Ranges stop at EOF; an offset beyond EOF or an empty file returns empty content. Lines are separated by LF, with original line endings (including CRLF), blank lines, and any final unterminated line preserved. The existing byte cap applies **after** selecting lines, so chunks can read beyond the first capped portion of a large file. `truncated` and `completeness` indicate whether the requested range fit within that byte cap, not whether it covers the entire file. `content_id` still hashes the **full file**, and `observed_head` still identifies the selected target. Path security rules are unchanged.

### Searching file chunks

The model-facing `search_text` tool accepts a required literal `query` and optional `path`, `offset`, and `limit`:

```json
{"query": "needle", "path": "src/main.rs", "offset": 100, "limit": 40}
```

This searches lines 100–139 in `src/main.rs` at the selected commit, index, or working-directory target. `offset` is a **1-based starting line** (default: 1), and `limit` is a **maximum number of file lines to search**, not a match count (default: through EOF). Either can be used alone; both must be positive integers at most `u64::MAX`. Invalid types, zero, negative values, nulls, and unknown arguments are rejected.

Omit `path` to search all searchable repository files; a supplied line range then applies independently to each file. Existing query-only calls still search entire files. `path` is an exact repository-relative file name using forward slashes, without empty, `.` or `..` components, backslashes, colons, or an absolute root. It is a filter over existing search visibility, not a new file-read interface: missing files, directory paths, and files excluded by the target's search rules return no matches. Working-directory searches retain existing ignore rules; sensitive paths are denied and symlinks remain excluded.

Matches retain their **original file line numbers**. Empty files and offsets beyond EOF return no matches; ranges stop at EOF. Path/line selection happens before the existing match cap, and `completeness` indicates whether all matches **within the requested scope** fit that cap—not whether the whole file or repository was searched. `observed_head` continues to identify the selected target.

## CLI shape

The `review-cli` binary supports either:

- a JSON request file via `--request`
- or demo-style request construction via flags like `--repository`, `--base-ref`, and `--head-ref`

Common flags include:

- `--request`
- `--repository`
- `--base-ref`
- `--head-ref`
- `--requirements`
- `--model`
- `--base-url`
- `--max-turns`
- `--max-tool-calls` (review CLI default: 120; override per run as needed)
- `--wall-clock-budget-secs`

Provider routing is model-driven:

- The default `--model opencode/gpt-5.6-terra` routes to OpenCode Console (`OPENCODE_API_KEY`). Unprefixed models route to OpenAI (`OPENAI_API_KEY`).
- `--model openai/<model-name>` routes to OpenAI (`OPENAI_API_KEY`)
- `--model ollama/<model-name>` routes to Ollama (`http://127.0.0.1:11434/v1/chat/completions`)
- `--model opencode/<model-name>` routes to OpenCode Console (`OPENCODE_API_KEY`). The base URL is `https://opencode.ai/inference/openai/v1` for Responses and Chat Completions models, or `https://opencode.ai/inference/anthropic/v1` for Messages models. Claude (`claude-*`) and Qwen Flash/Plus (`qwen3.8-flash`, `qwen3.6-plus`, `qwen3.5-plus`) use `/messages`; GPT-5/6, Grok and Muse use `/responses`; other models (including Gemini, Qwen Max, DeepSeek, GLM, Kimi, Mistral) use `/chat/completions`. Set `OPENCODE_BASE_URL` to override the inference root (e.g. `https://opencode.ai/inference/go` for a Go subscription).
- `--model anthropic/<model-name>` routes to the Anthropic Messages API (`https://api.anthropic.com/v1/messages`, `ANTHROPIC_API_KEY`).
- `--model copilot/<model-name>` or `--model github-copilot/<model-name>` routes to GitHub Copilot (`GITHUB_TOKEN`)

Messages requests use `x-api-key` and `anthropic-version: 2023-06-01`, with an output limit of 8192 tokens per turn. They support tool calls/results and JSON review completions. Truncated or refused completions are not accepted. Token usage includes cache reads/writes; dollar cost is left unknown rather than applying a generic rate. `--base-url` overrides the API root (for example `https://proxy.example/v1`); keep the provider prefix to select the Messages format.

The `implement-cli` binary follows the same provider-routing model and runtime flags, but builds `ImplementRequest` values instead. It supports either:

- a JSON request file via `--request`
- or demo-style request construction via flags like `--repository`, `--target-path`, `--expected-content`, and `--desired-content`

### Bounded inspection evidence

Both agents receive guidance to use optional 1-based `offset` and line-count `limit` for localized reads and smaller retries after byte truncation. Review also supports file-scoped searches. Ledger summaries preserve requested ranges and distinguish file, file-range, repository, and per-file repository-line-range scopes. Complete results describe only the requested scope. Review does not count empty reads as path inspection. Implementation accepts an empty read only when explicit empty-content metadata, complete nontruncated output, and the full-file `content_id` prove a genuinely empty target; an empty beyond-EOF slice of a nonempty file does not establish inspection. Nonempty ranged reads and diffs remain valid review exploration without requiring whole-file reads. Full-file read evidence is tracked separately.

The existing absence-phrase gate conservatively rejects absence claims while any literal query has unresolved scoped-search evidence. A successful complete repository-wide unbounded search for that same query resolves its scope limitation, not other queries or existing sticky truncated-search protection. This is not semantic claim-to-query matching and does not bypass the other review gates or repository visibility rules.

`implement-cli` still exposes no `search_text`: replacement preconditions and replacement text remain full-file values, and readiness verification uses full-file `content_id` even after a ranged read. Scripted production-application regressions establish schema/argument wiring, evidence behavior, and mutation safeguards; they do not demonstrate autonomous model adoption, fewer calls, or token savings. Those require a separate live-model evaluation.

## Example usage

Install the two CLIs directly with `cargo install`:

```bash
cargo install --git https://github.com/jared-two-foxes/review --locked --package review-cli
cargo install --git https://github.com/jared-two-foxes/review --locked --package implement-cli
```

Run the CLI against a request fixture:

```bash
cargo run -p review-cli -- run --request tests/fixtures/v0/minimal-request.json --format json
```

Run the CLI by constructing the request from flags:

```bash
cargo run -p review-cli -- run \
  --repository . \
  --base-ref HEAD~1 \
  --head-ref HEAD \
  --format json
```

Run the implement CLI by constructing an implementation request from flags:

```bash
cargo run -p implement-cli -- run \
  --repository . \
  --target-path README.md \
  --expected-content "before" \
  --desired-content "after" \
  --format json
```

To use a live provider path, set `OPENAI_API_KEY`. Optional environment variables used in tests and live smoke flows include:

- `OPENAI_API_KEY`
- `REVIEW_MODEL`
- `REVIEW_BASE_URL`
- `REVIEW_LIVE_TEST`
- `OPENCODE_BASE_URL` — overrides the OpenCode Console inference root (default `https://opencode.ai/inference`; set to `https://opencode.ai/inference/go` for a Go subscription)

## Development and testing

Build the workspace:

```bash
cargo build --release
```

Run the test suite:

```bash
cargo test
```

CI currently runs both commands on Ubuntu and Windows.

## Repository status

This repository is intentionally structured as a greenfield standalone workspace. The decision records describe two important boundaries:

- the CLI contract and exit-code behavior are treated as stable
- any future Scaffold integration is intended to remain subprocess-only rather than a direct code dependency

The broader implementation plan in `agent-platform-vertical-implementation-plan.md` shows that Review is both a product experiment and the first consumer of the shared agent platform components.

## Where to start

If you are exploring the repository for the first time, a good reading order is:

1. `docs/decisions/0001-v0-process-contract.md`
2. `agent-platform-vertical-implementation-plan.md`
3. `crates/review-cli/src/main.rs`
4. `crates/review-app/src/lib.rs`
5. `crates/agent-kernel/src/coordinator.rs`
6. `crates/code-agent-runtime/src/tools.rs`

### Pi continuation and recovery protocol

Indeterminate setup failures now include a nonempty run identity and completion
timestamp. Authentication, network, provider and rate-limit failures have structured
reason codes; resource exhaustion and cancellation retain their existing reasons and
usage. Kernel model-failure events retain the category without credential/error-body
text. The generated result schema lists all runtime reason variants.

Review completions may return `obligation_assessments`, each containing a stable
`obligation_id`, `disposition` (`verified`, `unresolved`, `not_applicable`) and concrete
`evidence`. Pi supplies the original contract, accumulated obligations and approved
amendments. Its native gate requires explicit verified assessments of open obligations;
author claims or a general APPROVED verdict cannot silently close old findings.
The result field is optional for existing callers with no persisted obligations.
Deploy the matching Pi/Scaffold continuation implementation when using this protocol.
