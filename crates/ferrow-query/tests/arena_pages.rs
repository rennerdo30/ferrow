//! First pages that one pass over the name arena answers: few entries tested
//! and sorted directly, many as bits for the walk, and pages that switch to
//! that pass because the walk found nothing at the front.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ferrow_index::{ColumnSet, EntryMetadata, Index, IndexBuilder, ROOT_PARENT, SortStatus, flags};
use ferrow_query::{CancelToken, Query, SearchOptions, SortKey, count, count_allowed, search};

const ENTRIES: u64 = 100_000;

/// `文書` is rare and `報告` is not; both sort after everything else. Every
/// 400 entries one name ends in `文` and the next begins with `書`, which is
/// no match of `文書`. Some names are equal, and some are not UTF-8.
fn name(i: u64) -> Vec<u8> {
    let text = match i {
        _ if i % 400 == 100 => format!("{i:06} 文"),
        _ if i % 400 == 101 => format!("書 {i:06}"),
        _ if i % 1000 == 17 => format!("文書-{i:06}.txt"),
        _ if i % 1000 == 18 => "文書.txt".into(),
        _ if i % 1000 == 19 => return [b"\xff\xfe ", format!("報告 {i:06}").as_bytes()].concat(),
        _ if i % 50 == 3 => format!("報告 {i:06}"),
        _ if i % 97 == 5 => format!("Report 2024 {i:06}.pdf"),
        _ if i % 97 == 6 => format!("report {i:06}.pdf"),
        _ if i % 97 == 7 => format!("2024 {i:06}.pdf"),
        _ => format!("file-{i:06}.log"),
    };
    text.into_bytes()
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
        builder.add_with_metadata(folder, &name(i), 0, metadata(i));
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
    for key in [SortKey::Modified, SortKey::Folder] {
        index.request_sort(key);
        let ticket = index.sort_ticket(key).unwrap();
        let status = ticket.wait_timeout(std::time::Duration::from_secs(30));
        assert_eq!(status, SortStatus::Ready);
    }
    // Every date is there once.
    let numbers: HashMap<_, u64> = (0..ENTRIES).map(|i| (metadata(i).modified, i)).collect();
    // `None` for the two folders, which no query matches.
    let number = |id: u32| numbers.get(&index.metadata(id).modified);
    // Two of three entries are visible.
    let mut visible = vec![0u64; index.len().div_ceil(64)];
    for id in (0..index.len()).filter(|id| id % 3 != 0) {
        visible[id / 64] |= 1 << (id % 64);
    }
    let visible = Arc::new(visible);

    // All entries in each order.
    let mut orders: Vec<(SortKey, bool, Vec<u32>)> = Vec::new();
    for descending in [false, true] {
        let mut by_name = index.sorted().to_vec();
        if descending {
            by_name.reverse();
        }
        orders.push((SortKey::Name, descending, by_name));
        for key in [SortKey::Modified, SortKey::Folder] {
            let order = index.metadata_order(key, descending).unwrap();
            orders.push((key, descending, order.range(0, order.len()).collect()));
        }
    }

    for (text, keep) in QUERIES {
        let query = Query::parse(text).unwrap();
        let hits: HashSet<u32> = (0..index.len() as u32)
            .filter(|&id| number(id).is_some_and(|&i| keep(i, &String::from_utf8_lossy(&name(i)))))
            .collect();
        let total = count(&index, &query, &CancelToken::new());
        assert_eq!(total, (hits.len(), false), "{text}");
        let shown = hits.iter().filter(|&id| id % 3 != 0).count();
        let total = count_allowed(&index, &query, &CancelToken::new(), Some(&visible));
        assert_eq!(total, (shown, false), "{text}, some hidden");
        for (sort, descending, order) in &orders {
            for allowed in [None, Some(visible.clone())] {
                let hidden = allowed.is_some();
                let ids = order.iter().copied();
                let all: Vec<u32> = ids
                    .filter(|id| hits.contains(id) && !(hidden && id % 3 == 0))
                    .collect();
                for limit in [1, 10, 100, 5_000] {
                    let options = SearchOptions {
                        sort: *sort,
                        descending: *descending,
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
                         some hidden {hidden}"
                    );
                }
            }
        }
    }
}

/// Whenever a search is cancelled, it gives the first hits or none, and says
/// that it was cancelled.
#[test]
fn a_cancelled_page_is_the_start_of_the_whole_one() {
    let index = fixture();
    for text in ["文書", "報告", "path:docs 報告", "path:docs 文書"] {
        let query = Query::parse(text).unwrap();
        let page = |cancel: CancelToken| {
            let options = SearchOptions {
                limit: Some(5_000),
                cancel,
                ..Default::default()
            };
            search(&index, &query, &options)
        };
        let whole = page(CancelToken::new());
        assert!(!whole.cancelled && whole.hits.len() > 30, "{text}");
        for step in 0..60 {
            let cancel = CancelToken::new();
            let got = std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(std::time::Duration::from_micros(step * 50));
                    cancel.cancel();
                });
                page(cancel.clone())
            });
            assert!(whole.hits.starts_with(&got.hits), "{text}, step {step}");
            assert!(
                got.cancelled || got.hits == whole.hits,
                "{text}, step {step}"
            );
        }
    }
}
