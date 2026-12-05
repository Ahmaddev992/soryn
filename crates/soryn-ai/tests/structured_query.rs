//! D5.1 acceptance: the structured query layer end to end against the
//! durable index (the same `SearchService` the `search.query`
//! capability drives).
//!
//! AC (1) — grammar acceptance suite: every operator (`type:`, `folder:`,
//! `date:`, `size:`, `tag:`, AND/OR/NOT, implicit AND, parens, phrases),
//! combinations, and malformed-query typed errors (a bad query is an
//! error, never a silent "no results").
//!
//! AC (2) — query planner test: structured predicates resolve to a
//! candidate set before scoring (the `scored` counter bounds the BM25
//! accumulation, never the corpus), on an acceptance corpus large enough
//! that a post-filter scan would be visible in the counters.

use std::sync::Arc;

use soryn_ai::content_type::ContentType;
use soryn_ai::query::parse_iso_date_utc;
use soryn_ai::{DocMeta, ScoredMatch, SearchService};
use soryn_core::Scope;

/// The acceptance corpus: three folders, three content types, dates and
/// sizes recorded, tags on a subset. Doc ids are path-shaped — the same
/// shape the ingest and folder-index paths produce.
fn acceptance_corpus() -> SearchService {
    let service = SearchService::new();
    let day = |date: &str| parse_iso_date_utc(date).expect("valid ISO test date");
    let docs: Vec<(&str, &str, DocMeta)> = vec![
        (
            "~/scans/invoice-2024-001.pdf",
            "acme invoice total due 1500",
            DocMeta {
                modified: Some(day("2024-01-15")),
                size_bytes: Some(90_000),
                tags: vec!["invoice".to_owned(), "urgent".to_owned()],
            },
        ),
        (
            "~/scans/invoice-2024-002.pdf",
            "globex invoice total due 2200",
            DocMeta {
                modified: Some(day("2024-03-02")),
                size_bytes: Some(120_000),
                tags: vec!["invoice".to_owned()],
            },
        ),
        (
            "~/scans/receipt-cafe.png",
            "cafe receipt 12.50",
            DocMeta {
                modified: Some(day("2024-03-03")),
                size_bytes: Some(800_000),
                tags: vec![],
            },
        ),
        (
            "~/notes/quarterly.md",
            "quarterly budget planning notes total spend",
            DocMeta {
                modified: Some(day("2024-06-10")),
                size_bytes: Some(4_000),
                tags: vec!["budget".to_owned()],
            },
        ),
        (
            "~/notes/ideas.md",
            "shower thoughts and ideas",
            DocMeta {
                modified: Some(day("2024-06-11")),
                size_bytes: Some(2_000),
                tags: vec![],
            },
        ),
        (
            "src/main.rs",
            "fn main() prints the quarterly report",
            DocMeta {
                modified: Some(day("2024-09-01")),
                size_bytes: Some(15_000_000),
                tags: vec!["code".to_owned()],
            },
        ),
        (
            "src/lib.rs",
            "library entry points and totals",
            DocMeta {
                modified: None, // deliberately unknown date
                size_bytes: None,
                tags: vec![],
            },
        ),
    ];
    for (doc_id, text, meta) in docs {
        service.add_document_with_meta(doc_id, text, meta);
    }
    service
}

fn ids(hits: &[ScoredMatch]) -> Vec<&str> {
    hits.iter().map(|hit| hit.doc_id.as_str()).collect()
}

// ---- AC (1): every operator ----

#[test]
fn type_predicate_selects_by_content_type() {
    let service = acceptance_corpus();
    let (hits, stats) = service
        .query_structured("type:document", 10)
        .expect("structured query");
    assert_eq!(
        ids(&hits),
        vec![
            "~/scans/invoice-2024-001.pdf",
            "~/scans/invoice-2024-002.pdf"
        ]
    );
    assert_eq!(stats.candidates, 2);
    // Predicate-only: unscored, but honestly counted.
    assert_eq!(stats.scored, 0);
}

