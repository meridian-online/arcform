//! `analyse_text@1`: score sentiment and detect language for each row of a text column.
//!
//! Sentiment is scored with VADER (`vader-sentimental`, an English lexicon and rule set
//! suited to short reviews, posts and comments) and language is detected with trigram
//! profiles (`whatlang`). Both are pure Rust with their data compiled in, so the step
//! uses no network and no downloaded model.

use serde::Deserialize;
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{
    NewColumn, TableRewrite, derive_columns, text, validate_column_name, validate_distinct_tables,
    validate_table_ref,
};
use crate::operator::{OpAssets, OpContext, Operator};

const NAME: &str = "analyse_text";

/// Sentiment columns added when `sentiment: true`, in order.
const SENTIMENT_PARTS: [(&str, &str); 5] = [
    ("sentiment_compound", "DOUBLE"),
    ("sentiment_positive", "DOUBLE"),
    ("sentiment_negative", "DOUBLE"),
    ("sentiment_neutral", "DOUBLE"),
    ("sentiment_label", "VARCHAR"),
];

/// Language columns added when `language: true`, in order.
const LANGUAGE_PARTS: [(&str, &str); 5] = [
    ("language_code", "VARCHAR"),
    ("language_name", "VARCHAR"),
    ("language_script", "VARCHAR"),
    ("language_confidence", "DOUBLE"),
    ("language_reliable", "BOOLEAN"),
];

/// Standard VADER thresholds for classifying the compound score (Hutto & Gilbert, 2014).
const POSITIVE_THRESHOLD: f64 = 0.05;
const NEGATIVE_THRESHOLD: f64 = -0.05;

fn default_true() -> bool {
    true
}

/// Typed `with:` configuration for `analyse_text@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AnalyseTextConfig {
    /// Source table or view in the pipeline database.
    input: String,
    /// Destination table created or replaced in the pipeline database.
    output: String,
    /// Column of `input` holding text to analyse.
    column: String,
    /// Whether to add VADER sentiment columns (English lexicon). Default: `true`.
    #[serde(default = "default_true")]
    sentiment: bool,
    /// Whether to add detected language columns. Default: `true`.
    #[serde(default = "default_true")]
    language: bool,
    /// Optional prefix prepended to every added column name. Default: `""`.
    #[serde(default)]
    prefix: String,
}

impl AnalyseTextConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        validate_table_ref(NAME, "input", &cfg.input)?;
        validate_table_ref(NAME, "output", &cfg.output)?;
        validate_distinct_tables(NAME, &cfg.input, &cfg.output)?;
        validate_column_name(NAME, "column", &cfg.column)?;
        if !cfg.sentiment && !cfg.language {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: set `sentiment: true`, `language: true` or both"
            )));
        }
        if !cfg.prefix.is_empty() {
            validate_column_name(NAME, "prefix", &cfg.prefix)?;
        }
        Ok(cfg)
    }

    fn added(&self) -> Vec<NewColumn> {
        let mut cols = Vec::new();
        if self.sentiment {
            cols.extend(SENTIMENT_PARTS.map(|(part, sql_type)| NewColumn {
                name: format!("{}{part}", self.prefix),
                sql_type,
            }));
        }
        if self.language {
            cols.extend(LANGUAGE_PARTS.map(|(part, sql_type)| NewColumn {
                name: format!("{}{part}", self.prefix),
                sql_type,
            }));
        }
        cols
    }
}

fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

fn sentiment_label(compound: f64) -> &'static str {
    if compound >= POSITIVE_THRESHOLD {
        "positive"
    } else if compound <= NEGATIVE_THRESHOLD {
        "negative"
    } else {
        "neutral"
    }
}

