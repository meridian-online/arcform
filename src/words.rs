//! What each SQL operation and explorer-facing operator arc holds is called:
//! its title, the one sentence saying what an analyst gets from it, its
//! [`OperationKind`], and the words other tools use for it; and the [`Stage`]
//! of the analyst's work each operation or operator belongs to.
//!
//! `src/operations.json` holds the SQL-operation extract published by
//! Meridian's operation catalogue together with arc's own `kind: "operator"`
//! entries for explorer-facing operators. arc embeds that file so a build
//! answers with no network and no catalogue checkout, and [`landscape_commit`]
//! names the catalogue commit the SQL extract was taken from. When refreshing
//! the SQL extract from a newer catalogue export, keep the `kind: "operator"`
//! entries and run the tests: they hold every SQL operation and every
//! explorer-facing operator arc holds to exactly one entry of its kind, and
//! keep internal operators out of the default catalogue.
//!
//! The stage is arc's own, not the catalogue's: each SQL operation declares it
//! in arc's operation catalogue and each operator declares it in `DESCRIBED`
//! (`src/operator.rs`), so neither can be added without one.
//!
//! An alias is for finding an operation or operator only. Each is still
//! recorded, described and looked up by its exact long name, and no alias is
//! ever written into a Protocol.
//!
//! The module also holds the one matcher that finds an operation or operator
//! from a text: [`rank`] places a query against one candidate in six tiers, and
//! [`search`] lists every catalogue entry a query finds, best first. The
//! palette and an agent searching arc read the same answer.
//!
//! This module is published, and compiled with no feature, so a sibling tool
//! linking arc with `default-features = false` reads the same words arc does.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

/// Another tool's word for an operation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Alias {
    /// The word, spelled as the tool spells it.
    pub word: String,
    /// The tool or the spec that uses the word, when the catalogue may name it;
    /// `None` for a word whose tool goes unnamed.
    #[serde(default)]
    pub source: Option<String>,
}

/// Whether an entry in the unified catalogue is a SQL operation or a packaged
/// operator (`op:` step).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OperationKind {
    /// A SQL catalogue operation (`sql:` step).
    #[default]
    Operation,
    /// A packaged operator (`op:` step).
    Operator,
}

impl OperationKind {
    /// The kind's name as JSON descriptions carry it: `operation` or `operator`.
    pub fn name(self) -> &'static str {
        match self {
            OperationKind::Operation => "operation",
            OperationKind::Operator => "operator",
        }
    }
}

/// What one operation or explorer-facing operator is called.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OperationWords {
    /// The operation's identity, as `arc operation list` prints it.
    pub long_name: String,
    /// Whether this entry is a SQL operation or a packaged operator.
    #[serde(default)]
    pub kind: OperationKind,
    /// The name an analyst reads, such as "Fill in missing values".
    pub title: String,
    /// One sentence saying what the operation gives the analyst.
    pub sentence: String,
    /// The words other tools use for the operation, sorted case-folded.
    pub aliases: Vec<Alias>,
}

/// A stage of the analyst's work, which a tool can group operations by.
///
/// The four run in this order: data is connected to where it lives, a table is
/// shaped, tables are related to one another, and the result is taken out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    /// Reading data in from where it lives.
    Connect,
    /// Shaping one table: its rows, its columns and their values.
    Shape,
    /// Relating tables to one another.
    Model,
    /// Taking the result out.
    Publish,
}

impl Stage {
    /// The stage's name as a description carries it, in lower case:
    /// `connect`, `shape`, `model` or `publish`.
    pub fn name(self) -> &'static str {
        match self {
            Stage::Connect => "connect",
            Stage::Shape => "shape",
            Stage::Model => "model",
            Stage::Publish => "publish",
        }
    }
}

/// The stage of the operation or operator called `long_name`, or `None` when
/// arc holds neither by that name. The match is exact, as [`of`]'s is.
pub fn stage(long_name: &str) -> Option<Stage> {
    crate::record::operation(long_name)
        .map(|op| op.stage)
        .or_else(|| crate::operator::stage(long_name))
}

/// The embedded file, as the catalogue writes it.
#[derive(Deserialize)]
struct Extract {
    version: u32,
    landscape_commit: String,
    operations: Vec<OperationWords>,
}

/// The one format of the extract this build reads.
const VERSION: u32 = 1;

static EXTRACT: LazyLock<Extract> = LazyLock::new(|| {
    let extract: Extract = serde_json::from_str(include_str!("operations.json"))
        .expect("the embedded operations.json parses");
    assert_eq!(
        extract.version, VERSION,
        "the embedded operations.json is format {}, and this build reads format {VERSION}",
        extract.version
    );
    extract
});

