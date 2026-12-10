// Protocol scaffolding for the end-to-end test.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub enum ReviewStatus {
    #[serde(rename = "INDETERMINATE")]
    Indeterminate,
    #[serde(rename = "APPROVED")]
    Approved,
    #[serde(rename = "CHANGES_REQUESTED")]
    ChangesRequested,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub enum ReviewReason {
    #[serde(rename = "REVIEW_ENGINE_NOT_AVAILABLE")]
    ReviewEngineNotAvailable,
    #[serde(rename = "REVIEW_COMPLETED")]
    ReviewCompleted,
    #[serde(rename = "MODEL_FAILURE")]
    ModelFailure,
    #[serde(rename = "BUDGET_EXHAUSTED")]
    BudgetExhausted,
    #[serde(rename = "SESSION_STALLED")]
    SessionStalled,
    #[serde(rename = "LIMIT_EXCEEDED")]
    LimitExceeded,
    #[serde(rename = "CANCELLED")]
    Cancelled,
    #[serde(rename = "AUTHENTICATION_FAILURE")]
    AuthenticationFailure,
    #[serde(rename = "NETWORK_FAILURE")]
    NetworkFailure,
    #[serde(rename = "PROVIDER_FAILURE")]
    ProviderFailure,
    #[serde(rename = "PROVIDER_PAYMENT_REQUIRED")]
    ProviderPaymentRequired,
    #[serde(rename = "RATE_LIMITED")]
    RateLimited,
}

/// Schema identifier of the original request: one free-text `requirements`.
pub const REQUEST_SCHEMA_V1: &str = "review.request/v1";
/// Schema identifier of the request that separates `context` from `obligations`.
pub const REQUEST_SCHEMA_V2: &str = "review.request/v2";

/// One question a `review.request/v2` review must answer with exactly one
/// `obligation_assessments` entry carrying the same `id`.
///
/// Decoding accepts only a JSON object with exactly the keys `id` and
/// `question`, each given once: positional arrays, repeated keys and unknown
/// keys are refused.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Obligation {
    pub id: String,
    pub question: String,
}

impl<'de> Deserialize<'de> for Obligation {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Only `visit_map` is implemented, so a positional array is refused.
        deserializer.deserialize_map(ObligationVisitor(Position(None)))
    }
}

/// Names the member or entry where a number the parser cannot represent
/// (such as `1e400`) was found, unless the message already contains
/// `needle`.  Wrong types are already named by the visitor's `expecting`;
/// an unrepresentable number is not, and serde_json classifies it as a
/// syntax error although the JSON is well-formed.  The named error is a
/// data error, so such a v2 document is reported as invalid v2.  Malformed
/// JSON is left unchanged.  The decoder appends the position again, so the
/// inner message's position is dropped.
fn name_error<E: serde::de::Error>(error: E, needle: &str, label: &str) -> E {
    let message = error.to_string();
    if message.contains(needle) || !message.starts_with("number out of range") {
        return error;
    }
    let message = message.rsplit_once(" at line ").map_or(message.as_str(), |(text, _)| text);
    E::custom(format!("{message} {label}"))
}

/// Where an obligation sits in a request's list, for diagnostics.
#[derive(Clone, Copy)]
struct Position(Option<usize>);

impl std::fmt::Display for Position {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.0 {
            Some(index) => write!(formatter, " in obligations[{index}]"),
            None => Ok(()),
        }
    }
}

struct ObligationVisitor(Position);

impl<'de> serde::de::Visitor<'de> for ObligationVisitor {
    type Value = Obligation;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(formatter, "an obligation object with `id` and `question`{}", self.0)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Obligation, A::Error> {
        use serde::de::Error;
        let at = self.0;
        let mut id: Option<String> = None;
        let mut question: Option<String> = None;
        while let Some(key) = map.next_key::<String>()? {
            let (slot, name) = match key.as_str() {
                "id" => (&mut id, "id"),
                "question" => (&mut question, "question"),
                _ => {
                    return Err(A::Error::custom(format!(
                        "unknown field `{key}`{at}, expected `id` or `question`"
                    )));
                }
            };
            if slot.is_some() {
                return Err(A::Error::custom(format!("duplicate field `{name}`{at}")));
            }
            *slot = Some(map.next_value_seed(StringField { name, at })?);
        }
        Ok(Obligation {
            id: id.ok_or_else(|| A::Error::custom(format!("missing field `id`{at}")))?,
            question: question.ok_or_else(|| A::Error::custom(format!("missing field `question`{at}")))?,
        })
    }
}

/// A string member; a value of another type is reported with the member's
/// name (and obligation position), e.g. "expected a string for `id` in
/// obligations[1]".
struct StringField {
    name: &'static str,
    at: Position,
}

impl<'de> serde::de::DeserializeSeed<'de> for StringField {
    type Value = String;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
        use serde::de::Error;
        let (name, at) = (self.name, self.at);
        let label = format!("for `{name}`{at}");
        deserializer.deserialize_string(self).map_err(|error| name_error(error, &label, &label))
    }
}

impl<'de> serde::de::Visitor<'de> for StringField {
    type Value = String;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(formatter, "a string for `{}`{}", self.name, self.at)
    }

    fn visit_str<E>(self, value: &str) -> Result<String, E> {
        Ok(value.to_owned())
    }

    fn visit_string<E>(self, value: String) -> Result<String, E> {
        Ok(value)
    }
}

/// Whether `text` has no character outside the ECMAScript whitespace set
/// (`\s` in the request schemas' patterns), so the validator and the
/// published `"\\S"` patterns accept exactly the same strings.
///
/// Public so that consumers checking obligation ids against a validated
/// request use the same definition of blank (Rust's `trim` also strips
/// U+0085, which this set does not).
pub fn is_blank(text: &str) -> bool {
    text.chars().all(|c| {
        matches!(
            c,
            '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}'
                | '\u{2000}'..='\u{200A}'
                | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
        )
    })
}

/// A v2 member that may be omitted but not `null`.
struct NonNull<S> {
    name: &'static str,
    inner: S,
}

impl<'de, S: serde::de::DeserializeSeed<'de>> serde::de::DeserializeSeed<'de> for NonNull<S> {
    type Value = S::Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<S::Value, D::Error> {
        let name = self.name;
        deserializer
            .deserialize_option(self)
            .map_err(|error| name_error(error, name, &format!("for `{name}`")))
    }
}

