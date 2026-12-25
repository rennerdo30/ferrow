//! First pages that one pass over the name arena answers: few entries tested
//! and sorted directly, many as bits for the walk, and pages that switch to
//! that pass because the walk found nothing at the front.
use std::collections::HashMap;
use std::sync::Arc;

use ferrow_index::{ColumnSet, EntryMetadata, Index, IndexBuilder, ROOT_PARENT, SortStatus, flags};
use ferrow_query::{CancelToken, Query, SearchOptions, SortKey, count, count_allowed, search};

const ENTRIES: u64 = 100_000;

/// `文書` is rare and `報告` is not; both sort after everything else. Every
/// 400 entries one name ends in `文` and the next begins with `書`, which is
/// no match of `文書`.
fn name(i: u64) -> String {
    match i {
        _ if i % 400 == 100 => format!("{i:06} 文"),
        _ if i % 400 == 101 => format!("書 {i:06}"),
        _ if i % 1000 == 17 => format!("文書-{i:06}.txt"),
        _ if i % 50 == 3 => format!("報告 {i:06}"),
        _ if i % 97 == 5 => format!("Report 2024 {i:06}.pdf"),
        _ if i % 97 == 6 => format!("report {i:06}.pdf"),
        _ if i % 97 == 7 => format!("2024 {i:06}.pdf"),
        _ => format!("file-{i:06}.log"),
    }
}

fn in_docs(i: u64) -> bool {
    i.is_multiple_of(3)
}

fn metadata(i: u64) -> EntryMetadata {
    EntryMetadata {
        size: Some(if i.is_multiple_of(7) { 10 } else { 5_000 }),
        modified: Some(((i * 7_919) % ENTRIES) as i64 * 10_000_000),
        ..Default::default()
    }
}

fn fixture() -> Index {
    let builder = IndexBuilder::with_columns(ColumnSet::DEFAULT);
    let docs = builder.add(ROOT_PARENT, b"docs", flags::DIR);
    let music = builder.add(ROOT_PARENT, b"music", flags::DIR);
    for i in 0..ENTRIES {
        let folder = if in_docs(i) { docs } else { music };
        builder.add_with_metadata(folder, name(i).as_bytes(), 0, metadata(i));
    }
    builder.freeze()
}

type Keep = fn(u64, &str) -> bool;
const QUERIES: [(&str, Keep); 19] = [
    // Names only.
    ("文書", |_, n| n.contains("文書")),
    ("報告", |_, n| n.contains("報告")),
    ("文書 !7", |_, n| n.contains("文書") && !n.contains('7')),
    ("report 2024", |_, n| {
        n.to_lowercase().contains("report") && n.contains("2024")
    }),
    ("case:Report", |_, n| n.contains("Report")),
    ("report !2024", |_, n| {
        n.to_lowercase().contains("report") && !n.contains("2024")
    }),
    ("報告 zz", |_, _| false),
    // A name and something else.
    ("path:docs 文書", |i, n| in_docs(i) && n.contains("文書")),
    ("path:docs 報告", |i, n| in_docs(i) && n.contains("報告")),
    ("!path:docs case:Report", |i, n| {
        !in_docs(i) && n.contains("Report")
    }),
    ("path:nowhere 報告", |_, _| false),
    ("path:docs 2024 !report", |i, n| {
        in_docs(i) && n.contains("2024") && !n.to_lowercase().contains("report")
    }),
    ("size:<1kb 報告", |i, n| {
        i.is_multiple_of(7) && n.contains("報告")
    }),
    ("報告 regex:3$", |_, n| {
        n.contains("報告") && n.ends_with('3')
    }),
    ("folder:文書", |_, _| false),
    // Wildcards.
    ("*.txt", |_, n| n.ends_with(".txt")),
    ("*告*5?", |_, n| {
        n.contains('告') && n.as_bytes()[n.len() - 2] == b'5'
    }),
    ("path:docs *report*2024*", |i, n| {
        in_docs(i) && n.starts_with("Report 2024")
    }),
    // No text that every match has.
    ("<文書|報告> path:docs", |i, n| {
        in_docs(i) && (n.contains("文書") || n.contains("報告"))
    }),
];

#[test]
fn pages_of_an_arena_scan_match_the_oracle() {
    let index = fixture();
    index.request_sort(SortKey::Modified);
    let ticket = index.sort_ticket(SortKey::Modified).unwrap();
    assert_eq!(
        ticket.wait_timeout(std::time::Duration::from_secs(30)),
        SortStatus::Ready
    );
    let numbers: HashMap<String, u64> = (0..ENTRIES).map(|i| (name(i), i)).collect();
    // `None` for the two folders, which no query matches.
    let number = |id: u32| numbers.get(std::str::from_utf8(index.name(id)).unwrap());
    // Two of three entries are visible.
    let mut visible = vec![0u64; index.len().div_ceil(64)];
    for id in (0..index.len()).filter(|id| id % 3 != 0) {
        visible[id / 64] |= 1 << (id % 64);
    }
    let visible = Arc::new(visible);

    for (text, keep) in QUERIES {
        let query = Query::parse(text).unwrap();
        let by_name: Vec<u32> = index
            .sorted()
            .iter()
            .copied()
            .filter(|&id| number(id).is_some_and(|&i| keep(i, &name(i))))
            .collect();
        let mut by_date = by_name.clone();
        by_date.sort_by_key(|&id| metadata(*number(id).unwrap()).modified);
        let total = count(&index, &query, &CancelToken::new());
        assert_eq!(total, (by_name.len(), false), "{text}");
        let shown = by_name.iter().filter(|&id| id % 3 != 0).count();
        let total = count_allowed(&index, &query, &CancelToken::new(), Some(&visible));
        assert_eq!(total, (shown, false), "{text}, some hidden");
        for (sort, order) in [(SortKey::Name, &by_name), (SortKey::Modified, &by_date)] {
            for descending in [false, true] {
                for allowed in [None, Some(visible.clone())] {
                    let mut all: Vec<u32> = order
                        .iter()
                        .copied()
                        .filter(|id| allowed.is_none() || id % 3 != 0)
                        .collect();
                    if descending {
                        all.reverse();
                    }
                    for limit in [1, 10, 100, 5_000] {
                        let options = SearchOptions {
                            sort,
                            descending,
                            limit: Some(limit),
                            allowed: allowed.clone(),
                            ..Default::default()
                        };
                        let got = search(&index, &query, &options);
                        assert!(!got.cancelled);
                        assert_eq!(
                            got.hits,
                            all[..limit.min(all.len())],
                            "{text} by {sort:?}, descending {descending}, limit {limit}, \
                             some hidden {}",
                            allowed.is_some()
                        );
                    }
                }
            }
        }
    }
}
