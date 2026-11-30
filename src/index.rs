//! Reconcile the archive index with what a repo lists (PLAN.md
//! "Split-brain operations"): the repo is the truth, SQLite is a cache,
//! and an archive that vanished without borg-cube pruning it is a sign of
//! tampering.

use std::collections::HashSet;

use crate::ipc::ArchiveInfo;

#[derive(Debug, Default, PartialEq)]
pub struct Diff {
    /// Listed by the repo, not yet in the index.
    pub new: Vec<ArchiveInfo>,
    /// In the index, no longer listed by the repo.
    pub missing: Vec<ArchiveInfo>,
}

/// Compare by archive id. Checkpoint archives are partial, short-lived and
/// removed by borg itself, so they never enter the index.
pub fn diff(
    indexed: &[ArchiveInfo],
    listed: &[ArchiveInfo],
    is_checkpoint: impl Fn(&str) -> bool,
) -> Diff {
    let have: HashSet<&str> = indexed.iter().map(|a| a.id.as_str()).collect();
    let now: HashSet<&str> = listed.iter().map(|a| a.id.as_str()).collect();
    Diff {
        new: listed
            .iter()
            .filter(|a| !have.contains(a.id.as_str()) && !is_checkpoint(&a.name))
            .cloned()
            .collect(),
        missing: indexed
            .iter()
            .filter(|a| !now.contains(a.id.as_str()))
            .cloned()
            .collect(),
    }
}

/// The freeze reason shown in the UI, `status` and the log.
pub fn freeze_reason(missing: &[ArchiveInfo], after: &str) -> String {
    const SHOW: usize = 10;
    let mut names: Vec<&str> = missing.iter().map(|a| a.name.as_str()).collect();
    names.sort();
    let more = names.len().saturating_sub(SHOW);
    names.truncate(SHOW);
    format!(
        "{} archive(s) disappeared without borg-cube pruning them, found after {after}: {}{}",
        missing.len(),
        names.join(", "),
        if more > 0 {
            format!(" (and {more} more)")
        } else {
            String::new()
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(id: &str, name: &str) -> ArchiveInfo {
        ArchiveInfo {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn finds_new_and_missing() {
        let indexed = [a("1", "h-1"), a("2", "h-2")];
        let listed = [a("2", "h-2"), a("3", "h-3"), a("4", "h-4.checkpoint")];
        let d = diff(&indexed, &listed, |n| n.ends_with(".checkpoint"));
        assert_eq!(d.new, [a("3", "h-3")]);
        assert_eq!(d.missing, [a("1", "h-1")]);
    }

    #[test]
    fn empty_index_has_nothing_missing() {
        let d = diff(&[], &[a("1", "h-1")], |_| false);
        assert!(d.missing.is_empty());
        assert_eq!(d.new.len(), 1);
    }

    #[test]
    fn reason_lists_names() {
        let r = freeze_reason(&[a("1", "h-2"), a("2", "h-1")], "create 5-001 from laptop");
        assert!(r.starts_with("2 archive(s) disappeared"), "{r}");
        assert!(r.ends_with("create 5-001 from laptop: h-1, h-2"), "{r}");
    }
}
