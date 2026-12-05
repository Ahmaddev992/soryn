//! Structured query layer (D5.1): fielded predicates and boolean
//! combinators over the durable index's metadata.
//!
//! Grammar (whitespace-separated; implicit AND between adjacent atoms;
//! `AND` / `OR` / `NOT` are uppercase-only so lowercase words like "and"
//! stay search terms):
//!
//! ```text
//! query   := or_expr
//! or_expr := and_expr ( OR and_expr )*
//! and_expr:= not_expr ( [AND] not_expr )*
//! not_expr:= NOT not_expr | atom
//! atom    := '(' or_expr ')' | field_pred | phrase | term
//!
//! field_pred := field ':' value
//!   type:<document|note|knowledge|image|code|other>
//!   folder:<path-prefix>            (quoted values allowed: folder:"my docs")
//!   date:(>|>=|<|<=)?YYYY-MM-DD     (bare date = that UTC day)
//!   size:(>|>=|<|<=)?<n>[b|kb|mb|gb] (bare = bytes; kb/mb/gb are 1024-based)
//!   tag:<name>
//! ```
//!
//! Execution is plan-then-score, never score-then-filter: predicates
//! resolve to a candidate doc-id set from the metadata indexes first
//! (inverted maps for `type:`/`tag:`, a range scan for `folder:`, one
//! metadata pass for `date:`/`size:`), then BM25 scores only the
//! candidates. A selective `type:code invoice` therefore never walks the
//! whole corpus's postings — the contract the D5.1 planner test pins.
//!
//! Scoring semantics: positive (non-`NOT`) free-text terms are scored
//! together as a BM25 bag — identical scores to searching those terms
//! unfiltered. Text under a `NOT` filters candidates but never scores.
//! A predicate-only query returns its candidates unscored, ordered by
//! doc id. Malformed input is a typed [`AiError::QuerySyntax`] — never a
//! silent "no results".

use std::collections::{BTreeSet, HashMap};

use crate::content_type::{content_type, ContentType};
use crate::error::AiError;

/// A free-text term or quoted phrase carried to BM25 as-is (it
/// re-tokenizes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextAtom {
    /// A bare term.
    Term(String),
    /// A quoted phrase — matched as its words (BM25 has no positions).
    Phrase(String),
}

/// A fielded metadata predicate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldPred {
    /// `type:<key>` — validated against the content-type catalog.
    Type(ContentType),
    /// `folder:<prefix>` — the doc id is the folder itself or under it.
    Folder(String),
    /// `date:…` — against the doc's recorded modification date.
    Date { op: DateOp, unix: i64 },
    /// `size:…` — against the doc's recorded file size.
    Size { op: SizeOp, bytes: u64 },
    /// `tag:<name>` — case-insensitive (normalized lowercase).
    Tag(String),
}

/// Comparison operator for `date:` predicates. `On` matches the whole
/// UTC day of the bare date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateOp {
    On,
    After,
    AfterEq,
    Before,
    BeforeEq,
}

/// Comparison operator for `size:` predicates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeOp {
    Eq,
    Gt,
    Gte,
    Lt,
    Lte,
}

/// The parsed query tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryNode {
    And(Vec<QueryNode>),
    Or(Vec<QueryNode>),
    Not(Box<QueryNode>),
    Field(FieldPred),
    Text(TextAtom),
}

/// One lexeme: a token plus its byte position in the original query —
/// every parse error reports that position.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lexeme {
    kind: LexemeKind,
    /// Byte offset in the original query — every error reports it.
    pos: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LexemeKind {
    LParen,
    RParen,
    And,
    Or,
    Not,
    Field { name: String, value: String },
    Word(String),
    Phrase(String),
}

