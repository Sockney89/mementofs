//! Write-time contracts.
//!
//! Every write is validated synchronously before it can mutate the in-memory
//! graph. Validation collects *all* failures so an agent can fix the whole
//! payload in one round-trip, and each failure carries a stable error code plus
//! a remediation hint (see `MEMENTOFS_SPEC.md`, section 5).

use std::collections::HashSet;

use serde::Serialize;

use crate::model::{EdgeRelation, TtlTier};

/// Maximum length of a virtual path, in characters.
pub const MAX_PATH_CHARS: usize = 160;
/// Minimum number of path segments (excluding the leading slash).
pub const MIN_PATH_DEPTH: usize = 2;
/// Maximum number of path segments (excluding the leading slash).
pub const MAX_PATH_DEPTH: usize = 8;
pub const MIN_TITLE_CHARS: usize = 3;
pub const MAX_TITLE_CHARS: usize = 80;
pub const MIN_SUMMARY_CHARS: usize = 20;
pub const MAX_SUMMARY_CHARS: usize = 120;
pub const MIN_BODY_CHARS: usize = 1;
pub const MAX_BODY_CHARS: usize = 1200;
pub const MIN_TAGS: usize = 2;
pub const MAX_TAGS: usize = 8;
pub const MAX_TAG_CHARS: usize = 32;

/// Stable machine-readable contract error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ErrorCode {
    #[serde(rename = "ERR_INVALID_PATH")]
    InvalidPath,
    #[serde(rename = "ERR_BODY_TOO_LONG")]
    BodyTooLong,
    #[serde(rename = "ERR_INVALID_SUMMARY")]
    InvalidSummary,
    #[serde(rename = "ERR_INVALID_TITLE")]
    InvalidTitle,
    #[serde(rename = "ERR_INVALID_TAGS")]
    InvalidTags,
    #[serde(rename = "ERR_MISSING_TTL")]
    MissingTtl,
    #[serde(rename = "ERR_INVALID_IMPORTANCE")]
    InvalidImportance,
}

impl ErrorCode {
    /// The wire code, e.g. `ERR_INVALID_PATH`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidPath => "ERR_INVALID_PATH",
            Self::BodyTooLong => "ERR_BODY_TOO_LONG",
            Self::InvalidSummary => "ERR_INVALID_SUMMARY",
            Self::InvalidTitle => "ERR_INVALID_TITLE",
            Self::InvalidTags => "ERR_INVALID_TAGS",
            Self::MissingTtl => "ERR_MISSING_TTL",
            Self::InvalidImportance => "ERR_INVALID_IMPORTANCE",
        }
    }
}

/// A single contract violation with an agent-facing remediation hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContractError {
    pub code: ErrorCode,
    pub field: &'static str,
    pub message: String,
    pub hint: String,
}

impl ContractError {
    fn new(
        code: ErrorCode,
        field: &'static str,
        message: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            code,
            field,
            message: message.into(),
            hint: hint.into(),
        }
    }
}

impl std::fmt::Display for ContractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ({}): {} Hint: {}",
            self.code.as_str(),
            self.field,
            self.message,
            self.hint
        )
    }
}

/// Raw, not-yet-validated input to `memento_write`.
#[derive(Debug, Clone, PartialEq)]
pub struct WriteInput {
    pub path: String,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub tags: Vec<String>,
    pub ttl_tier: Option<TtlTier>,
    pub importance: Option<f32>,
    pub links: Vec<(String, EdgeRelation)>,
    pub supersedes_path: Option<String>,
}

impl WriteInput {
    /// Build an input with the required fields; optional fields default to empty.
    pub fn new(
        path: impl Into<String>,
        title: impl Into<String>,
        summary: impl Into<String>,
        body: impl Into<String>,
        tags: Vec<String>,
        ttl_tier: TtlTier,
    ) -> Self {
        Self {
            path: path.into(),
            title: title.into(),
            summary: summary.into(),
            body: body.into(),
            tags,
            ttl_tier: Some(ttl_tier),
            importance: None,
            links: Vec::new(),
            supersedes_path: None,
        }
    }

    pub fn with_importance(mut self, importance: f32) -> Self {
        self.importance = Some(importance);
        self
    }

    pub fn with_link(mut self, target_path: impl Into<String>, relation: EdgeRelation) -> Self {
        self.links.push((target_path.into(), relation));
        self
    }

    pub fn with_supersedes(mut self, path: impl Into<String>) -> Self {
        self.supersedes_path = Some(path.into());
        self
    }
}

/// Input that has passed every contract check.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedWrite {
    pub path: String,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub tags: Vec<String>,
    pub ttl_tier: TtlTier,
    pub importance: f32,
    pub links: Vec<(String, EdgeRelation)>,
    pub supersedes_path: Option<String>,
    /// Valid `[[/path]]` targets found in the body, deduplicated in order.
    pub wikilinks: Vec<String>,
    /// Malformed `[[...]]` targets that were ignored.
    pub ignored_wikilinks: Vec<String>,
}

