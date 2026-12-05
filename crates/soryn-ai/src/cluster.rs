//! Semantic grouping of search results (D5.2): cluster a result set by
//! embedding similarity into named groups with group-level previews.
//!
//! The blueprint's constraints live here as code, not comments:
//! **pure-local** (labels and clusters are functions of member paths and
//! stored vectors — no model call, no network), and **deterministic given
//! the same index** (same input in any insertion order produces the same
//! groups). Determinism is structural: members are canonicalized into
//! doc-id order before any comparison, similarity ties and label ties
//! break lexicographically, and no hash-map iteration touches the output.
//!
//! Degradation is the design: a result set with no embeddings, too few
//! embedded docs, or no real clusters degrades to a typed
//! [`Grouping::Ungrouped`] with a displayable reason — never a silent
//! empty grouping and never an error that fails the query.

use std::collections::BTreeMap;

/// Similarity above which two documents join the same group. High on
/// purpose: grouping is a summary of *obviously related* results, not a
/// taxonomy — a mid threshold would fabricate families out of unrelated
/// files.
pub const DEFAULT_SIMILARITY_THRESHOLD: f32 = 0.9;

/// A group must hold at least this many members to exist; smaller
/// clusters are singletons and count as degenerate.
pub const DEFAULT_MIN_GROUP_SIZE: usize = 2;

/// How many member paths a group-level preview names before it
/// summarizes the rest.
pub const PREVIEW_MEMBERS: usize = 3;

/// Tuning knobs for [`cluster_by_similarity`]. Defaults are the
/// blueprint's published behavior; tests and callers may vary them.
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterConfig {
    /// Cosine similarity threshold for joining a group.
    pub similarity_threshold: f32,
    /// Minimum members for a cluster to count as a group.
    pub min_group_size: usize,
    /// Member paths named in the preview before "+n more".
    pub preview_members: usize,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            similarity_threshold: DEFAULT_SIMILARITY_THRESHOLD,
            min_group_size: DEFAULT_MIN_GROUP_SIZE,
            preview_members: PREVIEW_MEMBERS,
        }
    }
}

/// One named group of similar results, display-ready.
#[derive(Debug, Clone, PartialEq)]
pub struct SemanticGroup {
    /// Locally derived name, e.g. `invoices` — the most frequent
    /// discriminative token across member file names, or
    /// `related files` when members share none.
    pub label: String,
    /// Member doc ids, canonical (doc-id) order.
    pub members: Vec<String>,
    /// Group-level preview: an honest one-line summary naming
    /// representative members. Never a fabricated excerpt — the search
    /// response's snippet field carries no extracted text yet.
    pub preview: String,
}

/// The grouping outcome for one result set.
#[derive(Debug, Clone, PartialEq)]
pub enum Grouping {
    /// At least one non-degenerate cluster was found.
    Grouped { groups: Vec<SemanticGroup> },
    /// Typed degradation with the reason the shell displays.
    Ungrouped { reason: String },
}

/// Cluster one result set by embedding similarity.
///
/// Input: one `(doc_id, vector)` pair per embedded hit. Pairs whose
/// vector is zero-length or zero-magnitude participate (they cannot
/// be similar to anything, cosine of a zero vector is defined 0), so
/// partially-embedded result sets group the embedded part and leave
/// the rest as singletons — reported through the group sizes, never
/// silently merged.
///
/// Pure and deterministic: the same set of pairs produces the same
/// [`Grouping`] in any insertion order. Empty input degrades typed.
pub fn cluster_by_similarity(vectors: Vec<(String, Vec<f32>)>, config: ClusterConfig) -> Grouping {
    if vectors.is_empty() {
        return Grouping::Ungrouped {
            reason: "no embedded documents in the result set".to_string(),
        };
    }

    // Canonical order first: every comparison below runs on doc-id
    // sorted members, so insertion order cannot leak into the output.
    let mut members: Vec<(String, Vec<f32>)> = vectors;
    members.sort_by(|a, b| a.0.cmp(&b.0));

    // Agglomerate: each member joins the first cluster it is similar
    // enough to (single linkage), else starts one. Cluster list order
    // is creation order over the canonical sort — deterministic.
    let mut clusters: Vec<Vec<(String, Vec<f32>)>> = Vec::new();
    for (doc_id, vector) in members {
        let target = clusters.iter().position(|cluster| {
            cluster
                .iter()
                .any(|(_, other)| cosine(&vector, other) >= config.similarity_threshold)
        });
        match target {
            Some(i) => clusters[i].push((doc_id, vector)),
            None => clusters.push(vec![(doc_id, vector)]),
        }
    }

    // Drop singletons, then order groups by size (largest first) and
    // first member id — a stable, content-derived presentation order.
    let mut groups: Vec<SemanticGroup> = clusters
        .into_iter()
        .filter(|cluster| cluster.len() >= config.min_group_size)
        .map(|cluster| {
            let ids: Vec<String> = cluster.iter().map(|(id, _)| id.clone()).collect();
            let label = group_label(&ids);
            let preview = group_preview(&ids, config.preview_members);
            SemanticGroup {
                label,
                members: ids,
                preview,
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        b.members
            .len()
            .cmp(&a.members.len())
            .then_with(|| a.members[0].cmp(&b.members[0]))
    });

    if groups.is_empty() {
        return Grouping::Ungrouped {
            reason: "results are not similar enough to group".to_string(),
        };
    }
    Grouping::Grouped { groups }
}

/// Cosine similarity with zero-magnitude vectors defined as 0.0 — a
/// vector that carries no direction cannot be similar to anything, and
/// a division-by-zero must never reach the caller as NaN.
fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let (mut dot, mut norm_a, mut norm_b) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}

