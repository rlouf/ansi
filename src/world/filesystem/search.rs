//! Glob compilation and the bounded content search engine.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::path::Path;

use globset::{Glob as CompiledGlob, GlobSet, GlobSetBuilder};
use regex::{Regex, RegexBuilder};

use crate::semantic::action::{Search, SearchOutput};
use crate::semantic::observation::{
    Observation, ObservedFile, RejectionReason, SearchCompleted, SearchMatch,
};
use crate::semantic::refs::{FileRef, WorkspacePath};
use crate::world::filesystem::dir::read_bounded;
use crate::world::filesystem::revision::{FileFingerprint, hex_revision};
use crate::world::filesystem::{ActionFailure, FilesystemWorld, OperationResult, ScopeAccepts};

const SEARCH_FILE_OVERHEAD_BYTES: usize = 128;
const SEARCH_MATCH_OVERHEAD_BYTES: usize = 64;

impl FilesystemWorld {
    pub(super) fn search(&mut self, search: Search) -> Result<OperationResult, ActionFailure> {
        let Search {
            pattern,
            path,
            glob,
            output,
            before,
            after,
            case_insensitive,
            file_type,
            head_limit,
            offset,
            multiline,
        } = search;
        if pattern.is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "pattern cannot be empty",
            ));
        }
        let max_context = self.limits.max_search_context_lines;
        if before > max_context || after > max_context {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                format!("before and after must each be at most {max_context} lines"),
            ));
        }
        let requested = head_limit.unwrap_or(self.limits.default_search_results);
        if requested == 0 || requested > self.limits.max_search_results {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                format!(
                    "head_limit must be between 1 and {}",
                    self.limits.max_search_results
                ),
            ));
        }
        let regex = compile_regex(&pattern, case_insensitive, multiline)?;
        let scope = path.as_ref().map_or(Path::new(""), WorkspacePath::as_path);
        self.check_scope(scope, ScopeAccepts::FileOrDirectory)?;
        let filter = match glob.as_deref() {
            Some(glob) => Some(compile_glob(glob)?),
            None => None,
        };
        let files = self.search_files(scope)?;
        let query = SearchQuery {
            regex: &regex,
            multiline,
            output,
            before,
            after,
        };
        let mut collector = SearchCollector::new(
            offset,
            requested,
            self.limits.max_search_excerpt_bytes,
            self.limits.max_search_observation_bytes,
        );
        for relative in files {
            if !matches_file_filter(&relative, filter.as_ref(), file_type.as_deref()) {
                continue;
            }
            let Ok((file, metadata)) = self.workspace.open_file(&relative) else {
                continue;
            };
            if metadata.len() > self.limits.max_file_bytes {
                continue;
            }
            let Ok(bytes) = read_bounded(file, self.limits.max_file_bytes) else {
                continue;
            };
            if bytes.len() as u64 > self.limits.max_file_bytes {
                continue;
            }
            let Ok(content) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let file = self.index.reference(&relative);
            let revision = hex_revision(&blake3::hash(&bytes));
            self.index.record(
                &relative,
                FileFingerprint::capture_workspace(&metadata),
                revision.clone(),
            );
            let observed = ObservedFile {
                file,
                path: relative,
                revision,
            };
            if search_file(&query, content, &observed, &mut collector) {
                break;
            }
        }
        let (files, matches, truncated) = collector.finish();
        let observation = Observation::SearchCompleted(SearchCompleted {
            query: pattern,
            output,
            files,
            matches,
            truncated,
        });
        Ok(OperationResult::new(observation))
    }
}

/// Accumulates matches while enforcing the per-excerpt and whole-result budgets.
struct SearchCollector {
    offset: usize,
    limit: usize,
    excerpt_bytes: usize,
    observation_bytes: usize,
    skipped: usize,
    captured_bytes: usize,
    files: BTreeMap<FileRef, ObservedFile>,
    matches: Vec<SearchMatch>,
    truncated: bool,
}

impl SearchCollector {
    fn new(offset: usize, limit: usize, excerpt_bytes: usize, observation_bytes: usize) -> Self {
        Self {
            offset,
            limit,
            excerpt_bytes,
            observation_bytes,
            skipped: 0,
            captured_bytes: 0,
            files: BTreeMap::new(),
            matches: Vec::with_capacity(limit),
            truncated: false,
        }
    }

