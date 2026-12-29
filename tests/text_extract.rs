//! End-to-end tests for `analyse_text@1` (sentiment and language in Rust) and
//! `find_topics@1` (latent Dirichlet allocation under `uv`), driven through `arc run`.
//!
//! `analyse_text@1` runs inside `arc` with no network or external runtime, so its test
//! runs in every `cargo test`. `find_topics@1` runs Python under `uv` and resolves its
//! packages on first use, so its test is `#[ignore]`d and run by CI's `test-uv-operators` job with
//! `--include-ignored`.

use std::process::Command;

#[test]
fn analyse_text_scores_sentiment_and_detects_language_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::write(
        dir.join("models/corpus.sql"),
        r#"CREATE OR REPLACE TABLE corpus AS SELECT * FROM (VALUES
            (1, 'This product is wonderful, fast, and genuinely delightful!'),
            (2, 'Completely broken, awful quality, and a terrible waste of time.'),
            (3, 'The shipment left the depot at noon on Tuesday.'),
            (4, 'Bonjour tout le monde, ceci est un exemple écrit en français pour le test.'),
            (5, 'Guten Tag zusammen, dies ist ein deutscher Satz für den Sprachtest.'),
            (6, NULL),
            (7, '   ')
        ) AS t(id, body);
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("arcform.yaml"),
        r#"name: text_extract_fixture
engine: duckdb
db: work.duckdb

steps:
  - name: corpus
    sql: models/corpus.sql
  - name: analysed
    op: analyse_text@1
    with:
      input: corpus
      output: corpus_analysed
      column: body
  - name: sentiment_only
    op: analyse_text@1
    with:
      input: corpus
      output: corpus_sentiment
      column: body
      language: false
      prefix: review_
  - name: language_only
    op: analyse_text@1
    with:
      input: corpus
      output: corpus_language
      column: body
      sentiment: false
      prefix: doc_
"#,
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(dir)
            .env("ARCFORM_HISTORY_DIR", tmp.path().join("history"))
            .args(args)
            .output()
            .expect("spawn arc")
    };

    let out = run(&["run"]);
    assert!(
        out.status.success(),
        "arc run failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let conn = duckdb::Connection::open(dir.join("work.duckdb")).unwrap();
    let rows = |sql: &str| -> Vec<String> {
        let mut stmt = conn.prepare(sql).unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };

    let langs = rows(
        "SELECT concat_ws('|', id, coalesce(language_code, 'null'), \
         coalesce(language_name, 'null'), coalesce(language_script, 'null')) \
         FROM corpus_analysed ORDER BY id",
    );
    assert_eq!(
        langs,
        [
            "1|eng|English|Latin",
            "2|eng|English|Latin",
            "3|eng|English|Latin",
            "4|fra|French|Latin",
            "5|deu|German|Latin",
            "6|null|null|null",
            "7|null|null|null",
        ]
    );

    // VADER uses an English lexicon: check labels on the English rows and NULL on missing/blank.
    let sentiments = rows(
        "SELECT concat_ws('|', id, coalesce(sentiment_label, 'null')) \
         FROM corpus_analysed WHERE id IN (1, 2, 3, 6, 7) ORDER BY id",
    );
    assert_eq!(
        sentiments,
        ["1|positive", "2|negative", "3|neutral", "6|null", "7|null",]
    );

    // Compound scores reflect polarity direction.
    let compounds: Vec<(i32, f64)> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, sentiment_compound FROM corpus_analysed WHERE id IN (1, 2) ORDER BY id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(compounds[0].1 > 0.5, "{compounds:?}");
    assert!(compounds[1].1 < -0.5, "{compounds:?}");

    // Sentiment-only step with prefix writes only the five prefixed sentiment columns.
    let cols = rows("SELECT column_name FROM (DESCRIBE corpus_sentiment)");
    assert_eq!(
        cols,
        [
            "id",
            "body",
            "review_sentiment_compound",
            "review_sentiment_positive",
            "review_sentiment_negative",
            "review_sentiment_neutral",
            "review_sentiment_label",
        ]
    );

    // Language-only step with prefix writes only the five prefixed language columns.
    let lang_cols = rows("SELECT column_name FROM (DESCRIBE corpus_language)");
    assert_eq!(
        lang_cols,
        [
            "id",
            "body",
            "doc_language_code",
            "doc_language_name",
            "doc_language_script",
            "doc_language_confidence",
            "doc_language_reliable",
        ]
    );
    let lang_only_rows = rows(
        "SELECT concat_ws('|', id, coalesce(doc_language_code, 'null')) \
         FROM corpus_language ORDER BY id",
    );
    assert_eq!(
        lang_only_rows,
        [
            "1|eng", "2|eng", "3|eng", "4|fra", "5|deu", "6|null", "7|null",
        ]
    );

    // Close the inspection connection before the second `arc run` opens `work.duckdb`.
    drop(conn);

    // An unchanged second run skips every step.
    let again = run(&["run"]);
    assert!(
        again.status.success(),
        "second arc run failed:\n{}\n{}",
        String::from_utf8_lossy(&again.stdout),
        String::from_utf8_lossy(&again.stderr)
    );
    let stdout = String::from_utf8_lossy(&again.stdout);
    assert!(
        stdout.contains("0 steps"),
        "an unchanged run re-executed steps:\n{stdout}"
    );
}