/// Derive a group name from member doc ids, locally: the most frequent
/// alphabetic token across member file names, ties broken
/// lexicographically; `related files` when no token repeats. Pure
/// function of the paths — no model, no network.
pub fn group_label(members: &[String]) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for member in members {
        for token in name_tokens(member) {
            *counts.entry(token).or_insert(0) += 1;
        }
    }
    // Explicit fold so the tie-break is exactly as documented: highest
    // frequency wins, and a frequency tie resolves to the
    // lexicographically smallest token. BTreeMap alone cannot express
    // that ordering (max_by_key keeps the *last* max).
    let mut best: Option<(usize, String)> = None;
    for (token, count) in counts {
        let better = match &best {
            Some((best_count, best_token)) => {
                count > *best_count || (count == *best_count && token < *best_token)
            }
            None => count >= 2,
        };
        if better {
            best = Some((count, token));
        }
    }
    best.map(|(_, token)| token)
        .unwrap_or_else(|| "related files".to_string())
}

/// Alphabetic tokens of one member's file name, lowercased: the stem
/// split on non-alphanumerics, numeric-only and single-letter tokens
/// dropped (they cannot discriminate a family).
fn name_tokens(doc_id: &str) -> Vec<String> {
    let stem = std::path::Path::new(doc_id)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(doc_id);
    let mut tokens = Vec::new();
    for word in stem.split(|c: char| !c.is_ascii_alphanumeric()) {
        let lower = word.to_ascii_lowercase();
        let alphabetic = !lower.is_empty()
            && lower.chars().any(|c| c.is_ascii_alphabetic())
            && lower.chars().count() > 1;
        if alphabetic {
            tokens.push(lower);
        }
    }
    tokens
}

/// The group-level preview: an honest one-line summary naming
/// representative members, `+n more` past the cap.
pub fn group_preview(members: &[String], cap: usize) -> String {
    let shown = members.len().min(cap.max(1));
    // Short names only: the preview is one line, so the leaf file name
    // stands in for the full path.
    let names: Vec<String> = members[..shown]
        .iter()
        .map(|id| {
            std::path::Path::new(id)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(id.as_str())
                .to_string()
        })
        .collect();
    let mut preview = format!("{} results · {}", members.len(), names.join(", "));
    if members.len() > shown {
        preview.push_str(&format!(" +{} more", members.len() - shown));
    }
    preview
}

#[cfg(test)]
mod tests {
    use super::*;

    fn family(base: &[f32], jitter: f32, dim: usize) -> Vec<f32> {
        (0..dim)
            .map(|i| base[i % base.len()] + if i == dim - 1 { jitter } else { 0.0 })
            .collect()
    }

