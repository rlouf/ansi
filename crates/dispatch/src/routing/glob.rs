//! Shell patterns for event names and payload filters. The exhaustive
//! CPython check compiles this same matcher in isolation.
use std::collections::HashMap;

pub(super) fn shell_glob_matches(pattern: &str, candidate: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let candidate: Vec<char> = candidate.chars().collect();
    let mut memo = HashMap::new();
    glob_suffix_matches(&pattern, &candidate, 0, 0, &mut memo)
}

fn glob_suffix_matches(
    pattern: &[char],
    candidate: &[char],
    pattern_index: usize,
    candidate_index: usize,
    memo: &mut HashMap<(usize, usize), bool>,
) -> bool {
    if let Some(answer) = memo.get(&(pattern_index, candidate_index)) {
        return *answer;
    }
    let answer = if pattern_index == pattern.len() {
        candidate_index == candidate.len()
    } else if pattern[pattern_index] == '*' {
        glob_suffix_matches(pattern, candidate, pattern_index + 1, candidate_index, memo)
            || (candidate_index < candidate.len()
                && glob_suffix_matches(
                    pattern,
                    candidate,
                    pattern_index,
                    candidate_index + 1,
                    memo,
                ))
    } else if candidate_index == candidate.len() {
        false
    } else if pattern[pattern_index] == '?' {
        glob_suffix_matches(
            pattern,
            candidate,
            pattern_index + 1,
            candidate_index + 1,
            memo,
        )
    } else if pattern[pattern_index] == '[' {
        match character_class(pattern, pattern_index, candidate[candidate_index]) {
            Some((class_end, true)) => {
                glob_suffix_matches(pattern, candidate, class_end + 1, candidate_index + 1, memo)
            }
            Some((_class_end, false)) => false,
            None => {
                pattern[pattern_index] == candidate[candidate_index]
                    && glob_suffix_matches(
                        pattern,
                        candidate,
                        pattern_index + 1,
                        candidate_index + 1,
                        memo,
                    )
            }
        }
    } else {
        pattern[pattern_index] == candidate[candidate_index]
            && glob_suffix_matches(
                pattern,
                candidate,
                pattern_index + 1,
                candidate_index + 1,
                memo,
            )
    };
    memo.insert((pattern_index, candidate_index), answer);
    answer
}

fn character_class(pattern: &[char], start: usize, candidate: char) -> Option<(usize, bool)> {
    let mut index = start + 1;
    let negated = pattern.get(index) == Some(&'!');
    if negated {
        index += 1;
    }
    let content_start = index;
    if pattern.get(index) == Some(&']') {
        index += 1;
    }
    while index < pattern.len() && pattern[index] != ']' {
        index += 1;
    }
    if index == pattern.len() || index == content_start {
        return None;
    }

    let mut matched = false;
    let mut class_index = content_start;
    while class_index < index {
        let first = pattern[class_index];
        if class_index + 2 < index && pattern[class_index + 1] == '-' {
            let last = pattern[class_index + 2];
            if first <= candidate && candidate <= last {
                matched = true;
            }
            class_index += 3;
        } else {
            if first == candidate {
                matched = true;
            }
            class_index += 1;
        }
    }
    if negated {
        matched = !matched;
    }
    Some((index, matched))
}