#[test]
#[ignore = "needs `uv` and resolves scikit-learn from the network: run under \
            ci.yml's test-uv-operators job, which passes --include-ignored"]
fn find_topics_discovers_known_themes_through_arc_run() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    let docs_path = dir.join("build/docs.parquet").display().to_string();
    conn.execute_batch(&format!(
        r#"COPY (SELECT * FROM (VALUES
            ('astro_1', 'telescope galaxy orbit nebula crater planet starlight cosmos'),
            ('astro_2', 'planet telescope crater orbit moon gravity cosmos observatory'),
            ('astro_3', 'galaxy nebula starlight telescope pulsar orbit astronomy cosmos'),
            ('astro_4', 'observatory planet moon crater orbit telescope gravity eclipse'),
            ('astro_5', 'nebula galaxy pulsar starlight astronomy telescope cosmos orbit'),
            ('astro_6', 'eclipse moon planet crater observatory gravity telescope orbit'),
            ('astro_7', 'astronomy pulsar galaxy nebula starlight telescope orbit cosmos'),
            ('astro_8', 'cosmos planet gravity moon eclipse observatory crater telescope'),
            ('bake_1', 'flour sourdough yeast oven crust dough bakery loaf'),
            ('bake_2', 'oven dough flour butter pastry whisk bakery tart'),
            ('bake_3', 'sourdough yeast loaf crust flour dough oven starter'),
            ('bake_4', 'pastry butter flour whisk oven dough glaze tart'),
            ('bake_5', 'bakery loaf sourdough crust yeast flour dough oven'),
            ('bake_6', 'tart glaze pastry butter whisk flour oven dough'),
            ('bake_7', 'starter yeast sourdough loaf crust oven flour dough'),
            ('bake_8', 'dough bakery butter pastry oven flour loaf whisk')
        ) AS t(doc_id, body)) TO '{docs_path}' (FORMAT parquet);"#
    ))
    .unwrap();

    std::fs::write(
        dir.join("arcform.yaml"),
        r#"name: topics_fixture
engine: duckdb
db: build/fixture.duckdb

steps:
  - name: discover_topics
    op: find_topics@1
    with:
      input: build/docs.parquet
      column: body
      id: doc_id
      topics: 2
      top_words: 4
      min_df: 2
      seed: 42
      out: build/topics/topics.parquet
      weights: build/topics/weights.parquet
"#,
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(dir)
            .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
            .env("ARCFORM_HISTORY_DIR", tmp.path().join("history"))
            .args(args)
            .output()
            .expect("spawn arc")
    };

    let out = run(&["run"]);
    assert!(
        out.status.success(),
        "arc run failed (it needs `uv` on PATH):\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let topics_path = dir
        .join("build/topics/topics.parquet")
        .display()
        .to_string();
    let weights_path = dir
        .join("build/topics/weights.parquet")
        .display()
        .to_string();

    let topic_count: i64 = conn
        .query_row(
            &format!("SELECT count(*) FROM read_parquet('{topics_path}')"),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(topic_count, 8);

    // Every astronomy document gets the same dominant topic, and every baking document
    // gets the other one, each with > 0.8 weight.
    let summary: String = conn
        .query_row(
            &format!(
                "WITH dom AS ( \
                   SELECT doc_id, split_part(doc_id, '_', 1) AS theme, \
                          arg_max(topic, weight) AS best_topic, max(weight) AS best_w \
                   FROM read_parquet('{weights_path}') GROUP BY doc_id \
                 ) \
                 SELECT count(DISTINCT best_topic) || '|' || \
                        (SELECT count(DISTINCT best_topic) FROM dom WHERE theme = 'astro') || '|' || \
                        (SELECT count(DISTINCT best_topic) FROM dom WHERE theme = 'bake') || '|' || \
                        (min(best_w) > 0.8) \
                 FROM dom"
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(summary, "2|1|1|true");

    // An unchanged second run skips the step.
    let again = run(&["run"]);
    assert!(again.status.success());
    let stdout = String::from_utf8_lossy(&again.stdout);
    assert!(
        stdout.contains("0 steps"),
        "an unchanged run re-executed find_topics:\n{stdout}"
    );
}
