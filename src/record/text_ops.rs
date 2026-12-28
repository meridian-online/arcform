//! Text catalogue operations: `embed-text`, `train-text-classifier`,
//! `classify-text` and `search-text`.
//!
//! The first three take their vectors from the vetted `subtoken` extension, whose
//! model is compiled into it, so no step here calls a service or downloads a
//! model. `search-text` ranks rows with DuckDB's own `fts` extension.

use super::extension_ops::{
    TEXT_STEMMERS, arg_str, check_non_empty_text, check_unique_names, forbid_args,
};
use super::*;

pub(super) const EMBED_TEXT: &str = "embed-text";
pub(super) const TRAIN_TEXT_CLASSIFIER: &str = "train-text-classifier";
pub(super) const CLASSIFY_TEXT: &str = "classify-text";
pub(super) const SEARCH_TEXT: &str = "search-text";

/// The stop-word lists `create_fts_index` holds itself, by the name it takes.
const STOP_WORDS: [&str; 2] = ["english", "none"];

/// What separates one word from the next when a text is indexed: anything but a
/// letter or a digit of any script. The extension's own default keeps only the
/// letters `a` to `z`, so it drops every number and every word in another script.
const NOT_A_WORD: &str = r"[^\p{L}\p{N}]+";

const TABLE_TO_READ: Role = Role {
    name: "table",
    kind: "table",
    list: false,
    required: true,
    of: None,
    min_items: None,
    description: "The table holding the text.",
};

const TEXT_COLUMN: Role = Role {
    name: "column",
    kind: "column",
    list: false,
    required: false,
    of: Some("table"),
    min_items: None,
    description: "The text column, which the `column` argument names.",
};

pub(super) const EMBED_TEXT_OP: Operation = Operation {
    long_name: EMBED_TEXT,
    stage: Stage::Model,
    summary: "Adds a column of vectors that place each text by its meaning, for similarity, clustering or a map.",
    reads: &[TABLE_TO_READ, TEXT_COLUMN],
    writes: &[STEP_TABLE],
    parameters: embed_text_parameters,
    sql: embed_text_sql,
    recognised: None,
    checks: Some(embed_text_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(subtoken_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["subtoken"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const TRAIN_TEXT_CLASSIFIER_OP: Operation = Operation {
    long_name: TRAIN_TEXT_CLASSIFIER,
    stage: Stage::Model,
    summary: "Learns one average vector per label from labelled texts, as a model table that classify-text reads.",
    reads: &[
        Role {
            description: "The table of labelled example texts.",
            ..TABLE_TO_READ
        },
        TEXT_COLUMN,
    ],
    writes: &[STEP_TABLE],
    parameters: train_text_classifier_parameters,
    sql: train_text_classifier_sql,
    recognised: None,
    checks: Some(train_text_classifier_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(subtoken_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["subtoken"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const CLASSIFY_TEXT_OP: Operation = Operation {
    long_name: CLASSIFY_TEXT,
    stage: Stage::Model,
    summary: "Gives each text the closest label of a trained model, or the closest of the category names typed, with a score.",
    reads: &[
        Role {
            description: "The table of texts to classify.",
            ..TABLE_TO_READ
        },
        TEXT_COLUMN,
        Role {
            name: "model",
            kind: "table",
            list: false,
            required: false,
            of: None,
            min_items: None,
            description: "The model table a `train-text-classifier` step made, left out to choose between `categories` with no examples.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: classify_text_parameters,
    sql: classify_text_sql,
    recognised: None,
    checks: Some(classify_text_checks),
    reads_checks: Some(classify_text_reads_checks),
    notes: None,
    extensions: Some(subtoken_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["subtoken"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const SEARCH_TEXT_OP: Operation = Operation {
    long_name: SEARCH_TEXT,
    stage: Stage::Model,
    summary: "Keeps the rows whose text matches a query, best match first, with a relevance score.",
    reads: &[
        Role {
            description: "The table searched.",
            ..TABLE_TO_READ
        },
        Role {
            description: "A column searched, which `columns` may name.",
            ..TEXT_COLUMN
        },
    ],
    writes: &[STEP_TABLE],
    parameters: search_text_parameters,
    sql: search_text_sql,
    recognised: None,
    checks: Some(search_text_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(search_text_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["fts"])),
    preview_sql: None,
    outputs: None,
};

fn subtoken_extension(_recording: &Recording) -> Vec<&'static str> {
    vec!["subtoken"]
}

fn search_text_extension(_recording: &Recording) -> Vec<&'static str> {
    vec!["fts"]
}

/// The argument `key` of a recording, or `default` when it was left out.
fn text_or<'a>(recording: &Recording<'a>, key: &str, default: &'a str) -> &'a str {
    arg_str(recording.arguments, key).unwrap_or(default)
}

// -------------------------------------------------------------- embed-text

fn embed_text_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["column"],
        "properties": {
            "column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Text column to turn into vectors.",
            },
            "into": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "embedding",
                "description": "Name of the vector column (`embedding` by default), a `FLOAT[]` of \
                    256 numbers. A NULL text has a NULL vector, and a text holding no word the \
                    model knows has a vector of zeros.",
            },
            "model_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "description": "Name of a column recording the id of the model that made each \
                    vector (left out by default). Vectors from two models cannot be compared, so \
                    keep it when the vectors outlive this Protocol.",
            },
        },
    })
}

fn embed_text_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let into = arg_str(arguments, "into").unwrap_or("embedding");
    let mut names = vec![into];
    names.extend(arg_str(arguments, "model_column"));
    check_unique_names(EMBED_TEXT, "into` and `model_column", &names)
}

fn embed_text_sql(recording: &Recording) -> String {
    let prelude = load_extensions_sql(&subtoken_extension(recording));
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let source = recording.column("column");
    let into = column_ident(text_or(recording, "into", "embedding"));
    let (model, rename_model) = match arg_str(recording.arguments, "model_column") {
        Some(name) => (
            ", subtoken_model_id() AS __arc_model",
            format!(
                "ALTER TABLE {table} RENAME COLUMN __arc_model TO {};\n",
                column_ident(name)
            ),
        ),
        None => ("", String::new()),
    };
    format!(
        "{prelude}BEGIN TRANSACTION;\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         SELECT *, subtoken_embed(CAST({source} AS VARCHAR)) AS __arc_vector{model}\n\
         FROM {from};\n\
         ALTER TABLE {table} RENAME COLUMN __arc_vector TO {into};\n\
         {rename_model}COMMIT;\n"
    )
}

// --------------------------------------------------- train-text-classifier

fn train_text_classifier_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["column", "label_column"],
        "properties": {
            "column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Text column holding the examples.",
            },
            "label_column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Column holding each example's label. A row with no label, no text \
                    or no word the model knows is left out.",
            },
        },
    })
}

