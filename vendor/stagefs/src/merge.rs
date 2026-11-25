//! Merge = diffy's diff3. Binary sniff = git's heuristic (NUL in the first
//! 8000 bytes). We wrap rather than reimplement.

const SNIFF: usize = 8000;

pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(SNIFF).any(|b| *b == 0)
}

pub enum MergeOutcome {
    Clean(Vec<u8>),
    Conflict,
}

/// Three-way merge: `ancestor` is the base at `begin`, `ours` is the staged
/// content, `theirs` is what the base holds now.
pub fn three_way(ancestor: &[u8], ours: &[u8], theirs: &[u8]) -> MergeOutcome {
    if is_binary(ancestor) || is_binary(ours) || is_binary(theirs) {
        return MergeOutcome::Conflict;
    }
    let (Ok(a), Ok(o), Ok(t)) = (
        std::str::from_utf8(ancestor),
        std::str::from_utf8(ours),
        std::str::from_utf8(theirs),
    ) else {
        return MergeOutcome::Conflict;
    };
    match diffy::merge(a, o, t) {
        Ok(merged) => MergeOutcome::Clean(merged.into_bytes()),
        Err(_with_markers) => MergeOutcome::Conflict,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_disjoint_edits() {
        let anc = b"one\ntwo\nthree\n";
        let ours = b"ONE\ntwo\nthree\n";
        let theirs = b"one\ntwo\nTHREE\n";
        match three_way(anc, ours, theirs) {
            MergeOutcome::Clean(m) => assert_eq!(m, b"ONE\ntwo\nTHREE\n"),
            MergeOutcome::Conflict => panic!("should merge cleanly"),
        }
    }

    #[test]
    fn conflicting_edits_conflict() {
        let anc = b"x\n";
        match three_way(anc, b"a\n", b"b\n") {
            MergeOutcome::Conflict => {}
            MergeOutcome::Clean(_) => panic!("should conflict"),
        }
    }
}