/// Tokenize the query into lexemes. Every malformed shape is a typed
/// [`AiError::QuerySyntax`] with the byte position — a typo must never
/// look like "matched nothing".
fn lex(input: &str) -> Result<Vec<Lexeme>, AiError> {
    let bytes = input.as_bytes();
    let mut lexemes = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\n' | b'\r' => {
                i += 1;
            }
            b'(' => {
                lexemes.push(Lexeme {
                    kind: LexemeKind::LParen,
                    pos: i,
                });
                i += 1;
            }
            b')' => {
                lexemes.push(Lexeme {
                    kind: LexemeKind::RParen,
                    pos: i,
                });
                i += 1;
            }
            b'"' => {
                let start = i;
                let Some(close) = input[i + 1..].find('"') else {
                    return Err(AiError::QuerySyntax {
                        message: "unterminated quoted phrase".to_owned(),
                        position: start,
                    });
                };
                let phrase = &input[i + 1..i + 1 + close];
                if phrase.trim().is_empty() {
                    return Err(AiError::QuerySyntax {
                        message: "empty quoted phrase".to_owned(),
                        position: start,
                    });
                }
                lexemes.push(Lexeme {
                    kind: LexemeKind::Phrase(phrase.to_owned()),
                    pos: start,
                });
                i = i + 1 + close + 1;
            }
            _ => {
                let start = i;
                let mut word = String::new();
                let mut field: Option<String> = None;
                while i < bytes.len() {
                    match bytes[i] {
                        b' ' | b'\t' | b'\n' | b'\r' | b'(' | b')' => break,
                        b'"' if field.is_some() => {
                            // A quoted value: `folder:"my docs"` — the
                            // quote opens the value, the closing quote
                            // ends the lexeme. The field name survives
                            // (no take): it still names the lexeme.
                            let field_name = field.clone().expect("guarded non-empty");
                            let Some(close) = input[i + 1..].find('"') else {
                                return Err(AiError::QuerySyntax {
                                    message: format!(
                                        "unterminated quoted value for field '{field_name}'"
                                    ),
                                    position: i,
                                });
                            };
                            let value = &input[i + 1..i + 1 + close];
                            if value.trim().is_empty() {
                                return Err(AiError::QuerySyntax {
                                    message: format!("field '{field_name}' has an empty value"),
                                    position: i,
                                });
                            }
                            word.push_str(value);
                            i += 1 + close + 1;
                            continue;
                        }
                        b'"' => {
                            // A quote outside a field value: error.
                            return Err(AiError::QuerySyntax {
                                message: "unexpected '\"' — quote a whole term instead".to_owned(),
                                position: i,
                            });
                        }
                        b':' if field.is_none() => {
                            field = Some(word.clone());
                            word.clear();
                            i += 1;
                        }
                        _ => {
                            let ch = input[i..].chars().next().expect("non-empty suffix");
                            word.push(ch);
                            i += ch.len_utf8();
                        }
                    }
                }

                let kind = match field {
                    Some(name) => {
                        if !matches!(name.as_str(), "type" | "folder" | "date" | "size" | "tag") {
                            return Err(AiError::QuerySyntax {
                                message: format!(
                                    "unknown field '{name}' (valid: type, folder, date, size, tag)"
                                ),
                                position: start,
                            });
                        }
                        if word.trim().is_empty() {
                            return Err(AiError::QuerySyntax {
                                message: format!("field '{name}' is missing a value"),
                                position: start,
                            });
                        }
                        LexemeKind::Field { name, value: word }
                    }
                    None => match word.as_str() {
                        "AND" => LexemeKind::And,
                        "OR" => LexemeKind::Or,
                        "NOT" => LexemeKind::Not,
                        _ => LexemeKind::Word(word),
                    },
                };
                lexemes.push(Lexeme { kind, pos: start });
            }
        }
    }
    Ok(lexemes)
}

/// Recursive-descent parse over the lexemes. Precedence: NOT > AND > OR.
struct Parser {
    lexemes: Vec<Lexeme>,
    cursor: usize,
}

impl Parser {
    fn parse(&mut self) -> Result<QueryNode, AiError> {
        let node = self.parse_or()?;
        if let Some(lexeme) = self.peek() {
            return Err(unexpected(lexeme));
        }
        Ok(node)
    }