fn train_text_classifier_checks(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let column = arg_str(arguments, "column").unwrap_or_default();
    let label = arg_str(arguments, "label_column").unwrap_or_default();
    if column.to_lowercase() == label.to_lowercase() {
        return Err(refused(format!(
            "`column` and `label_column` of `{TRAIN_TEXT_CLASSIFIER}` both name `{column}`; the \
             text and its label are two columns"
        )));
    }
    Ok(())
}

/// Each number is summed as a `DECIMAL`, which adds exactly whatever order the
/// threads take the rows in, so a second run writes the same model byte for byte.
fn train_text_classifier_sql(recording: &Recording) -> String {
    let prelude = load_extensions_sql(&subtoken_extension(recording));
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let source = recording.column("column");
    let label = recording.column("label_column");
    format!(
        "{prelude}CREATE OR REPLACE TABLE {table} AS\n\
         WITH __arc_examples AS MATERIALIZED (\n  \
           SELECT {label} AS __arc_label, subtoken_embed(CAST({source} AS VARCHAR)) AS __arc_vector\n  \
           FROM {from}\n  \
           WHERE {label} IS NOT NULL AND {source} IS NOT NULL\n\
         ),\n\
         __arc_parts AS (\n  \
           SELECT __arc_label, generate_subscripts(__arc_vector, 1) AS __arc_at, unnest(__arc_vector) AS __arc_value\n  \
           FROM __arc_examples\n  \
           WHERE list_dot_product(__arc_vector, __arc_vector) > 0\n\
         ),\n\
         __arc_sums AS (\n  \
           SELECT __arc_label, __arc_at, count(*) AS __arc_n, sum(CAST(__arc_value AS DECIMAL(18, 12))) AS __arc_total\n  \
           FROM __arc_parts\n  \
           GROUP BY __arc_label, __arc_at\n\
         )\n\
         SELECT __arc_label AS label,\n  \
           any_value(__arc_n) AS examples,\n  \
           list(CAST(__arc_total / __arc_n AS FLOAT) ORDER BY __arc_at) AS centroid,\n  \
           subtoken_model_id() AS model_id\n\
         FROM __arc_sums\n\
         GROUP BY __arc_label\n\
         ORDER BY __arc_label;\n"
    )
}