/// Validate a write payload, returning every violation at once.
pub fn validate(input: &WriteInput) -> Result<ValidatedWrite, Vec<ContractError>> {
    let mut errors = Vec::new();

    if let Some(error) = path_error(&input.path) {
        errors.push(error);
    }
    if let Some((target, _)) = input
        .links
        .iter()
        .find(|(target, _)| path_error(target).is_some())
    {
        let mut error = path_error(target).expect("checked above");
        error.field = "links.target_path";
        errors.push(error);
    }
    if let Some(supersedes) = &input.supersedes_path {
        if let Some(mut error) = path_error(supersedes) {
            error.field = "supersedes_path";
            errors.push(error);
        }
    }

    let title_chars = input.title.chars().count();
    if !(MIN_TITLE_CHARS..=MAX_TITLE_CHARS).contains(&title_chars) || !is_single_line(&input.title)
    {
        errors.push(ContractError::new(
            ErrorCode::InvalidTitle,
            "title",
            format!(
                "title must be {MIN_TITLE_CHARS}..={MAX_TITLE_CHARS} characters on a single line (got {title_chars})"
            ),
            format!(
                "Provide a concise single-line title between {MIN_TITLE_CHARS} and {MAX_TITLE_CHARS} characters."
            ),
        ));
    }

    let summary_chars = input.summary.chars().count();
    if !(MIN_SUMMARY_CHARS..=MAX_SUMMARY_CHARS).contains(&summary_chars)
        || !is_single_line(&input.summary)
    {
        errors.push(ContractError::new(
            ErrorCode::InvalidSummary,
            "summary",
            format!(
                "summary must be {MIN_SUMMARY_CHARS}..={MAX_SUMMARY_CHARS} characters on a single line (got {summary_chars})"
            ),
            format!(
                "Provide a dense 1-line abstract between {MIN_SUMMARY_CHARS} and {MAX_SUMMARY_CHARS} characters for index previews."
            ),
        ));
    }

    let body_chars = input.body.chars().count();
    if !(MIN_BODY_CHARS..=MAX_BODY_CHARS).contains(&body_chars) {
        errors.push(ContractError::new(
            ErrorCode::BodyTooLong,
            "body",
            format!("body must be {MIN_BODY_CHARS}..={MAX_BODY_CHARS} characters (got {body_chars})"),
            format!(
                "Distill into atomic facts (<= {MAX_BODY_CHARS} chars) or split into 2-3 linked child nodes."
            ),
        ));
    }

    let mut seen_tags = HashSet::new();
    if !(MIN_TAGS..=MAX_TAGS).contains(&input.tags.len()) {
        errors.push(ContractError::new(
            ErrorCode::InvalidTags,
            "tags",
            format!(
                "expected {MIN_TAGS}..={MAX_TAGS} tags, got {}",
                input.tags.len()
            ),
            "Supply 2 to 8 normalized lowercase kebab-case tags (include the project name tag).",
        ));
    }
    if let Some(bad) = input.tags.iter().find(|tag| !is_valid_tag(tag)) {
        errors.push(ContractError::new(
            ErrorCode::InvalidTags,
            "tags",
            format!("tag `{bad}` must match [a-z0-9-] and be 1..={MAX_TAG_CHARS} characters"),
            "Normalize every tag to lowercase kebab-case, e.g. `auth-service`.",
        ));
    }
    if let Some(duplicate) = input
        .tags
        .iter()
        .find(|tag| !seen_tags.insert((*tag).clone()))
    {
        errors.push(ContractError::new(
            ErrorCode::InvalidTags,
            "tags",
            format!("duplicate tag `{duplicate}`"),
            "Each tag may appear only once.",
        ));
    }

    let ttl_tier = match input.ttl_tier {
        Some(tier) => tier,
        None => {
            errors.push(ContractError::new(
                ErrorCode::MissingTtl,
                "ttl_tier",
                "ttl_tier is required",
                "Classify longevity explicitly using one of: ephemeral, sprint, architectural, permanent.",
            ));
            TtlTier::Sprint
        }
    };

    let importance = match input.importance {
        Some(value) if value.is_finite() && (0.0..=1.0).contains(&value) => value,
        Some(value) => {
            errors.push(ContractError::new(
                ErrorCode::InvalidImportance,
                "importance",
                format!("importance must be a finite float between 0.0 and 1.0 (got {value})"),
                "Provide a float between 0.0 and 1.0.",
            ));
            ttl_tier.default_importance()
        }
        None => ttl_tier.default_importance(),
    };

    let (wikilinks, ignored_wikilinks) = extract_wikilinks(&input.body);

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(ValidatedWrite {
        path: input.path.clone(),
        title: input.title.clone(),
        summary: input.summary.clone(),
        body: input.body.clone(),
        tags: input.tags.clone(),
        ttl_tier,
        importance,
        links: input.links.clone(),
        supersedes_path: input.supersedes_path.clone(),
        wikilinks,
        ignored_wikilinks,
    })
}

