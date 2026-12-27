// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
// SPDX-License-Identifier: MIT

use anyhow::{Context, Error};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

/// Builds a `GlobSet` from the optional `--name` patterns (empty set matches
/// nothing).
///
/// # Errors
///
/// If any pattern is not a valid glob, or the set fails to compile.
pub fn build_glob_set(
    patterns: Option<&[String]>,
    case_insensitive: bool,
) -> Result<GlobSet, Error> {
    build_mixed_glob_set(patterns, &[], case_insensitive)
}

/// Like [`build_glob_set`], plus `ipatterns` that ignore case regardless of
/// `case_insensitive` (`-iname` and friends).
///
/// # Errors
///
/// If any pattern is not a valid glob, or the set fails to compile.
pub fn build_mixed_glob_set(
    patterns: Option<&[String]>,
    ipatterns: &[String],
    case_insensitive: bool,
) -> Result<GlobSet, Error> {
    let mut builder = GlobSetBuilder::new();

    let patterns =
        patterns.into_iter().flatten().map(|p| (p, case_insensitive));
    for (p, ignore_case) in patterns.chain(ipatterns.iter().map(|p| (p, true)))
    {
        builder.add(
            GlobBuilder::new(p)
                .case_insensitive(ignore_case)
                .build()
                .context("Unable to parse and build glob pattern")?,
        );
    }

    builder.build().context("Unable to build globbing set")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_glob_set_none() {
        let gs = build_glob_set(None, false).unwrap();
        assert!(!gs.is_match("anything"));
    }

    #[test]
    fn test_build_glob_set_empty_vec() {
        let patterns: Vec<String> = vec![];
        let gs = build_glob_set(Some(&patterns), false).unwrap();
        assert!(!gs.is_match("anything"));
    }

    #[test]
    fn test_build_glob_set_single_pattern() {
        let patterns = vec!["*.rs".to_string()];
        let gs = build_glob_set(Some(&patterns), false).unwrap();
        assert!(gs.is_match("main.rs"));
        assert!(!gs.is_match("main.py"));
    }

    #[test]
    fn test_build_glob_set_multiple_patterns() {
        let patterns = vec!["*.rs".to_string(), "*.toml".to_string()];
        let gs = build_glob_set(Some(&patterns), false).unwrap();
        assert!(gs.is_match("main.rs"));
        assert!(gs.is_match("Cargo.toml"));
        assert!(!gs.is_match("main.py"));
    }

    #[test]
    fn test_build_glob_set_case_sensitive() {
        let patterns = vec!["*.RS".to_string()];
        let gs = build_glob_set(Some(&patterns), false).unwrap();
        assert!(!gs.is_match("main.rs"));
        assert!(gs.is_match("main.RS"));
    }

    #[test]
    fn test_build_glob_set_case_insensitive() {
        let patterns = vec!["*.RS".to_string()];
        let gs = build_glob_set(Some(&patterns), true).unwrap();
        assert!(gs.is_match("main.rs"));
        assert!(gs.is_match("main.RS"));
    }

    #[test]
    fn test_build_mixed_glob_set_scopes_case_to_each_pattern() {
        let gs = build_mixed_glob_set(
            Some(&["Exact".to_string()]),
            &["Any".to_string()],
            false,
        )
        .unwrap();
        assert!(gs.is_match("Exact") && !gs.is_match("exact"));
        assert!(gs.is_match("Any") && gs.is_match("aNY"));
    }

    #[test]
    fn test_build_glob_set_invalid_pattern() {
        // Unclosed bracket is an invalid glob pattern
        let patterns = vec!["[invalid".to_string()];
        assert!(build_glob_set(Some(&patterns), false).is_err());
    }

    #[test]
    fn test_build_glob_set_wildcard() {
        let patterns = vec!["*".to_string()];
        let gs = build_glob_set(Some(&patterns), false).unwrap();
        assert!(gs.is_match("anything"));
        assert!(gs.is_match("file.txt"));
    }

    #[test]
    fn test_build_glob_set_question_mark() {
        let patterns = vec!["?.rs".to_string()];
        let gs = build_glob_set(Some(&patterns), false).unwrap();
        assert!(gs.is_match("a.rs"));
        assert!(!gs.is_match("ab.rs"));
    }

    #[test]
    fn test_build_glob_set_double_star() {
        let patterns = vec!["**/*.rs".to_string()];
        let gs = build_glob_set(Some(&patterns), false).unwrap();
        assert!(gs.is_match("src/main.rs"));
        assert!(gs.is_match("a/b/c.rs"));
        assert!(!gs.is_match("src/main.py"));
    }
}