/// Every SQL operation's and explorer-facing operator's words, in the
/// embedded catalogue's order.
pub fn operations() -> &'static [OperationWords] {
    &EXTRACT.operations
}

/// The words of the SQL operation or explorer-facing operator called
/// `long_name`, or `None` when the embedded catalogue holds no entry by that
/// name (including internal operators). The match is exact, as a long name's
/// is everywhere in arc.
pub fn of(long_name: &str) -> Option<&'static OperationWords> {
    operations().iter().find(|op| op.long_name == long_name)
}

/// The catalogue commit the embedded SQL-operation words were taken from.
pub fn landscape_commit() -> &'static str {
    &EXTRACT.landscape_commit
}

impl OperationWords {
    /// The words as a description carries them: `title`, `sentence` and
    /// `aliases`, each alias's `source` only where it has one.
    pub(crate) fn fields(&self) -> [(&'static str, serde_json::Value); 3] {
        let aliases = self
            .aliases
            .iter()
            .map(|alias| match &alias.source {
                Some(source) => serde_json::json!({ "word": alias.word, "source": source }),
                None => serde_json::json!({ "word": alias.word }),
            })
            .collect::<Vec<_>>();
        [
            ("title", self.title.clone().into()),
            ("sentence", self.sentence.clone().into()),
            ("aliases", aliases.into()),
        ]
    }
}

/// What a query matched on an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Matched {
    /// The operation's title, such as "Fill in missing values".
    Title,
    /// The operation's long name, such as `fill-nulls`.
    LongName,
    /// Another tool's word for the operation, with the tool or spec that uses
    /// it where the catalogue may name it.
    Alias {
        word: String,
        source: Option<String>,
    },
    /// The operation's one sentence.
    Sentence,
}

/// How well a query matched an operation.
///
/// The tiers, highest first:
///
/// 1. the whole title or long name;
/// 2. the start of the title or long name, or of any word in either, a long
///    name's words being split at its hyphens or underscores;
/// 3. a whole alias;
/// 4. the start of any word inside an alias;
/// 5. a fuzzy subsequence of the title or long name;
/// 6. a piece of the sentence.
///
/// At each degree of match the operation's own names rank above another tool's
/// word, and an alias never matches fuzzily.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rank {
    /// The tier, 1 being the highest.
    pub tier: u8,
    /// How well the query matched within its tier: higher is better. Scores
    /// compare only within one tier.
    pub score: i32,
    /// What the query matched.
    pub matched: Matched,
}

/// What [`rank`] matches a query against. A verb that is not an operation has
/// no title, no aliases and, in place of a sentence, its help text.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    pub title: Option<&'a str>,
    pub long_name: &'a str,
    pub aliases: &'a [Alias],
    pub sentence: &'a str,
}

impl<'a> From<&'a OperationWords> for Candidate<'a> {
    fn from(words: &'a OperationWords) -> Self {
        Candidate {
            title: Some(&words.title),
            long_name: &words.long_name,
            aliases: &words.aliases,
            sentence: &words.sentence,
        }
    }
}

/// An operation or explorer-facing operator a query found, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub long_name: &'static str,
    pub kind: OperationKind,
    pub title: &'static str,
    /// The operation's one sentence, which [`Hit::detail`] reads for a title or
    /// sentence match.
    pub sentence: &'static str,
    pub rank: Rank,
}

impl Hit {
    /// How the hit matched, as a palette words it beside the title: the
    /// sentence for a title or sentence match, the long name for a long-name
    /// match, `<word> in <source>` for an alias whose tool is named, and
    /// `also known as “<word>”` for one whose tool is not.
    pub fn detail(&self) -> String {
        match &self.rank.matched {
            Matched::Title | Matched::Sentence => self.sentence.to_string(),
            Matched::LongName => self.long_name.to_string(),
            Matched::Alias {
                word,
                source: Some(source),
            } => format!("{word} in {source}"),
            Matched::Alias { word, source: None } => {
                format!("also known as \u{201c}{word}\u{201d}")
            }
        }
    }

    /// The hit as `arc operation search --json` and `arc mcp`'s
    /// `operation_search` give it: `long_name`, `kind` (`operation` or
    /// `operator`), `title`, `tier` and `matched` (`title`, `long_name`,
    /// `alias` or `sentence`), and for an alias its `word`, with `source` only
    /// where the alias has one.
    pub fn to_json(&self) -> serde_json::Value {
        let matched = match &self.rank.matched {
            Matched::Title => "title",
            Matched::LongName => "long_name",
            Matched::Alias { .. } => "alias",
            Matched::Sentence => "sentence",
        };
        let mut hit = serde_json::json!({
            "long_name": self.long_name,
            "kind": self.kind.name(),
            "title": self.title,
            "tier": self.rank.tier,
            "matched": matched,
        });
        if let Matched::Alias { word, source } = &self.rank.matched {
            hit["word"] = word.as_str().into();
            if let Some(source) = source {
                hit["source"] = source.as_str().into();
            }
        }
        hit
    }
}

