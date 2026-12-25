//! First pages that one pass over the name arena answers: few hits sorted
//! directly, many hits as bits for the walk, and pages that switch to that
//! pass because the walk found nothing at the front.
use std::collections::HashMap;
use std::sync::Arc;

use ferrow_index::{ColumnSet, EntryMetadata, Index, IndexBuilder, ROOT_PARENT, SortStatus};
use ferrow_query::{CancelToken, Query, SearchOptions, SortKey, count, search};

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

fn modified(i: u64) -> i64 {
    ((i * 7_919) % ENTRIES) as i64 * 10_000_000
}

fn fixture() -> Index {
    let builder = IndexBuilder::with_columns(ColumnSet::DEFAULT);
    for i in 0..ENTRIES {
        let meta = EntryMetadata {
            modified: Some(modified(i)),
            ..Default::default()
        };
        builder.add_with_metadata(ROOT_PARENT, name(i).as_bytes(), 0, meta);
    }
    builder.freeze()
}

#[test]
fn pages_of_an_arena_scan_match_the_oracle() {
    let index = fixture();
    index.request_sort(SortKey::Modified);
    let ticket = index.sort_ticket(SortKey::Modified).unwrap();
    assert_eq!(
        ticket.wait_timeout(std::time::Duration::from_secs(30)),
        SortStatus::Ready
    );
    let dates: HashMap<String, i64> = (0..ENTRIES).map(|i| (name(i), modified(i))).collect();
    let name_of = |id: u32| std::str::from_utf8(index.name(id)).unwrap();
    // Two of three entries are visible.
    let mut visible = vec![0u64; index.len().div_ceil(64)];
    for id in (0..index.len()).filter(|id| id % 3 != 0) {
        visible[id / 64] |= 1 << (id % 64);
    }
    let visible = Arc::new(visible);

    type Keep = fn(&str) -> bool;
    let queries: [(&str, Keep); 7] = [
        ("文書", |n| n.contains("文書")),
        ("報告", |n| n.contains("報告")),
        ("文書 !7", |n| n.contains("文書") && !n.contains('7')),
        ("report 2024", |n| {
            n.to_lowercase().contains("report") && n.contains("2024")
        }),
        ("case:Report", |n| n.contains("Report")),
        ("report !2024", |n| {
            n.to_lowercase().contains("report") && !n.contains("2024")
        }),
        ("報告 zz", |_| false),
    ];
    for (text, keep) in queries {
        let query = Query::parse(text).unwrap();
        let by_name: Vec<u32> = index
            .sorted()
            .iter()
            .copied()
            .filter(|&id| keep(name_of(id)))
            .collect();
        let mut by_date = by_name.clone();
        by_date.sort_by_key(|&id| dates[name_of(id)]);
        let total = count(&index, &query, &CancelToken::new());
        assert_eq!(total, (by_name.len(), false), "{text}");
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