    fn peek(&self) -> Option<&Lexeme> {
        self.lexemes.get(self.cursor)
    }

    fn parse_or(&mut self) -> Result<QueryNode, AiError> {
        let mut branches = vec![self.parse_and()?];
        while matches!(self.peek().map(|l| &l.kind), Some(LexemeKind::Or)) {
            self.cursor += 1;
            branches.push(self.parse_and()?);
        }
        Ok(if branches.len() == 1 {
            branches.pop().expect("one branch")
        } else {
            QueryNode::Or(branches)
        })
    }

    fn parse_and(&mut self) -> Result<QueryNode, AiError> {
        let mut branches = vec![self.parse_not()?];
        loop {
            match self.peek().map(|l| &l.kind) {
                Some(LexemeKind::And) => {
                    self.cursor += 1;
                    branches.push(self.parse_not()?);
                }
                // Implicit AND: the next lexeme can start an atom.
                Some(LexemeKind::LParen)
                | Some(LexemeKind::Not)
                | Some(LexemeKind::Field { .. })
                | Some(LexemeKind::Word(_))
                | Some(LexemeKind::Phrase(_)) => {
                    branches.push(self.parse_not()?);
                }
                _ => break,
            }
        }
        Ok(if branches.len() == 1 {
            branches.pop().expect("one branch")
        } else {
            QueryNode::And(branches)
        })
    }