impl<'de, S: serde::de::DeserializeSeed<'de>> serde::de::Visitor<'de> for NonNull<S> {
    type Value = S::Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(formatter, "a non-null `{}`", self.name)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<S::Value, E> {
        Err(E::custom(format!("{} must not be null", self.name)))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<S::Value, E> {
        self.visit_none()
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<S::Value, D::Error> {
        self.inner.deserialize(deserializer)
    }
}

/// The `obligations` array, decoding each entry with its index for
/// diagnostics.
struct ObligationList;

impl<'de> serde::de::DeserializeSeed<'de> for ObligationList {
    type Value = Vec<Obligation>;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Vec<Obligation>, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> serde::de::Visitor<'de> for ObligationList {
    type Value = Vec<Obligation>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("an array of obligations")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Obligation>, A::Error> {
        struct Entry(usize);

        impl<'de> serde::de::DeserializeSeed<'de> for Entry {
            type Value = Obligation;

            fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Obligation, D::Error> {
                let at = Position(Some(self.0));
                deserializer
                    .deserialize_map(ObligationVisitor(at))
                    .map_err(|error| name_error(error, &at.to_string(), &format!("for entry{at}")))
            }
        }

        let mut obligations = Vec::new();
        while let Some(obligation) = seq.next_element_seed(Entry(obligations.len()))? {
            obligations.push(obligation);
        }
        Ok(obligations)
    }
}

/// A review request.  `review.request/v1` uses `requirements` (a file path or
/// literal text); `review.request/v2` uses `context` (plain data, never a
/// path) and `obligations`.  Fields a version does not use are absent from its
/// serialized form, so v1 requests serialize exactly as before v2 existed.
///
/// Decoding is version-aware (see the `Deserialize` impl): a key that is not
/// part of the declared version is refused even when its value is `null`, so
/// v1 requests decode exactly as they did before v2 existed.
#[derive(Serialize, Clone, Debug)]
pub struct ReviewRequest {
    pub schema: String,
    pub repository_path: String,
    pub base_ref: String,
    pub head_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requirements: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub obligations: Option<Vec<Obligation>>,
}

/// Whether `bytes` is a JSON object whose `schema` is `review.request/v2`.
/// Lets a caller report a v2 document that fails to decode as invalid v2
/// input rather than as malformed JSON.
///
/// The declaration counts only when the object has exactly one top-level
/// `schema` key: a document repeating it is ambiguous, whatever the order.
pub fn declares_request_v2(bytes: &[u8]) -> bool {
    let scan = scan_schema_declarations(bytes);
    scan.complete && scan.declares_v2()
}

/// The top-level `schema` values of a JSON object, in order, read without
/// decoding any other value.  `complete` is false when the scan stopped at
/// malformed input; `declarations` then holds those read before it.
struct SchemaScan {
    declarations: Vec<Option<String>>,
    complete: bool,
}

impl SchemaScan {
    /// One `schema` declaration, and it is v2.
    fn declares_v2(&self) -> bool {
        matches!(self.declarations.as_slice(), [Some(schema)] if schema == REQUEST_SCHEMA_V2)
    }
}

fn scan_schema_declarations(bytes: &[u8]) -> SchemaScan {
    use serde::de::Deserializer as _;
    struct Visitor<'a>(&'a mut Vec<Option<String>>);

    impl<'de> serde::de::Visitor<'de> for Visitor<'_> {
        type Value = ();

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            while let Some(key) = map.next_key::<String>()? {
                if key == "schema" {
                    let value = map.next_value::<serde_json::Value>()?;
                    self.0.push(value.as_str().map(str::to_owned));
                } else {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
            Ok(())
        }
    }

    let mut declarations = Vec::new();
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let complete = (&mut deserializer).deserialize_map(Visitor(&mut declarations)).is_ok() && deserializer.end().is_ok();
    SchemaScan { declarations, complete }
}

/// Fields a `review.request/v2` request may carry, for unknown-field errors.
const REQUEST_V2_FIELDS: &[&str] = &["schema", "repository_path", "base_ref", "head_ref", "context", "obligations"];

/// The request exactly as it was derived before v2 existed.  Every request
/// that is not an object declaring v2 is decoded by it from the original
/// text, so it is accepted, decoded and rejected exactly as before.
/// (Its Rust name is part of the derived messages, such as "expected struct
/// ReviewRequest with 5 elements", so it keeps the original name.)
mod legacy {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct ReviewRequest {
        pub(super) schema: String,
        pub(super) repository_path: String,
        pub(super) base_ref: String,
        pub(super) head_ref: String,
        #[serde(default)]
        pub(super) requirements: Option<String>,
    }
}

/// Decodes an object that declares `review.request/v2`, straight from the
/// input.  Each key is checked when it is read, before its value: a
/// `requirements` key or an unknown key is refused whatever its value, so a
/// value that cannot be decoded never hides the real problem.
struct V2Visitor;

impl<'de> serde::de::Visitor<'de> for V2Visitor {
    type Value = ReviewRequest;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a review.request/v2 object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<ReviewRequest, A::Error> {
        use serde::de::Error;
        let mut schema: Option<String> = None;
        let mut repository_path: Option<String> = None;
        let mut base_ref: Option<String> = None;
        let mut head_ref: Option<String> = None;
        let mut context: Option<String> = None;
        let mut obligations: Option<Vec<Obligation>> = None;
        let top = |name| StringField { name, at: Position(None) };

        macro_rules! take {
            ($slot:ident, $seed:expr) => {{
                if $slot.is_some() {
                    return Err(A::Error::duplicate_field(stringify!($slot)));
                }
                $slot = Some(map.next_value_seed($seed)?);
            }};
        }

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "schema" => take!(schema, top("schema")),
                "repository_path" => take!(repository_path, top("repository_path")),
                "base_ref" => take!(base_ref, top("base_ref")),
                "head_ref" => take!(head_ref, top("head_ref")),
                "context" => take!(context, NonNull { name: "context", inner: top("context") }),
                "obligations" => take!(obligations, NonNull { name: "obligations", inner: ObligationList }),
                "requirements" => {
                    return Err(A::Error::custom("requirements is not part of review.request/v2; use context"));
                }
                _ => return Err(A::Error::unknown_field(&key, REQUEST_V2_FIELDS)),
            }
        }
        Ok(ReviewRequest {
            schema: schema.ok_or_else(|| A::Error::missing_field("schema"))?,
            repository_path: repository_path.ok_or_else(|| A::Error::missing_field("repository_path"))?,
            base_ref: base_ref.ok_or_else(|| A::Error::missing_field("base_ref"))?,
            head_ref: head_ref.ok_or_else(|| A::Error::missing_field("head_ref"))?,
            requirements: None,
            context,
            obligations,
        })
    }
}