/// A query or a name as the matcher compares it: trimmed, case-folded, with a
/// typographic apostrophe read as a straight one and each run of whitespace
/// read as one space.
pub fn normalise(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .replace('\u{2019}', "'")
}

/// How well `query` matches `candidate`, or `None` when it does not match.
/// When several of the candidate's names match, the best tier wins, then the
/// best score; between equals the title wins in tiers 1 and 2, and the long
/// name in tier 5, where a query is an abbreviation of the working vocabulary.
pub fn rank(query: &str, candidate: &Candidate) -> Option<Rank> {
    let query = normalise(query);
    if query.is_empty() {
        return None;
    }
    let title = candidate.title.map(normalise);
    let long_name = normalise(candidate.long_name);
    // The long name read as words, so "fill nulls" is the whole of fill-nulls
    // and "parquet export" is the whole of parquet_export.
    let long_words = long_name.replace(['-', '_'], " ");
    // The operation's own names, the title first so it wins a tie.
    let names: Vec<(&str, Matched)> = title
        .iter()
        .map(|t| (t.as_str(), Matched::Title))
        .chain([
            (long_name.as_str(), Matched::LongName),
            (long_words.as_str(), Matched::LongName),
        ])
        .collect();

    // Tier 1: a whole name.
    if let Some((_, matched)) = names.iter().find(|(name, _)| *name == query) {
        return Some(Rank {
            tier: 1,
            score: 0,
            matched: matched.clone(),
        });
    }

    // Tier 2: the start of a name, or of a word in it.
    if let Some((score, matched)) = best(
        names
            .iter()
            .filter_map(|(name, matched)| word_prefix(&query, name).map(|s| (s, matched.clone()))),
    ) {
        return Some(Rank {
            tier: 2,
            score,
            matched,
        });
    }

    let aliases: Vec<(String, &Alias)> = candidate
        .aliases
        .iter()
        .map(|alias| (normalise(&alias.word), alias))
        .collect();
    let as_matched = |alias: &Alias| Matched::Alias {
        word: alias.word.clone(),
        source: alias.source.clone(),
    };

    // Tier 3: a whole alias.
    if let Some((_, alias)) = aliases.iter().find(|(word, _)| *word == query) {
        return Some(Rank {
            tier: 3,
            score: 0,
            matched: as_matched(alias),
        });
    }

    // Tier 4: the start of a word inside an alias. A shorter alias is a closer
    // match, so it scores higher.
    if let Some((score, matched)) = best(aliases.iter().filter_map(|(word, alias)| {
        word_prefix(&query, word).map(|s| (s - word.chars().count() as i32, as_matched(alias)))
    })) {
        return Some(Rank {
            tier: 4,
            score,
            matched,
        });
    }

    // Tier 5: a fuzzy subsequence of a name, the long name first so it wins a
    // tie. The query's spaces are not matched.
    let squeezed: Vec<char> = query.chars().filter(|c| !c.is_whitespace()).collect();
    if let Some((score, matched)) =
        best(names.iter().rev().filter_map(|(name, matched)| {
            subsequence(&squeezed, name).map(|s| (s, matched.clone()))
        }))
    {
        return Some(Rank {
            tier: 5,
            score,
            matched,
        });
    }

    // Tier 6: a piece of the sentence. An earlier piece scores higher.
    // Count characters, not bytes, as `word_prefix` does.
    let sentence = normalise(candidate.sentence);
    sentence.find(&query).map(|at| Rank {
        tier: 6,
        score: -(sentence[..at].chars().count() as i32),
        matched: Matched::Sentence,
    })
}

/// Every operation `query` matches, best first: by tier, then score, then long
/// name. Each operation is listed once, at its best match.
pub fn search(query: &str) -> Vec<Hit> {
    search_in(query, operations())
        .into_iter()
        .map(|(words, rank)| Hit {
            long_name: &words.long_name,
            kind: words.kind,
            title: &words.title,
            sentence: &words.sentence,
            rank,
        })
        .collect()
}

/// [`search`]'s hits as a JSON array of [`Hit::to_json`], best first: the one
/// answer `arc operation search --json` and `arc mcp`'s `operation_search` give.
pub fn search_json(query: &str) -> serde_json::Value {
    search(query).iter().map(Hit::to_json).collect()
}