    fn parse_not(&mut self) -> Result<QueryNode, AiError> {
        if matches!(self.peek().map(|l| &l.kind), Some(LexemeKind::Not)) {
            self.cursor += 1;
            let inner = self.parse_not()?;
            return Ok(QueryNode::Not(Box::new(inner)));
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> Result<QueryNode, AiError> {
        // Own the lexeme: the recursive calls below mutate the cursor,
        // so a borrowed reference cannot survive the match arms.
        let Some(lexeme) = self.peek().cloned() else {
            return Err(AiError::QuerySyntax {
                message: "expected a term, predicate, or '(' — the query ends here".to_owned(),
                position: input_end(&self.lexemes),
            });
        };
        let node = match lexeme.kind {
            LexemeKind::LParen => {
                // The group manages its own cursor (it consumes both
                // parens), so it returns early — no trailing advance.
                self.cursor += 1;
                let inner = self.parse_or()?;
                match self.peek().map(|l| &l.kind) {
                    Some(LexemeKind::RParen) => {
                        self.cursor += 1;
                    }
                    _ => {
                        return Err(AiError::QuerySyntax {
                            message: "unbalanced parenthesis — expected ')'".to_owned(),
                            position: lexeme.pos,
                        })
                    }
                }
                return Ok(inner);
            }
            LexemeKind::RParen => return Err(unexpected(&lexeme)),
            LexemeKind::And | LexemeKind::Or | LexemeKind::Not => return Err(unexpected(&lexeme)),
            LexemeKind::Field { name, value } => {
                let pred =
                    parse_field_pred(&name, &value).map_err(|message| AiError::QuerySyntax {
                        message,
                        position: lexeme.pos,
                    })?;
                QueryNode::Field(pred)
            }
            LexemeKind::Word(term) => QueryNode::Text(TextAtom::Term(term)),
            LexemeKind::Phrase(phrase) => QueryNode::Text(TextAtom::Phrase(phrase)),
        };
        self.cursor += 1;
        Ok(node)
    }
}

fn unexpected(lexeme: &Lexeme) -> AiError {
    let what = match &lexeme.kind {
        LexemeKind::RParen => "')'",
        LexemeKind::And => "'AND'",
        LexemeKind::Or => "'OR'",
        LexemeKind::Not => "'NOT'",
        _ => "term",
    };
    AiError::QuerySyntax {
        message: format!("unexpected {what}"),
        position: lexeme.pos,
    }
}

/// The end of input — where "expected a term" errors point.
fn input_end(lexemes: &[Lexeme]) -> usize {
    lexemes.last().map(|l| l.pos).unwrap_or(0)
}

/// Parse one `field:value` pair into a predicate. Errors are messages —
/// the caller attaches the position.
fn parse_field_pred(name: &str, value: &str) -> Result<FieldPred, String> {
    match name {
        "type" => ContentType::from_key(&value.to_ascii_lowercase())
            .ok_or_else(|| {
                format!(
                    "unknown content type '{value}' (valid: {})",
                    ContentType::keys_help()
                )
            })
            .map(FieldPred::Type),
        "folder" => {
            // Trailing slashes are path noise; the prefix match is on the
            // normalized form (same rule as folder-scope removal, D2.3).
            let prefix = value.trim_end_matches('/').to_owned();
            if prefix.is_empty() {
                return Err("field 'folder' has an empty path".to_owned());
            }
            Ok(FieldPred::Folder(prefix))
        }
        "date" => parse_date_pred(value).map(|(op, unix)| FieldPred::Date { op, unix }),
        "size" => parse_size_pred(value).map(|(op, bytes)| FieldPred::Size { op, bytes }),
        "tag" => {
            let tag = tag_key(value);
            if tag.is_empty() {
                return Err("field 'tag' has an empty name".to_owned());
            }
            Ok(FieldPred::Tag(tag))
        }
        other => Err(format!(
            "unknown field '{other}' (valid: type, folder, date, size, tag)"
        )),
    }
}

/// `date:(>|>=|<|<=)?YYYY-MM-DD`. Bare date = the whole UTC day.
fn parse_date_pred(value: &str) -> Result<(DateOp, i64), String> {
    let (op, rest) = if let Some(rest) = value.strip_prefix(">=") {
        (DateOp::AfterEq, rest)
    } else if let Some(rest) = value.strip_prefix('>') {
        (DateOp::After, rest)
    } else if let Some(rest) = value.strip_prefix("<=") {
        (DateOp::BeforeEq, rest)
    } else if let Some(rest) = value.strip_prefix('<') {
        (DateOp::Before, rest)
    } else {
        (DateOp::On, value)
    };
    let unix = parse_iso_date_utc(rest)
        .ok_or_else(|| format!("invalid date '{rest}' — expected YYYY-MM-DD"))?;
    Ok((op, unix))
}

/// `size:(>|>=|<|<=)?<n>[b|kb|mb|gb]` — bare number is bytes; the unit
/// suffixes are 1024-based (kb = 1024 bytes). Overflow is a typed error.
fn parse_size_pred(value: &str) -> Result<(SizeOp, u64), String> {
    let (op, rest) = if let Some(rest) = value.strip_prefix(">=") {
        (SizeOp::Gte, rest)
    } else if let Some(rest) = value.strip_prefix('>') {
        (SizeOp::Gt, rest)
    } else if let Some(rest) = value.strip_prefix("<=") {
        (SizeOp::Lte, rest)
    } else if let Some(rest) = value.strip_prefix('<') {
        (SizeOp::Lt, rest)
    } else {
        (SizeOp::Eq, value)
    };
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let (digits, unit) = rest.split_at(digits_end);
    if digits.is_empty() {
        return Err(format!(
            "invalid size '{value}' — expected a number (optionally with a b/kb/mb/gb unit)"
        ));
    }
    let count: u64 = digits
        .parse()
        .map_err(|_| format!("size '{digits}' is too large"))?;
    let multiplier: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1024,
        "mb" => 1024 * 1024,
        "gb" => 1024 * 1024 * 1024,
        other => {
            return Err(format!(
                "unknown size unit '{other}' (valid: b, kb, mb, gb)"
            ))
        }
    };
    let bytes = count
        .checked_mul(multiplier)
        .ok_or_else(|| format!("size '{value}' is too large"))?;
    Ok((op, bytes))
}

/// Tag normalization: trimmed, lowercased — the single rule every tag
/// comparison goes through.
pub(crate) fn tag_key(tag: &str) -> String {
    tag.trim().to_lowercase()
}

/// Parse an ISO `YYYY-MM-DD` date to unix seconds (UTC midnight). Pure
/// and dependency-free — proleptic Gregorian via days-from-civil.
/// Moved here (from the D7.2 filter parser) so the grammar and the
/// structured layer share one date parser.
pub fn parse_iso_date_utc(value: &str) -> Option<i64> {
    let mut parts = value.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) {
        return None;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let month_days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day < 1 || day > month_days[(month - 1) as usize] {
        return None;
    }
    // Howard Hinnant's days_from_civil, inline: months 3..14 roll into
    // the previous civil year so leap day is always the era's tail.
    let year_shifted = if month <= 2 { year - 1 } else { year };
    let era = year_shifted.div_euclid(400);
    let year_of_era = year_shifted - era * 400;
    let month_shifted = (month + 9) % 12;
    let day_of_year = (153 * month_shifted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400)
}

/// Parse a structured query string into its tree.
pub fn parse_query(input: &str) -> Result<QueryNode, AiError> {
    if input.trim().is_empty() {
        return Err(AiError::QuerySyntax {
            message: "empty query".to_owned(),
            position: 0,
        });
    }
    let lexemes = lex(input)?;
    let mut parser = Parser { lexemes, cursor: 0 };
    parser.parse()
}

/// The free-text terms in positive (non-`NOT`) position — the only text
/// that scores. Deterministic order: left-to-right through the tree.
pub fn positive_text_terms(node: &QueryNode) -> Vec<TextAtom> {
    let mut terms = Vec::new();
    collect(node, &mut terms);
    terms
}

fn collect(node: &QueryNode, terms: &mut Vec<TextAtom>) {
    match node {
        QueryNode::And(children) | QueryNode::Or(children) => {
            for child in children {
                collect(child, terms);
            }
        }
        QueryNode::Not(_) => {}
        QueryNode::Field(_) => {}
        QueryNode::Text(atom) => terms.push(atom.clone()),
    }
}

/// How one query executed — the honest counters the planner test pins
/// and the shell can show.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryStats {
    /// Docs the predicates selected before any scoring.
    pub candidates: usize,
    /// Docs BM25 actually accumulated score for — bounded by the
    /// candidate set, never the whole corpus when a predicate is
    /// selective. The structural proof of plan-then-score.
    pub scored: usize,
    /// Docs excluded only because a positive `date:` predicate could
    /// not verify their date (none was recorded at index time).
    pub unknown_date_excluded: u64,
}

