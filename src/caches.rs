//! The Actions caches against a budget: which entries are superseded, and the report of them.
//! The pure core of `prune --caches`, the port of rust-build's `cache-budget.sh` and
//! `cache-prune.sh`. Listing and deleting the entries is `github.rs`'s; printing is `main.rs`'s.

use std::collections::BTreeMap;

/// The default budget: 8 GiB, as the script's.
pub(crate) const DEFAULT_BUDGET: u64 = 8 * 1024 * 1024 * 1024;
/// One GiB in bytes, as the script divides by.
const GIB: u64 = 1024 * 1024 * 1024;

/// One Actions cache entry, as the API lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) id: u64,
    pub(crate) key: String,
    pub(crate) size: u64,
    pub(crate) ref_: String,
    pub(crate) accessed: String,
}

/// The group a key belongs to, as the script's awk makes it: one trailing `-again` off, then a
/// last segment of lowercase hex longer than 7 chars (the awk matched the dash with it and
/// asked for more than 8), then, for a `deps-` key, a last segment of exactly 40 lowercase hex.
/// ci-setup's `deps-` keys end toolchain16-lockfile40-manifests; rust-cache keys end
/// envhash-lockhash; fuzz keys end a run id.
pub(crate) fn group_of(key: &str) -> String {
    let key = key.strip_suffix("-again").unwrap_or(key);
    let key = strip_hex_tail(key, |len| len > 7);
    let key = if key.starts_with("deps-") { strip_hex_tail(key, |len| len == 40) } else { key };
    key.to_owned()
}

/// Strips the last `-segment` when it is all lowercase hex and its length passes `keep_not`.
fn strip_hex_tail(key: &str, keep_not: impl Fn(usize) -> bool) -> &str {
    let Some(dash) = key.rfind('-') else { return key };
    let tail = &key[dash + 1..];
    let hex = !tail.is_empty() && tail.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if hex && keep_not(tail.len()) { &key[..dash] } else { key }
}

/// The superseded entries' ids, newest first within each (group, ref): the newest copy stays —
/// the one last accessed, ties going to the larger id, where the script's sort left ties
/// arbitrary — and the rest are stale, ordered by group, then ref, then accessed descending.
pub(crate) fn stale(entries: &[Entry]) -> Vec<u64> {
    let mut rows: Vec<(String, &Entry)> = entries.iter().map(|entry| (group_of(&entry.key), entry)).collect();
    rows.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| a.1.ref_.cmp(&b.1.ref_)).then_with(|| b.1.accessed.cmp(&a.1.accessed)).then_with(|| b.1.id.cmp(&a.1.id))
    });
    let mut ids = Vec::new();
    let mut kept: Option<(&str, &str)> = None;
    for (group, entry) in &rows {
        let here = (group.as_str(), entry.ref_.as_str());
        if Some(here) == kept {
            ids.push(entry.id);
        } else {
            kept = Some(here);
        }
    }
    ids
}

/// The script's report, and whether the total is over the budget. Groups are listed biggest
/// first; a group holding more than one entry warns that its older ones are stale. No budget
/// (`--no-budget`) names the total with no budget and is never over it.
pub(crate) fn report(entries: &[Entry], budget: Option<u64>) -> (String, bool) {
    let total = entries.iter().fold(0_u64, |sum, entry| sum.saturating_add(entry.size));
    let mut groups: BTreeMap<(String, String), (usize, u64)> = BTreeMap::new();
    for entry in entries {
        let cell = groups.entry((group_of(&entry.key), entry.ref_.clone())).or_default();
        cell.0 += 1;
        cell.1 = cell.1.saturating_add(entry.size);
    }
    let mut listed: Vec<((String, String), (usize, u64))> = groups.iter().map(|(k, v)| (k.clone(), *v)).collect();
    listed.sort_by(|a, b| b.1.1.cmp(&a.1.1).then_with(|| a.0.cmp(&b.0)));

    let head = match budget {
        Some(budget) => format!("Actions cache: {} of {} budget", gb(total), gb(budget)),
        None => format!("Actions cache: {} (no budget)", gb(total)),
    };
    let mut text = format!("{head}\n\n| Group (ref) | Entries | Size |\n| --- | --- | --- |");
    for ((group, reference), (count, size)) in &listed {
        text.push_str(&format!("\n| {group} ({reference}) | {count} | {} |", gb(*size)));
    }
    for ((group, reference), (count, _)) in &groups {
        if *count > 1 {
            text.push_str(&format!("\n::warning::{group} ({reference}) holds {count} entries; the older ones are stale"));
        }
    }
    if let Some(budget) = budget
        && total > budget
    {
        text.push_str(&format!(
            "\n::error::the Actions cache holds {}, over its {} budget: GitHub evicts past 10 GB",
            gb(total),
            gb(budget)
        ));
        return (text, true);
    }
    (text, false)
}

