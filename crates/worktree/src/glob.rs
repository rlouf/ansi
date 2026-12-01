//! Linear-space, polynomial-time path glob matching for write-scope
//! enforcement without pulling in external regex or glob crates.

use crate::WorktreeError;

#[derive(Clone, Debug, Eq, PartialEq)]
enum Token {
    /// `**/` or `/**/` or standalone `**`: matches zero or more characters
    /// including `/`.
    AnyPath,
    /// `**/` prefix or `/**/` infix that may match zero directory segments.
    ZeroOrMoreDirs,
    /// `*`: matches zero or more non-`/` characters.
    AnySegment,
    /// `?`: matches one non-`/` character.
    SingleChar,
    /// `[...]`: matches one non-`/` character against a class.
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
    /// Literal character.
    Literal(char),
}

/// Validates and compiles a repository-relative path glob pattern.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GlobPattern {
    raw: String,
    tokens: Vec<Token>,
}

impl GlobPattern {
    pub(crate) fn parse(pattern: &str) -> Result<Self, WorktreeError> {
        let normalized = normalize_pattern(pattern)?;
        let chars: Vec<char> = normalized.chars().collect();
        let mut tokens = Vec::new();
        let mut index = 0;

        while index < chars.len() {
            match chars[index] {
                '*' => {
                    if index + 1 < chars.len() && chars[index + 1] == '*' {
                        while index + 1 < chars.len() && chars[index + 1] == '*' {
                            index += 1;
                        }
                        if index + 1 < chars.len() && chars[index + 1] == '/' {
                            tokens.push(Token::ZeroOrMoreDirs);
                            index += 2;
                        } else {
                            tokens.push(Token::AnyPath);
                            index += 1;
                        }
                    } else {
                        tokens.push(Token::AnySegment);
                        index += 1;
                    }
                }
                '?' => {
                    tokens.push(Token::SingleChar);
                    index += 1;
                }
                '[' => {
                    let (token, next_index) = parse_class(&chars, index)?;
                    tokens.push(token);
                    index = next_index;
                }
                character => {
                    tokens.push(Token::Literal(character));
                    index += 1;
                }
            }
        }

        Ok(Self {
            raw: normalized,
            tokens,
        })
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.raw
    }

    pub(crate) fn matches(&self, path: &str) -> bool {
        let normalized = path.trim_start_matches("./");
        let text: Vec<char> = normalized.chars().collect();
        let m = self.tokens.len();
        let n = text.len();
        let mut dp = vec![vec![false; n + 1]; m + 1];
        dp[m][n] = true;

        for pi in (0..m).rev() {
            match &self.tokens[pi] {
                Token::AnyPath => {
                    for ti in (0..=n).rev() {
                        dp[pi][ti] = dp[pi + 1][ti] || (ti < n && dp[pi][ti + 1]);
                    }
                }
                Token::ZeroOrMoreDirs => {
                    for ti in (0..=n).rev() {
                        // Zero directories: skip `**/` completely.
                        let mut matched = dp[pi + 1][ti];
                        // Or consume characters up to and including a `/`, then
                        // either finish `**/` or stay inside it.
                        if !matched && ti < n {
                            if text[ti] == '/' {
                                matched = dp[pi + 1][ti + 1] || dp[pi][ti + 1];
                            } else {
                                matched = dp[pi][ti + 1];
                            }
                        }
                        dp[pi][ti] = matched;
                    }
                }
                Token::AnySegment => {
                    for ti in (0..=n).rev() {
                        dp[pi][ti] =
                            dp[pi + 1][ti] || (ti < n && text[ti] != '/' && dp[pi][ti + 1]);
                    }
                }
                Token::SingleChar => {
                    for ti in 0..n {
                        if text[ti] != '/' {
                            dp[pi][ti] = dp[pi + 1][ti + 1];
                        }
                    }
                }
                Token::Class { negated, ranges } => {
                    for ti in 0..n {
                        let ch = text[ti];
                        if ch == '/' {
                            continue;
                        }
                        let in_set = ranges.iter().any(|(start, end)| ch >= *start && ch <= *end);
                        if in_set != *negated {
                            dp[pi][ti] = dp[pi + 1][ti + 1];
                        }
                    }
                }
                Token::Literal(expected) => {
                    for ti in 0..n {
                        if text[ti] == *expected {
                            dp[pi][ti] = dp[pi + 1][ti + 1];
                        }
                    }
                }
            }
        }

        dp[0][0]
    }
}

