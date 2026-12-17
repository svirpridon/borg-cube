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

/// How far ahead of the server's clock an archive may be dated before the
/// tamper check calls it a forgery (clock skew between client and server).
pub const FUTURE_SLACK_SECS: i64 = 3600;

/// What a tamper check found. Each kind freezes the repo.
#[derive(Debug, Default, PartialEq)]
pub struct Tampering {
    /// In the index, gone from the repo, not pruned by borg-cube.
    pub missing: Vec<ArchiveInfo>,
    /// New in the repo, but no borg-cube backup reported making them.
    pub unexpected: Vec<ArchiveInfo>,
    /// Dated in the future. Server-side prune keeps the newest archives,
    /// so a client that adds future-dated ones makes prune delete the
    /// real history.
    pub future: Vec<ArchiveInfo>,
}

impl Tampering {
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.unexpected.is_empty() && self.future.is_empty()
    }
}

/// New archives that no borg-cube create reported making (`made`: the
/// archive ids its creates reported). Each create makes one archive, so a
/// client can't slip in more than that.
pub fn unexpected(new: &[ArchiveInfo], made: &HashSet<String>) -> Vec<ArchiveInfo> {
    new.iter()
        .filter(|a| !made.contains(&a.id))
        .cloned()
        .collect()
}

/// Archives that start more than `FUTURE_SLACK_SECS` after `now`.
pub fn future(
    listed: &[ArchiveInfo],
    now: i64,
    start_unix: impl Fn(&str) -> Option<i64>,
) -> Vec<ArchiveInfo> {
    listed
        .iter()
        .filter(|a| {
            (a.start.as_deref())
                .and_then(&start_unix)
                .is_some_and(|t| t > now + FUTURE_SLACK_SECS)
        })
        .cloned()
        .collect()
}

fn names(list: &[ArchiveInfo]) -> String {
    const SHOW: usize = 10;
    let mut names: Vec<&str> = list.iter().map(|a| a.name.as_str()).collect();
    names.sort();
    let more = names.len().saturating_sub(SHOW);
    names.truncate(SHOW);
    let mut s = names.join(", ");
    if more > 0 {
        s.push_str(&format!(" (and {more} more)"));
    }
    s
}

/// The freeze reason shown in the UI, `status` and the log.
pub fn freeze_reason(t: &Tampering, after: &str) -> String {
    let mut parts = Vec::new();
    for (list, what) in [
        (&t.missing, "disappeared without borg-cube pruning them"),
        (
            &t.unexpected,
            "appeared that no borg-cube backup reported making",
        ),
        (
            &t.future,
            "are dated in the future (a client's wrong clock, or archives forged to make \
             prune delete the real ones)",
        ),
    ] {
        if !list.is_empty() {
            parts.push(format!(
                "{} archive(s) {what}, found after {after}: {}",
                list.len(),
                names(list)
            ));
        }
    }
    parts.join("; ")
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

    fn at(id: &str, start: &str) -> ArchiveInfo {
        ArchiveInfo {
            start: Some(start.into()),
            ..a(id, &format!("h-{id}"))
        }
    }

    #[test]
    fn reason_lists_names() {
        let t = Tampering {
            missing: vec![a("1", "h-2"), a("2", "h-1")],
            ..Default::default()
        };
        let r = freeze_reason(&t, "create 5-001 from laptop");
        assert!(r.starts_with("2 archive(s) disappeared"), "{r}");
        assert!(r.ends_with("create 5-001 from laptop: h-1, h-2"), "{r}");
        let many: Vec<_> = (0..12)
            .map(|i| a(&i.to_string(), &format!("h-{i:02}")))
            .collect();
        let t = Tampering {
            unexpected: many,
            future: vec![a("f", "h-2031")],
            ..Default::default()
        };
        let r = freeze_reason(&t, "mount 7-001");
        assert!(
            r.starts_with("12 archive(s) appeared that no borg-cube backup reported making"),
            "{r}"
        );
        assert!(
            r.contains("h-09 (and 2 more); 1 archive(s) are dated in the future"),
            "{r}"
        );
        assert!(r.ends_with("found after mount 7-001: h-2031"), "{r}");
        assert!(!t.is_empty() && Tampering::default().is_empty());
    }

    #[test]
    fn only_reported_archives_may_appear() {
        let made: HashSet<String> = ["3".to_string()].into();
        let new = [a("3", "h-3"), a("4", "h-4")];
        assert_eq!(unexpected(&new, &made), [a("4", "h-4")]);
        assert!(unexpected(&new[..1], &made).is_empty());
        assert_eq!(unexpected(&new, &HashSet::new()).len(), 2);
    }

    #[test]
    fn future_dated_archives() {
        // starts as plain numbers stand in for borg's timestamps
        let parse = |s: &str| s.parse::<i64>().ok();
        let listed = [
            at("old", "100"),
            at("now", "1000"),
            at("skewed", &(1000 + FUTURE_SLACK_SECS).to_string()),
            at("forged", &(1001 + FUTURE_SLACK_SECS).to_string()),
            at("odd", "not a time"),
            a("none", "h-none"),
        ];
        let f = future(&listed, 1000, parse);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].id, "forged");
    }
}