/// The derived metadata indexes predicates resolve against: inverted
/// maps for the exact-match fields (`type:`, `tag:`). Folder, date, and
/// size predicates evaluate over the per-doc metadata rows in one pass
/// — an index probe before scoring, never a post-filter of scored hits.
#[derive(Debug, Default, Clone)]
pub(crate) struct MetaIndex {
    by_type: HashMap<ContentType, BTreeSet<String>>,
    by_tag: HashMap<String, BTreeSet<String>>,
}

impl MetaIndex {
    /// Rebuild from the canonical meta map — the boot/restore path
    /// ([`SearchService::from_loaded`]).
    pub(crate) fn build(meta: &HashMap<String, crate::capability::DocMeta>) -> Self {
        let mut index = Self::default();
        for (doc_id, doc_meta) in meta {
            index.insert(doc_id, doc_meta);
        }
        index
    }

    /// Index one document's metadata. The type side derives from the
    /// doc id (the same pure classifier every result shows), so it can
    /// never disagree with a hit's displayed content type.
    pub(crate) fn insert(&mut self, doc_id: &str, meta: &crate::capability::DocMeta) {
        self.by_type
            .entry(content_type(doc_id))
            .or_default()
            .insert(doc_id.to_owned());
        for tag in &meta.tags {
            self.by_tag
                .entry(tag_key(tag))
                .or_default()
                .insert(doc_id.to_owned());
        }
    }