/// Decodes a `review.request` JSON document by version.
///
/// An object declaring v2 is decoded as v2, each key checked as it is read.
/// Any other input is decoded by the pre-v2 derived decoder straight from
/// `bytes`, so v1 acceptance, values and errors, positions included, are
/// exactly as before v2 existed.  A document that breaks off before its
/// version is settled is decoded as v2 only if the one `schema` read so far
/// is v2, so its first error is reported in the terms of the version it
/// declares.
///
/// Prefer this to the `Deserialize` impl when decoding a document: that
/// impl must read the whole value before choosing a version (see there).
pub fn decode_request_json(bytes: &[u8]) -> Result<ReviewRequest, serde_json::Error> {
    use serde::de::{Deserializer as _, Error};
    if scan_schema_declarations(bytes).declares_v2() {
        let mut deserializer = serde_json::Deserializer::from_slice(bytes);
        let request = (&mut deserializer).deserialize_map(V2Visitor).map_err(|error| {
            // Every member names its own errors (see `name_error`), so this
            // is a backstop: an error on a well-formed document is invalid v2,
            // never malformed JSON.
            if error.is_data() || !is_well_formed_json(bytes) {
                error
            } else {
                serde_json::Error::custom(error.to_string())
            }
        })?;
        deserializer.end()?;
        return Ok(request);
    }
    let legacy: legacy::ReviewRequest = serde_json::from_slice(bytes)?;
    if legacy.schema == REQUEST_SCHEMA_V2 {
        // Only an array reaches here declaring v2.
        return Err(serde_json::Error::custom("review.request/v2 must be a JSON object"));
    }
    Ok(ReviewRequest {
        schema: legacy.schema,
        repository_path: legacy.repository_path,
        base_ref: legacy.base_ref,
        head_ref: legacy.head_ref,
        requirements: legacy.requirements,
        context: None,
        obligations: None,
    })
}

/// Whether `bytes` is one complete JSON value, read without decoding any
/// value (so `1e400` is well-formed).
fn is_well_formed_json(bytes: &[u8]) -> bool {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    serde::de::IgnoredAny::deserialize(&mut deserializer).is_ok() && deserializer.end().is_ok()
}

impl<'de> Deserialize<'de> for ReviewRequest {
    /// Captures the request as raw JSON text, which decodes no values, then
    /// decodes it with `decode_request_json`: the same acceptance, values
    /// and data errors.  A generic deserializer cannot be read twice, so the
    /// whole value is read first: malformed JSON anywhere in it is reported
    /// before any data error, and error positions count from the start of
    /// the value.  `decode_request_json` has neither difference.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let raw = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
        decode_request_json(raw.get().as_bytes()).map_err(D::Error::custom)
    }
}

impl ReviewRequest {
    /// Whether this request uses the `review.request/v2` schema.
    pub fn is_v2(&self) -> bool {
        self.schema == REQUEST_SCHEMA_V2
    }