/// VADER sentiment values in the order of [`SENTIMENT_PARTS`], all NULL for missing or
/// blank text.
fn sentiment_parts(
    analyzer: &vader_sentimental::SentimentIntensityAnalyzer<'_>,
    raw: Option<&str>,
) -> Vec<duckdb::types::Value> {
    use duckdb::types::Value::{Double, Null};
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return vec![Null; SENTIMENT_PARTS.len()];
    };
    let scores = analyzer.polarity_scores(trimmed);
    let compound = finite_or_zero(scores.compound);
    let pos = finite_or_zero(scores.pos);
    let neg = finite_or_zero(scores.neg);
    let neu = finite_or_zero(scores.neu);
    vec![
        Double(compound),
        Double(pos),
        Double(neg),
        Double(neu),
        text(Some(sentiment_label(compound))),
    ]
}

/// Detected language values in the order of [`LANGUAGE_PARTS`], all NULL when the text is
/// missing, blank or carries no recognisable language (for example digits alone).
fn language_parts(raw: Option<&str>) -> Vec<duckdb::types::Value> {
    use duckdb::types::Value::{Boolean, Double, Null};
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return vec![Null; LANGUAGE_PARTS.len()];
    };
    let Some(info) = whatlang::detect(trimmed) else {
        return vec![Null; LANGUAGE_PARTS.len()];
    };
    vec![
        text(Some(info.lang().code())),
        text(Some(info.lang().eng_name())),
        text(Some(info.script().name())),
        Double(finite_or_zero(info.confidence())),
        Boolean(info.is_reliable()),
    ]
}

/// Operator `analyse_text@1`.
pub(crate) struct AnalyseText;

impl Operator for AnalyseText {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = AnalyseTextConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input, AssetKind::Table);
        assets.record_produces(cfg.output, AssetKind::Table);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = AnalyseTextConfig::parse(with)?;
        let added = cfg.added();
        let analyzer = vader_sentimental::SentimentIntensityAnalyzer::new();
        derive_columns(
            TableRewrite {
                op: NAME,
                db_path: ctx.db_path,
                input: &cfg.input,
                output: &cfg.output,
            },
            &[&cfg.column],
            &added,
            |given| {
                let cell = given[0].as_deref();
                let mut values = Vec::with_capacity(added.len());
                if cfg.sentiment {
                    values.extend(sentiment_parts(&analyzer, cell));
                }
                if cfg.language {
                    values.extend(language_parts(cell));
                }
                Ok(values)
            },
            |_| Ok(()),
        )?;
        Ok(StepOutput {
            stdout: None,
            stderr: String::new(),
            report: None,
            child_run: None,
        })
    }
}