#[test]
fn type_predicate_accepts_every_catalog_key_and_rejects_unknown() {
    let service = acceptance_corpus();
    for key in ContentType::DISPLAY_ORDER.iter().map(|kind| kind.key()) {
        let result = service.query_structured(&format!("type:{key}"), 10);
        assert!(result.is_ok(), "type:{key} must parse");
        // Every nonempty key returns a typed Ok — an empty match set for
        // a key with no docs is honest, not silent (candidates == 0).
    }
    let err = service
        .query_structured("type:pdfx", 10)
        .expect_err("unknown type is a typed error");
    assert!(err.to_string().contains("unknown content type 'pdfx'"));
}

#[test]
fn folder_predicate_matches_exact_and_prefix() {
    let service = acceptance_corpus();
    let (hits, _) = service
        .query_structured("folder:~/scans", 10)
        .expect("folder query");
    assert_eq!(ids(&hits).len(), 3);
    let (hits, _) = service
        .query_structured("folder:src", 10)
        .expect("folder query");
    assert_eq!(ids(&hits), vec!["src/lib.rs", "src/main.rs"]);
    // Trailing slash is path noise.
    let (hits, _) = service
        .query_structured("folder:src/", 10)
        .expect("folder query");
    assert_eq!(ids(&hits).len(), 2);
}

#[test]
fn date_predicates_cover_all_operators() {
    let service = acceptance_corpus();
    // On = the whole UTC day.
    let (hits, _) = service
        .query_structured("date:2024-06-10", 10)
        .expect("date on");
    assert_eq!(ids(&hits), vec!["~/notes/quarterly.md"]);
    // After: strictly later. Unscored candidates surface in doc-id
    // (byte) order — deterministic, no score to rank by; '~' sorts
    // after letters.
    let (hits, _) = service
        .query_structured("date:>2024-06-01", 10)
        .expect("date after");
    assert_eq!(
        ids(&hits),
        vec!["src/main.rs", "~/notes/ideas.md", "~/notes/quarterly.md"]
    );
    // Before-or-equal.
    let (hits, _) = service
        .query_structured("date:<=2024-01-15", 10)
        .expect("date before eq");
    assert_eq!(ids(&hits), vec!["~/scans/invoice-2024-001.pdf"]);
    // A doc with no recorded date cannot verify membership: excluded
    // and counted, never silently dropped.
    let (_, stats) = service
        .query_structured("date:>2000-01-01", 10)
        .expect("date query");
    assert_eq!(stats.unknown_date_excluded, 1, "src/lib.rs has no date");
}

#[test]
fn size_predicates_cover_units_and_operators() {
    let service = acceptance_corpus();
    let (hits, _) = service
        .query_structured("size:>1mb", 10)
        .expect("size query");
    assert_eq!(ids(&hits), vec!["src/main.rs"]);
    let (hits, _) = service
        .query_structured("size:<=4kb", 10)
        .expect("small docs");
    assert_eq!(ids(&hits), vec!["~/notes/ideas.md", "~/notes/quarterly.md"]);
    let (hits, _) = service
        .query_structured("size:120000b", 10)
        .expect("exact bytes");
    assert_eq!(ids(&hits), vec!["~/scans/invoice-2024-002.pdf"]);
    // A doc with no recorded size is excluded, honestly: lib.rs has no
    // size recorded, so a size:>0b query must not match it.
    let (hits, stats) = service.query_structured("size:>0b", 10).expect("size");
    assert_eq!(stats.candidates, 6);
    assert!(!ids(&hits).contains(&"src/lib.rs"));
}

#[test]
fn tag_predicate_is_case_insensitive_and_normalized() {
    let service = acceptance_corpus();
    let (hits, _) = service
        .query_structured("tag:URGENT", 10)
        .expect("tag query");
    assert_eq!(ids(&hits), vec!["~/scans/invoice-2024-001.pdf"]);
    // Tags normalize at the API boundary: any case stored, one form hit.
    let service2 = SearchService::new();
    service2.add_document("doc", "content here");
    service2
        .set_tags("doc", vec!["Receipt".to_owned(), "  receipt ".to_owned()])
        .expect("set tags");
    let (hits, _) = service2
        .query_structured("tag:receipt", 10)
        .expect("tag query");
    assert_eq!(ids(&hits), vec!["doc"]);
    assert_eq!(hits.len(), 1, "duplicate tags deduplicate");
}

// ---- AC (1): combinations ----