    #[test]
    fn similar_members_cluster_into_named_groups() {
        let vectors = vec![
            (
                "~/docs/invoice-2026-01.pdf".to_string(),
                family(&[1.0, 0.0], 0.01, 8),
            ),
            (
                "~/docs/invoice-2026-02.pdf".to_string(),
                family(&[1.0, 0.0], 0.02, 8),
            ),
            (
                "~/docs/invoice-2026-03.pdf".to_string(),
                family(&[1.0, 0.0], -0.01, 8),
            ),
            (
                "~/notes/standup.md".to_string(),
                family(&[0.0, 1.0], 0.01, 8),
            ),
            (
                "~/notes/standup-2.md".to_string(),
                family(&[0.0, 1.0], 0.02, 8),
            ),
        ];
        let grouping = cluster_by_similarity(vectors, ClusterConfig::default());
        let Grouping::Grouped { groups } = grouping else {
            panic!("expected grouped");
        };
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].label, "invoice");
        assert_eq!(groups[0].members.len(), 3);
        assert_eq!(groups[1].label, "standup");
        assert!(groups[0]
            .preview
            .starts_with("3 results · invoice-2026-01.pdf, "));
    }

    #[test]
    fn same_corpus_same_groups_in_any_insertion_order() {
        // Golden: the fixture corpus yields identical groups regardless
        // of the order pairs arrive in — hash maps and caller ordering
        // may never leak into the output.
        let vectors = vec![
            (
                "~/docs/invoice-a.pdf".to_string(),
                family(&[1.0, 0.0], 0.01, 6),
            ),
            (
                "~/docs/invoice-b.pdf".to_string(),
                family(&[1.0, 0.0], 0.0, 6),
            ),
            (
                "~/docs/invoice-c.pdf".to_string(),
                family(&[1.0, 0.0], -0.01, 6),
            ),
            (
                "~/docs/receipt-a.pdf".to_string(),
                family(&[0.0, 1.0], 0.01, 6),
            ),
            (
                "~/docs/receipt-b.pdf".to_string(),
                family(&[0.0, 1.0], 0.0, 6),
            ),
        ];
        let mut shuffled = vectors.clone();
        shuffled.reverse();
        for _ in 0..25 {
            let first = cluster_by_similarity(vectors.clone(), ClusterConfig::default());
            let again = cluster_by_similarity(shuffled.clone(), ClusterConfig::default());
            assert_eq!(first, again);
        }
        let Grouping::Grouped { groups } = cluster_by_similarity(vectors, ClusterConfig::default())
        else {
            panic!("expected grouped");
        };
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].label, "invoice");
        assert_eq!(groups[1].label, "receipt");
        // Members are in canonical doc-id order.
        assert_eq!(groups[0].members[0], "~/docs/invoice-a.pdf");
        assert_eq!(groups[0].members[2], "~/docs/invoice-c.pdf");
    }

    #[test]
    fn empty_and_vectorless_inputs_degrade_typed() {
        let empty = cluster_by_similarity(Vec::new(), ClusterConfig::default());
        assert_eq!(
            empty,
            Grouping::Ungrouped {
                reason: "no embedded documents in the result set".to_string()
            }
        );
        // Zero-magnitude vectors cannot be similar to anything: typed
        // degeneration, not NaN comparisons.
        let zeroed = vec![
            ("a.pdf".to_string(), vec![0.0; 4]),
            ("b.pdf".to_string(), vec![0.0; 4]),
        ];
        assert_eq!(
            cluster_by_similarity(zeroed, ClusterConfig::default()),
            Grouping::Ungrouped {
                reason: "results are not similar enough to group".to_string()
            }
        );
    }

    #[test]
    fn dissimilar_singletons_degrade_typed() {
        let vectors = vec![
            ("a.pdf".to_string(), vec![1.0, 0.0, 0.0]),
            ("b.pdf".to_string(), vec![0.0, 1.0, 0.0]),
            ("c.pdf".to_string(), vec![0.0, 0.0, 1.0]),
        ];
        assert_eq!(
            cluster_by_similarity(vectors, ClusterConfig::default()),
            Grouping::Ungrouped {
                reason: "results are not similar enough to group".to_string()
            }
        );
    }

    #[test]
    fn labels_come_from_member_file_names_only() {
        assert_eq!(
            group_label(&["~/docs/invoice-1.pdf".into(), "~/docs/invoice-2.pdf".into()]),
            "invoice"
        );
        // A tie on frequency breaks lexicographically.
        assert_eq!(
            group_label(&[
                "a-report.pdf".into(),
                "a-report.docx".into(),
                "b-plan.pdf".into()
            ]),
            "report"
        );
        // A frequency tie breaks lexicographically (smallest wins).
        assert_eq!(
            group_label(&[
                "banana.pdf".into(),
                "banana-2.pdf".into(),
                "apple.pdf".into(),
                "apple-2.pdf".into()
            ]),
            "apple"
        );
        // No repeated token: the honest fallback.
        assert_eq!(
            group_label(&["alpha.pdf".into(), "beta.pdf".into()]),
            "related files"
        );
        // Numeric-only and extension tokens never become the label.
        assert_eq!(
            group_label(&[
                "2026-01.pdf".into(),
                "2026-02.pdf".into(),
                "2026-03.pdf".into()
            ]),
            "related files"
        );
    }

    #[test]
    fn preview_names_representative_members_and_counts_the_rest() {
        let members: Vec<String> = (1..=5)
            .map(|i| format!("~/docs/very/deep/invoice-2026-0{i}.pdf"))
            .collect();
        assert_eq!(
            group_preview(&members, 3),
            "5 results · invoice-2026-01.pdf, invoice-2026-02.pdf, invoice-2026-03.pdf +2 more"
        );
        // Everything fits under the cap: no "+n more" tail.
        assert_eq!(
            group_preview(&members[..1], 3),
            "1 results · invoice-2026-01.pdf"
        );
    }
}