    fn push(&mut self, mut matched: SearchMatch, observed: &ObservedFile) -> bool {
        if self.skipped < self.offset {
            self.skipped = self.skipped.saturating_add(1);
            return false;
        }
        if self.matches.len() >= self.limit {
            self.truncated = true;
            return true;
        }
        if matched.excerpt.len() > self.excerpt_bytes {
            matched
                .excerpt
                .truncate(matched.excerpt.floor_char_boundary(self.excerpt_bytes));
            self.truncated = true;
        }
        let file_bytes = if self.files.contains_key(&observed.file) {
            0
        } else {
            observed
                .path
                .as_os_str()
                .as_encoded_bytes()
                .len()
                .saturating_add(observed.revision.as_str().len())
                .saturating_add(SEARCH_FILE_OVERHEAD_BYTES)
        };
        let fixed_bytes = file_bytes.saturating_add(SEARCH_MATCH_OVERHEAD_BYTES);
        let remaining = self.observation_bytes.saturating_sub(self.captured_bytes);
        if fixed_bytes > remaining {
            self.truncated = true;
            return true;
        }
        let excerpt_bytes = remaining
            .saturating_sub(fixed_bytes)
            .min(matched.excerpt.len());
        let budget_truncated = excerpt_bytes < matched.excerpt.len();
        if budget_truncated {
            matched
                .excerpt
                .truncate(matched.excerpt.floor_char_boundary(excerpt_bytes));
            self.truncated = true;
        }
        self.captured_bytes = self
            .captured_bytes
            .saturating_add(fixed_bytes)
            .saturating_add(matched.excerpt.len());
        self.files
            .entry(observed.file)
            .or_insert_with(|| observed.clone());
        self.matches.push(matched);
        budget_truncated
    }

    fn finish(self) -> (Vec<ObservedFile>, Vec<SearchMatch>, bool) {
        let mut selected = BTreeSet::new();
        let mut files = Vec::new();
        for matched in &self.matches {
            if selected.insert(matched.file)
                && let Some(observed) = self.files.get(&matched.file)
            {
                files.push(observed.clone());
            }
        }
        (files, self.matches, self.truncated)
    }
}

struct SearchQuery<'a> {
    regex: &'a Regex,
    multiline: bool,
    output: SearchOutput,
    before: usize,
    after: usize,
}

pub(super) fn compile_glob(pattern: &str) -> Result<GlobSet, ActionFailure> {
    let compiled = CompiledGlob::new(pattern).map_err(|error| {
        ActionFailure::new(
            RejectionReason::InvalidGlob,
            format!("invalid glob pattern {pattern:?}: {error}"),
        )
    })?;
    let mut builder = GlobSetBuilder::new();
    builder.add(compiled);
    builder.build().map_err(|error| {
        ActionFailure::new(
            RejectionReason::InvalidGlob,
            format!("could not compile glob pattern {pattern:?}: {error}"),
        )
    })
}

fn compile_regex(
    pattern: &str,
    case_insensitive: bool,
    multiline: bool,
) -> Result<Regex, ActionFailure> {
    RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .multi_line(true)
        .dot_matches_new_line(multiline)
        .build()
        .map_err(|error| {
            ActionFailure::new(
                RejectionReason::InvalidRegex,
                format!("invalid regular expression {pattern:?}: {error}"),
            )
        })
}

fn matches_file_filter(relative: &Path, glob: Option<&GlobSet>, file_type: Option<&str>) -> bool {
    if glob.is_some_and(|matcher| !matcher.is_match(relative)) {
        return false;
    }
    let Some(file_type) = file_type else {
        return true;
    };
    let extension = relative
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let accepted: &[&str] = match file_type {
        "rust" => &["rs"],
        "py" | "python" => &["py"],
        "js" | "javascript" => &["js", "jsx", "mjs", "cjs"],
        "ts" | "typescript" => &["ts", "tsx", "mts", "cts"],
        "json" => &["json"],
        "md" | "markdown" => &["md", "markdown"],
        "toml" => &["toml"],
        "yaml" => &["yaml", "yml"],
        "c" => &["c", "h"],
        "cpp" => &["cc", "cpp", "cxx", "hh", "hpp"],
        "go" => &["go"],
        "java" => &["java"],
        "sh" | "shell" => &["sh", "bash"],
        other => return extension == other,
    };
    accepted.contains(&extension)
}