/// Deterministic plan emitted for the operator schema-agreement test suite.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = AnalyseTextConfig::parse(with)?;
    Ok(serde_json::json!({
        "input": cfg.input,
        "output": cfg.output,
        "column": cfg.column,
        "sentiment": cfg.sentiment,
        "language": cfg.language,
        "added": cfg.added().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::types::Value as Cell;

    fn as_f64(cell: &Cell) -> f64 {
        match cell {
            Cell::Double(v) => *v,
            other => panic!("expected Double, got {other:?}"),
        }
    }

    fn as_str(cell: &Cell) -> &str {
        match cell {
            Cell::Text(s) => s.as_str(),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn sentiment_distinguishes_positive_negative_and_neutral_and_handles_missing() {
        let analyzer = vader_sentimental::SentimentIntensityAnalyzer::new();

        let pos = sentiment_parts(
            &analyzer,
            Some("This tool is wonderful, fast, and super helpful!"),
        );
        assert!(as_f64(&pos[0]) > 0.5, "{pos:?}");
        assert_eq!(as_str(&pos[4]), "positive");

        let neg = sentiment_parts(
            &analyzer,
            Some("Terrible experience, completely broken and awful."),
        );
        assert!(as_f64(&neg[0]) < -0.5, "{neg:?}");
        assert_eq!(as_str(&neg[4]), "negative");

        let neu = sentiment_parts(
            &analyzer,
            Some("The train departs at 14:30 from platform four."),
        );
        assert_eq!(as_str(&neu[4]), "neutral");

        // Punctuation or digits alone stay finite and never panic.
        for edge in ["12345", "???", "very"] {
            let cells = sentiment_parts(&analyzer, Some(edge));
            assert!(as_f64(&cells[0]).is_finite(), "{edge}: {cells:?}");
            assert!(as_f64(&cells[1]).is_finite(), "{edge}: {cells:?}");
            assert!(as_f64(&cells[2]).is_finite(), "{edge}: {cells:?}");
            assert!(as_f64(&cells[3]).is_finite(), "{edge}: {cells:?}");
        }

        // NULL and blank yield NULL across every sentiment column.
        assert_eq!(sentiment_parts(&analyzer, None), vec![Cell::Null; 5]);
        assert_eq!(
            sentiment_parts(&analyzer, Some("   \t\n")),
            vec![Cell::Null; 5]
        );
    }

    #[test]
    fn language_detects_known_languages_and_returns_null_when_absent_or_non_linguistic() {
        for (sample, code, name, script) in [
            (
                "This is a clear sentence written in everyday English for testing language detection.",
                "eng",
                "English",
                "Latin",
            ),
            (
                "Bonjour tout le monde, ceci est une phrase écrite en français pour tester la détection.",
                "fra",
                "French",
                "Latin",
            ),
            (
                "Guten Tag zusammen, dies ist ein deutscher Satz zur Prüfung der Spracherkennung.",
                "deu",
                "German",
                "Latin",
            ),
            (
                "Hola a todos, esta es una oración escrita en español para probar la detección de idioma.",
                "spa",
                "Spanish",
                "Latin",
            ),
            (
                "これは言語検出をテストするための日本語の文章です。",
                "jpn",
                "Japanese",
                "Hiragana",
            ),
        ] {
            let cells = language_parts(Some(sample));
            assert_eq!(as_str(&cells[0]), code, "{sample}: {cells:?}");
            assert_eq!(as_str(&cells[1]), name, "{sample}: {cells:?}");
            assert_eq!(as_str(&cells[2]), script, "{sample}: {cells:?}");
            assert!(as_f64(&cells[3]) > 0.0, "{sample}: {cells:?}");
            assert_eq!(cells[4], Cell::Boolean(true), "{sample}: {cells:?}");
        }

        assert_eq!(language_parts(None), vec![Cell::Null; 5]);
        assert_eq!(language_parts(Some("   ")), vec![Cell::Null; 5]);
        assert_eq!(language_parts(Some("1234567890 !!!")), vec![Cell::Null; 5]);
    }

    #[test]
    fn config_refuses_turning_off_both_analyses_or_overwriting_input() {
        let refused = |yaml: &str| {
            AnalyseTextConfig::parse(&serde_yaml::from_str(yaml).unwrap())
                .unwrap_err()
                .to_string()
        };
        assert!(
            refused("{input: a, output: b, column: c, sentiment: false, language: false}")
                .contains("`sentiment: true`, `language: true` or both")
        );
        assert!(refused("{input: a, output: main.A, column: c}").contains("different table"));
        assert!(
            refused("{input: a, output: b, column: c, prefix: '   '}")
                .contains("`prefix` must be a non-empty column name")
        );
        assert!(
            refused("{input: a, output: b, column: c, prefix: \"bad\\u0001\"}")
                .contains("invalid control characters")
        );

        let lang_only = AnalyseTextConfig::parse(
            &serde_yaml::from_str(
                "{input: a, output: b, column: c, sentiment: false, prefix: doc_}",
            )
            .unwrap(),
        )
        .unwrap();
        let names: Vec<String> = lang_only.added().into_iter().map(|c| c.name).collect();
        assert_eq!(
            names,
            [
                "doc_language_code",
                "doc_language_name",
                "doc_language_script",
                "doc_language_confidence",
                "doc_language_reliable",
            ]
        );
    }
}