    /// Drop a document from every derived map.
    pub(crate) fn remove(&mut self, doc_id: &str) {
        let kind = content_type(doc_id);
        if let Some(set) = self.by_type.get_mut(&kind) {
            set.remove(doc_id);
            if set.is_empty() {
                self.by_type.remove(&kind);
            }
        }
        self.by_tag.retain(|_, docs| {
            docs.remove(doc_id);
            !docs.is_empty()
        });
    }

    /// Resolve the query tree to candidate doc ids. `meta` is the
    /// canonical per-doc metadata the range fields (folder, date, size)
    /// evaluate against; `index` resolves text atoms through the
    /// postings (a `NOT`-wrapped term excludes exactly its matches).
    pub(crate) fn resolve(
        &self,
        node: &QueryNode,
        meta: &HashMap<String, crate::capability::DocMeta>,
        index: &crate::bm25::Bm25Index,
        stats: &mut QueryStats,
    ) -> BTreeSet<String> {
        match node {
            QueryNode::And(children) => {
                let mut result: Option<BTreeSet<String>> = None;
                for child in children {
                    let set = self.resolve(child, meta, index, stats);
                    result = Some(match result {
                        Some(acc) => acc.intersection(&set).cloned().collect(),
                        None => set,
                    });
                    if result.as_ref().is_some_and(|acc| acc.is_empty()) {
                        return BTreeSet::new();
                    }
                }
                result.unwrap_or_default()
            }
            QueryNode::Or(children) => {
                let mut acc = BTreeSet::new();
                for child in children {
                    acc.extend(self.resolve(child, meta, index, stats).into_iter());
                }
                acc
            }
            QueryNode::Not(inner) => {
                let excluded = self.resolve(inner, meta, index, stats);
                // Complement over the whole indexed corpus. NOT is not
                // counted toward unknown-date exclusions: it states what
                // to remove, not what to verify.
                meta.keys()
                    .filter(|id| !excluded.contains(*id))
                    .cloned()
                    .collect()
            }
            QueryNode::Field(pred) => self.resolve_field(pred, meta, stats),
            // A text atom selects the docs that match any of its terms
            // (via the postings) — so a text-only query's candidate set
            // is exactly its scored set, and NOT text excludes rightly.
            QueryNode::Text(atom) => {
                let text = match atom {
                    TextAtom::Term(term) => term.as_str(),
                    TextAtom::Phrase(phrase) => phrase.as_str(),
                };
                index.docs_with_any_term(text)
            }
        }
    }

    fn resolve_field(
        &self,
        pred: &FieldPred,
        meta: &HashMap<String, crate::capability::DocMeta>,
        stats: &mut QueryStats,
    ) -> BTreeSet<String> {
        match pred {
            FieldPred::Type(kind) => self.by_type.get(kind).cloned().unwrap_or_default(),
            FieldPred::Tag(tag) => self.by_tag.get(&tag_key(tag)).cloned().unwrap_or_default(),
            FieldPred::Folder(prefix) => meta
                .keys()
                .filter(|id| folder_matches(id, prefix))
                .cloned()
                .collect(),
            FieldPred::Date { op, unix } => {
                let mut selected = BTreeSet::new();
                for (id, doc_meta) in meta {
                    let Some(modified) = doc_meta.modified else {
                        // No recorded date: cannot verify membership —
                        // excluded and counted, never silent.
                        stats.unknown_date_excluded += 1;
                        continue;
                    };
                    if date_matches(modified, *op, *unix) {
                        selected.insert(id.clone());
                    }
                }
                selected
            }
            FieldPred::Size { op, bytes } => meta
                .iter()
                .filter(|(_, doc_meta)| {
                    doc_meta
                        .size_bytes
                        .is_some_and(|size| size_matches(size, *op, *bytes))
                })
                .map(|(id, _)| id.clone())
                .collect(),
        }
    }
}

/// Folder membership: the doc id is the folder itself or lives under it
/// (`folder/…`) — the same boundary as folder-scope removal (D2.3).
fn folder_matches(doc_id: &str, folder: &str) -> bool {
    doc_id == folder || doc_id.starts_with(&format!("{folder}/"))
}