// ----------------------------------------------------------- classify-text

fn classify_text_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["column"],
        "properties": {
            "column": {
                "type": "string",
                "x-kind": "column",
                "x-of": ["table"],
                "description": "Text column to classify.",
            },
            "categories": {
                "type": "array",
                "minItems": 2,
                "items": { "type": "string" },
                "description": "Category names to choose between when no `model` table is read. A \
                    text is compared with the words of each name, so a descriptive name such as \
                    `sport and games` finds more than a code such as `SPT`.",
            },
            "into": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "category",
                "description": "Name of the column holding the chosen label (`category` by \
                    default). It is NULL where the text is NULL or holds no word the model knows.",
            },
            "score_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "score",
                "description": "Name of the column holding how close the text is to the chosen \
                    label (`score` by default), a cosine similarity from -1 to 1.",
            },
        },
    })
}

fn classify_text_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let categories = string_list(arguments, "categories");
    check_unique_names(CLASSIFY_TEXT, "categories", &categories)?;
    let into = arg_str(arguments, "into").unwrap_or("category");
    let score = arg_str(arguments, "score_column").unwrap_or("score");
    check_unique_names(CLASSIFY_TEXT, "into` and `score_column", &[into, score])
}

fn classify_text_reads_checks(
    reads: &Reads,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    match reads.maybe_one("model") {
        Some(model) => {
            forbid_args(
                CLASSIFY_TEXT,
                "with a `model` table",
                arguments,
                &["categories"],
            )?;
            if model.eq_ignore_ascii_case(reads.one("table")) {
                return Err(refused(format!(
                    "`{CLASSIFY_TEXT}` cannot read `{model}` as both `table` and `model`"
                )));
            }
        }
        None if string_list(arguments, "categories").is_empty() => {
            return Err(refused(format!(
                "`{CLASSIFY_TEXT}` needs a `model` table that `{TRAIN_TEXT_CLASSIFIER}` made, or \
                 `categories` to choose between, and neither was given"
            )));
        }
        None => {}
    }
    Ok(())
}