    /// The obligations the review must answer; empty when none were supplied.
    pub fn obligations(&self) -> &[Obligation] {
        self.obligations.as_deref().unwrap_or(&[])
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FindingOutput {
    pub blocking: bool,
    pub message: String,
    pub severity: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub recommendation: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct UsageSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SkillOutput {
    pub id: String,
    pub version: String,
    pub content_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObligationAssessment {
    pub obligation_id: String,
    pub disposition: String,
    pub evidence: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewResult {
    pub schema: String,
    pub status: ReviewStatus,
    pub reason: ReviewReason,
    pub review_id: String,
    pub completed_at: String,
    pub findings: Vec<FindingOutput>,
    pub usage: UsageSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillOutput>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub obligation_assessments: Vec<ObligationAssessment>,
    /// Obligation ids a `review.request/v2` review ended without answering
    /// (the review did not complete); empty and omitted otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unanswered_obligations: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct AgentError {
    pub schema_version: String,
    pub code: String,
    pub category: String,
    pub message: String,
    pub retryable: bool,
}

pub fn validate_request(request: &ReviewRequest) -> Result<(), String> {
    match request.schema.as_str() {
        REQUEST_SCHEMA_V1 => validate_v1(request),
        REQUEST_SCHEMA_V2 => validate_v2(request),
        other => Err(format!("unsupported schema version: {}", other)),
    }
}

fn validate_v1(request: &ReviewRequest) -> Result<(), String> {
    validate_changeset(request)?;
    if matches!(request.requirements.as_deref(), Some("")) {
        return Err("requirements must not be empty".into());
    }
    if request.context.is_some() {
        return Err("context is not part of review.request/v1; use review.request/v2".into());
    }
    if request.obligations.is_some() {
        return Err("obligations are not part of review.request/v1; use review.request/v2".into());
    }
    Ok(())
}

fn validate_v2(request: &ReviewRequest) -> Result<(), String> {
    validate_changeset(request)?;
    if request.requirements.is_some() {
        return Err("requirements is not part of review.request/v2; use context".into());
    }
    if request.context.as_deref().is_some_and(|context| is_blank(context)) {
        return Err("context must not be empty".into());
    }
    let mut seen = std::collections::HashSet::new();
    for (index, obligation) in request.obligations().iter().enumerate() {
        if is_blank(&obligation.id) {
            return Err(format!("obligations[{index}].id must not be empty"));
        }
        if is_blank(&obligation.question) {
            return Err(format!(
                "question for obligation {} must not be empty",
                obligation.id
            ));
        }
        if !seen.insert(obligation.id.as_str()) {
            return Err(format!("duplicate obligation id: {}", obligation.id));
        }
    }
    Ok(())
}

fn validate_changeset(request: &ReviewRequest) -> Result<(), String> {
    // Check repository path exists
    if !std::path::Path::new(&request.repository_path).exists() {
        return Err(format!(
            "repository path does not exist: {}",
            request.repository_path
        ));
    }
    if request.base_ref.is_empty() {
        return Err("base_ref must not be empty".into());
    }
    if request.head_ref.is_empty() {
        return Err("head_ref must not be empty".into());
    }
    Ok(())
}

pub fn generate_schemas() -> Vec<(&'static str, String)> {
    vec![
        ("review.request.v1.json", request_schema()),
        ("review.request.v2.json", request_v2_schema()),
        ("review.result.v1.json", review_schema()),
        ("agent.error.v1.json", error_schema()),
    ]
}

fn request_schema() -> String {
    "{\n  \"$schema\": \"http://json-schema.org/draft/2020-12/schema\",\n  \"additionalProperties\": false,\n  \"properties\": {\n    \"base_ref\": {\n      \"type\": \"string\"\n    },\n    \"head_ref\": {\n      \"type\": \"string\"\n    },\n    \"repository_path\": {\n      \"type\": \"string\"\n    },\n    \"requirements\": {\n      \"type\": [\"string\", \"null\"]\n    },\n    \"schema\": {\n      \"type\": \"string\",\n      \"const\": \"review.request/v1\"\n    }\n  },\n  \"required\": [\n    \"schema\", \"repository_path\", \"base_ref\", \"head_ref\"\n  ],\n  \"title\": \"Review Request\",\n  \"type\": \"object\"\n}\n".to_string()
}

fn request_v2_schema() -> String {
    r#"{
  "$schema": "http://json-schema.org/draft/2020-12/schema",
  "title": "Review Request v2",
  "type": "object",
  "additionalProperties": false,
  "required": ["schema", "repository_path", "base_ref", "head_ref"],
  "properties": {
    "schema": {
      "type": "string",
      "const": "review.request/v2"
    },
    "repository_path": {
      "type": "string"
    },
    "base_ref": {
      "type": "string",
      "minLength": 1
    },
    "head_ref": {
      "type": "string",
      "minLength": 1
    },
    "context": {
      "description": "Free text that informs the review's judgement. Plain data: never read as a file path.",
      "type": "string",
      "pattern": "\\S"
    },
    "obligations": {
      "description": "Questions the review must answer, each with exactly one obligation_assessments entry. Ids must be unique (checked at validation, compared exactly). May be empty.",
      "type": "array",
      "items": {
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "question"],
        "properties": {
          "id": { "type": "string", "pattern": "\\S" },
          "question": { "type": "string", "pattern": "\\S" }
        }
      }
    }
  }
}
"#
    .to_string()
}

fn review_schema() -> String {
    r#"{
  "$schema": "http://json-schema.org/draft/2020-12/schema",
  "title": "Review Result",
  "type": "object",
  "additionalProperties": false,
  "required": ["schema", "status", "reason", "review_id", "completed_at", "findings", "usage"],
  "properties": {
    "schema": {
      "type": "string",
      "const": "review.result/v1"
    },
    "status": {
      "type": "string",
      "enum": ["APPROVED", "CHANGES_REQUESTED", "INDETERMINATE"]
    },
    "reason": {
      "type": "string",
      "enum": ["REVIEW_ENGINE_NOT_AVAILABLE", "REVIEW_COMPLETED", "MODEL_FAILURE", "BUDGET_EXHAUSTED", "SESSION_STALLED", "LIMIT_EXCEEDED", "CANCELLED", "AUTHENTICATION_FAILURE", "NETWORK_FAILURE", "PROVIDER_FAILURE", "PROVIDER_PAYMENT_REQUIRED", "RATE_LIMITED"]
    },
    "review_id": {
      "type": "string"
    },
    "completed_at": {
      "type": "string"
    },
    "findings": {
      "type": "array",
      "items": {
        "type": "object",
        "additionalProperties": false,
        "required": ["blocking", "message", "severity"],
        "properties": {
          "blocking": { "type": "boolean" },
          "message": { "type": "string" },
          "severity": { "type": "string" },
          "path": { "type": ["string", "null"] },
          "line": { "type": ["integer", "null"] },
          "recommendation": { "type": ["string", "null"] }
        }
      }
    },
    "usage": {
      "type": "object",
      "additionalProperties": false,
      "required": ["input_tokens", "output_tokens"],
      "properties": {
        "input_tokens": { "type": "integer" },
        "output_tokens": { "type": "integer" },
        "estimated_cost_usd": { "type": ["number", "null"] }
      }
    },
    "obligation_assessments": {
      "type": "array",
      "items": {
        "type": "object", "additionalProperties": false,
        "required": ["obligation_id", "disposition", "evidence"],
        "properties": {
          "obligation_id": {"type": "string", "minLength": 1},
          "disposition": {"type": "string", "enum": ["verified", "unresolved", "not_applicable"]},
          "evidence": {"type": "string", "minLength": 1}
        }
      }
    },
    "unanswered_obligations": {
      "type": "array",
      "items": {"type": "string", "minLength": 1}
    },
    "skills": {
      "type": "array",
      "items": {
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "version", "content_hash"],
        "properties": {
          "id": { "type": "string" },
          "version": { "type": "string" },
          "content_hash": { "type": "string" }
        }
      }
    }
  }
}
"#
    .to_string()
}

fn error_schema() -> String {
    "{\n  \"$schema\": \"https://json-schema.org/draft/2020-12/schema\",\n  \"title\": \"Agent Error\",\n  \"type\": \"object\",\n  \"additionalProperties\": false,\n  \"required\": [\"schema_version\", \"code\", \"category\", \"message\", \"retryable\"],\n  \"properties\": {\n    \"schema_version\": { \"type\": \"string\", \"const\": \"agent.error/v1\" },\n    \"code\": { \"type\": \"string\" },\n    \"category\": { \"type\": \"string\" },\n    \"message\": { \"type\": \"string\" },\n    \"retryable\": { \"type\": \"boolean\" }\n  }\n}\n"
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2(obligations: Option<Vec<Obligation>>) -> ReviewRequest {
        ReviewRequest {
            schema: REQUEST_SCHEMA_V2.into(),
            repository_path: ".".into(),
            base_ref: "HEAD~1".into(),
            head_ref: "HEAD".into(),
            requirements: None,
            context: Some("Ticket SA-700: separate context from obligations".into()),
            obligations,
        }
    }

    fn obligation(id: &str, question: &str) -> Obligation {
        Obligation { id: id.into(), question: question.into() }
    }

    fn v1() -> ReviewRequest {
        ReviewRequest {
            schema: REQUEST_SCHEMA_V1.into(),
            repository_path: ".".into(),
            base_ref: "HEAD~1".into(),
            head_ref: "HEAD".into(),
            requirements: None,
            context: None,
            obligations: None,
        }
    }

    #[test]
    fn v2_with_context_and_unique_obligations_is_valid() {
        let request = v2(Some(vec![
            obligation("requirement:SA-698.tests-edges", "Do tests cover the edges?"),
            obligation("requirement:SA-698.index", "Is the index present?"),
        ]));
        assert_eq!(validate_request(&request), Ok(()));
        assert!(request.is_v2());
        assert_eq!(request.obligations().len(), 2);
    }

    #[test]
    fn v2_obligations_may_be_empty_or_absent_and_context_may_be_absent() {
        assert_eq!(validate_request(&v2(Some(vec![]))), Ok(()));
        assert_eq!(validate_request(&v2(None)), Ok(()));
        assert!(v2(None).obligations().is_empty());
        let mut without_context = v2(Some(vec![obligation("a", "q?")]));
        without_context.context = None;
        assert_eq!(validate_request(&without_context), Ok(()));
        let parsed: ReviewRequest = serde_json::from_str(
            r#"{"schema":"review.request/v2","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD"}"#,
        )
        .expect("a v2 request without context or obligations parses");
        assert_eq!(validate_request(&parsed), Ok(()));
    }

    #[test]
    fn v2_rejects_empty_or_blank_obligation_ids() {
        for id in ["", "   "] {
            let error = validate_request(&v2(Some(vec![obligation("ok", "q?"), obligation(id, "q?")])))
                .expect_err("blank id must be rejected");
            assert_eq!(error, "obligations[1].id must not be empty");
        }
    }

    #[test]
    fn v2_rejects_duplicate_ids_and_names_them() {
        let error = validate_request(&v2(Some(vec![
            obligation("requirement:SA-1.a", "q1?"),
            obligation("requirement:SA-1.b", "q2?"),
            obligation("requirement:SA-1.a", "q3?"),
        ])))
        .expect_err("duplicate id must be rejected");
        assert_eq!(error, "duplicate obligation id: requirement:SA-1.a");
    }

    #[test]
    fn v2_ids_are_compared_exactly() {
        let request = v2(Some(vec![obligation("SA-1.a", "q?"), obligation("sa-1.a", "q?")]));
        assert_eq!(validate_request(&request), Ok(()));
    }

    #[test]
    fn v2_rejects_blank_questions_and_names_the_id() {
        for question in ["", " \n"] {
            let error = validate_request(&v2(Some(vec![obligation("requirement:SA-1.a", question)])))
                .expect_err("blank question must be rejected");
            assert_eq!(error, "question for obligation requirement:SA-1.a must not be empty");
        }
    }

    #[test]
    fn v2_rejects_empty_context_and_v1_requirements() {
        let mut empty_context = v2(None);
        empty_context.context = Some(" ".into());
        assert_eq!(validate_request(&empty_context), Err("context must not be empty".into()));
        let mut with_requirements = v2(None);
        with_requirements.requirements = Some("requirements.md".into());
        assert_eq!(
            validate_request(&with_requirements),
            Err("requirements is not part of review.request/v2; use context".into())
        );
    }

    #[test]
    fn v2_rejects_unknown_obligation_fields() {
        let parsed = serde_json::from_str::<ReviewRequest>(
            r#"{"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":"b","obligations":[{"id":"a","question":"q","extra":1}]}"#,
        );
        assert!(parsed.is_err());
    }

    #[test]
    fn v1_rejects_v2_fields() {
        let mut with_context = v1();
        with_context.context = Some("background".into());
        assert_eq!(
            validate_request(&with_context),
            Err("context is not part of review.request/v1; use review.request/v2".into())
        );
        let mut with_obligations = v1();
        with_obligations.obligations = Some(vec![]);
        assert_eq!(
            validate_request(&with_obligations),
            Err("obligations are not part of review.request/v1; use review.request/v2".into())
        );
    }

    #[test]
    fn v1_validation_and_serialization_are_unchanged() {
        assert_eq!(validate_request(&v1()), Ok(()));
        let mut with_requirements = v1();
        with_requirements.requirements = Some("Add retries".into());
        assert_eq!(validate_request(&with_requirements), Ok(()));
        with_requirements.requirements = Some(String::new());
        assert_eq!(
            validate_request(&with_requirements),
            Err("requirements must not be empty".into())
        );
        let mut unsupported = v1();
        unsupported.schema = "review.request/v3".into();
        assert_eq!(
            validate_request(&unsupported),
            Err("unsupported schema version: review.request/v3".into())
        );
        let mut empty_base = v1();
        empty_base.base_ref = String::new();
        assert_eq!(validate_request(&empty_base), Err("base_ref must not be empty".into()));
        assert_eq!(
            serde_json::to_string(&v1()).unwrap(),
            r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD"}"#
        );
        let mut requirements = v1();
        requirements.requirements = Some("r".into());
        assert_eq!(
            serde_json::to_string(&requirements).unwrap(),
            r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD","requirements":"r"}"#
        );
        assert!(!v1().is_v2());
    }

    #[test]
    fn unanswered_obligations_are_omitted_when_empty() {
        let result = ReviewResult {
            schema: "review.result/v1".into(),
            status: ReviewStatus::Indeterminate,
            reason: ReviewReason::LimitExceeded,
            review_id: "rev".into(),
            completed_at: "now".into(),
            findings: vec![],
            usage: UsageSummary::default(),
            skills: vec![],
            obligation_assessments: vec![],
            unanswered_obligations: vec![],
        };
        let json = serde_json::to_value(&result).unwrap();
        assert!(json.get("unanswered_obligations").is_none());
        let named = ReviewResult { unanswered_obligations: vec!["requirement:SA-1.a".into()], ..result };
        let json = serde_json::to_value(&named).unwrap();
        assert_eq!(json["unanswered_obligations"], serde_json::json!(["requirement:SA-1.a"]));
    }

    /// Decodes with `decode_request_json`, the document decoder.
    fn decode(json: &str) -> Result<ReviewRequest, String> {
        decode_request_json(json.as_bytes()).map_err(|e| e.to_string())
    }

    fn v2_with(extra: &str) -> String {
        format!(r#"{{"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":"b"{extra}}}"#)
    }

    #[test]
    fn v2_refuses_repeated_obligation_keys() {
        for (extra, key) in [
            (r#","obligations":[{"id":"a","question":"","question":"Is it covered?"}]"#, "question"),
            (r#","obligations":[{"id":"a","id":"b","question":"Is it covered?"}]"#, "id"),
            (r#","context":"a","context":"b""#, "context"),
            (r#","obligations":[],"obligations":[]"#, "obligations"),
            (r#","base_ref":"c""#, "base_ref"),
        ] {
            let json = v2_with(extra);
            let error = decode(&json).expect_err("a repeated key is ambiguous");
            assert!(error.contains(&format!("duplicate field `{key}`")), "{json}: {error}");
        }
    }

    #[test]
    fn a_positional_request_is_refused_for_v2_and_kept_for_v1() {
        let error = decode(r#"["review.request/v2",".","HEAD~1","HEAD"]"#).expect_err("v2 is an object");
        assert!(error.contains("review.request/v2 must be a JSON object"), "{error}");
        let error = decode(r#"["review.request/v2",".","HEAD~1","HEAD",null]"#).expect_err("v2 is an object");
        assert!(error.contains("review.request/v2 must be a JSON object"), "{error}");
        let legacy = decode(r#"["review.request/v1",".","HEAD~1","HEAD","Add retries"]"#)
            .expect("v1 keeps its legacy positional form");
        assert_eq!(validate_request(&legacy), Ok(()));
        assert_eq!(legacy.requirements.as_deref(), Some("Add retries"));
    }

    /// Complete decoder output for requests that are not v2, recorded from
    /// the decoder derived before v2 existed (baseline 94244a5): values and
    /// error text, including positions, must match exactly.
    #[test]
    fn non_v2_decoding_matches_the_pre_v2_decoder_exactly() {
        let ok = |json: &str| decode(json).map(|request| serde_json::to_string(&request).unwrap());
        let expect_err = |json: &str, expected: &str| assert_eq!(ok(json), Err(expected.to_string()), "{json}");
        let v1 = |rest: &str| format!(r#"{{"schema":"review.request/v1","repository_path":".","base_ref":"a","head_ref":"b"{rest}}}"#);
        let fields = "expected one of `schema`, `repository_path`, `base_ref`, `head_ref`, `requirements`";

        // Positional form: four or five elements, as before.
        assert_eq!(
            ok(r#"["review.request/v1",".","HEAD~1","HEAD"]"#),
            Ok(r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD"}"#.to_string())
        );
        assert_eq!(
            ok(r#"["review.request/v1",".","HEAD~1","HEAD",null]"#),
            Ok(r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD"}"#.to_string())
        );
        assert_eq!(
            ok(r#"["review.request/v1",".","HEAD~1","HEAD","x"]"#),
            Ok(r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD","requirements":"x"}"#.to_string())
        );
        expect_err(r#"["review.request/v1",".","HEAD~1","HEAD","x",1]"#, "trailing characters at line 1 column 46");
        expect_err(
            r#"["review.request/v1",".","HEAD~1"]"#,
            "invalid length 3, expected struct ReviewRequest with 5 elements at line 1 column 34",
        );
        expect_err("[]", "invalid length 0, expected struct ReviewRequest with 5 elements at line 1 column 2");
        expect_err(r#""str""#, r#"invalid type: string "str", expected struct ReviewRequest at line 1 column 5"#);

        // Object form.
        expect_err(&v1(r#","zzz":1"#), &format!("unknown field `zzz`, {fields} at line 1 column 87"));
        expect_err(r#"{"zzz":1,"schema":"review.request/v1"}"#, &format!("unknown field `zzz`, {fields} at line 1 column 6"));
        expect_err(&v1(r#","context":"x""#), &format!("unknown field `context`, {fields} at line 1 column 91"));
        expect_err(
            r#"{"context":"x","schema":"review.request/v1","repository_path":".","base_ref":"a","head_ref":"b"}"#,
            &format!("unknown field `context`, {fields} at line 1 column 10"),
        );
        expect_err(
            r#"{"schema":"review.request/v9","repository_path":".","base_ref":"a","head_ref":"b","obligations":[]}"#,
            &format!("unknown field `obligations`, {fields} at line 1 column 95"),
        );
        expect_err(
            r#"{"schema":"review.request/v1","schema":"review.request/v1"}"#,
            "duplicate field `schema` at line 1 column 38",
        );
        expect_err(r#"{"schema":"review.request/v1"}"#, "missing field `repository_path` at line 1 column 30");
        expect_err(r#"{"repository_path":"."}"#, "missing field `schema` at line 1 column 23");
        expect_err(r#"{"schema":1}"#, "invalid type: integer `1`, expected a string at line 1 column 11");
        expect_err(&v1(r#","requirements":3"#), "invalid type: integer `3`, expected a string at line 1 column 98");
        expect_err(&format!("{} x", v1("")), "trailing characters at line 1 column 84");
        assert_eq!(
            ok(&v1(r#","requirements":null"#)),
            Ok(r#"{"schema":"review.request/v1","repository_path":".","base_ref":"a","head_ref":"b"}"#.to_string())
        );
        assert_eq!(
            ok(r#"{"schema":"review.request/v9","repository_path":".","base_ref":"a","head_ref":"b"}"#),
            Ok(r#"{"schema":"review.request/v9","repository_path":".","base_ref":"a","head_ref":"b"}"#.to_string())
        );

        // The first error is the pre-v2 decoder's first error, even when a
        // later value is a type error or a number out of range.
        expect_err(
            r#"{"context":"x","schema":"review.request/v1","repository_path":".","base_ref":"a","head_ref":42}"#,
            &format!("unknown field `context`, {fields} at line 1 column 10"),
        );
        expect_err(
            r#"{"context":"x","schema":"review.request/v1","head_ref":1e400}"#,
            &format!("unknown field `context`, {fields} at line 1 column 10"),
        );
        expect_err(
            r#"{"schema":"review.request/v1","repository_path":".","base_ref":"a","head_ref":1e400}"#,
            "number out of range at line 1 column 83",
        );
        expect_err(
            r#"  {"schema":"review.request/v1","repository_path":".","base_ref":"a","head_ref":1e400}"#,
            "number out of range at line 1 column 85",
        );
        // A data error is still the first error when malformed JSON follows.
        expect_err(
            r#"{"context":"x","schema":"review.request/v1","head_ref":}"#,
            &format!("unknown field `context`, {fields} at line 1 column 10"),
        );
        expect_err(
            "\n{\"zzz\":1,\"schema\":\"review.request/v1\",",
            &format!("unknown field `zzz`, {fields} at line 2 column 6"),
        );
        expect_err(r#"{"schema":"review.request/v1","#, "EOF while parsing a value at line 1 column 30");
        // Conflicting schema declarations are not v2: the first error is the
        // repeated key, whichever value comes first.
        expect_err(
            r#"{"schema":"review.request/v2","schema":"review.request/v1","context":"x"}"#,
            "duplicate field `schema` at line 1 column 38",
        );
    }

    #[test]
    fn v2_refuses_requirements_by_presence_whatever_its_value() {
        for extra in [
            r#","requirements":42"#,
            r#","requirements":{"a":1}"#,
            r#","requirements":"x""#,
            r#","requirements":1e400"#,
        ] {
            let json = v2_with(extra);
            let error = decode(&json).expect_err("requirements is not part of v2");
            assert!(error.starts_with("requirements is not part of review.request/v2; use context at line 1"), "{json}: {error}");
        }
        let error = decode(r#"{"requirements":1e400,"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":"b"}"#)
            .expect_err("requirements is not part of v2");
        assert!(error.starts_with("requirements is not part of review.request/v2; use context"), "{error}");
        let error = decode(&v2_with(r#","zzz":1e400"#)).expect_err("unknown field");
        assert!(error.starts_with("unknown field `zzz`"), "{error}");
    }

    #[test]
    fn v2_type_errors_name_the_field_and_obligation() {
        for (extra, expected) in [
            (r#","head_ref":1"#, "expected a string for `head_ref`"),
            (r#","context":1"#, "expected a string for `context`"),
            (r#","obligations":[{"id":"a","question":"q?"},{"id":1,"question":"q?"}]"#, "expected a string for `id` in obligations[1]"),
            (r#","obligations":[{"id":"a","question":2}]"#, "expected a string for `question` in obligations[0]"),
            (r#","obligations":[{"id":"a","question":"q?"},{"id":"b"}]"#, "missing field `question` in obligations[1]"),
            (r#","obligations":[{"id":"a","question":"q?","extra":1}]"#, "unknown field `extra` in obligations[0]"),
            (r#","obligations":{"id":"a"}"#, "expected an array of obligations"),
        ] {
            let json = if extra.starts_with(r#","head_ref""#) {
                r#"{"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":1}"#.to_string()
            } else {
                v2_with(extra)
            };
            let error = decode(&json).expect_err("wrong type");
            assert!(error.contains(expected), "{json}: {error}");
        }
    }

    #[test]
    fn a_malformed_v2_document_reports_its_first_error_as_v2() {
        let error = decode(r#"{"schema":"review.request/v2","zzz":1,"context":}"#).expect_err("malformed");
        assert!(error.starts_with("unknown field `zzz`, expected one of `schema`"), "{error}");
        assert!(error.contains("`context`, `obligations`"), "{error}");
        let error = decode(r#"{"schema":"review.request/v2","context":}"#).expect_err("malformed");
        assert!(error.starts_with("expected value"), "{error}");
        assert!(!declares_request_v2(br#"{"schema":"review.request/v2","context":}"#));
    }

    #[test]
    fn out_of_range_values_name_the_field() {
        for (extra, expected) in [
            (r#","obligations":[{"id":"a","question":1e400}]"#, "number out of range for `question` in obligations[0] at line 1"),
            (r#","obligations":[{"id":"a","question":"q?"},{"id":-1e400,"question":"q?"}]"#, "number out of range for `id` in obligations[1] at line 1"),
            (r#","context":1e400"#, "number out of range for `context` at line 1"),
            (r#","obligations":1e400"#, "number out of range for `obligations` at line 1"),
            (r#","obligations":[1e400]"#, "number out of range for entry in obligations[0] at line 1"),
            (r#","obligations":[{"id":"a","question":"q?"},-1e400]"#, "number out of range for entry in obligations[1] at line 1"),
        ] {
            let json = v2_with(extra);
            let error = decode_request_json(json.as_bytes()).expect_err("out of range");
            assert!(error.is_data(), "{json}: a well-formed v2 document is invalid v2, not malformed JSON");
            let error = error.to_string();
            assert!(error.starts_with(expected), "{json}: {error}");
        }
    }

    /// The `Deserialize` impl agrees with `decode_request_json` on every
    /// well-formed document; it reads the whole value first, so it reports
    /// malformed JSON before data errors and counts positions from the
    /// value.
    #[test]
    fn the_deserialize_impl_agrees_on_well_formed_documents() {
        let generic = |json: &str| serde_json::from_str::<ReviewRequest>(json).map_err(|e| e.to_string());
        let text = |result: Result<ReviewRequest, String>| result.map(|request| serde_json::to_string(&request).unwrap());
        for json in [
            r#"["review.request/v1",".","HEAD~1","HEAD","x"]"#,
            r#"{"schema":"review.request/v1","repository_path":".","base_ref":"a","head_ref":"b"}"#,
            r#"{"context":"x","schema":"review.request/v1","head_ref":1e400}"#,
            r#"{"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":"b","context":"c","obligations":[]}"#,
            r#"{"requirements":1e400,"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":"b"}"#,
            r#"{"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":"b","obligations":[{"id":1}]}"#,
            r#"["review.request/v2",".","a","b"]"#,
        ] {
            assert_eq!(text(generic(json)), text(decode(json)), "{json}");
        }
        let error = generic(r#"{"context":"x","schema":"review.request/v1","head_ref":}"#).expect_err("malformed");
        assert!(error.starts_with("expected value"), "{error}");
    }

    /// Every rejected well-formed v2 document is a data error, so callers
    /// report it as invalid v2; malformed JSON stays a syntax error.
    #[test]
    fn v2_errors_on_well_formed_documents_are_data_errors() {
        for extra in [
            r#","obligations":1e400"#,
            r#","obligations":[1e400]"#,
            r#","obligations":[{"id":1e400,"question":"q?"}]"#,
            r#","obligations":[{"id":"a","question":"q?","x":1e400}]"#,
            r#","context":-1e400"#,
            r#","zzz":1e400"#,
            r#","requirements":1e400"#,
            r#","obligations":[[1e400]]"#,
            r#","obligations":{"id":1e400}"#,
        ] {
            let json = v2_with(extra);
            let error = decode_request_json(json.as_bytes()).expect_err("invalid v2");
            assert!(error.is_data(), "{json}: {error}");
        }
        for malformed in [
            &br#"{"schema":"review.request/v2","obligations":["#[..],
            br#"{"schema":"review.request/v2","obligations":[{"id":}]}"#,
            br#"{"schema":"review.request/v2","context":}"#,
            format!("{} x", v2_with("")).as_bytes(),
        ] {
            let error = decode_request_json(malformed).expect_err("malformed");
            assert!(!error.is_data(), "{error}");
        }
        assert!(!is_well_formed_json(br#"{"a":1} 2"#));
        assert!(is_well_formed_json(br#" {"a":[1e400,-1e400]} "#));
    }

    #[test]
    fn requests_also_decode_from_a_json_value() {
        let request: ReviewRequest = serde_json::from_value(serde_json::json!({
            "schema": "review.request/v2", "repository_path": ".", "base_ref": "a", "head_ref": "b",
            "context": "Ticket", "obligations": [{"id": "requirement:SA-1.a", "question": "Covered?"}],
        }))
        .expect("v2 value decodes");
        assert_eq!(request.obligations(), &[obligation("requirement:SA-1.a", "Covered?")]);
        let request: ReviewRequest = serde_json::from_value(serde_json::json!({
            "schema": "review.request/v1", "repository_path": ".", "base_ref": "a", "head_ref": "b",
        }))
        .expect("v1 value decodes");
        assert_eq!(validate_request(&request), Ok(()));
    }

    #[test]
    fn v2_unknown_fields_list_the_v2_fields() {
        let error = decode(&v2_with(r#","zzz":1"#)).expect_err("unknown field");
        assert!(
            error.starts_with("unknown field `zzz`, expected one of `schema`, `repository_path`, `base_ref`, `head_ref`, `context`, `obligations`"),
            "{error}"
        );
        let request = decode(r#"{"context":"Ticket","obligations":[],"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":"b"}"#)
            .expect("v2 keys may precede the schema key");
        assert_eq!(request.context.as_deref(), Some("Ticket"));
        let error = decode(&v2_with(r#","context":"a","context":"b""#)).expect_err("repeated context");
        assert!(error.contains("duplicate field `context`"), "{error}");
    }

    #[test]
    fn v2_refuses_positional_obligations() {
        for extra in [r#","obligations":[["a","Is it covered?"]]"#, r#","obligations":["a"]"#] {
            let json = v2_with(extra);
            let error = decode(&json).expect_err("an obligation must be an object");
            assert!(error.contains("expected an obligation object"), "{json}: {error}");
        }
    }

    #[test]
    fn blank_means_ecmascript_whitespace_like_the_schema_patterns() {
        // U+FEFF is whitespace to ECMAScript `\s` but not to `str::trim`;
        // U+0085 is the reverse.  Validation follows the schema.
        assert!(is_blank("\u{FEFF}"));
        assert!(is_blank(" \t\u{A0}\u{3000}\u{2028}"));
        assert!(!is_blank("\u{85}"));
        assert!(!is_blank(" a "));
        for (extra, expected) in [
            (r#","context":"\uFEFF""#, Err("context must not be empty".to_string())),
            (r#","context":"\u0085""#, Ok(())),
            (r#","obligations":[{"id":"\uFEFF","question":"q?"}]"#, Err("obligations[0].id must not be empty".to_string())),
            (r#","obligations":[{"id":"a","question":"\uFEFF"}]"#, Err("question for obligation a must not be empty".to_string())),
            (r#","obligations":[{"id":"\u0085","question":"\u0085"}]"#, Ok(())),
        ] {
            let json = v2_with(extra);
            let request = decode(&json).expect("well-formed v2 request decodes");
            assert_eq!(validate_request(&request), expected, "{json}");
        }
    }

    #[test]
    fn a_repeated_schema_key_never_declares_v2() {
        let v1 = r#""schema":"review.request/v1""#;
        let v2 = r#""schema":"review.request/v2""#;
        for json in [format!("{{{v1},{v2}}}"), format!("{{{v2},{v1}}}"), format!("{{{v2},{v2}}}")] {
            assert!(!declares_request_v2(json.as_bytes()), "{json}");
        }
        assert!(declares_request_v2(format!(r#"{{"a":{{"schema":1}},{v2}}}"#).as_bytes()));
        assert!(!declares_request_v2(br#"{"schema":null}"#));
        assert!(!declares_request_v2(b"[]"));
    }

    #[test]
    fn v1_json_round_trips_with_its_pre_v2_outcome() {
        for (json, expected) in [
            (
                r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD"}"#,
                r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD"}"#,
            ),
            (
                r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD","requirements":"Add retries"}"#,
                r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD","requirements":"Add retries"}"#,
            ),
            (
                r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD","requirements":null}"#,
                r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD"}"#,
            ),
        ] {
            let request = decode(json).expect("v1 request decodes");
            assert_eq!(validate_request(&request), Ok(()), "{json}");
            assert_eq!(serde_json::to_string(&request).unwrap(), expected, "{json}");
        }
        let empty = decode(
            r#"{"schema":"review.request/v1","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD","requirements":""}"#,
        )
        .expect("v1 request decodes");
        assert_eq!(validate_request(&empty), Err("requirements must not be empty".into()));
        assert!(decode(r#"{"schema":"review.request/v1","repository_path":".","base_ref":"a","head_ref":"b","unexpected":1}"#)
            .unwrap_err()
            .contains("unknown field `unexpected`"));
    }

    #[test]
    fn v1_refuses_v2_keys_even_when_null() {
        for key in ["context", "obligations"] {
            for value in ["null", r#""x""#, "[]"] {
                let json = format!(
                    r#"{{"schema":"review.request/v1","repository_path":".","base_ref":"a","head_ref":"b","{key}":{value}}}"#
                );
                let error = decode(&json).expect_err("a v2 key is not part of v1");
                assert!(error.contains(&format!("unknown field `{key}`")), "{json}: {error}");
            }
        }
    }

    #[test]
    fn v2_refuses_requirements_and_null_v2_keys() {
        let error = decode(
            r#"{"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":"b","requirements":null}"#,
        )
        .expect_err("requirements is not part of v2");
        assert!(error.contains("requirements is not part of review.request/v2; use context"), "{error}");
        for key in ["context", "obligations"] {
            let json = format!(
                r#"{{"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":"b","{key}":null}}"#
            );
            let error = decode(&json).expect_err("explicit null is refused");
            assert!(error.contains(&format!("{key} must not be null")), "{json}: {error}");
        }
        let missing_question = decode(
            r#"{"schema":"review.request/v2","repository_path":".","base_ref":"a","head_ref":"b","obligations":[{"id":"a"}]}"#,
        )
        .expect_err("a question is required");
        assert!(missing_question.contains("missing field `question`"), "{missing_question}");
    }

    #[test]
    fn v2_json_round_trips() {
        let json = r#"{"schema":"review.request/v2","repository_path":".","base_ref":"HEAD~1","head_ref":"HEAD","context":"Ticket","obligations":[{"id":"requirement:SA-1.a","question":"Covered?"}]}"#;
        assert!(declares_request_v2(json.as_bytes()));
        assert!(!declares_request_v2(br#"{"schema":"review.request/v1"}"#));
        assert!(!declares_request_v2(b"not json"));
        let request = decode(json).expect("v2 request decodes");
        assert_eq!(validate_request(&request), Ok(()));
        assert_eq!(request.obligations(), &[obligation("requirement:SA-1.a", "Covered?")]);
        assert_eq!(serde_json::to_string(&request).unwrap(), json);
    }
}