/// [`search`] over any list of operations' words.
fn search_in<'a>(query: &str, all: &'a [OperationWords]) -> Vec<(&'a OperationWords, Rank)> {
    let mut hits: Vec<_> = all
        .iter()
        .filter_map(|words| rank(query, &words.into()).map(|rank| (words, rank)))
        .collect();
    hits.sort_by(|(a, ra), (b, rb)| {
        ra.tier
            .cmp(&rb.tier)
            .then(rb.score.cmp(&ra.score))
            .then(a.long_name.cmp(&b.long_name))
    });
    hits
}

/// The match with the highest score, the first among equals.
fn best(matches: impl Iterator<Item = (i32, Matched)>) -> Option<(i32, Matched)> {
    matches.fold(None, |kept, (score, matched)| match kept {
        Some((top, _)) if top >= score => kept,
        _ => Some((score, matched)),
    })
}

/// Where `query` starts `text` or a word of it, as a score: 0 at the start of
/// the text, lower for each character further in. The text's start matches
/// whatever its first character, so "@order" starts "@ORDER_BY". Further in, a
/// word is a letter or digit that follows a character that is neither a
/// letter, a digit nor an apostrophe, so "kee" starts "Keep Only" but "eek"
/// does not start "Peek".
fn word_prefix(query: &str, text: &str) -> Option<i32> {
    let mut previous: Option<char> = None;
    for (at, c) in text.char_indices() {
        let starts_word = match previous {
            None => true,
            Some(p) => c.is_alphanumeric() && !(p.is_alphanumeric() || p == '\''),
        };
        if starts_word && text[at..].starts_with(query) {
            return Some(-(text[..at].chars().count() as i32));
        }
        previous = Some(c);
    }
    None
}