/// The model's rows are checked where their vectors are read, so an empty model, one
/// another embedding model made, or a category the model knows no word of, stops the
/// step rather than scoring against numbers that mean nothing, even when there is no
/// text to classify. A text with no known word has a vector of zeros, whose similarity
/// to anything is NaN.
fn classify_text_sql(recording: &Recording) -> String {
    let prelude = load_extensions_sql(&subtoken_extension(recording));
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let source = recording.column("column");
    let into = column_ident(text_or(recording, "into", "category"));
    let score = column_ident(text_or(recording, "score_column", "score"));

    let classes = match recording.reads.maybe_one("model") {
        Some(model) => {
            let named = sql_escape(model);
            let model = from_ident(model);
            format!(
                "__arc_classes AS MATERIALIZED (\n  \
                       SELECT label AS __arc_label, row_number() OVER (ORDER BY label) AS __arc_rank,\n    \
                         CASE WHEN model_id = subtoken_model_id() THEN centroid\n      \
                           ELSE CAST(error('{CLASSIFY_TEXT}: the model table {named} was trained with another version of the embedding model; run its {TRAIN_TEXT_CLASSIFIER} step again') AS FLOAT[])\n    \
                         END AS __arc_centroid\n  \
                       FROM {model}\n  \
                       UNION ALL\n  \
                       SELECT NULL, NULL, CAST(error('{CLASSIFY_TEXT}: the model table {named} holds no label') AS FLOAT[])\n  \
                       WHERE NOT EXISTS (FROM {model})\n\
                     )"
            )
        }
        None => {
            let typed: Vec<String> = string_list(recording.arguments, "categories")
                .iter()
                .zip(1..)
                .map(|(name, rank)| format!("({rank}, '{}')", sql_escape(name)))
                .collect();
            format!(
                "__arc_named AS (\n  \
                       SELECT __arc_rank, __arc_label, subtoken_embed(__arc_label) AS __arc_centroid\n  \
                       FROM (VALUES {}) AS __arc_typed(__arc_rank, __arc_label)\n\
                     ),\n\
                     __arc_classes AS MATERIALIZED (\n  \
                       SELECT __arc_label, __arc_rank,\n    \
                         CASE WHEN list_dot_product(__arc_centroid, __arc_centroid) > 0 THEN __arc_centroid\n      \
                           ELSE CAST(error('{CLASSIFY_TEXT}: the embedding model knows no word of the category ' || __arc_label) AS FLOAT[])\n    \
                         END AS __arc_centroid\n  \
                       FROM __arc_named\n\
                     )",
                typed.join(", ")
            )
        }
    };

    let guard = refuse_working_columns(CLASSIFY_TEXT, &[(recording.on, &["__arc_rn"])]);
    format!(
        "{prelude}{guard}BEGIN TRANSACTION;\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         WITH __arc_rows AS MATERIALIZED (\n  \
           SELECT *, row_number() OVER () AS __arc_rn\n  \
           FROM {from}\n\
         ),\n\
         __arc_text AS MATERIALIZED (\n  \
           SELECT __arc_rn, subtoken_embed(CAST({source} AS VARCHAR)) AS __arc_vector\n  \
           FROM __arc_rows\n  \
           WHERE {source} IS NOT NULL\n\
         ),\n\
         {classes},\n\
         __arc_scores AS (\n  \
           SELECT __arc_rn, __arc_label, __arc_rank,\n    \
             list_cosine_similarity(__arc_vector, __arc_centroid) AS __arc_score\n  \
           FROM __arc_text CROSS JOIN __arc_classes\n\
         ),\n\
         __arc_best AS (\n  \
           SELECT __arc_rn, __arc_label, __arc_score\n  \
           FROM __arc_scores\n  \
           WHERE NOT isnan(__arc_score)\n  \
           QUALIFY row_number() OVER (PARTITION BY __arc_rn ORDER BY __arc_score DESC, __arc_rank) = 1\n\
         )\n\
         SELECT __arc_rows.* EXCLUDE (__arc_rn), __arc_best.__arc_label, __arc_best.__arc_score\n\
         FROM __arc_rows LEFT JOIN __arc_best ON __arc_rows.__arc_rn = __arc_best.__arc_rn\n\
         ORDER BY __arc_rows.__arc_rn;\n\
         ALTER TABLE {table} RENAME COLUMN __arc_label TO {into};\n\
         ALTER TABLE {table} RENAME COLUMN __arc_score TO {score};\n\
         COMMIT;\n"
    )
}

// ------------------------------------------------------------- search-text

fn search_text_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["columns", "query"],
        "properties": {
            "columns": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "string",
                    "x-kind": "column",
                    "x-of": ["table"],
                },
                "description": "Columns searched together, so a word counts whichever of them \
                    holds it.",
            },
            "query": {
                "type": "string",
                "description": "Words to look for. A row matches when it holds any of them, and \
                    ranks higher the more it holds and the rarer they are. A word is what spaces or \
                    punctuation set apart, so in a language written without spaces, such as \
                    Chinese or Japanese, only a whole unbroken run of text is found.",
            },
            "match_all": {
                "type": "boolean",
                "default": false,
                "description": "Keep only the rows holding every word of the query (`false` by \
                    default).",
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": i64::MAX,
                "description": "Keep this many of the best matches (every match by default).",
            },
            "score_column": {
                "type": "string",
                "x-kind": "column",
                "x-new": true,
                "default": "score",
                "description": "Name of the column holding each row's BM25 relevance score \
                    (`score` by default). Scores rank the rows of one search and mean nothing \
                    between two.",
            },
            "stemmer": {
                "type": "string",
                "enum": TEXT_STEMMERS.as_slice(),
                "default": "english",
                "description": "Language whose word endings are ignored, so `penalties` finds \
                    `penalty` (`english` by default, `none` to match words as written).",
            },
            "stop_words": {
                "type": "string",
                "enum": STOP_WORDS,
                "default": STOP_WORDS[0],
                "description": "Common words left out of the search: `english` (`the`, `and`, …, \
                    by default) or `none`.",
            },
        },
    })
}