#[test]
fn and_or_not_combinations() {
    let service = acceptance_corpus();

    // Implicit AND: predicate + term.
    let (hits, _) = service
        .query_structured("type:document globex", 10)
        .expect("mixed query");
    assert_eq!(ids(&hits), vec!["~/scans/invoice-2024-002.pdf"]);

    // Explicit AND.
    let (hits, _) = service
        .query_structured("folder:~/scans AND tag:invoice", 10)
        .expect("AND query");
    assert_eq!(
        ids(&hits),
        vec![
            "~/scans/invoice-2024-001.pdf",
            "~/scans/invoice-2024-002.pdf"
        ]
    );

    // OR with parens. Only quarterly.md is in the folders AND contains
    // "total" (lib.rs has "totals" — a different token).
    let (hits, _) = service
        .query_structured("(folder:src OR folder:~/notes) AND total", 10)
        .expect("OR group");
    assert_eq!(ids(&hits), vec!["~/notes/quarterly.md"]);

    // NOT removes matches: scans without the invoice tag.
    let (hits, _) = service
        .query_structured("folder:~/scans NOT tag:invoice", 10)
        .expect("NOT query");
    assert_eq!(ids(&hits), vec!["~/scans/receipt-cafe.png"]);

    // NOT a bare term (the postings, not just metadata, drive it).
    let (hits, _) = service.query_structured("NOT total", 10).expect("NOT term");
    assert!(!ids(&hits).iter().any(|id| id.contains("invoice")));
    assert!(ids(&hits).contains(&"~/notes/ideas.md"));

    // Precedence: AND binds tighter than OR.
    let (hits, _) = service
        .query_structured("tag:budget OR type:document AND globex", 10)
        .expect("precedence query");
    assert_eq!(
        ids(&hits),
        vec!["~/scans/invoice-2024-002.pdf", "~/notes/quarterly.md"]
    );

    // Quoted phrase keeps words together through BM25's tokenizer.
    let (hits, _) = service
        .query_structured("\"total due\" AND type:document", 10)
        .expect("phrase query");
    assert_eq!(
        ids(&hits),
        vec![
            "~/scans/invoice-2024-001.pdf",
            "~/scans/invoice-2024-002.pdf"
        ]
    );
}

#[test]
fn structured_text_only_matches_plain_bm25_ranking() {
    let service = acceptance_corpus();
    // A single-term structured query ranks with exactly the plain
    // path's BM25 scores — the candidate restriction changes nothing
    // when the candidate set is the term's posting list.
    let (structured, _) = service.query_structured("globex", 10).expect("structured");
    let plain = service.query("globex", 10);
    assert_eq!(structured.len(), plain.len());
    for (a, b) in structured.iter().zip(&plain) {
        assert_eq!(a.doc_id, b.doc_id);
        assert_eq!(a.score, b.score);
    }
}

#[test]
fn predicate_only_query_returns_candidates_in_doc_id_order() {
    let service = acceptance_corpus();
    let (hits, stats) = service
        .query_structured("folder:src", 10)
        .expect("predicate only");
    assert_eq!(ids(&hits), vec!["src/lib.rs", "src/main.rs"]);
    assert_eq!(stats.scored, 0);
    assert_eq!(stats.candidates, 2);
}

#[test]
fn limit_truncates_and_results_stay_deterministic() {
    let service = acceptance_corpus();
    let (first, _) = service.query_structured("tag:invoice", 1).expect("q1");
    let (second, _) = service.query_structured("tag:invoice", 1).expect("q2");
    assert_eq!(ids(&first), ids(&second));
    assert_eq!(first.len(), 1);
}

// ---- AC (1): malformed queries are typed errors ----

#[test]
fn malformed_structured_queries_fail_typed_never_silently_empty() {
    let service = acceptance_corpus();
    for bad in [
        "foo:bar",          // unknown field
        "type:",            // empty value
        "type:pdfx",        // unknown content type
        "date:2024-13-40",  // impossible date
        "date:>=yesterday", // relative dates are not in the grammar
        "size:>12zz",       // unknown unit
        "size:>",           // no number
        "a AND",            // dangling operator
        "AND a",            // leading operator
        "a OR OR b",        // doubled operator
        "(a OR b",          // unbalanced paren
        "a OR b)",          // stray close
        "\"unterminated",   // unterminated phrase
        "",                 // empty
        "   ",              // whitespace-only
    ] {
        let result = service.query_structured(bad, 10);
        let error = result.expect_err(&format!("`{bad}` must fail typed"));
        assert!(
            error.to_string().contains("query syntax error"),
            "`{bad}` must be a QuerySyntax error, got: {error}"
        );
    }
    // Every error message names the offending position or value — the
    // shell can show the user what was wrong, not just "no results".
    match service.query_structured("foo:bar", 10) {
        Err(err) => assert!(err.to_string().contains("unknown field 'foo'")),
        Ok(_) => panic!("unknown field must fail"),
    }
}