/// How well `query`'s characters appear in order in `text`, or `None` when
/// they do not. Each matched character scores one, more when it starts a word
/// or follows the previous match directly; the best placement is kept.
fn subsequence(query: &[char], text: &str) -> Option<i32> {
    const WORD_START: i32 = 4;
    const RUN: i32 = 5;
    let text: Vec<char> = text.chars().collect();
    if query.is_empty() || query.len() > text.len() {
        return None;
    }
    // best[j]: the best score with the query so far matched and its last
    // character placed at text[j].
    let mut best: Vec<Option<i32>> = vec![None; text.len()];
    for (i, q) in query.iter().enumerate() {
        let mut next = vec![None; text.len()];
        // The best score of any placement ending before j, for a gap.
        let mut before: Option<i32> = None;
        for j in 0..text.len() {
            if text[j] == *q {
                let start = j == 0 || !text[j - 1].is_alphanumeric();
                let gain = 1 + if start { WORD_START } else { 0 };
                let placed = if i == 0 {
                    Some(gain)
                } else {
                    let run = (j > 0)
                        .then(|| best[j - 1])
                        .flatten()
                        .map(|s| s + gain + RUN);
                    let gap = before.map(|s| s + gain);
                    run.max(gap)
                };
                next[j] = placed;
            }
            if i > 0 {
                before = before.max(best[j]);
            }
        }
        best = next;
    }
    best.into_iter().flatten().max()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The embedded file parses, and the catalogue and arc agree on which
    /// operations and explorer-facing operators exist: every SQL operation and
    /// every explorer-facing operator has one entry of its kind, internal
    /// operators stay out of the default catalogue, and no entry names anything
    /// else.
    #[test]
    fn every_catalogue_operation_has_words_and_every_entry_an_operation() {
        let held_ops = crate::record::operations();
        let held_operators = crate::operator::explorer_facing_names();
        for op in held_ops {
            let entry = of(op.long_name)
                .unwrap_or_else(|| panic!("operations.json has no entry for {}", op.long_name));
            assert_eq!(entry.kind, OperationKind::Operation, "{}", op.long_name);
        }
        for op in &held_operators {
            let entry =
                of(op).unwrap_or_else(|| panic!("operations.json has no entry for operator {op}"));
            assert_eq!(entry.kind, OperationKind::Operator, "{op}");
        }
        let mut seen = std::collections::BTreeSet::new();
        for words in operations() {
            assert!(
                seen.insert(words.long_name.as_str()),
                "operations.json duplicates {}",
                words.long_name
            );
            match words.kind {
                OperationKind::Operation => {
                    assert!(
                        crate::record::operation(&words.long_name).is_some(),
                        "operations.json describes operation {}, which arc does not hold",
                        words.long_name
                    );
                }
                OperationKind::Operator => {
                    assert!(
                        crate::operator::explorer_facing(&words.long_name),
                        "operations.json describes operator {}, which is not explorer-facing",
                        words.long_name
                    );
                }
            }
        }
        assert_eq!(operations().len(), held_ops.len() + held_operators.len());
    }

    #[test]
    fn each_operation_has_a_title_a_sentence_and_distinct_aliases() {
        for words in operations() {
            assert!(
                !words.title.trim().is_empty(),
                "{} has no title",
                words.long_name
            );
            assert!(
                words.sentence.ends_with('.'),
                "{}'s sentence does not end with a full stop",
                words.long_name
            );
            let mut folded: Vec<String> = words
                .aliases
                .iter()
                .map(|a| a.word.to_lowercase())
                .collect();
            let count = folded.len();
            folded.sort();
            folded.dedup();
            assert_eq!(folded.len(), count, "{} repeats an alias", words.long_name);
        }
    }

    #[test]
    fn the_extract_names_the_catalogue_commit_it_came_from() {
        let commit = landscape_commit();
        assert!(
            commit.len() >= 7 && commit.chars().all(|c| c.is_ascii_hexdigit()),
            "landscape_commit {commit:?} is not a commit id"
        );
    }

    #[test]
    fn an_alias_keeps_its_source_only_where_it_has_one() {
        let fill = of("fill-nulls").expect("fill-nulls has words");
        assert_eq!(fill.title, "Fill in missing values");
        assert!(fill.aliases.contains(&Alias {
            word: "fill_null".to_string(),
            source: Some("Polars".to_string()),
        }));
        let filter = of("filter-rows").expect("filter-rows has words");
        assert!(filter.aliases.iter().any(|a| a.source.is_none()));
    }

    #[test]
    fn a_long_name_is_matched_exactly() {
        assert!(of("Fill-Nulls").is_none());
        assert!(of("fill").is_none());
        assert!(stage("Fill-Nulls").is_none());
        assert!(stage("fill").is_none());
    }

    /// Reading a file connects to data, joining, combining, comparing,
    /// grouping, merging and survivorship operations relate tables (`model`),
    /// writing a file publishes, and every other operation shapes one.
    #[test]
    fn each_operation_declares_its_stage() {
        for op in crate::record::operations() {
            let expected = match op.long_name {
                "read-file" | "read-delimited" | "read-columnar" | "read-elements"
                | "read-yaml" | "read-log" | "read-ods" | "read-google-sheet" | "read-xml"
                | "read-html-table" | "read-table" | "query-in-database" | "list-files"
                | "generate-rows" => Stage::Connect,
                "write-file" | "write-delimited" | "write-json" | "write-columnar"
                | "write-xlsx" | "write-xml" | "write-html-table" | "write-feed" | "write-map" => {
                    Stage::Publish
                }
                "join-tables"
                | "append-rows"
                | "join-positional"
                | "set-operation"
                | "compare-tables"
                | "join-range"
                | "join-fuzzy"
                | "group-matches"
                | "merge-tables"
                | "pick-survivor"
                | "find-similar"
                | "find-outliers"
                | "find-itemsets"
                | "evaluate-model"
                | "build-features"
                | "walk-graph"
                | "fit-regression"
                | "classify-neighbours"
                | "resample-series"
                | "tokenise-text"
                | "train-linear-model"
                | "apply-model"
                | "calibrate-confidence"
                | "cluster-rows"
                | "test-means"
                | "test-groups"
                | "test-counts"
                | "simulate-rows"
                | "fit-survival"
                | "evaluate-distribution"
                | "estimate-density"
                | "embed-text"
                | "train-text-classifier"
                | "classify-text"
                | "search-text"
                | "make-geometry"
                | "measure-geometry"
                | "buffer-geometry"
                | "transform-geometry"
                | "overlay-geometry"
                | "test-geometry-relation"
                | "geocode-address"
                | "grid-cell"
                | "route-network"
                | "join-spatial" => Stage::Model,
                _ => Stage::Shape,
            };
            assert_eq!(stage(op.long_name), Some(expected), "{}", op.long_name);
        }
    }

    #[test]
    fn a_stage_is_named_in_lower_case() {
        let names: Vec<&str> = [Stage::Connect, Stage::Shape, Stage::Model, Stage::Publish]
            .into_iter()
            .map(Stage::name)
            .collect();
        assert_eq!(names, ["connect", "shape", "model", "publish"]);
    }

    #[test]
    fn operation_kind_defaults_to_operation_and_serialises_in_lower_case() {
        assert_eq!(OperationKind::default(), OperationKind::Operation);
        assert_eq!(OperationKind::Operation.name(), "operation");
        assert_eq!(OperationKind::Operator.name(), "operator");
        assert_eq!(
            serde_json::to_value(OperationKind::Operation).unwrap(),
            serde_json::json!("operation")
        );
        assert_eq!(
            serde_json::to_value(OperationKind::Operator).unwrap(),
            serde_json::json!("operator")
        );
        let omitted: OperationWords = serde_json::from_value(serde_json::json!({
            "long_name": "filter-rows",
            "title": "Filter rows",
            "sentence": "Keep matching rows.",
            "aliases": []
        }))
        .unwrap();
        assert_eq!(omitted.kind, OperationKind::Operation);
        let explicit: OperationWords = serde_json::from_value(serde_json::json!({
            "long_name": "parquet_export",
            "kind": "operator",
            "title": "Export to Parquet",
            "sentence": "Write a Parquet file.",
            "aliases": []
        }))
        .unwrap();
        assert_eq!(explicit.kind, OperationKind::Operator);
    }

    fn words(long_name: &str) -> &'static OperationWords {
        of(long_name).unwrap_or_else(|| panic!("{long_name} has words"))
    }

    fn ranked(query: &str, long_name: &str) -> Option<Rank> {
        rank(query, &words(long_name).into())
    }

    fn alias(word: &str) -> Matched {
        Matched::Alias {
            word: word.to_string(),
            source: None,
        }
    }

    /// One row per tier, each with what the query matched. Where an operation's
    /// own name and an alias both match, the better tier wins.
    #[test]
    fn ranks_follow_the_six_tiers() {
        let rows = [
            ("Fill in missing values", "fill-nulls", 1, Matched::Title),
            ("fill-nulls", "fill-nulls", 1, Matched::LongName),
            ("fill nulls", "fill-nulls", 1, Matched::LongName),
            ("derive", "derive-column", 2, Matched::LongName),
            ("column", "hide-column", 2, Matched::LongName),
            ("filter", "filter-rows", 2, Matched::Title),
            ("missing val", "fill-nulls", 2, Matched::Title),
            ("forecast", "statsforecast", 2, Matched::Title),
            ("recommend", "surprise", 2, Matched::Title),
            ("hidden states", "hmmlearn", 2, Matched::Title),
            ("optimisation", "highs", 2, Matched::Title),
            ("keep only", "filter-rows", 3, alias("Keep Only")),
            ("kee", "filter-rows", 4, alias("Keep")),
            ("keep on", "filter-rows", 4, alias("Keep Only")),
            (
                "@order",
                "sort-rows",
                4,
                Matched::Alias {
                    word: "@ORDER_BY".to_string(),
                    source: Some("SQLMesh".to_string()),
                },
            ),
            ("fltr", "filter-rows", 5, Matched::LongName),
            ("each missing value", "fill-nulls", 6, Matched::Sentence),
        ];
        for (query, long_name, tier, matched) in rows {
            let got = ranked(query, long_name)
                .unwrap_or_else(|| panic!("{query:?} does not match {long_name}"));
            assert_eq!(
                (got.tier, &got.matched),
                (tier, &matched),
                "{query:?} on {long_name}"
            );
        }
    }

    #[test]
    fn an_alias_match_carries_its_source() {
        let got = ranked("fill_null", "fill-nulls").expect("fill_null matches");
        assert_eq!(got.tier, 3);
        assert_eq!(
            got.matched,
            Matched::Alias {
                word: "fill_null".to_string(),
                source: Some("Polars".to_string()),
            }
        );
    }

    #[test]
    fn aliases_never_match_fuzzily() {
        // "kp nly" is a subsequence of the alias "Keep Only", and of no name.
        let got = ranked("kp nly", "filter-rows");
        assert!(
            got.as_ref()
                .is_none_or(|r| !matches!(r.matched, Matched::Alias { .. })),
            "{got:?}"
        );
    }

    /// A piece in the middle of an alias's word is not the start of a word.
    #[test]
    fn eek_does_not_find_peek() {
        let aliases = [Alias {
            word: "Peek".to_string(),
            source: None,
        }];
        let candidate = Candidate {
            title: Some("Look"),
            long_name: "look-rows",
            aliases: &aliases,
            sentence: "A sentence.",
        };
        assert_eq!(rank("pee", &candidate).map(|r| r.tier), Some(4));
        assert_eq!(rank("eek", &candidate), None);
    }

    #[test]
    fn case_spacing_and_apostrophes_fold() {
        for query in [
            "CHANGE A COLUMN\u{2019}S TYPE ",
            "change a column's type",
            "  Change   a column's   type",
        ] {
            let got = ranked(query, "cast-column").expect("the title matches");
            assert_eq!((got.tier, got.matched), (1, Matched::Title), "{query:?}");
        }
        let got = ranked("KEEP ONLY ", "filter-rows").expect("the alias matches");
        assert_eq!((got.tier, got.matched), (3, alias("Keep Only")));
    }

    #[test]
    fn an_empty_query_matches_nothing() {
        assert!(search("").is_empty());
        assert!(search("   ").is_empty());
    }

    #[test]
    fn filter_lists_filter_rows_before_any_alias_named_filter() {
        let hits = search("filter");
        let at = hits
            .iter()
            .position(|h| h.long_name == "filter-rows")
            .expect("filter finds filter-rows");
        assert!(
            hits.iter()
                .any(|h| h.long_name == "hide-column" && h.rank.tier == 3),
            "hide-column's alias \"Filter\" is listed: {hits:?}"
        );
        for hit in &hits[..at] {
            assert!(
                hit.rank.tier < 3,
                "{} lists before filter-rows",
                hit.long_name
            );
        }
    }

    #[test]
    fn hits_order_by_tier_then_score_then_long_name() {
        let hits = search("column");
        assert!(hits.len() > 1, "{hits:?}");
        for pair in hits.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            assert!(
                (a.rank.tier, -a.rank.score, a.long_name)
                    <= (b.rank.tier, -b.rank.score, b.long_name),
                "{a:?} lists before {b:?}"
            );
        }
    }

    #[test]
    fn a_word_shared_by_operations_lists_each_once() {
        let fixture = |long_name: &str| OperationWords {
            long_name: long_name.to_string(),
            kind: OperationKind::Operation,
            title: format!("Title of {long_name}"),
            sentence: "A sentence.".to_string(),
            aliases: vec![Alias {
                word: "Select".to_string(),
                source: None,
            }],
        };
        let all = [fixture("pick-b"), fixture("pick-a")];
        let hits: Vec<&str> = search_in("select", &all)
            .into_iter()
            .map(|(words, rank)| {
                assert_eq!(rank.tier, 3);
                words.long_name.as_str()
            })
            .collect();
        assert_eq!(hits, ["pick-a", "pick-b"]);

        // Three of arc's operations carry the alias "SELECT".
        let hits = search("select");
        let mut names: Vec<&str> = hits.iter().map(|h| h.long_name).collect();
        let count = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), count, "an operation is listed twice: {hits:?}");
        for long_name in ["cast-column", "hide-column", "rename-column"] {
            assert!(names.contains(&long_name), "select finds {long_name}");
        }
    }

    #[test]
    fn a_verb_with_no_title_matches_on_its_long_name_and_help() {
        let verb = Candidate {
            title: None,
            long_name: "undo-last-step",
            aliases: &[],
            sentence: "Take back the step you recorded last.",
        };
        assert_eq!(rank("undo-last-step", &verb).map(|r| r.tier), Some(1));
        assert_eq!(rank("last", &verb).map(|r| r.tier), Some(2));
        assert_eq!(rank("unls", &verb).map(|r| r.tier), Some(5));
        assert_eq!(rank("recorded last", &verb).map(|r| r.tier), Some(6));
        assert_eq!(rank("zzz", &verb), None);
    }

    #[test]
    fn a_sentence_match_scores_by_characters_not_bytes() {
        let verb = |sentence| Candidate {
            title: None,
            long_name: "x",
            aliases: &[],
            sentence,
        };
        let plain = rank("rows", &verb("Ab the rows.")).expect("plain matches");
        let accented = rank("rows", &verb("\u{e9}b the rows.")).expect("accented matches");
        assert_eq!((plain.tier, plain.score), (6, -7));
        assert_eq!(accented.score, plain.score);
    }

    #[test]
    fn the_subsequence_scorer_rewards_runs_and_word_starts() {
        let q: Vec<char> = "fr".chars().collect();
        // f and r each start a word in "filter rows", and neither does in "offer".
        assert!(subsequence(&q, "filter rows") > subsequence(&q, "offer"));
        let q: Vec<char> = "fil".chars().collect();
        assert!(subsequence(&q, "file") > subsequence(&q, "f i l"));
        assert_eq!(subsequence(&q, "lif"), None);
    }

    #[test]
    fn snake_case_operator_names_split_at_underscores_in_tier_two() {
        let got = ranked("export", "parquet_export").expect("export matches parquet_export");
        assert_eq!(got.tier, 2);
        assert!(matches!(got.matched, Matched::Title | Matched::LongName));
        let fetch = ranked("fetch", "http_fetch").expect("fetch matches http_fetch");
        assert_eq!(fetch.tier, 2);
        // Second token of a snake_case long name not present in the title must still hit tier 2.
        let extract =
            ranked("extract", "archive_extract").expect("extract matches archive_extract");
        assert_eq!(extract.tier, 2);
        assert_eq!(extract.matched, Matched::LongName);
        // Space-separated snake_case long name hits tier 1 as a whole name.
        let whole =
            ranked("parquet export", "parquet_export").expect("parquet export matches tier 1");
        assert_eq!(whole.tier, 1);
        assert_eq!(whole.matched, Matched::LongName);
    }

    #[test]
    fn search_hits_carry_operation_or_operator_kind() {
        let op_hits = search_json("parquet export");
        let first_op = &op_hits.as_array().expect("json array")[0];
        assert_eq!(first_op["long_name"], "parquet_export");
        assert_eq!(first_op["kind"], "operator");

        let sql_hits = search_json("fill-nulls");
        let first_sql = &sql_hits.as_array().expect("json array")[0];
        assert_eq!(first_sql["long_name"], "fill-nulls");
        assert_eq!(first_sql["kind"], "operation");
    }

    #[test]
    fn operations_json_covers_all_sql_operations_and_explorer_operators() {
        let expected_operators = [
            ("http_fetch", Stage::Connect),
            ("opendal_fetch", Stage::Connect),
            ("opendal_list", Stage::Connect),
            ("opendal_put", Stage::Publish),
            ("dlt", Stage::Connect),
            ("archive_extract", Stage::Connect),
            ("statistics_read", Stage::Connect),
            ("pdf_read", Stage::Connect),
            ("evtx_read", Stage::Connect),
            ("mongodb_read", Stage::Connect),
            ("uv", Stage::Shape),
            ("bun", Stage::Shape),
            ("uvr", Stage::Shape),
            ("finetype_validate", Stage::Shape),
            ("frictionless_validate", Stage::Shape),
            ("run_protocol", Stage::Shape),
            ("convert_charset", Stage::Shape),
            ("encrypt_column", Stage::Shape),
            ("standardise_contact", Stage::Shape),
            ("parse_international_address", Stage::Shape),
            ("reconcile", Stage::Model),
            ("splink", Stage::Model),
            ("ydf", Stage::Model),
            ("ydf_analyze", Stage::Model),
            ("ydf_apply", Stage::Model),
            ("sklearn_linear", Stage::Model),
            ("model_store", Stage::Model),
            ("statsforecast", Stage::Model),
            ("surprise", Stage::Model),
            ("hmmlearn", Stage::Model),
            ("highs", Stage::Model),
            ("sklearn_mlp", Stage::Model),
            ("rules", Stage::Model),
            ("umap_project", Stage::Model),
            ("image_embed", Stage::Model),
            ("analyse_text", Stage::Model),
            ("find_topics", Stage::Model),
            ("reduce_columns", Stage::Model),
            ("parquet_export", Stage::Publish),
            ("ducklake_publish", Stage::Publish),
            ("datapackage_describe", Stage::Publish),
            ("describe_write", Stage::Publish),
            ("archive_create", Stage::Publish),
            ("stata_write", Stage::Publish),
            ("google_sheets_write", Stage::Publish),
            ("database_write", Stage::Publish),
        ];
        assert_eq!(
            expected_operators.len(),
            crate::operator::explorer_facing_names().len(),
            "update expected_operators when adding an explorer-facing operator"
        );
        for (name, expected_stage) in expected_operators {
            let entry = of(name).unwrap_or_else(|| panic!("{name} missing from operations.json"));
            assert_eq!(entry.kind, OperationKind::Operator);
            assert_eq!(stage(name), Some(expected_stage), "{name}");
            assert!(crate::operator::explorer_facing(name), "{name}");
        }
        for (internal, expected_stage) in [
            ("ducklake_write", Stage::Publish),
            ("lake_descriptor", Stage::Publish),
            ("html_link_discover", Stage::Connect),
        ] {
            assert!(
                of(internal).is_none(),
                "{internal} must stay out of default operations.json"
            );
            assert_eq!(
                stage(internal),
                Some(expected_stage),
                "{internal} still declares its stage"
            );
            assert!(!crate::operator::explorer_facing(internal), "{internal}");
        }
    }

    #[test]
    fn alias_sources_name_only_open_source_tools_and_canonical_specs() {
        const ALLOWED_SOURCES: &[&str] = &[
            "Apache Hop",
            "Apache NiFi",
            "Apache OpenDAL",
            "DataFusion",
            "DuckDB",
            "DuckLake",
            "FineType",
            "Frictionless",
            "HTTP",
            "HiGHS",
            "Ibis",
            "KNIME",
            "OpenRefine",
            "Polars",
            "RFC 5297",
            "SQL",
            "SQLMesh",
            "Splink",
            "Surprise",
            "VisiData",
            "WHATWG",
            "YDF",
            "bun",
            "curl",
            "dbt",
            "dlt",
            "hmmlearn",
            "mlpack",
            "pysubgroup",
            "scikit-learn",
            "statsforecast",
            "subtoken",
            "umap-learn",
            "uv",
            "uvr",
            "wittgenstein",
        ];
        for words in operations() {
            assert!(
                !words.aliases.is_empty(),
                "{} has no aliases",
                words.long_name
            );
            for alias in &words.aliases {
                if let Some(source) = alias.source.as_deref() {
                    assert!(
                        ALLOWED_SOURCES.contains(&source),
                        "{} alias {:?} names unapproved source {source:?}",
                        words.long_name,
                        alias.word
                    );
                }
            }
        }
    }
}