fn normalize_pattern(pattern: &str) -> Result<String, WorktreeError> {
    if pattern.trim().is_empty() {
        return Err(WorktreeError::invalid_scope(
            "write-scope pattern must be non-empty",
        ));
    }
    if pattern.contains('\\') {
        return Err(WorktreeError::invalid_scope(format!(
            "write-scope pattern {pattern:?} must use forward slashes"
        )));
    }
    if pattern.starts_with('/') {
        return Err(WorktreeError::invalid_scope(format!(
            "write-scope pattern {pattern:?} must be repository-relative"
        )));
    }
    let normalized = pattern.trim_start_matches("./");
    if normalized.is_empty() {
        return Err(WorktreeError::invalid_scope(format!(
            "write-scope pattern {pattern:?} must name a path"
        )));
    }
    for segment in normalized.split('/') {
        if segment == ".." {
            return Err(WorktreeError::invalid_scope(format!(
                "write-scope pattern {pattern:?} must not contain '..'"
            )));
        }
    }
    Ok(normalized.to_owned())
}

fn parse_class(chars: &[char], start: usize) -> Result<(Token, usize), WorktreeError> {
    let mut index = start + 1;
    if index >= chars.len() {
        return Err(WorktreeError::invalid_scope("unterminated character class"));
    }
    let negated = if chars[index] == '!' || chars[index] == '^' {
        index += 1;
        true
    } else {
        false
    };
    let mut ranges = Vec::new();
    let class_start = index;
    while index < chars.len() {
        if chars[index] == ']' && index > class_start {
            return Ok((Token::Class { negated, ranges }, index + 1));
        }
        let first = chars[index];
        if index + 2 < chars.len() && chars[index + 1] == '-' && chars[index + 2] != ']' {
            let end = chars[index + 2];
            if end < first {
                return Err(WorktreeError::invalid_scope(
                    "character class range is reversed",
                ));
            }
            ranges.push((first, end));
            index += 3;
        } else {
            ranges.push((first, first));
            index += 1;
        }
    }
    Err(WorktreeError::invalid_scope("unterminated character class"))
}

#[cfg(test)]
mod tests {
    use super::GlobPattern;

    #[test]
    fn matches_single_and_recursive_globs() {
        let single = GlobPattern::parse("docs/*.md").unwrap();
        assert!(single.matches("docs/index.md"));
        assert!(!single.matches("docs/sub/index.md"));
        assert!(!single.matches("README.md"));

        let recursive = GlobPattern::parse("docs/**/*.md").unwrap();
        assert!(recursive.matches("docs/index.md"));
        assert!(recursive.matches("docs/a/b/index.md"));
        assert!(!recursive.matches("src/index.md"));

        let compact = GlobPattern::parse("docs/**.md").unwrap();
        assert!(compact.matches("docs/index.md"));
        assert!(compact.matches("docs/a/b/index.md"));

        let leading = GlobPattern::parse("**/*.rs").unwrap();
        assert!(leading.matches("main.rs"));
        assert!(leading.matches("src/lib.rs"));
        assert!(leading.matches("a/b/c.rs"));

        let classes = GlobPattern::parse("src/test_?[0-9].rs").unwrap();
        assert!(classes.matches("src/test_a1.rs"));
        assert!(!classes.matches("src/test_aa.rs"));
        assert!(!classes.matches("src/test_/1.rs"));
    }

    #[test]
    fn rejects_invalid_patterns() {
        assert!(GlobPattern::parse("").is_err());
        assert!(GlobPattern::parse("/etc/passwd").is_err());
        assert!(GlobPattern::parse("../secret.md").is_err());
        assert!(GlobPattern::parse("docs/[abc").is_err());
    }
}