fn is_single_line(value: &str) -> bool {
    !value.chars().any(|c| c == '\n' || c == '\r')
}

fn is_valid_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.chars().count() <= MAX_TAG_CHARS
        && tag
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn is_path_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.' | '/')
}

/// Validate a virtual path. Returns `None` when the path is well formed.
pub fn path_error(path: &str) -> Option<ContractError> {
    let hint = "Format path like /projects/<repo>/<topic>/<node-slug>.";
    let invalid = |message: String| {
        Some(ContractError::new(
            ErrorCode::InvalidPath,
            "path",
            message,
            hint,
        ))
    };

    if path.is_empty() {
        return invalid("path is empty".to_string());
    }
    if path.chars().count() > MAX_PATH_CHARS {
        return invalid(format!("path exceeds {MAX_PATH_CHARS} characters"));
    }
    if !path.starts_with('/') {
        return invalid("path must start with `/`".to_string());
    }
    if path.ends_with('/') {
        return invalid("path must not end with `/`".to_string());
    }
    if let Some(c) = path.chars().find(|c| !is_path_char(*c)) {
        return invalid(format!(
            "path contains `{c}`; allowed characters are [a-z0-9-_./]"
        ));
    }

    let segments: Vec<&str> = path[1..].split('/').collect();
    if segments.len() < MIN_PATH_DEPTH || segments.len() > MAX_PATH_DEPTH {
        return invalid(format!(
            "path depth must be {MIN_PATH_DEPTH}..={MAX_PATH_DEPTH} segments (got {})",
            segments.len()
        ));
    }
    if let Some(segment) = segments.iter().find(|segment| segment.is_empty()) {
        let _ = segment;
        return invalid("path must not contain empty segments (`//`)".to_string());
    }
    if let Some(segment) = segments
        .iter()
        .find(|segment| **segment == "." || **segment == "..")
    {
        return invalid(format!("path segment `{segment}` is not allowed"));
    }

    None
}