#[expect(clippy::cast_precision_loss, reason = "the script divides bytes by 2^30 in a double and prints two decimals; so does this")]
fn gb(bytes: u64) -> String {
    format!("{:.2} GB", bytes as f64 / GIB as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const G: u64 = 1024 * 1024 * 1024;

    fn entry(id: u64, key: &str, size: u64, reference: &str, accessed: &str) -> Entry {
        Entry { id, key: key.to_owned(), size, ref_: reference.to_owned(), accessed: accessed.to_owned() }
    }

    /// cache-budget.test.sh's list.
    fn budget_list() -> Vec<Entry> {
        vec![
            entry(11, "v0-rust-test-Linux-x64-0a1b2c3d-1e2f3a4b", 2 * G, "refs/heads/main", "2026-12-01T00:00:00Z"),
            entry(12, "v0-rust-test-Linux-x64-0a1b2c3d-9e8f7a6b", 2 * G, "refs/heads/main", "2026-12-10T00:00:00Z"),
            entry(13, "v0-rust-lint-Linux-x64-0a1b2c3d-9e8f7a6b", G, "refs/heads/main", "2026-12-10T00:00:00Z"),
            entry(14, "v0-rust-test-Linux-x64-0a1b2c3d-9e8f7a6b", G, "refs/pull/7/merge", "2026-12-11T00:00:00Z"),
            entry(15, "fuzz-corpus-codec-12345678901", 1000, "refs/heads/main", "2026-12-11T00:00:00Z"),
            entry(16, "v0-rust-lint-Linux-x64-ffffffff-9e8f7a6b", 1000, "refs/heads/main", "2026-12-01T00:00:00Z"),
        ]
    }

    /// cache-budget.test.sh's ci-setup entries.
    fn deps_list() -> Vec<Entry> {
        let tc = "3a6b5a26b7782a60";
        let (lock1, lock2) = ("1".repeat(40), "2".repeat(40));
        let at = |day: u8| format!("2026-12-{day:02}T00:00:00Z");
        vec![
            entry(21, &format!("deps-Linux-X64-test-{tc}-{lock1}-{}", "3".repeat(24)), 1, "refs/heads/main", &at(1)),
            entry(22, &format!("deps-Linux-X64-test-{tc}-{lock1}-aaaaaaaaaaaaaaaa"), 1, "refs/heads/main", &at(2)),
            entry(23, &format!("deps-Linux-X64-test-{tc}-{lock2}-bbbbbbbbbbbbbbbb"), 1, "refs/heads/main", &at(3)),
            entry(24, &format!("deps-Linux-X64-test-{tc}-{lock2}-cccccccccccccccc"), 1, "refs/heads/main", &at(4)),
            entry(25, &format!("deps-Linux-X64-test-{tc}-{lock2}-cccccccccccccccc-again"), 1, "refs/heads/main", &at(5)),
            entry(26, &format!("deps-Linux-X64-lint-{tc}-{lock1}-aaaaaaaaaaaaaaaa"), 1, "refs/heads/main", &at(1)),
            entry(27, &format!("deps-Linux-X64-test-ffffffffffffffff-{lock1}-aaaaaaaaaaaaaaaa"), 1, "refs/heads/main", &at(1)),
        ]
    }

    /// cache-prune.test.sh's entries.
    fn workspace_list() -> Vec<Entry> {
        let (sha1, sha2) = ("1".repeat(40), "2".repeat(40));
        vec![
            entry(1, &format!("workspace-test-Linux-X64-{sha1}"), 100, "refs/heads/main", "2026-12-13T01:00:00Z"),
            entry(2, &format!("workspace-lint-Linux-X64-{sha1}"), 10, "refs/heads/main", "2026-12-13T01:00:00Z"),
            entry(3, &format!("workspace-test-Linux-X64-{sha2}"), 100, "refs/heads/main", "2026-12-13T02:00:00Z"),
            entry(4, &format!("workspace-test-Linux-X64-{sha1}"), 100, "refs/pull/9/merge", "2026-12-13T01:00:00Z"),
        ]
    }

    #[test]
    fn caches_group_of_strips_as_the_awk_does() {
        let lock = "1".repeat(40);
        let tc = "3a6b5a26b7782a60";
        for (key, group) in [
            ("v0-rust-test-Linux-x64-0a1b2c3d-1e2f3a4b", "v0-rust-test-Linux-x64-0a1b2c3d"),
            ("fuzz-corpus-codec-12345678901", "fuzz-corpus-codec"),
            ("x-12345678", "x"),
            ("x-123456789", "x"),
            ("x-1234567", "x-1234567"),
            ("x-ABCDEF12", "x-ABCDEF12"),
            ("x-1234567A", "x-1234567A"),
            ("x-1234567g", "x-1234567g"),
            ("x-", "x-"),
            ("12345678", "12345678"),
            ("x-12345678-again", "x"),
            ("x-again", "x"),
            ("x-again-again", "x-again"),
            ("x-12345678-again-again", "x-12345678-again"),
        ] {
            assert_eq!(group_of(key), group, "{key}");
        }
        let deps = format!("deps-Linux-X64-test-{tc}-{lock}-aaaaaaaaaaaaaaaa");
        assert_eq!(group_of(&deps), format!("deps-Linux-X64-test-{tc}"));
        assert_eq!(group_of(&format!("{deps}-again")), format!("deps-Linux-X64-test-{tc}"));
        // A 39-hex lockfile is not the lockfile segment: it stays.
        let short = format!("deps-Linux-X64-test-{tc}-{}-aaaaaaaaaaaaaaaa", "1".repeat(39));
        assert_eq!(group_of(&short), format!("deps-Linux-X64-test-{tc}-{}", "1".repeat(39)));
        // An uppercase lockfile segment stays too, the first strip having taken the manifests.
        let upper = format!("deps-Linux-X64-test-{tc}-{}-aaaaaaaaaaaaaaaa", "A".repeat(40));
        assert_eq!(group_of(&upper), format!("deps-Linux-X64-test-{tc}-{}", "A".repeat(40)));
    }

    #[test]
    fn caches_budget_fixture_reports_and_picks_the_stale_one() {
        let entries = budget_list();
        let (text, over) = report(&entries, Some(DEFAULT_BUDGET));
        assert!(!over);
        assert!(text.starts_with("Actions cache: 6.00 GB of 8.00 GB budget\n"), "{text}");
        let row = "| v0-rust-test-Linux-x64-0a1b2c3d (refs/heads/main) | 2 | 4.00 GB |";
        assert!(text.contains(row), "{text}");
        let first = text.lines().find(|line| line.starts_with("| v0")).expect("a group row");
        assert_eq!(first, row, "the biggest group is first:\n{text}");
        assert_eq!(text.matches("::warning::").count(), 1, "{text}");
        assert!(
            text.contains("::warning::v0-rust-test-Linux-x64-0a1b2c3d (refs/heads/main) holds 2 entries; the older ones are stale"),
            "{text}"
        );
        // 16 differs from 13 only in its environment hash: live, not stale.
        assert_eq!(stale(&entries), [11]);

        let (text, over) = report(&entries, Some(5 * G));
        assert!(over);
        assert!(text.contains("::error::the Actions cache holds 6.00 GB, over its 5.00 GB budget: GitHub evicts past 10 GB"), "{text}");
    }

    #[test]
    fn caches_deps_fixture_keeps_one_per_job_and_toolchain() {
        let entries = deps_list();
        let stale = stale(&entries);
        assert_eq!(stale.iter().copied().collect::<BTreeSet<_>>(), [21, 22, 23, 24].into_iter().collect::<BTreeSet<_>>());
        // Newest first within the group, as listed.
        assert_eq!(stale, [24, 23, 22, 21]);
    }

    #[test]
    fn caches_no_budget_report_names_the_total_without_a_budget_or_error() {
        let (text, over) = report(&budget_list(), None);
        assert!(!over);
        assert!(text.starts_with("Actions cache: 6.00 GB (no budget)\n"), "{text}");
        assert!(text.contains("| v0-rust-test-Linux-x64-0a1b2c3d (refs/heads/main) | 2 | 4.00 GB |"), "{text}");
        assert!(text.contains("::warning::"), "{text}");
        assert!(!text.contains("::error::"), "{text}");
    }

    #[test]
    fn caches_workspace_fixture_keeps_the_same_key_on_another_ref() {
        assert_eq!(stale(&workspace_list()), [1]);
    }

    #[test]
    fn caches_newest_of_each_group_is_never_stale() {
        for (entries, newest) in
            [(budget_list(), vec![12, 13, 14, 15, 16]), (deps_list(), vec![25, 26, 27]), (workspace_list(), vec![2, 3, 4])]
        {
            let stale = stale(&entries);
            for id in newest {
                assert!(!stale.contains(&id), "{id} is stale in {stale:?}");
            }
        }
    }

    #[test]
    fn caches_empty_list_is_zero_and_nothing_stale() {
        assert_eq!(stale(&[]), Vec::<u64>::new());
        let (text, over) = report(&[], Some(DEFAULT_BUDGET));
        assert!(!over);
        assert!(text.starts_with("Actions cache: 0.00 GB of 8.00 GB budget"), "{text}");
        assert!(text.contains("| Group (ref) | Entries | Size |"), "{text}");
        assert!(!text.contains("::"), "{text}");
    }

    #[test]
    fn caches_tie_on_accessed_keeps_the_larger_id() {
        let entries = vec![
            entry(31, "k-aaaaaaaa1", 1, "refs/heads/main", "2026-12-01T00:00:00Z"),
            entry(32, "k-bbbbbbbb2", 1, "refs/heads/main", "2026-12-01T00:00:00Z"),
        ];
        assert_eq!(stale(&entries), [31]);
    }
}