fn search_file(
    query: &SearchQuery<'_>,
    content: &str,
    observed: &ObservedFile,
    collector: &mut SearchCollector,
) -> bool {
    match query.output {
        SearchOutput::FilesWithMatches => {
            let mut found = false;
            visit_search_lines(
                content,
                query.regex,
                query.multiline,
                |_index, _line, matched| {
                    found = matched;
                    found
                },
            );
            if !found {
                return false;
            }
            collector.push(
                SearchMatch {
                    file: observed.file,
                    line: None,
                    excerpt: String::new(),
                },
                observed,
            )
        }
        SearchOutput::Count => {
            let mut count = 0usize;
            visit_search_lines(
                content,
                query.regex,
                query.multiline,
                |_index, _line, matched| {
                    count = count.saturating_add(usize::from(matched));
                    false
                },
            );
            if count == 0 {
                return false;
            }
            collector.push(
                SearchMatch {
                    file: observed.file,
                    line: None,
                    excerpt: count.to_string(),
                },
                observed,
            )
        }
        SearchOutput::Content => search_content_lines(query, content, observed, collector),
    }
}

fn search_content_lines(
    query: &SearchQuery<'_>,
    content: &str,
    observed: &ObservedFile,
    collector: &mut SearchCollector,
) -> bool {
    let before = query.before;
    let after = query.after;
    let mut history: VecDeque<(usize, &str)> = VecDeque::with_capacity(before);
    let mut after_remaining = 0usize;
    let mut last_emitted = None;
    let mut stop = false;
    visit_search_lines(
        content,
        query.regex,
        query.multiline,
        |index, line, matched| {
            if matched {
                for (history_index, history_line) in &history {
                    if last_emitted.is_some_and(|last| *history_index <= last) {
                        continue;
                    }
                    stop = push_search_line(*history_index, history_line, observed, collector);
                    last_emitted = Some(*history_index);
                    if stop {
                        return true;
                    }
                }
                if last_emitted.is_none_or(|last| index > last) {
                    stop = push_search_line(index, line, observed, collector);
                    last_emitted = Some(index);
                    if stop {
                        return true;
                    }
                }
                after_remaining = after;
            } else if after_remaining != 0 {
                stop = push_search_line(index, line, observed, collector);
                last_emitted = Some(index);
                after_remaining = after_remaining.saturating_sub(1);
                if stop {
                    return true;
                }
            }
            if before != 0 {
                history.push_back((index, line));
                if history.len() > before {
                    history.pop_front();
                }
            }
            false
        },
    );
    stop
}

fn push_search_line(
    index: usize,
    line: &str,
    observed: &ObservedFile,
    collector: &mut SearchCollector,
) -> bool {
    collector.push(
        SearchMatch {
            file: observed.file,
            line: u64::try_from(index.saturating_add(1)).ok(),
            excerpt: line.to_owned(),
        },
        observed,
    )
}

fn visit_search_lines<'a>(
    content: &'a str,
    regex: &Regex,
    multiline: bool,
    mut visit: impl FnMut(usize, &'a str, bool) -> bool,
) {
    let line_count = content.lines().count();
    if line_count == 0 {
        return;
    }
    let mut matches = regex.find_iter(content).peekable();
    let mut byte_offset = 0usize;
    for (index, segment) in content.split_inclusive('\n').enumerate() {
        let without_newline = segment.strip_suffix('\n').unwrap_or(segment);
        let line = without_newline
            .strip_suffix('\r')
            .unwrap_or(without_newline);
        let content_end = byte_offset.saturating_add(without_newline.len());
        let segment_end = byte_offset.saturating_add(segment.len());
        let assignment_end = if index.saturating_add(1) == line_count {
            segment_end
        } else {
            content_end
        };
        let matched = if multiline {
            let mut matched = false;
            while matches
                .peek()
                .is_some_and(|candidate| candidate.start() <= assignment_end)
            {
                matches.next();
                matched = true;
            }
            matched
        } else {
            regex.is_match(line)
        };
        if visit(index, line, matched) {
            return;
        }
        byte_offset = segment_end;
    }
}