/// Extract valid `[[/path]]` wikilinks from a body.
///
/// Returns `(valid, ignored)`: valid targets are deduplicated in order of
/// appearance; malformed targets are reported separately rather than failing
/// the write.
pub fn extract_wikilinks(body: &str) -> (Vec<String>, Vec<String>) {
    let mut valid = Vec::new();
    let mut ignored = Vec::new();
    let mut seen = HashSet::new();
    let mut rest = body;

    while let Some(start) = rest.find("[[") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("]]") else {
            break;
        };
        let inner = after[..end].trim();
        if path_error(inner).is_none() {
            if seen.insert(inner.to_string()) {
                valid.push(inner.to_string());
            }
        } else {
            ignored.push(inner.to_string());
        }
        rest = &after[end + 2..];
    }

    (valid, ignored)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_input() -> WriteInput {
        WriteInput::new(
            "/projects/demo/auth-contract",
            "Auth contract",
            "RS256 token contract between service A and service B.",
            "Service B validates tokens using [[/projects/demo/jwks-contract]].",
            vec!["demo".to_string(), "auth".to_string()],
            TtlTier::Architectural,
        )
    }

    fn codes(errors: Vec<ContractError>) -> Vec<ErrorCode> {
        errors.into_iter().map(|error| error.code).collect()
    }

    #[test]
    fn valid_input_passes_and_fills_defaults() {
        let validated = validate(&valid_input()).expect("valid");
        assert_eq!(
            validated.importance,
            TtlTier::Architectural.default_importance()
        );
        assert_eq!(
            validated.wikilinks,
            vec!["/projects/demo/jwks-contract".to_string()]
        );
        assert!(validated.ignored_wikilinks.is_empty());
    }

    #[test]
    fn path_rules() {
        let bad = [
            "",
            "projects/demo/auth",
            "/projects/demo/",
            "/Projects/demo/auth",
            "/projects//auth",
            "/one",
            "/a/b/c/d/e/f/g/h/i",
            "/projects/demo/../auth",
            "/projects/demo/auth!",
        ];
        for path in bad {
            assert!(
                path_error(path).is_some(),
                "expected `{path}` to be invalid"
            );
        }
        assert!(path_error("/a/b").is_none());
        assert!(path_error("/a/b/c/d/e/f/g/h").is_none());
        assert!(path_error(&format!("/a/{}", "b".repeat(160))).is_some());
    }

    #[test]
    fn title_rules() {
        let mut input = valid_input();
        input.title = "ab".to_string();
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidTitle));

        input.title = "a".repeat(81);
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidTitle));

        input.title = "two\nlines".to_string();
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidTitle));
    }

    #[test]
    fn summary_rules() {
        let mut input = valid_input();
        input.summary = "too short".to_string();
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidSummary));

        input.summary = "x".repeat(121);
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidSummary));

        input.summary = "first line\nsecond line".to_string();
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidSummary));
    }

    #[test]
    fn body_rules() {
        let mut input = valid_input();
        input.body = String::new();
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::BodyTooLong));

        input.body = "x".repeat(1201);
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::BodyTooLong));

        input.body = "x".repeat(1200);
        assert!(validate(&input).is_ok());
    }

    #[test]
    fn tag_rules() {
        let mut input = valid_input();
        input.tags = vec!["only-one".to_string()];
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidTags));

        input.tags = (0..9).map(|i| format!("tag-{i}")).collect();
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidTags));

        input.tags = vec!["Bad_Tag".to_string(), "ok".to_string()];
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidTags));

        input.tags = vec!["a".repeat(33), "ok".to_string()];
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidTags));

        input.tags = vec!["dup".to_string(), "dup".to_string()];
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidTags));
    }

    #[test]
    fn ttl_is_required() {
        let mut input = valid_input();
        input.ttl_tier = None;
        assert!(codes(validate(&input).unwrap_err()).contains(&ErrorCode::MissingTtl));
    }

    #[test]
    fn importance_rules() {
        for bad in [-0.1, 1.1, f32::NAN, f32::INFINITY] {
            let input = valid_input().with_importance(bad);
            assert!(
                codes(validate(&input).unwrap_err()).contains(&ErrorCode::InvalidImportance),
                "expected {bad} to be rejected"
            );
        }
        assert!(validate(&valid_input().with_importance(1.0)).is_ok());
        assert!(validate(&valid_input().with_importance(0.0)).is_ok());
    }

    #[test]
    fn all_failures_are_collected() {
        let mut input = valid_input();
        input.path = "bad".to_string();
        input.title = String::new();
        input.summary = String::new();
        input.body = String::new();
        input.tags.clear();
        input.ttl_tier = None;
        let errors = validate(&input).unwrap_err();
        assert_eq!(errors.len(), 6);
    }

    #[test]
    fn boundary_values_pass() {
        let mut input = valid_input();
        input.title = "abc".to_string();
        input.summary = "x".repeat(20);
        input.body = "x".repeat(1200);
        input.tags = (0..8).map(|i| format!("t{i}")).collect();
        assert!(validate(&input).is_ok());

        input.title = "x".repeat(80);
        input.summary = "x".repeat(120);
        assert!(validate(&input).is_ok());
    }

    #[test]
    fn link_and_supersede_targets_must_be_valid_paths() {
        let input = valid_input().with_link("Bad Path", EdgeRelation::Calls);
        let errors = validate(&input).unwrap_err();
        assert!(errors.iter().any(|error| {
            error.code == ErrorCode::InvalidPath && error.field == "links.target_path"
        }));

        let input = valid_input().with_supersedes("also bad");
        let errors = validate(&input).unwrap_err();
        assert!(errors.iter().any(|error| error.field == "supersedes_path"));
    }

    #[test]
    fn wikilinks_are_deduplicated_and_malformed_ones_ignored() {
        let (valid, ignored) =
            extract_wikilinks("[[/a/b]] [[/a/b]] [[Bad]] [[/a/c/]] [[/a/d]] no closing [[/a/e");
        assert_eq!(valid, vec!["/a/b".to_string(), "/a/d".to_string()]);
        assert_eq!(ignored, vec!["Bad".to_string(), "/a/c/".to_string()]);
    }

    #[test]
    fn error_serializes_with_wire_code() {
        let error = path_error("bad").unwrap();
        let json = serde_json::to_value(&error).unwrap();
        assert_eq!(json["code"], "ERR_INVALID_PATH");
        assert_eq!(json["field"], "path");
    }

    use proptest::prelude::*;

    proptest! {
        #[test]
        fn arbitrary_writes_never_panic(
            path in ".{0,200}",
            title in ".{0,120}",
            summary in ".{0,160}",
            body in ".{0,1500}",
            tags in prop::collection::vec(".{0,40}", 0..10),
            importance in prop::option::of(any::<f32>()),
            ttl in prop::option::of(0u8..4),
        ) {
            let ttl = ttl.map(|index| match index {
                0 => TtlTier::Ephemeral,
                1 => TtlTier::Sprint,
                2 => TtlTier::Architectural,
                _ => TtlTier::Permanent,
            });
            let input = WriteInput {
                path,
                title,
                summary,
                body,
                tags,
                ttl_tier: ttl,
                importance,
                links: Vec::new(),
                supersedes_path: None,
            };
            let _ = validate(&input);
        }
    }
}
