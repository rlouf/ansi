//! Kani proof that event patterns match exactly as Python's `fnmatch` does.
//!
//! Authored agents were first routed by a Python host, whose patterns went
//! through `fnmatch.fnmatchcase`; a pattern that matched differently here
//! would silently route an event to a different set of agents. The reference
//! below transcribes CPython 3.12's `fnmatch._translate`, including its
//! chunking of `-` inside brackets and its removal of reversed ranges, into
//! a token list with a naive backtracking matcher, and the harness proves the
//! memoized matcher agrees with it on every pattern and candidate within the
//! bounds.

use super::shell_glob_matches;

const PATTERN_ALPHABET: [char; 8] = ['a', 'c', '-', '!', '[', ']', '*', '?'];
const CANDIDATE_ALPHABET: [char; 5] = ['a', 'b', 'c', '-', ']'];
const PATTERN_LENGTH: usize = 5;
const CANDIDATE_LENGTH: usize = 3;

enum Token {
    Star,
    AnyCharacter,
    Literal(char),
    /// Members as inclusive ranges; a literal is a range of one character.
    Class {
        negated: bool,
        members: Vec<(char, char)>,
    },
    Never,
}

/// CPython's `fnmatch._translate`, producing tokens instead of regex text.
fn translate(pattern: &[char]) -> Vec<Token> {
    let mut tokens = Vec::new();
    let length = pattern.len();
    let mut i = 0;
    while i < length {
        let c = pattern[i];
        i += 1;
        if c == '*' {
            if !matches!(tokens.last(), Some(Token::Star)) {
                tokens.push(Token::Star);
            }
        } else if c == '?' {
            tokens.push(Token::AnyCharacter);
        } else if c == '[' {
            let mut j = i;
            if j < length && pattern[j] == '!' {
                j += 1;
            }
            if j < length && pattern[j] == ']' {
                j += 1;
            }
            while j < length && pattern[j] != ']' {
                j += 1;
            }
            if j >= length {
                tokens.push(Token::Literal('['));
                continue;
            }
            let stuff = &pattern[i..j];
            let chunks: Vec<Vec<char>> = if !stuff.contains(&'-') {
                vec![stuff.to_vec()]
            } else {
                let mut chunks: Vec<Vec<char>> = Vec::new();
                let mut start = i;
                let mut k = if pattern[start] == '!' {
                    start + 2
                } else {
                    start + 1
                };
                loop {
                    let found = (k..j).find(|index| pattern[*index] == '-');
                    let Some(dash) = found else { break };
                    chunks.push(pattern[start..dash].to_vec());
                    start = dash + 1;
                    k = dash + 3;
                }
                let chunk = pattern[start..j].to_vec();
                if chunk.is_empty() {
                    chunks.last_mut().unwrap().push('-');
                } else {
                    chunks.push(chunk);
                }
                let mut k = chunks.len() - 1;
                while k > 0 {
                    if *chunks[k - 1].last().unwrap() > chunks[k][0] {
                        let tail = chunks[k][1..].to_vec();
                        chunks[k - 1].pop();
                        chunks[k - 1].extend(tail);
                        chunks.remove(k);
                    }
                    k -= 1;
                }
                chunks
            };
            i = j + 1;
            // Rebuild the regex set: chunks joined by range dashes.
            let mut text: Vec<char> = Vec::new();
            let mut range_after: Vec<bool> = Vec::new();
            for (index, chunk) in chunks.iter().enumerate() {
                for character in chunk {
                    text.push(*character);
                    range_after.push(false);
                }
                if index + 1 < chunks.len() {
                    *range_after.last_mut().unwrap() = true;
                }
            }
            if text.is_empty() {
                tokens.push(Token::Never);
                continue;
            }
            if text == ['!'] {
                tokens.push(Token::AnyCharacter);
                continue;
            }
            let negated = text[0] == '!';
            let first = usize::from(negated);
            let mut members = Vec::new();
            let mut index = first;
            while index < text.len() {
                if range_after[index] {
                    members.push((text[index], text[index + 1]));
                    index += 2;
                } else {
                    members.push((text[index], text[index]));
                    index += 1;
                }
            }
            tokens.push(Token::Class { negated, members });
        } else {
            tokens.push(Token::Literal(c));
        }
    }
    tokens
}

fn reference_matches(tokens: &[Token], candidate: &[char]) -> bool {
    let Some((token, rest)) = tokens.split_first() else {
        return candidate.is_empty();
    };
    match token {
        Token::Star => {
            (0..=candidate.len()).any(|skip| reference_matches(rest, &candidate[skip..]))
        }
        _other if candidate.is_empty() => false,
        Token::AnyCharacter => reference_matches(rest, &candidate[1..]),
        Token::Literal(expected) => {
            *expected == candidate[0] && reference_matches(rest, &candidate[1..])
        }
        Token::Class { negated, members } => {
            let inside = members
                .iter()
                .any(|(low, high)| *low <= candidate[0] && candidate[0] <= *high);
            inside != *negated && reference_matches(rest, &candidate[1..])
        }
        Token::Never => false,
    }
}

fn any_text<const N: usize>(alphabet: &[char]) -> String {
    let length: usize = kani::any();
    kani::assume(length <= N);
    let mut text = String::new();
    for _index in 0..length {
        let choice: usize = kani::any();
        kani::assume(choice < alphabet.len());
        text.push(alphabet[choice]);
    }
    text
}

/// Every pattern of up to five characters, drawn from the glob syntax and
/// two letters, accepts exactly the candidates `fnmatchcase` accepts.
#[kani::proof]
#[kani::unwind(8)]
fn globs_match_like_fnmatch() {
    let pattern = any_text::<PATTERN_LENGTH>(&PATTERN_ALPHABET);
    let candidate = any_text::<CANDIDATE_LENGTH>(&CANDIDATE_ALPHABET);
    let pattern_characters: Vec<char> = pattern.chars().collect();
    let candidate_characters: Vec<char> = candidate.chars().collect();
    let expected = reference_matches(&translate(&pattern_characters), &candidate_characters);
    assert_eq!(shell_glob_matches(&pattern, &candidate), expected);
}