fn date_matches(modified: i64, op: DateOp, unix: i64) -> bool {
    match op {
        DateOp::On => modified >= unix && modified < unix + 86_400,
        DateOp::After => modified > unix,
        DateOp::AfterEq => modified >= unix,
        DateOp::Before => modified < unix,
        DateOp::BeforeEq => modified <= unix,
    }
}

fn size_matches(size: u64, op: SizeOp, bytes: u64) -> bool {
    match op {
        SizeOp::Eq => size == bytes,
        SizeOp::Gt => size > bytes,
        SizeOp::Gte => size >= bytes,
        SizeOp::Lt => size < bytes,
        SizeOp::Lte => size <= bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Result<QueryNode, AiError> {
        parse_query(input)
    }

    fn syntax_err(input: &str) -> String {
        match parse(input) {
            Err(AiError::QuerySyntax { message, position }) => {
                assert!(
                    input.len() >= position,
                    "position {position} outside input of len {}",
                    input.len()
                );
                message
            }
            other => panic!("expected QuerySyntax for `{input}`, got {other:?}"),
        }
    }

    fn term(s: &str) -> QueryNode {
        QueryNode::Text(TextAtom::Term(s.to_owned()))
    }

    // ---- grammar: every operator ----

    #[test]
    fn bare_term_and_implicit_and() {
        assert_eq!(parse("invoice"), Ok(term("invoice")));
        assert_eq!(
            parse("invoice total"),
            Ok(QueryNode::And(vec![term("invoice"), term("total")]))
        );
    }

    #[test]
    fn explicit_and_or_not_and_precedence() {
        // AND binds tighter than OR: a AND b OR c == (a AND b) OR c.
        assert_eq!(
            parse("a AND b OR c"),
            Ok(QueryNode::Or(vec![
                QueryNode::And(vec![term("a"), term("b")]),
                term("c")
            ]))
        );
        // NOT binds tightest.
        assert_eq!(
            parse("a NOT b"),
            Ok(QueryNode::And(vec![
                term("a"),
                QueryNode::Not(Box::new(term("b")))
            ]))
        );
        assert_eq!(
            parse("NOT a OR b"),
            Ok(QueryNode::Or(vec![
                QueryNode::Not(Box::new(term("a"))),
                term("b")
            ]))
        );
    }

    #[test]
    fn parentheses_group() {
        assert_eq!(
            parse("(a OR b) AND c"),
            Ok(QueryNode::And(vec![
                QueryNode::Or(vec![term("a"), term("b")]),
                term("c")
            ]))
        );
        assert_eq!(
            parse("a AND (b OR c)"),
            Ok(QueryNode::And(vec![
                term("a"),
                QueryNode::Or(vec![term("b"), term("c")])
            ]))
        );
    }

    #[test]
    fn every_field_predicate_parses() {
        assert_eq!(
            parse("type:document"),
            Ok(QueryNode::Field(FieldPred::Type(ContentType::Document)))
        );
        assert_eq!(
            parse("type:NOTE"),
            Ok(QueryNode::Field(FieldPred::Type(ContentType::Note)))
        );
        assert_eq!(
            parse("type:knowledge"),
            Ok(QueryNode::Field(FieldPred::Type(ContentType::Knowledge)))
        );
        assert_eq!(
            parse("folder:~/scans"),
            Ok(QueryNode::Field(FieldPred::Folder("~/scans".to_owned())))
        );
        assert_eq!(
            parse("date:2024-05-01"),
            Ok(QueryNode::Field(FieldPred::Date {
                op: DateOp::On,
                unix: parse_iso_date_utc("2024-05-01").unwrap()
            }))
        );
        assert_eq!(
            parse("date:>2024-05-01"),
            Ok(QueryNode::Field(FieldPred::Date {
                op: DateOp::After,
                unix: parse_iso_date_utc("2024-05-01").unwrap()
            }))
        );
        assert_eq!(
            parse("size:>10mb"),
            Ok(QueryNode::Field(FieldPred::Size {
                op: SizeOp::Gt,
                bytes: 10 * 1024 * 1024
            }))
        );
        assert_eq!(
            parse("size:512b"),
            Ok(QueryNode::Field(FieldPred::Size {
                op: SizeOp::Eq,
                bytes: 512
            }))
        );
        assert_eq!(
            parse("tag:receipt"),
            Ok(QueryNode::Field(FieldPred::Tag("receipt".to_owned())))
        );
        // Quoted folder values (paths with spaces).
        assert_eq!(
            parse("folder:\"my docs\""),
            Ok(QueryNode::Field(FieldPred::Folder("my docs".to_owned())))
        );
    }

    #[test]
    fn lowercase_operators_are_terms_not_operators() {
        // "and" lowercase is a search term — only uppercase combines.
        assert_eq!(
            parse("rock and roll"),
            Ok(QueryNode::And(vec![
                term("rock"),
                term("and"),
                term("roll")
            ]))
        );
    }

    #[test]
    fn combinations_parse() {
        assert_eq!(
            parse("type:document (folder:~/scans OR tag:receipt) NOT draft"),
            Ok(QueryNode::And(vec![
                QueryNode::Field(FieldPred::Type(ContentType::Document)),
                QueryNode::Or(vec![
                    QueryNode::Field(FieldPred::Folder("~/scans".to_owned())),
                    QueryNode::Field(FieldPred::Tag("receipt".to_owned()))
                ]),
                QueryNode::Not(Box::new(term("draft"))),
            ]))
        );
    }

    // ---- grammar: malformed queries are typed errors ----

    #[test]
    fn malformed_queries_are_typed_errors() {
        // Unknown field — the classic silent-empty trap.
        assert!(syntax_err("foo:bar").contains("unknown field 'foo'"));
        // Empty predicate value.
        assert!(syntax_err("type:").contains("missing a value"));
        assert!(syntax_err("tag:").contains("missing a value"));
        // Unknown content type.
        assert!(syntax_err("type:pdfx").contains("unknown content type"));
        // Bad dates.
        assert!(syntax_err("date:2024-13-01").contains("invalid date"));
        assert!(syntax_err("date:>=may").contains("invalid date"));
        // Bad sizes.
        assert!(syntax_err("size:>10zb").contains("unknown size unit"));
        assert!(syntax_err("size:kb").contains("expected a number"));
        assert!(syntax_err("size:>").contains("expected a number"));
        // Operator misuse.
        assert!(syntax_err("a AND").contains("ends here"));
        assert!(syntax_err("AND a").contains("unexpected 'AND'"));
        assert!(syntax_err("a OR OR b").contains("unexpected 'OR'"));
        assert!(syntax_err("NOT").contains("ends here"));
        // Parens.
        assert!(syntax_err("(a OR b").contains("unbalanced"));
        assert!(syntax_err("a OR b)").contains("unexpected ')'"));
        // Phrases.
        assert!(syntax_err("\"unterminated").contains("unterminated"));
        assert!(syntax_err("\"\"").contains("empty quoted phrase"));
        // Empty input.
        assert!(syntax_err("   ").contains("empty query"));
        // NOT with no operand.
        assert!(syntax_err("a NOT").contains("ends here"));
    }

    #[test]
    fn errors_carry_positions() {
        match parse("invoice foo:bar") {
            Err(AiError::QuerySyntax { position, .. }) => assert_eq!(position, 8),
            other => panic!("expected QuerySyntax, got {other:?}"),
        }
    }

    // ---- planner helpers ----

    #[test]
    fn positive_terms_skip_not_branches() {
        let node = parse("invoice NOT paid OR (draft tag:x)").expect("parse");
        let terms = positive_text_terms(&node);
        assert!(terms.contains(&TextAtom::Term("invoice".to_owned())));
        assert!(terms.contains(&TextAtom::Term("draft".to_owned())));
        assert!(!terms
            .iter()
            .any(|t| t == &TextAtom::Term("paid".to_owned())));
    }
}