fn search_text_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    check_unique_names(SEARCH_TEXT, "columns", &string_list(arguments, "columns"))?;
    let query = arg_str(arguments, "query").unwrap_or_default();
    check_non_empty_text(SEARCH_TEXT, "query", query)?;
    if !query.chars().any(char::is_alphanumeric) {
        return Err(refused(format!(
            "the argument `query` of `{SEARCH_TEXT}` holds no letter or digit, so no row can match it"
        )));
    }
    Ok(())
}

/// The index is built on a numbered copy of the table, so the table needs no key,
/// and both are dropped once the matches are written. DuckDB cannot build an index
/// and drop it in one transaction, so only the matches are written in one; an index
/// a failed run leaves behind is replaced by the next. The copy is named for the
/// step, so no two searches share an index.
fn search_text_sql(recording: &Recording) -> String {
    let prelude = load_extensions_sql(&search_text_extension(recording));
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let copy_name = format!("__arc_search_{}", recording.name);
    let copy = quote_ident(&copy_name);
    let copy_literal = sql_escape(&copy);
    let index = quote_ident(&format!("fts_main_{copy_name}"));
    let columns = string_list(recording.arguments, "columns")
        .iter()
        .map(|column| format!("'{}'", sql_escape(column)))
        .collect::<Vec<_>>()
        .join(", ");
    let query = sql_escape(recording.text("query"));
    let stemmer = text_or(recording, "stemmer", "english");
    let stop_words = text_or(recording, "stop_words", STOP_WORDS[0]);
    let match_all = if super::extension_ops::arg_bool(recording.arguments, "match_all", false) {
        ", conjunctive := 1"
    } else {
        ""
    };
    let limit = recording
        .arguments
        .get("limit")
        .and_then(serde_json::Value::as_i64)
        .map_or(String::new(), |limit| format!("\nLIMIT {limit}"));
    let score = column_ident(text_or(recording, "score_column", "score"));
    // The step does not end in a `COMMIT`, so the check made there on renamed columns
    // passes it by and `__arc_score` is looked for here too.
    let working = ["__arc_id", "__arc_score"];
    let guard = refuse_working_columns(SEARCH_TEXT, &[(recording.on, &working)]);
    format!(
        "{prelude}{guard}CREATE OR REPLACE TEMP TABLE {copy} AS\n\
         SELECT *, row_number() OVER () AS __arc_id\n\
         FROM {from};\n\
         PRAGMA create_fts_index('{copy_literal}', '__arc_id', {columns}, stemmer = '{stemmer}', \
         stopwords = '{stop_words}', ignore = '{NOT_A_WORD}', overwrite = 1);\n\
         BEGIN TRANSACTION;\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         SELECT * EXCLUDE (__arc_id)\n\
         FROM (\n  \
           SELECT *, {index}.match_bm25(__arc_id, '{query}'{match_all}) AS __arc_score\n  \
           FROM {copy}\n\
         )\n\
         WHERE __arc_score IS NOT NULL\n\
         ORDER BY __arc_score DESC, __arc_id{limit};\n\
         ALTER TABLE {table} RENAME COLUMN __arc_score TO {score};\n\
         COMMIT;\n\
         PRAGMA drop_fts_index('{copy_literal}');\n\
         DROP TABLE {copy};\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(
        op: &str,
        on: &str,
        reads: serde_json::Value,
        arguments: serde_json::Value,
    ) -> Result<(String, Vec<String>)> {
        let model = operation_model(&OperationRequest {
            long_name: op,
            name: "out",
            on: Some(on),
            reads: reads.as_object().expect("object reads"),
            arguments: arguments.as_object().expect("object arguments"),
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: None,
        })?;
        Ok((
            model.model.lines().skip(2).collect::<Vec<_>>().join("\n"),
            model.extensions,
        ))
    }

    fn refusal(
        op: &str,
        on: &str,
        reads: serde_json::Value,
        arguments: serde_json::Value,
    ) -> String {
        match render(op, on, reads.clone(), arguments.clone()) {
            Ok((sql, _)) => panic!("{op} admitted {reads} {arguments}:\n{sql}"),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn each_operation_loads_its_one_extension_and_installs_nothing() {
        for (op, arguments, extension) in [
            (
                EMBED_TEXT,
                serde_json::json!({ "column": "body" }),
                "subtoken",
            ),
            (
                TRAIN_TEXT_CLASSIFIER,
                serde_json::json!({ "column": "body", "label_column": "topic" }),
                "subtoken",
            ),
            (
                CLASSIFY_TEXT,
                serde_json::json!({ "column": "body", "categories": ["a", "b"] }),
                "subtoken",
            ),
            (
                SEARCH_TEXT,
                serde_json::json!({ "columns": ["body"], "query": "cats" }),
                "fts",
            ),
        ] {
            let (sql, extensions) = render(op, "docs", serde_json::json!({}), arguments).expect(op);
            assert_eq!(extensions, [extension], "{op}");
            assert!(sql.starts_with(&format!("LOAD {extension};\n")), "{sql}");
            assert!(!sql.contains("INSTALL"), "{sql}");
        }
    }

    #[test]
    fn what_is_typed_stays_inside_its_literal() {
        let (typed, _) = render(
            CLASSIFY_TEXT,
            "docs",
            serde_json::json!({}),
            serde_json::json!({ "column": "body", "categories": ["it's", "b'); DROP TABLE x; --"] }),
        )
        .unwrap();
        assert!(
            typed.contains("VALUES (1, 'it''s'), (2, 'b''); DROP TABLE x; --')"),
            "{typed}"
        );

        let (search, _) = render(
            SEARCH_TEXT,
            "docs",
            serde_json::json!({}),
            serde_json::json!({ "columns": ["it's"], "query": "o'clock" }),
        )
        .unwrap();
        assert!(search.contains("'it''s', stemmer"), "{search}");
        assert!(search.contains("(__arc_id, 'o''clock')"), "{search}");
    }

    #[test]
    fn classify_text_takes_a_model_or_categories_and_never_both_or_neither() {
        let column = serde_json::json!({ "column": "body" });
        let both = refusal(
            CLASSIFY_TEXT,
            "docs",
            serde_json::json!({ "model": "topics" }),
            serde_json::json!({ "column": "body", "categories": ["a", "b"] }),
        );
        assert!(both.contains("takes no `categories`"), "{both}");
        let neither = refusal(CLASSIFY_TEXT, "docs", serde_json::json!({}), column.clone());
        assert!(neither.contains("neither was given"), "{neither}");
        let same = refusal(
            CLASSIFY_TEXT,
            "docs",
            serde_json::json!({ "model": "DOCS" }),
            column,
        );
        assert!(same.contains("both `table` and `model`"), "{same}");
    }

    #[test]
    fn arguments_that_cannot_give_a_table_are_refused() {
        for (op, arguments, said) in [
            (
                EMBED_TEXT,
                serde_json::json!({ "column": "body", "model_column": "Embedding" }),
                "twice",
            ),
            (
                TRAIN_TEXT_CLASSIFIER,
                serde_json::json!({ "column": "body", "label_column": "BODY" }),
                "two columns",
            ),
            (
                CLASSIFY_TEXT,
                serde_json::json!({ "column": "body", "categories": ["Sport", "sport"] }),
                "twice",
            ),
            (
                CLASSIFY_TEXT,
                serde_json::json!({ "column": "body", "categories": ["a", "b"], "into": "score" }),
                "twice",
            ),
            (
                SEARCH_TEXT,
                serde_json::json!({ "columns": ["body", "Body"], "query": "cats" }),
                "twice",
            ),
            (
                SEARCH_TEXT,
                serde_json::json!({ "columns": ["body"], "query": " ?! " }),
                "no letter or digit",
            ),
        ] {
            let message = refusal(op, "docs", serde_json::json!({}), arguments);
            assert!(message.contains(said), "{op}: {message}");
        }
    }

    #[test]
    fn two_searches_share_no_scratch_table() {
        let (sql, _) = render(
            SEARCH_TEXT,
            "docs",
            serde_json::json!({}),
            serde_json::json!({ "columns": ["body"], "query": "cats", "match_all": true, "limit": 3 }),
        )
        .unwrap();
        assert!(sql.contains("\"__arc_search_out\""), "{sql}");
        assert!(
            sql.contains("\"fts_main___arc_search_out\".match_bm25"),
            "{sql}"
        );
        assert!(sql.contains("conjunctive := 1"), "{sql}");
        assert!(sql.contains("\nLIMIT 3;"), "{sql}");
    }
}