// ---- AC (2): the planner hits the index, not a post-filter scan ----

#[test]
fn planner_scores_only_candidates_not_the_corpus() {
    // A corpus big enough that a post-filter scan would be visible in
    // the counters: 400 non-code docs vs 6 code docs.
    let service = SearchService::new();
    for i in 0..400 {
        service.add_document(
            format!("~/notes/bulk-{i:03}.md"),
            &format!("meeting minutes number {i} agenda recap"),
        );
    }
    for i in 0..6 {
        service.add_document_with_meta(
            format!("src/code-{i}.rs"),
            &format!("quarterly report function {i}"),
            DocMeta {
                size_bytes: Some(1_000 + i),
                ..DocMeta::default()
            },
        );
    }

    // Structured: the type: predicate resolves 6 candidates from the
    // inverted index; BM25 accumulates score for at most those.
    let (hits, stats) = service
        .query_structured("type:code quarterly", 10)
        .expect("planner query");
    assert_eq!(stats.candidates, 6);
    assert!(
        stats.scored <= stats.candidates,
        "scored {} > candidates {} — scoring leaked past the candidate set",
        stats.scored,
        stats.candidates
    );
    assert_eq!(hits[0].doc_id, "src/code-0.rs");
    assert!(hits.iter().all(|hit| hit.doc_id.starts_with("src/")));

    // The same corpus, text-only: the candidate set is the postings
    // match set (all 406 docs share "quarterly"? no — only the code
    // docs do), so the counters must agree with the truth.
    let (_, text_stats) = service
        .query_structured("quarterly", 10)
        .expect("text only");
    assert_eq!(text_stats.candidates, 6);
    assert_eq!(text_stats.scored, 6);

    // Contrast: the UNstructured plain path still scans everything —
    // unchanged behavior, unchanged semantics.
    let plain = service.query("quarterly", 10);
    assert_eq!(plain.len(), 6);
}

#[test]
fn planner_stats_surface_through_the_capability() {
    // The capability output carries the counters additively — the
    // shell's reason lines read them, nothing else changes.
    let service = acceptance_corpus();
    let registry = Arc::new(soryn_core::CapabilityRegistry::new());
    let user = soryn_core::Principal::new("test.shell");
    soryn_core::grant_scope(
        &registry,
        user.clone(),
        Scope::new(soryn_ai::SEARCH_CAPABILITY),
    );
    soryn_ai::register_search_capability(
        &registry,
        Arc::new(service),
        Scope::new(soryn_ai::SEARCH_CAPABILITY),
    )
    .expect("register");

    let response = pollster::block_on(registry.invoke(
        soryn_ai::SEARCH_CAPABILITY,
        &user,
        serde_json::json!({
            "query": "type:document globex",
            "structured": true,
            "limit": 10
        }),
    ))
    .expect("structured invoke");
    assert_eq!(response["query_stats"]["candidates"], 1);
    assert_eq!(response["hits"].as_array().unwrap().len(), 1);
    assert_eq!(response["hits"][0]["path"], "~/scans/invoice-2024-002.pdf");

    // A malformed structured query fails the invocation typed — the
    // response is an error naming the reason, never empty hits.
    let error = pollster::block_on(registry.invoke(
        soryn_ai::SEARCH_CAPABILITY,
        &user,
        serde_json::json!({ "query": "foo:bar", "structured": true }),
    ))
    .expect_err("typed failure");
    assert!(
        error.to_string().contains("unknown field 'foo'"),
        "got: {error}"
    );

    // The plain path is unchanged: no structured flag, no new fields.
    let plain = pollster::block_on(registry.invoke(
        soryn_ai::SEARCH_CAPABILITY,
        &user,
        serde_json::json!({ "query": "globex" }),
    ))
    .expect("plain invoke");
    assert!(plain.get("query_stats").is_none());
}
