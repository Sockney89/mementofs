//! Path scopes: an optional virtual-path prefix that contains an agent session.
//!
//! A scope is a guardrail, not an authorization boundary. A same-user client
//! can connect without one; real isolation means a separate OS user and data
//! directory.

use serde::{Deserialize, Serialize};

use crate::contract::MAX_PATH_CHARS;

/// A normalized virtual-path prefix, e.g. `/projects/purchase-rw`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope(String);

/// Why a scope or a path was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScopeError {
    #[error("scope must start with `/`")]
    MissingLeadingSlash,
    #[error("scope must not end with `/`")]
    TrailingSlash,
    #[error("scope must not contain empty segments (`//`)")]
    EmptySegment,
    #[error("scope contains `{0}`; allowed characters are [a-z0-9-_./]")]
    InvalidCharacter(char),
    #[error("scope segment `{0}` is not allowed")]
    InvalidSegment(String),
    #[error("scope exceeds {MAX_PATH_CHARS} characters")]
    TooLong,
    #[error("path `{path}` is outside the scope `{scope}`")]
    Outside { scope: String, path: String },
}

impl Scope {
    /// Parse and normalize a scope prefix.
    pub fn parse(value: &str) -> Result<Self, ScopeError> {
        let value = value.trim();
        if value.is_empty() || !value.starts_with('/') {
            return Err(ScopeError::MissingLeadingSlash);
        }
        if value.chars().count() > MAX_PATH_CHARS {
            return Err(ScopeError::TooLong);
        }
        if value != "/" && value.ends_with('/') {
            return Err(ScopeError::TrailingSlash);
        }
        if let Some(character) = value.chars().find(|character| {
            !(character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '-' | '_' | '.' | '/'))
        }) {
            return Err(ScopeError::InvalidCharacter(character));
        }
        if value != "/" {
            for segment in value[1..].split('/') {
                if segment.is_empty() {
                    return Err(ScopeError::EmptySegment);
                }
                if segment == "." || segment == ".." {
                    return Err(ScopeError::InvalidSegment(segment.to_string()));
                }
            }
        }
        Ok(Self(value.to_string()))
    }

    /// Segment-aware containment: `/projects/a` contains `/projects/a/b`,
    /// but not `/projects/ab`.
    pub fn contains(&self, path: &str) -> bool {
        if self.0 == "/" {
            return path.starts_with('/');
        }
        path == self.0
            || path
                .strip_prefix(&self.0)
                .is_some_and(|rest| rest.starts_with('/'))
    }

    /// Resolve a requested prefix against the scope.
    ///
    /// `None` defaults to the scope itself; a requested prefix must be inside
    /// the scope (a parent prefix would widen the view and is rejected).
    pub fn resolve_prefix(&self, requested: Option<&str>) -> Result<String, ScopeError> {
        match requested {
            None => Ok(self.0.clone()),
            Some(requested) => {
                let normalized = if requested == "/" {
                    "/"
                } else {
                    requested.trim_end_matches('/')
                };
                if self.contains(normalized) {
                    Ok(normalized.to_string())
                } else {
                    Err(ScopeError::Outside {
                        scope: self.0.clone(),
                        path: requested.to_string(),
                    })
                }
            }
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_rejects_prefixes() {
        assert!(Scope::parse("/projects/a").is_ok());
        assert!(Scope::parse("/").is_ok());
        assert!(Scope::parse("  /projects/a  ").is_ok());

        for bad in [
            "",
            "projects/a",
            "/projects/a/",
            "/Projects/a",
            "/projects//a",
            "/projects/../a",
            "/projects/a!",
        ] {
            assert!(Scope::parse(bad).is_err(), "expected `{bad}` to be invalid");
        }
        assert!(Scope::parse(&format!("/{}", "a".repeat(200))).is_err());
    }

    #[test]
    fn containment_respects_segment_boundaries() {
        let scope = Scope::parse("/projects/a").unwrap();
        assert!(scope.contains("/projects/a"));
        assert!(scope.contains("/projects/a/b/c"));
        assert!(!scope.contains("/projects/ab"));
        assert!(!scope.contains("/projects"));
        assert!(!scope.contains("/other"));

        let root = Scope::parse("/").unwrap();
        assert!(root.contains("/anything/at/all"));
    }

    #[test]
    fn prefix_resolution_defaults_and_narrows_only() {
        let scope = Scope::parse("/projects/a").unwrap();
        assert_eq!(scope.resolve_prefix(None).unwrap(), "/projects/a");
        assert_eq!(
            scope.resolve_prefix(Some("/projects/a/auth")).unwrap(),
            "/projects/a/auth"
        );
        assert!(scope.resolve_prefix(Some("/projects")).is_err());
        assert!(scope.resolve_prefix(Some("/other")).is_err());

        let root = Scope::parse("/").unwrap();
        assert_eq!(root.resolve_prefix(Some("/projects")).unwrap(), "/projects");
    }

    use proptest::prelude::*;

    proptest! {
        #[test]
        fn arbitrary_scopes_never_panic(value in ".{0,200}") {
            let _ = Scope::parse(&value);
        }

        #[test]
        fn parsed_scopes_contain_themselves(value in "/[a-z0-9/_-]{0,120}") {
            if let Ok(scope) = Scope::parse(&value) {
                prop_assert!(scope.contains(scope.as_str()));
            }
        }
    }
}
