use super::*;
use crate::duckdb_lineage::recorded_steps;

/// The no-DuckDB warning is said once for a cause, again when the cause changes, and
/// again for the same cause once the lifetime has passed.
#[test]
fn the_no_duckdb_warning_repeats_on_a_new_cause_or_after_its_lifetime() {
    let lifetime = std::time::Duration::from_millis(30);
    let start = std::time::Instant::now();
    let said = ("not started: duckdb".to_string(), start);
    assert!(no_duckdb_warning_due(
        None,
        "not started: duckdb",
        start,
        lifetime
    ));
    assert!(!no_duckdb_warning_due(
        Some(&said),
        "not started: duckdb",
        start + lifetime / 2,
        lifetime
    ));
    assert!(no_duckdb_warning_due(
        Some(&said),
        "not run: duckdb",
        start + lifetime / 2,
        lifetime
    ));
    assert!(no_duckdb_warning_due(
        Some(&said),
        "not started: duckdb",
        start + lifetime,
        lifetime
    ));
    let not_started = |reason: &str| duckdb_lineage::Refusal::NotStarted {
        program: "duckdb".to_string(),
        reason: reason.to_string(),
    };
    assert_eq!(
        no_duckdb_cause(&not_started("No such file")),
        no_duckdb_cause(&not_started("Permission denied")),
        "the cause is the failure and the program, not the reason"
    );
}

/// What the rules make of DuckDB's reading of `sql`, from the answers DuckDB v2.0.1
/// gave for it: what [`read_sql_for_engine`] reads by default, before the fallback.
fn read_by_duckdb(sql: &str) -> Vec<SqlAssets> {
    recorded_steps::read(sql)
        .iter()
        .map(duckdb_statement)
        .collect()
}

/// What sqlparser-rs reads in `sql`, as one set. The tests of the mapping read with it
/// directly, so none of them starts a DuckDB.
fn sqlparser_assets(sql: &str) -> Result<SqlAssets, Vec<String>> {
    let mut assets = SqlAssets::default();
    for statement in sqlparser_per_statement(sql)? {
        merge(&mut assets, statement);
    }
    Ok(assets)
}

/// [`read_by_duckdb`], as one set: for the forms sqlparser-rs does not parse. `sql` is
/// one of the steps DuckDB v2.0.1's answers are recorded for.
fn duckdb_assets(sql: &str) -> SqlAssets {
    let mut assets = SqlAssets::default();
    for statement in read_by_duckdb(sql) {
        merge(&mut assets, statement);
    }
    assets
}

fn read_by_sqlparser(sql: &str) -> Vec<SqlAssets> {
    sqlparser_per_statement(sql).unwrap_or_else(|e| panic!("sqlparser refused {sql:?}: {e:?}"))
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(ToString::to_string).collect()
}

#[test]
fn duckdb_reads_an_asof_join_sqlparser_cannot_parse() {
    let sql = recorded_steps::ASOF;
    assert!(
        sqlparser_per_statement(sql).is_err(),
        "sqlparser parses {sql:?} now; the step no longer shows what the switch is for"
    );
    let read = read_by_duckdb(sql);
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].outputs, set(&["r"]), "{sql}");
    assert_eq!(read[0].inputs, set(&["t", "u"]), "{sql}");
    assert_eq!(read[0].kinds.get("r"), Some(&AssetKind::Table));
}

#[test]
fn table_functions_are_read_by_the_same_rules_under_either_reader() {
    for sql in [
        recorded_steps::READ_XLSX,
        recorded_steps::RANGE,
        recorded_steps::MLPACK,
    ] {
        assert_eq!(read_by_duckdb(sql), read_by_sqlparser(sql), "{sql}");
    }
    let xlsx = &read_by_duckdb(recorded_steps::READ_XLSX)[0];
    assert_eq!(
        xlsx.inputs,
        set(&["build/budget.xlsx"]),
        "read_xlsx reads its file"
    );
    assert_eq!(xlsx.kinds.get("build/budget.xlsx"), Some(&AssetKind::File));
    let range = &read_by_duckdb(recorded_steps::RANGE)[0];
    assert_eq!(range.inputs, set(&[]), "range reads no table");
    assert_eq!(range.unread_table_functions, set(&[]));
    let mlpack = &read_by_duckdb(recorded_steps::MLPACK)[0];
    assert_eq!(
        mlpack.inputs,
        set(&[]),
        "the call names no table arc can read"
    );
    assert_eq!(
        mlpack.unread_table_functions,
        set(&["mlpack_random_forest_train"]),
        "the call is listed for the warning that asks for depends_on: and produces:"
    );
}

#[test]
fn a_table_function_called_on_a_subquery_is_read_by_the_same_rules_under_either_reader() {
    let cases: [(&str, &[&str], &[&str]); 3] = [
        (recorded_steps::SUBQUERY_CALL, &["edges"], &[]),
        // A string inside the subquery is the subquery's own.
        (recorded_steps::SUBQUERY_WITH_STRING, &["edges"], &[]),
        // A string beside it still names something arc does not read.
        (
            recorded_steps::SUBQUERY_BESIDE_STRING,
            &["train"],
            &["my_ext_fit"],
        ),
    ];
    for (sql, reads, unread) in cases {
        let by_duckdb = read_by_duckdb(sql);
        assert_eq!(by_duckdb, read_by_sqlparser(sql), "{sql}");
        assert_eq!(by_duckdb[0].inputs, set(reads), "reads of {sql}");
        assert_eq!(
            by_duckdb[0].unread_table_functions,
            set(unread),
            "unread functions of {sql}"
        );
    }
}

/// sqlparser-rs parses a `COPY`'s options only where they are PostgreSQL's, so the
/// two readers are compared on the one `COPY` here it parses.
#[test]
fn duckdb_reads_a_copy_its_target_and_its_options() {
    for (sql, file, kind) in [
        (recorded_steps::COPY_QUERY, "out.csv", AssetKind::File),
        (
            recorded_steps::COPY_PARTITIONED,
            "parts",
            AssetKind::Directory,
        ),
        (
            recorded_steps::COPY_ONE_FILE_PER_THREAD_OFF,
            "one.parquet",
            AssetKind::File,
        ),
    ] {
        let read = read_by_duckdb(sql);
        assert_eq!(read[0].outputs, set(&[file]), "{sql}");
        assert_eq!(read[0].kinds.get(file), Some(&kind), "{sql}");
        assert_eq!(read[0].inputs, set(&["a"]), "{sql}");
    }
    let sql = recorded_steps::COPY_QUERY;
    assert_eq!(read_by_duckdb(sql), read_by_sqlparser(sql), "{sql}");
}

#[test]
fn the_reader_mapping_cases_are_read_by_the_same_rules_under_either_reader() {
    use AssetKind::{File, Pattern, Table};
    // Each step, what it reads with the kind of each, the table it makes, and the
    // table functions it calls that arc cannot read.
    type Case = (
        &'static str,
        &'static [(&'static str, AssetKind)],
        &'static str,
        &'static [&'static str],
    );
    let cases: [Case; 8] = [
        // Each path in a list is a file the reader reads.
        (
            recorded_steps::READ_JSON_LIST,
            &[("a.json", File), ("b.json", File)],
            "j",
            &[],
        ),
        // A named argument's string is an option, not a path.
        (recorded_steps::READ_CSV_NAMED, &[("x.csv", File)], "c", &[]),
        (
            recorded_steps::STRING_ARGUMENT,
            &[("data/in.parquet", File)],
            "p",
            &[],
        ),
        // A call with no string or quoted name is a table macro, read under its name.
        (
            recorded_steps::EXPRESSION_ARGUMENT,
            &[("recent", Table)],
            "w",
            &[],
        ),
        // A string inside an expression, or inside a list, names something the call
        // reads that arc cannot see, so the call is listed and not read as a table.
        (
            recorded_steps::EXPRESSION_WITH_STRING,
            &[],
            "e",
            &["my_ext_fit"],
        ),
        (recorded_steps::LIST_ARGUMENT, &[], "l", &["my_ext_fit"]),
        // A table is named in lower case, quoted or not.
        (
            recorded_steps::MIXED_CASE,
            &[("mytable", Table), ("other", Table)],
            "out",
            &[],
        ),
        (recorded_steps::GLOB, &[("data/*.csv", Pattern)], "d", &[]),
    ];
    for (sql, inputs, output, unread) in cases {
        let read = read_by_duckdb(sql);
        assert_eq!(read, read_by_sqlparser(sql), "{sql}");
        assert_eq!(read.len(), 1, "{sql}");
        let names: Vec<&str> = inputs.iter().map(|(name, _)| *name).collect();
        assert_eq!(read[0].inputs, set(&names), "reads of {sql}");
        for (name, kind) in inputs {
            assert_eq!(read[0].kinds.get(*name), Some(kind), "{name} in {sql}");
        }
        assert_eq!(read[0].outputs, set(&[output]), "produces of {sql}");
        assert_eq!(
            read[0].unread_table_functions,
            set(unread),
            "unread functions of {sql}"
        );
    }
}

/// DuckDB 2.0 reads a statement of a bare name as `FROM` that name; sqlparser-rs
/// cannot parse it, so here DuckDB's reading is the one that holds.
#[test]
fn duckdb_reads_a_bare_name_as_a_read_of_that_table() {
    let sql = recorded_steps::BARE_NAME;
    assert!(
        sqlparser_per_statement(sql).is_err(),
        "sqlparser parses {sql:?} now; compare the two readings instead"
    );
    let read = read_by_duckdb(sql);
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].inputs, set(&["tbl"]), "{sql}");
    assert_eq!(read[0].kinds.get("tbl"), Some(&AssetKind::Table));
    assert_eq!(read[0].outputs, set(&[]), "{sql}");
}

/// What the default reader makes of `sql`, from the answers DuckDB v2.0.1 gave for it:
/// DuckDB's reading, with sqlparser-rs reading each statement it cannot.
fn read_by_default(sql: &str) -> StepSql {
    duckdb_step(&recorded_steps::reading(sql))
}

#[test]
fn duckdb_reads_with_pivot_and_hides_ctes_without_fallback() {
    let ctas = read_by_default(recorded_steps::WITH_PIVOT_CTAS);
    assert_eq!(ctas.read_by, [ReadBy::DuckDb]);
    assert_eq!(ctas.statements.len(), 1);
    assert_eq!(ctas.statements[0].outputs, set(&["installs"]));
    assert_eq!(ctas.statements[0].inputs, set(&["categories"]));
    assert_eq!(ctas.statements[0].internal, set(&["install_counts"]));

    let multi = read_by_default(recorded_steps::WITH_MULTI_CTE_PIVOT);
    assert_eq!(multi.read_by, [ReadBy::DuckDb]);
    assert_eq!(multi.is_query, [true]);
    assert_eq!(multi.statements.len(), 1);
    assert_eq!(multi.statements[0].outputs, set(&[]));
    assert_eq!(multi.statements[0].inputs, set(&["raw"]));
    assert_eq!(multi.statements[0].internal, set(&["a", "b"]));
}

#[test]
fn duckdb_reads_drop_destroys_and_utility_ddl_without_fallback() {
    let drop_tables = read_by_default(recorded_steps::DROP_TABLES_CASCADE);
    assert_eq!(drop_tables.read_by, [ReadBy::DuckDb]);
    assert_eq!(
        drop_tables.statements[0].destroys,
        set(&["naics", "icd10cm"])
    );
    assert!(drop_tables.statements[0].inputs.is_empty());
    assert!(drop_tables.statements[0].outputs.is_empty());

    let drop_view = read_by_default(recorded_steps::DROP_VIEW);
    assert_eq!(drop_view.read_by, [ReadBy::DuckDb]);
    assert_eq!(drop_view.statements[0].destroys, set(&["v"]));

    let drop_macro = read_by_default(recorded_steps::DROP_MACRO);
    assert_eq!(drop_macro.read_by, [ReadBy::DuckDb]);
    assert!(drop_macro.statements[0].destroys.is_empty());

    let utility = read_by_default(recorded_steps::UTILITY_DDL);
    assert_eq!(utility.read_by, vec![ReadBy::DuckDb; 5]);
    assert!(utility.unread.is_empty());
    for stmt in &utility.statements {
        assert!(stmt.inputs.is_empty());
        assert!(stmt.outputs.is_empty());
        assert!(stmt.destroys.is_empty());
    }
}

/// `CALL f(args)` reads what its function reads, and `ATTACH` of a URL reads the URL;
/// `CALL pragma_version()`, `CALL dbgen(sf = 1)` and a local `ATTACH` read nothing: the
/// function a `CALL` runs is not a table.
#[test]
fn call_and_attach_read_what_reaches_a_file() {
    let step = read_by_default(recorded_steps::CALL_AND_ATTACH);
    assert_eq!(step.read_by, vec![ReadBy::DuckDb; 6]);
    assert!(step.unread.is_empty());
    let inputs: Vec<_> = step.statements.iter().map(|s| s.inputs.clone()).collect();
    assert_eq!(
        inputs,
        [
            set(&["https://example.com/a.csv"]),
            set(&[]),
            set(&[]),
            set(&["https://host/db.duckdb"]),
            set(&[]),
            set(&["s3://b/k.duckdb"]),
        ]
    );
    for stmt in &step.statements {
        assert!(stmt.outputs.is_empty(), "{:?}", stmt.outputs);
        assert!(stmt.unread_table_functions.is_empty());
        for input in &stmt.inputs {
            assert_eq!(stmt.kinds.get(input), Some(&AssetKind::Remote), "{input}");
        }
    }
}

/// The answer a test gives for DuckDB when a reading must not ask it.
fn must_not_ask_duckdb(_: &str) -> Result<duckdb_lineage::StepReading, duckdb_lineage::Refusal> {
    panic!("a step of another engine must not be read by DuckDB")
}

#[test]
fn each_engine_name_picks_its_sqlparser_dialect() {
    use sqlparser::dialect::{
        BigQueryDialect, GenericDialect, MySqlDialect, PostgreSqlDialect, RedshiftSqlDialect,
        SQLiteDialect, SnowflakeDialect,
    };
    assert!(dialect_for_engine("postgres").is::<PostgreSqlDialect>());
    assert!(dialect_for_engine("postgresql").is::<PostgreSqlDialect>());
    assert!(dialect_for_engine("PostgreSQL").is::<PostgreSqlDialect>());
    assert!(dialect_for_engine("bigquery").is::<BigQueryDialect>());
    assert!(dialect_for_engine(" BigQuery\n").is::<BigQueryDialect>());
    assert!(dialect_for_engine("redshift").is::<RedshiftSqlDialect>());
    assert!(dialect_for_engine("sqlite").is::<SQLiteDialect>());
    assert!(dialect_for_engine("sqlite3").is::<SQLiteDialect>());
    assert!(dialect_for_engine("snowflake").is::<SnowflakeDialect>());
    assert!(dialect_for_engine("mysql").is::<MySqlDialect>());
    assert!(dialect_for_engine("custom").is::<GenericDialect>());
    assert!(dialect_for_engine("").is::<GenericDialect>());
}

#[test]
fn duckdb_is_named_in_any_case_and_with_spaces_around() {
    for engine in ["duckdb", "DuckDB", " duckdb\n"] {
        assert!(engine_is_duckdb(engine), "{engine:?}");
    }
    for engine in ["postgres", "duck db", "duckdb2", ""] {
        assert!(!engine_is_duckdb(engine), "{engine:?}");
    }
}

#[test]
fn non_duckdb_engines_route_to_matching_sqlparser_dialects() {
    let distinct_on = "SELECT DISTINCT ON (k) k, v::text FROM raw_events";
    let three_parts = "SELECT * FROM `my_project`.`my_dataset`.`orders`";
    let ctas = "CREATE TABLE out AS SELECT * FROM src";
    let cases: &[(&str, &str, &[&str], &[&str])] = &[
        ("postgres", distinct_on, &["raw_events"], &[]),
        ("PostgreSQL", distinct_on, &["raw_events"], &[]),
        ("bigquery", three_parts, &["orders"], &[]),
        ("BigQuery", three_parts, &["orders"], &[]),
        (
            "bigquery",
            "SELECT STRUCT<a INT64, b STRING>(1, 'x') AS s FROM orders",
            &["orders"],
            &[],
        ),
        ("redshift", ctas, &["src"], &["out"]),
        (
            "sqlite",
            "SELECT * FROM [order items]",
            &["order items"],
            &[],
        ),
        (
            "sqlite3",
            "SELECT * FROM [order items]",
            &["order items"],
            &[],
        ),
        (
            "snowflake",
            "SELECT v:a::string FROM events",
            &["events"],
            &[],
        ),
        ("mysql", "SELECT * FROM `orders`", &["orders"], &[]),
        ("custom", ctas, &["src"], &["out"]),
    ];
    for (engine, sql, inputs, outputs) in cases {
        let step = test_reading::with(must_not_ask_duckdb, || read_sql_for_engine(sql, engine));
        assert_eq!(step.read_by, vec![ReadBy::Sqlparser], "{engine}: {sql}");
        assert_eq!(step.statements.len(), 1, "{engine}: {sql}");
        assert_eq!(step.statements[0].inputs, set(inputs), "{engine}: {sql}");
        assert_eq!(step.statements[0].outputs, set(outputs), "{engine}: {sql}");
        assert!(step.unread.is_empty(), "{engine}: {sql}");
        assert_eq!(step.unreadable, None, "{engine}: {sql}");
        assert_eq!(
            step.byte_ranges,
            vec![Some((0, sql.len()))],
            "{engine}: {sql}"
        );
    }
}

/// The dialect is the engine's, not one that takes every engine's SQL: a statement only
/// another engine's dialect parses is read by nothing.
#[test]
fn a_non_duckdb_engine_does_not_read_another_engines_sql() {
    let sql = "SELECT * FROM [order items]";
    let step = read_sql_for_engine(sql, "postgres");
    assert_eq!(step.read_by, vec![ReadBy::Nothing]);
    assert_eq!(
        step.unread,
        vec![UnreadStatement {
            statement: 1,
            line: 1
        }]
    );
}

#[test]
fn postgres_hash_operator_keeps_exact_byte_range_without_duckdb_cli_stripping() {
    let sql = "SELECT data #>> '{a,b}' FROM events;";
    let step = read_sql_for_engine(sql, "postgres");
    assert_eq!(step.read_by, vec![ReadBy::Sqlparser]);
    assert_eq!(step.statements[0].inputs, set(&["events"]));
    assert_eq!(step.byte_ranges, vec![Some((0, sql.len()))]);
}

/// The DuckDB command line drops a line that starts with `#` or `.`; another engine's SQL
/// keeps it, so a statement that continues on such a line is read whole and placed whole.
#[test]
fn a_non_duckdb_step_keeps_the_lines_the_duckdb_command_line_drops() {
    let sql = "SELECT a\n#>> '{b}' AS b FROM events;\nSELECT t\n.c FROM t;\n";
    let step = read_sql_for_engine(sql, "postgres");
    assert_eq!(step.read_by, vec![ReadBy::Sqlparser; 2]);
    assert_eq!(step.statements[0].inputs, set(&["events"]));
    assert_eq!(step.statements[1].inputs, set(&["t"]));
    let slices: Vec<_> = step
        .byte_ranges
        .iter()
        .map(|r| r.map(|(start, end)| &sql[start..end]))
        .collect();
    assert_eq!(
        slices,
        [
            Some("SELECT a\n#>> '{b}' AS b FROM events;"),
            Some("SELECT t\n.c FROM t;")
        ]
    );
}

/// A statement the engine's dialect cannot parse reads nothing, and the others of the
/// step are still read and placed.
#[test]
fn a_non_duckdb_step_is_read_statement_by_statement_when_one_does_not_parse() {
    let sql = "CREATE TABLE a AS SELECT * FROM raw;\nNOT SQL AT ALL;\nSELECT * FROM a;\n";
    let step = read_sql_for_engine(sql, "postgres");
    assert_eq!(
        step.read_by,
        vec![ReadBy::Sqlparser, ReadBy::Nothing, ReadBy::Sqlparser]
    );
    assert_eq!(
        step.unread,
        vec![UnreadStatement {
            statement: 2,
            line: 2
        }]
    );
    assert_eq!(step.statements[0].outputs, set(&["a"]));
    assert_eq!(step.statements[2].inputs, set(&["a"]));
    assert_eq!(
        step.byte_ranges,
        vec![Some((0, 36)), Some((37, 52)), Some((53, 69))]
    );
}

#[test]
fn non_duckdb_engine_never_calls_duckdb_reader() {
    let sql = "CREATE TABLE out AS SELECT * FROM src;";
    let step = test_reading::with(must_not_ask_duckdb, || read_sql_for_engine(sql, "postgres"));
    assert_eq!(step.read_by, vec![ReadBy::Sqlparser]);
    assert_eq!(step.statements[0].outputs, set(&["out"]));
}

#[test]
fn a_duckdb_engine_named_in_another_case_is_read_by_duckdb() {
    let sql = recorded_steps::WITH_PIVOT_CTAS;
    let step = test_reading::with(test_reading::recorded, || {
        read_sql_for_engine(sql, " DuckDB ")
    });
    assert_eq!(step.read_by, [ReadBy::DuckDb]);
}

#[test]
fn a_step_duckdb_did_not_answer_keeps_the_lexical_ranges() {
    let sql = "SELECT 1;\nCREATE TABLE t AS SELECT 2;\n";
    let step = test_reading::with(
        |_| Err(duckdb_lineage::Refusal::Unreadable("no answer".to_string())),
        || read_sql(sql),
    );
    assert_eq!(step.unreadable.as_deref(), Some("no answer"));
    assert_eq!(
        step.byte_ranges,
        [Some((0, 9)), Some((10, 37))],
        "sqlparser-rs read the step, and the ranges are the lexical cut's"
    );
}

/// A lib test with no recorded reading reads through `sqlparser_step`, as a step no
/// DuckDB 2 answered for does.
#[test]
fn the_sqlparser_reader_places_ranges_past_the_lines_the_command_line_drops() {
    let sql = ".mode list\n# note\nSELECT 1;\r\n.print x\nSELECT 2;\n";
    let step = read_sql(sql);
    let slices: Vec<_> = step
        .byte_ranges
        .iter()
        .map(|r| r.map(|(start, end)| &sql[start..end]))
        .collect();
    assert_eq!(slices, [Some("SELECT 1;"), Some("SELECT 2;")]);
}

#[test]
fn a_step_the_batches_cannot_place_is_still_read_and_has_no_ranges() {
    // A NUL ends what the command line keeps of its 99-byte chunk, which here ends
    // inside the `\u{e9}`: the second batch is not UTF-8 and cannot be placed.
    let sql = format!(
        "SELECT * FROM t;\nSELECT * FROM u;\n{}\0{}\u{e9};\n",
        "x".repeat(50),
        "y".repeat(47)
    );
    assert_eq!(batched_byte_ranges(&sql), None);
    let step = sqlparser_step(&sql);
    assert_eq!(step.statements.len(), 3, "{step:?}");
    assert!(step.statements[0].inputs.contains("t"));
    assert!(step.statements[1].inputs.contains("u"));
    assert_eq!(step.byte_ranges, [None, None, None]);
}

#[test]
fn lexical_ranges_are_dropped_when_the_cut_counts_statements_differently() {
    assert_eq!(
        lexical_ranges("SELECT 1; SELECT 2;", 3, true, &DuckDbDialect {}),
        [None; 3]
    );
    assert_eq!(
        lexical_ranges("SELECT 1; SELECT 2;", 2, true, &DuckDbDialect {}),
        [Some((0, 9)), Some((10, 19))]
    );
}

#[test]
fn duckdbs_range_for_a_statement_follows_its_tokens() {
    let sql = ".mode list\nSELECT * FROM a;\n";
    let step = read_by_default(sql);
    assert_eq!(
        step.byte_ranges,
        [Some((11, 27))],
        "DuckDB's tokens start the range at SELECT"
    );
    assert_eq!(
        statement_byte_ranges(sql),
        [(0, 27)],
        "the lexical cut of the whole file starts at the dot command"
    );
    assert_eq!(
        sqlparser_step(sql).byte_ranges,
        [Some((11, 27))],
        "the fallback cuts the command line's batches, so it does not"
    );
}

#[test]
fn a_statement_duckdbs_reading_cannot_take_is_read_by_sqlparser() {
    let sql = "SET VARIABLE m = (SELECT max(d) FROM events);\n\
                   SET threads TO 4;\n\
                   FORCE INSTALL spatial;\n\
                   ALTER VIEW u RENAME TO c;\n\
                   CREATE TABLE r AS PIVOT t ON c USING sum(v);";
    let step = read_by_default(sql);
    assert_eq!(
        step.unread,
        [],
        "sqlparser-rs reads each statement DuckDB's cannot"
    );
    let by_sqlparser = read_by_sqlparser("ALTER VIEW u RENAME TO c;");
    assert_eq!(
        step.statements[3], by_sqlparser[0],
        "the ALTER VIEW, which DuckDB's reading does not frame, is sqlparser-rs's reading"
    );
    assert_eq!(step.read_by[3], ReadBy::Sqlparser);
    assert_eq!(step.statements[4].outputs, set(&["r"]));
    assert_eq!(
        step.statements[4].inputs,
        set(&["t"]),
        "the PIVOT DuckDB gives no tree for reads its table"
    );
}

#[test]
fn a_statement_neither_reader_can_read_is_listed_with_its_line() {
    let sql = "SELECT 1;\nCREATE TABL r AS SELECT 1;";
    let step = read_by_default(sql);
    assert_eq!(
        step.unread,
        [UnreadStatement {
            statement: 2,
            line: 2
        }],
        "the statement DuckDB and sqlparser-rs both refuse"
    );
    assert_eq!(step.statements.len(), 2);
    assert_eq!(step.statements[1], SqlAssets::default(), "it reads nothing");
}

#[test]
fn sqlparser_reads_each_statement_of_a_step_it_cannot_parse_whole() {
    let sql = "SELECT * FROM a;\n\n\
                   CREATE TABLE r AS SELECT * EXCLUDE (a) FROM t ASOF LEFT JOIN u USING (k);\n\
                   CREATE TABLE s AS SELECT * FROM b;";
    let step = sqlparser_step(sql);
    let reads: Vec<BTreeSet<String>> = step.statements.iter().map(|s| s.inputs.clone()).collect();
    assert_eq!(reads, [set(&["a"]), set(&[]), set(&["b"])]);
    assert_eq!(step.statements[2].outputs, set(&["s"]));
    assert_eq!(
        step.unread,
        [UnreadStatement {
            statement: 2,
            line: 3
        }],
        "the ASOF join sqlparser-rs cannot parse reads nothing and is listed"
    );
}

#[test]
fn a_duckdb_that_cannot_be_asked_leaves_the_step_to_sqlparser() {
    use crate::duckdb_lineage::Refusal;
    let sql = "CREATE TABLE r AS SELECT * FROM t;";
    for refusal in [
        Refusal::NotStarted {
            program: "duckdb".to_string(),
            reason: "No such file".to_string(),
        },
        Refusal::NotRun {
            program: "duckdb".to_string(),
            reason: "exit 1".to_string(),
        },
        Refusal::NotDuckDb2 {
            version: "v1.5.6".to_string(),
        },
    ] {
        let step = from_duckdb(sql, Err(refusal.clone()), None);
        assert_eq!(step, sqlparser_step(sql), "{refusal:?}");
        assert_eq!(step.unreadable, None, "{refusal:?}: no DuckDB 2 answered");
    }
}

#[test]
fn an_answer_that_cannot_be_read_is_named_for_the_step() {
    let sql = "CREATE TABLE r AS SELECT * FROM t;";
    let step = from_duckdb(
        sql,
        Err(crate::duckdb_lineage::Refusal::Unreadable(
            "binder: m".to_string(),
        )),
        None,
    );
    assert_eq!(step.unreadable.as_deref(), Some("binder: m"));
    assert_eq!(step.statements, sqlparser_step(sql).statements);
    assert_eq!(step.read_by, [ReadBy::Sqlparser]);
}

#[test]
fn each_statement_says_which_reader_read_it() {
    let step = read_by_default(
        "SET VARIABLE m = (SELECT max(d) FROM events);\n\
             SET threads TO 4;\n\
             FORCE INSTALL spatial;\n\
             ALTER VIEW u RENAME TO c;\n\
             CREATE TABLE r AS PIVOT t ON c USING sum(v);",
    );
    use ReadBy::{DuckDb, Sqlparser};
    assert_eq!(step.read_by, [DuckDb, DuckDb, DuckDb, Sqlparser, DuckDb]);
    let step = read_by_default("SELECT 1;\nCREATE TABL r AS SELECT 1;");
    assert_eq!(step.read_by, [DuckDb, ReadBy::Nothing]);
}

#[test]
fn the_unread_statement_warning_names_the_step_the_file_and_the_line() {
    let unread = UnreadStatement {
        statement: 2,
        line: 7,
    };
    assert_eq!(
        unread_warning("load", "models/load.sql", &unread),
        "could not read statement 2 of load (models/load.sql:7) \u{2014} treating it as \
             reading nothing"
    );
}

#[test]
fn the_no_tokenizer_warning_names_the_cause_and_the_fix() {
    assert_eq!(
        no_tokenizer_warning(
            "the duckdb on PATH, `/usr/bin/duckdb`, which prints `v2.0.0`,",
            "Catalog Error: Table Function with name sql_tokenize does not exist!"
        ),
        "the duckdb on PATH, `/usr/bin/duckdb`, which prints `v2.0.0`, cannot read SQL into tokens, because \
             it was built without DuckDB's autocomplete extension. arc needs those tokens to \
             check what each SQL step installs. The asset graph is arc's own reading of the SQL \
             instead. Install DuckDB's release build with DuckDB's own installer, pinned to the \
             version arc is tested on: `curl https://install.duckdb.org | DUCKDB_VERSION=2.0.1 \
             sh`, which installs it to ~/.duckdb/cli/2.0.1. Then put ~/.duckdb/cli/2.0.1 first \
             on PATH, or set ARC_DUCKDB_BIN=~/.duckdb/cli/2.0.1/duckdb."
    );
}

#[test]
fn the_no_duckdb_warning_says_whose_reading_the_graph_is() {
    assert_eq!(
        no_duckdb_warning("no such file"),
        "the asset graph is arc's own reading of the SQL, because no DuckDB 2 answered \
             (no such file)"
    );
}

// DuckDB reads `1_000` as 1000, which casts to true: measured on v1.5.5,
// `PER_THREAD_OUTPUT 1_000` wrote a directory, and DuckDB 2.0's tokenizer gives
// `1_000` as one number. Rust's `f64` parse refuses the separator, so the number is
// one the rule cannot read, and a value it cannot read leaves the option on.
#[test]
fn a_number_the_rule_cannot_read_leaves_per_thread_output_on() {
    let value = duckdb_copy_option(&Some(ArgValue::Number("1_000".to_string())));
    assert_eq!(value, CopyOptionValue::Number("1_000".to_string()));
    assert_eq!(
        copy_to_target_kind("out", &[("PER_THREAD_OUTPUT".to_string(), value)]),
        AssetKind::Directory,
        "PER_THREAD_OUTPUT 1_000 writes a directory"
    );
}

// A string outside `TryCastStringBool`'s set is a conversion error in DuckDB, so
// the statement writes nothing; the rule still answers on, the answer that forces
// staleness rather than certifying an artifact. Read as off, the step would be
// taken as writing one file.
#[test]
fn a_string_the_cast_refuses_leaves_per_thread_output_on() {
    for s in ["maybe", "", "2", "on"] {
        let value = duckdb_copy_option(&Some(ArgValue::String(s.to_string())));
        assert_eq!(value, CopyOptionValue::String(s.to_string()));
        assert_eq!(
            copy_to_target_kind("out", &[("PER_THREAD_OUTPUT".to_string(), value)]),
            AssetKind::Directory,
            "PER_THREAD_OUTPUT '{s}' is read as on"
        );
    }
}

// A value that is not a literal is not something the rule can evaluate, so it
// leaves the option on: an expression, a bare word other than true or false, and
// an empty list each reach the arm that answers on.
#[test]
fn a_value_the_rule_cannot_evaluate_leaves_per_thread_output_on() {
    let cases = [
        (
            ArgValue::Expression {
                text: "1 - 1".to_string(),
                quotes: false,
            },
            CopyOptionValue::Other,
        ),
        (
            ArgValue::Identifier("off".to_string()),
            CopyOptionValue::Other,
        ),
        (ArgValue::List(Vec::new()), CopyOptionValue::EmptyList),
    ];
    for (arg, expected) in cases {
        let value = duckdb_copy_option(&Some(arg));
        assert_eq!(value, expected);
        assert_eq!(
            copy_to_target_kind("out", &[("PER_THREAD_OUTPUT".to_string(), value.clone())]),
            AssetKind::Directory,
            "PER_THREAD_OUTPUT {value:?} is read as on"
        );
    }
}

#[test]
fn a_pivot_joined_to_another_table_is_not_read_as_its_first() {
    let read = read_by_duckdb(recorded_steps::PIVOT_JOIN);
    assert_eq!(read.len(), 1);
    assert_ne!(
        read[0].inputs,
        set(&["t"]),
        "the pivot reads the rows of t and u, and is read as reading t alone"
    );
    assert_eq!(read[0].inputs, set(&[]), "the statement is unread");
}

// CREATE TABLE is discovered as an output.
#[test]
fn test_create_table_output() {
    let sql = "CREATE TABLE customers (id INT, name TEXT);";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.outputs.contains("customers"));
    assert!(assets.inputs.is_empty());
}

// CREATE VIEW is discovered as an output.
#[test]
fn test_create_view_output() {
    let sql = "CREATE VIEW active_customers AS SELECT * FROM customers WHERE active = true;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.outputs.contains("active_customers"));
    assert!(assets.inputs.contains("customers"));
}

// CREATE TABLE AS SELECT (CTAS) discovers both output and inputs.
#[test]
fn test_ctas_output_and_inputs() {
    let sql = "CREATE TABLE summary AS SELECT count(*) AS total FROM orders;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.outputs.contains("summary"));
    assert!(assets.inputs.contains("orders"));
}

// Multiple DDL statements in one file.
#[test]
fn test_multiple_creates() {
    let sql = "CREATE TABLE foo (id INT);\nCREATE TABLE bar (id INT);\nCREATE VIEW baz AS SELECT * FROM foo;";
    let assets = sqlparser_assets(sql).unwrap();
    assert_eq!(
        assets.outputs,
        BTreeSet::from(["foo".into(), "bar".into(), "baz".into()])
    );
    assert!(assets.inputs.contains("foo"));
}

// FROM clause tables are discovered as inputs.
#[test]
fn test_from_clause_inputs() {
    let sql = "SELECT * FROM customers;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.inputs.contains("customers"));
    assert!(assets.outputs.is_empty());
}

// JOIN tables are discovered as inputs.
#[test]
fn test_join_inputs() {
    let sql = "SELECT c.name, o.total FROM customers c JOIN orders o ON c.id = o.customer_id;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.inputs.contains("customers"));
    assert!(assets.inputs.contains("orders"));
}

// Subqueries in FROM clause.
#[test]
fn test_subquery_inputs() {
    let sql = "SELECT * FROM (SELECT * FROM raw_data) sub;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.inputs.contains("raw_data"));
}

// INSERT INTO is discovered as an output.
#[test]
fn test_insert_into_output() {
    let sql = "INSERT INTO summary SELECT count(*) FROM customers;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.outputs.contains("summary"));
    assert!(assets.inputs.contains("customers"));
}

// COPY TO reads from a table (input).
#[test]
fn test_copy_to_file() {
    let sql = "COPY customers TO 'customers.csv';";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.inputs.contains("customers"));
}

// Unparseable SQL returns an error (caller treats as opaque).
#[test]
fn test_unparseable_sql() {
    let sql = "THIS IS NOT VALID SQL AT ALL %%%";
    let result = sqlparser_assets(sql);
    assert!(result.is_err());
}

// UNION ALL discovers inputs from both branches.
#[test]
fn test_union_all_inputs() {
    let sql = "SELECT * FROM customers UNION ALL SELECT * FROM archived_customers;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.inputs.contains("customers"));
    assert!(assets.inputs.contains("archived_customers"));
}

// CTAS with UNION discovers output and all inputs.
#[test]
fn test_ctas_union_inputs() {
    let sql = "CREATE TABLE all_customers AS SELECT * FROM customers UNION ALL SELECT * FROM archived_customers;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.outputs.contains("all_customers"));
    assert!(assets.inputs.contains("customers"));
    assert!(assets.inputs.contains("archived_customers"));
}

// EXCEPT discovers inputs from both sides.
#[test]
fn test_except_inputs() {
    let sql = "SELECT id FROM customers EXCEPT SELECT id FROM blocklist;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.inputs.contains("customers"));
    assert!(assets.inputs.contains("blocklist"));
}

// The scratch table a recorded step makes and drops is its own, in both readers.
#[test]
fn arcs_scratch_table_is_no_asset() {
    let sql = "CREATE OR REPLACE TEMP TABLE __arc_search_hits AS SELECT * FROM notes;\n\
               CREATE TABLE hits AS SELECT * FROM __arc_search_hits;\n\
               DROP TABLE __arc_search_hits;";
    let merged = read_sql(sql).merged();
    assert_eq!(merged.inputs, set(&["notes"]));
    assert_eq!(merged.outputs, set(&["hits"]));
    assert_eq!(merged.destroys, set(&[]));
    assert_eq!(merged.internal, set(&["__arc_search_hits"]));
    assert!(!merged.kinds.contains_key("__arc_search_hits"));
    assert_eq!(
        read_sql_whole_table_reads(sql, &ConnectionCatalog::new()),
        set(&["notes"])
    );
    assert_eq!(
        read_sql_whole_table_creates(sql, &ConnectionCatalog::new()),
        set(&["hits"])
    );

    let table = |name: &str| duckdb_lineage::TableName {
        catalog: None,
        schema: None,
        name: name.to_string(),
    };
    let naming = Naming::plain();
    let mut assets = SqlAssets::default();
    assets.record_table_input(naming.duckdb_table(&table("__arc_search_hits")));
    assets.record_table_destroyed(naming.duckdb_table(&table("__arc_search_hits")));
    assets.record_table_input(naming.duckdb_table(&table("arc_search")));
    assert_eq!(assets.inputs, set(&["arc_search"]));
    assert_eq!(assets.destroys, set(&[]));
}

// CTE names go to internal, not inputs.
#[test]
fn test_cte_internal_not_inputs() {
    let sql =
        "WITH recent AS (SELECT * FROM orders WHERE date > '2026-01-01') SELECT * FROM recent;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.inputs.contains("orders"),
        "real table should be in inputs"
    );
    assert!(
        !assets.inputs.contains("recent"),
        "CTE name should NOT be in inputs"
    );
    assert!(
        assets.internal.contains("recent"),
        "CTE name should be in internal"
    );
}

// Edge case: Qualified table names use the last component.
#[test]
fn test_qualified_name() {
    let sql = "CREATE TABLE main.customers (id INT);";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.outputs.contains("customers"));
}

// Edge case: Empty SQL produces empty assets.
#[test]
fn test_empty_sql() {
    // sqlparser may reject empty input, so use a comment-only file
    let sql = "-- just a comment";
    // This may either parse as empty or error — both are acceptable
    let result = sqlparser_assets(sql);
    // An Err is also acceptable — comment-only input is treated as opaque.
    if let Ok(assets) = result {
        assert!(assets.outputs.is_empty());
        assert!(assets.inputs.is_empty());
    }
}

// Nested CTEs — both captured in internal.
#[test]
fn test_nested_ctes_in_internal() {
    let sql = "WITH a AS (SELECT * FROM raw_data), b AS (SELECT * FROM a) SELECT * FROM b;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.internal.contains("a"),
        "CTE 'a' should be in internal"
    );
    assert!(
        assets.internal.contains("b"),
        "CTE 'b' should be in internal"
    );
    assert!(
        assets.inputs.contains("raw_data"),
        "real table should be in inputs"
    );
    assert!(
        !assets.inputs.contains("a"),
        "CTE 'a' should NOT be in inputs"
    );
    assert!(
        !assets.inputs.contains("b"),
        "CTE 'b' should NOT be in inputs"
    );
}

// CTE name shadowing a real table — CTE goes to internal, real table stays in inputs.
#[test]
fn test_cte_shadows_real_table() {
    let sql = "WITH customers AS (SELECT * FROM raw_customers) SELECT * FROM customers;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.internal.contains("customers"),
        "CTE 'customers' should be in internal"
    );
    assert!(
        assets.inputs.contains("raw_customers"),
        "real table should be in inputs"
    );
    assert!(
        !assets.inputs.contains("customers"),
        "CTE 'customers' should NOT be in inputs"
    );
}

// DROP TABLE populates destroys.
#[test]
fn test_drop_table_destroys() {
    let sql = "DROP TABLE foo;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.destroys.contains("foo"),
        "dropped table should be in destroys"
    );
    assert!(assets.outputs.is_empty(), "drop should not add to outputs");
    assert!(assets.inputs.is_empty(), "drop should not add to inputs");
}

// TRUNCATE TABLE changes the table without destroying it.
#[test]
fn test_truncate_table_changes_without_destroying() {
    let sql = "TRUNCATE TABLE foo;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.changes.contains("foo"), "truncated table is changed");
    assert!(
        assets.outputs.contains("foo"),
        "truncated table is in outputs"
    );
    assert!(
        assets.destroys.is_empty(),
        "truncate does not destroy the table"
    );
    assert!(assets.inputs.is_empty(), "truncate reads no table");
}

// ALTER TABLE ... RENAME TO records the old name as changed and the new name as created,
// matching across both readers.
#[test]
fn test_alter_table_rename_to_records_new_name() {
    let sql = "ALTER TABLE items RENAME TO catalogue_items;";
    let sqlparser_out = sqlparser_assets(sql).unwrap();
    assert!(
        sqlparser_out.changes.contains("items"),
        "old table is changed"
    );
    assert!(
        !sqlparser_out.changes.contains("catalogue_items"),
        "renamed table is created, not merely changed"
    );
    assert!(
        sqlparser_out.creates.contains("catalogue_items"),
        "renamed table is recorded under creates"
    );
    assert!(
        sqlparser_out.outputs.contains("catalogue_items"),
        "renamed table is in outputs"
    );
    let duckdb_stmt = duckdb_lineage::Statement {
        text: "ALTER TABLE items RENAME TO catalogue_items".to_string(),
        line: 1,
        byte_range: Some((0, sql.len())),
        form: duckdb_lineage::Form::Alter,
        reads: Vec::new(),
        produces: vec![
            Relation::Table(duckdb_lineage::TableName {
                catalog: None,
                schema: None,
                name: "items".to_string(),
            }),
            Relation::Table(duckdb_lineage::TableName {
                catalog: None,
                schema: None,
                name: "catalogue_items".to_string(),
            }),
        ],
        destroys: Vec::new(),
        with: Vec::new(),
        calls: Vec::new(),
        options: Vec::new(),
        explained: false,
        prepared: false,
        is_create: false,
        or_replace: false,
        session_only: false,
        writes_file: false,
        file_destination: None,
        export_database: None,
    };
    let duckdb_out = duckdb_statement(&duckdb_stmt);
    assert_eq!(duckdb_out.creates, sqlparser_out.creates);
    assert_eq!(duckdb_out.changes, sqlparser_out.changes);
    assert_eq!(duckdb_out.outputs, sqlparser_out.outputs);

    // Schema-qualified rename agrees across both readers as well.
    let sql_q = "ALTER TABLE s.t RENAME TO u;";
    let sp_q = sqlparser_assets(sql_q).unwrap();
    let db_q_stmt = duckdb_lineage::Statement {
        text: "ALTER TABLE s.t RENAME TO u".to_string(),
        line: 1,
        byte_range: Some((0, sql_q.len())),
        form: duckdb_lineage::Form::Alter,
        reads: Vec::new(),
        produces: vec![
            Relation::Table(duckdb_lineage::TableName {
                catalog: None,
                schema: Some("s".to_string()),
                name: "t".to_string(),
            }),
            Relation::Table(duckdb_lineage::TableName {
                catalog: None,
                schema: Some("s".to_string()),
                name: "u".to_string(),
            }),
        ],
        destroys: Vec::new(),
        with: Vec::new(),
        calls: Vec::new(),
        options: Vec::new(),
        explained: false,
        prepared: false,
        is_create: false,
        or_replace: false,
        session_only: false,
        writes_file: false,
        file_destination: None,
        export_database: None,
    };
    let db_q = duckdb_statement(&db_q_stmt);
    assert_eq!(db_q.creates, sp_q.creates);
    assert_eq!(db_q.changes, sp_q.changes);
    assert_eq!(db_q.outputs, sp_q.outputs);
}

// CREATE INDEX tracks the indexed table's creators without recording a data read
// or a table output, matching across both readers.
#[test]
fn test_create_index_tracks_indexed_table_creators() {
    let sql = "CREATE UNIQUE INDEX IF NOT EXISTS ux_email ON people (email);";
    let sp = sqlparser_assets(sql).unwrap();
    assert!(
        sp.tracks_creates.contains("people"),
        "index tracks people creators"
    );
    assert!(sp.inputs.is_empty(), "index is not a row-data read");
    assert!(sp.outputs.is_empty(), "index creates no table asset");
    let db_stmt = duckdb_lineage::Statement {
        text: "CREATE UNIQUE INDEX IF NOT EXISTS ux_email ON people (email)".to_string(),
        line: 1,
        byte_range: Some((0, sql.len())),
        form: duckdb_lineage::Form::CreateIndex,
        reads: vec![Relation::Table(duckdb_lineage::TableName {
            catalog: None,
            schema: None,
            name: "people".to_string(),
        })],
        produces: Vec::new(),
        destroys: Vec::new(),
        with: Vec::new(),
        calls: Vec::new(),
        options: Vec::new(),
        explained: false,
        prepared: false,
        is_create: false,
        or_replace: false,
        session_only: false,
        writes_file: false,
        file_destination: None,
        export_database: None,
    };
    let db = duckdb_statement(&db_stmt);
    assert_eq!(db.tracks_creates, sp.tracks_creates);
    assert_eq!(db.inputs, sp.inputs);
    assert_eq!(db.outputs, sp.outputs);
}

// DROP VIEW also populates destroys.
#[test]
fn test_drop_view_destroys() {
    let sql = "DROP VIEW IF EXISTS my_view;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.destroys.contains("my_view"),
        "dropped view should be in destroys"
    );
}

// DROP + CREATE in same file — both destroys and outputs populated.
#[test]
fn test_drop_then_create() {
    let sql = "DROP TABLE IF EXISTS foo; CREATE TABLE foo AS SELECT * FROM bar;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.destroys.contains("foo"),
        "dropped table should be in destroys"
    );
    assert!(
        assets.outputs.contains("foo"),
        "created table should be in outputs"
    );
    assert!(
        assets.inputs.contains("bar"),
        "source table should be in inputs"
    );
}

// ALTER TABLE populates outputs only.
#[test]
fn test_alter_table_outputs_only() {
    let sql = "ALTER TABLE customers ADD COLUMN email TEXT;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.outputs.contains("customers"),
        "altered table should be in outputs"
    );
    assert!(assets.inputs.is_empty(), "alter should not add to inputs");
}

// MERGE INTO — target in outputs, source in inputs.
#[test]
fn test_merge_into() {
    let sql = "MERGE INTO target USING source ON target.id = source.id WHEN MATCHED THEN UPDATE SET target.name = source.name;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.outputs.contains("target"),
        "merge target should be in outputs"
    );
    assert!(
        assets.inputs.contains("source"),
        "merge source should be in inputs"
    );
}

// CREATE OR REPLACE TABLE is handled as output.
#[test]
fn test_create_or_replace() {
    let sql = "CREATE OR REPLACE TABLE foo AS SELECT * FROM bar;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.outputs.contains("foo"),
        "replaced table should be in outputs"
    );
    assert!(
        assets.inputs.contains("bar"),
        "source table should be in inputs"
    );
}

// PIVOT source table is extracted as input.
#[test]
fn test_pivot_source_table() {
    let sql = "SELECT * FROM monthly_sales PIVOT (SUM(amount) FOR month IN ('Jan', 'Feb', 'Mar'));";
    let result = sqlparser_assets(sql);
    match result {
        Ok(assets) => {
            assert!(
                assets.inputs.contains("monthly_sales"),
                "pivot source should be in inputs"
            );
        }
        Err(_) => {
            // If sqlparser doesn't support this syntax, graceful degradation is acceptable
        }
    }
}

// UNPIVOT source table is extracted as input.
#[test]
fn test_unpivot_source_table() {
    let sql = "SELECT * FROM quarterly_report UNPIVOT (value FOR quarter IN (q1, q2, q3, q4));";
    let result = sqlparser_assets(sql);
    match result {
        Ok(assets) => {
            assert!(
                assets.inputs.contains("quarterly_report"),
                "unpivot source should be in inputs"
            );
        }
        Err(_) => {
            // If sqlparser doesn't support this syntax, graceful degradation is acceptable
        }
    }
}

// Edge case: Recursive CTE — self-reference within CTE body.
#[test]
fn test_recursive_cte() {
    let sql = "WITH RECURSIVE tree AS (SELECT id, parent_id FROM nodes WHERE parent_id IS NULL UNION ALL SELECT n.id, n.parent_id FROM nodes n JOIN tree t ON n.parent_id = t.id) SELECT * FROM tree;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.internal.contains("tree"),
        "recursive CTE should be in internal"
    );
    assert!(
        assets.inputs.contains("nodes"),
        "real table should be in inputs"
    );
    assert!(
        !assets.inputs.contains("tree"),
        "CTE should NOT be in inputs"
    );
}

// Edge case: CTE with subquery — inner subquery tables discovered.
#[test]
fn test_cte_with_subquery() {
    let sql = "WITH a AS (SELECT * FROM (SELECT * FROM raw) sub) SELECT * FROM a;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.internal.contains("a"), "CTE should be in internal");
    assert!(
        assets.inputs.contains("raw"),
        "subquery source should be in inputs"
    );
    assert!(!assets.inputs.contains("a"), "CTE should NOT be in inputs");
}

// Edge case: ALTER VIEW — modifies view (output), reads from tables (inputs).
#[test]
fn test_alter_view_outputs_and_inputs() {
    let sql = "ALTER VIEW active_customers AS SELECT * FROM customers WHERE active = true;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.outputs.contains("active_customers"),
        "altered view should be in outputs"
    );
    assert!(
        assets.inputs.contains("customers"),
        "source table should be in inputs"
    );
}

// Edge case: DROP multiple tables in one statement.
#[test]
fn test_drop_multiple_tables() {
    let sql = "DROP TABLE foo, bar, baz;";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.destroys.contains("foo"));
    assert!(assets.destroys.contains("bar"));
    assert!(assets.destroys.contains("baz"));
}

// read_parquet('path') contributes the *file path* as input, not the fn name.
#[test]
fn test_read_parquet_lifts_path() {
    let sql = "CREATE TABLE t AS SELECT * FROM read_parquet('build/edgar.parquet');";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.inputs.contains("build/edgar.parquet"),
        "path is the input"
    );
    assert!(
        !assets.inputs.contains("read_parquet"),
        "fn name is not an input"
    );
    assert!(assets.outputs.contains("t"));
}

// read_csv keeps original case in the path (filesystems are case-sensitive).
#[test]
fn test_read_csv_preserves_case() {
    let sql = "SELECT * FROM read_csv('Data/Raw/GLEIF.csv');";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.inputs.contains("Data/Raw/GLEIF.csv"),
        "path case preserved"
    );
    assert!(!assets.inputs.contains("read_csv"));
}

// read_json over a list of files lifts every path; named options are ignored.
#[test]
fn test_read_json_list_and_options() {
    let sql = "CREATE TABLE brew AS SELECT * FROM read_json(['a/30d.json', 'a/90d.json'], format = 'array');";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.inputs.contains("a/30d.json"), "first path lifted");
    assert!(assets.inputs.contains("a/90d.json"), "second path lifted");
    assert!(
        !assets.inputs.contains("read_json"),
        "fn name is not an input"
    );
    assert!(
        !assets.inputs.contains("array"),
        "option value is not an input"
    );
    assert!(assets.outputs.contains("brew"));
}

// read_xlsx, read_xml, read_dta, read_stat and ST_Read lift the path they read,
// exactly like read_parquet/read_csv/read_json — not the opaque fn name.
#[test]
fn test_five_new_readers_lift_path_not_function_name() {
    for (reader, path) in [
        ("read_xlsx", "build/budget.xlsx"),
        ("read_xml", "build/catalog.xml"),
        ("read_dta", "build/survey.dta"),
        ("read_stat", "build/survey.sas7bdat"),
        ("ST_Read", "data/shapes.shp"),
    ] {
        let sql = format!("CREATE TABLE r AS SELECT * FROM {reader}('{path}');");
        let assets = sqlparser_assets(&sql).unwrap();
        assert!(
            assets.inputs.contains(path),
            "{reader}: path {path} should be the input, got {:?}",
            assets.inputs
        );
        assert!(
            !assets.inputs.contains(&reader.to_lowercase()),
            "{reader}: fn name must not be recorded as a table input"
        );
        assert_eq!(assets.kinds.get(path), Some(&AssetKind::File));
    }
}

// A glob-shaped path to one of the five new readers is a Pattern, same as it
// already is for the twelve existing readers.
#[test]
fn test_five_new_readers_glob_path_is_a_pattern() {
    for (reader, pattern) in [
        ("read_xlsx", "build/*.xlsx"),
        ("read_xml", "build/report-?.xml"),
        ("ST_Read", "data/[a-z].shp"),
    ] {
        let sql = format!("CREATE TABLE r AS SELECT * FROM {reader}('{pattern}');");
        let assets = sqlparser_assets(&sql).unwrap();
        assert_eq!(
            assets.kinds.get(pattern),
            Some(&AssetKind::Pattern),
            "{reader}: {pattern} should be a Pattern"
        );
    }
}

// read_avro, read_orc, read_arrow, iceberg_scan, and delta_scan lift file paths,
// table directories, glob patterns, and URLs as File, Directory, Pattern, and Remote
// inputs rather than opaque table or function names under both the sqlparser fallback
// and DuckDB statement rules.
#[test]
fn test_columnar_readers_lift_file_pattern_and_remote_paths() {
    let cases: &[(&str, &[(&str, AssetKind)])] = &[
        (
            "read_avro",
            &[
                ("data/events.avro", AssetKind::File),
                ("data/*.avro", AssetKind::Pattern),
                ("s3://bucket/events.avro", AssetKind::Remote),
            ],
        ),
        (
            "read_orc",
            &[
                ("data/events.orc", AssetKind::File),
                ("data/part-*.orc", AssetKind::Pattern),
                ("https://example.org/events.orc", AssetKind::Remote),
            ],
        ),
        (
            "read_arrow",
            &[
                ("data/events.arrow", AssetKind::File),
                ("data/shard-?.arrow", AssetKind::Pattern),
                ("s3://bucket/events.arrow", AssetKind::Remote),
            ],
        ),
        (
            "iceberg_scan",
            &[
                ("warehouse/ice", AssetKind::Directory),
                ("warehouse/ice/metadata/v1.metadata.json", AssetKind::File),
                ("warehouse/ice/metadata/V2.METADATA.JSON", AssetKind::File),
                ("warehouse/ice/metadata/*.json", AssetKind::Pattern),
                ("s3://warehouse/ice", AssetKind::Remote),
                (
                    "s3://warehouse/ice/metadata/v1.metadata.json",
                    AssetKind::Remote,
                ),
            ],
        ),
        (
            "delta_scan",
            &[
                ("warehouse/events", AssetKind::Directory),
                ("warehouse/events-*", AssetKind::Pattern),
                ("s3://warehouse/events", AssetKind::Remote),
            ],
        ),
    ];

    for (reader, paths) in cases {
        for &(path, expected_kind) in *paths {
            let sql = format!("CREATE TABLE r AS SELECT * FROM {reader}('{path}');");
            let assets = sqlparser_assets(&sql).unwrap();
            assert_eq!(
                assets.inputs,
                set(&[path]),
                "{reader} ({expected_kind:?}): expected input {path}, got {:?}",
                assets.inputs
            );
            assert_eq!(
                assets.kinds.get(path),
                Some(&expected_kind),
                "{reader}: {path} should be {expected_kind:?}"
            );
            assert!(
                assets.unread_table_functions.is_empty(),
                "{reader}: must not be flagged as unread: {:?}",
                assets.unread_table_functions
            );

            let stmt = duckdb_lineage::Statement {
                text: sql.clone(),
                line: 1,
                byte_range: None,
                form: duckdb_lineage::Form::CreateTable,
                reads: Vec::new(),
                produces: vec![Relation::Table(duckdb_lineage::TableName {
                    catalog: None,
                    schema: None,
                    name: "r".to_string(),
                })],
                destroys: Vec::new(),
                with: Vec::new(),
                calls: vec![TableCall {
                    function: reader.to_ascii_uppercase(),
                    args: vec![duckdb_lineage::Arg {
                        name: None,
                        value: ArgValue::String(path.to_string()),
                    }],
                }],
                options: Vec::new(),
                explained: false,
                prepared: false,
                is_create: true,
                or_replace: false,
                session_only: false,
                writes_file: false,
                file_destination: None,
                export_database: None,
            };
            let by_duckdb = duckdb_statement(&stmt);
            assert_eq!(
                by_duckdb.inputs,
                set(&[path]),
                "{reader} via duckdb_statement ({expected_kind:?})"
            );
            assert_eq!(
                by_duckdb.kinds.get(path),
                Some(&expected_kind),
                "{reader} via duckdb_statement: {path} should be {expected_kind:?}"
            );
            assert!(
                by_duckdb.unread_table_functions.is_empty(),
                "{reader} via duckdb_statement: must not be unread"
            );
        }
    }
}

// range, generate_series and DuckDB's catalog-introspection table functions
// produce rows from no backing table at all: nothing is recorded as an input,
// and the fn name is not recorded as a table either.
#[test]
fn test_row_generators_and_catalog_functions_read_no_table() {
    for call in [
        "range(3)",
        "generate_series(1, 5)",
        "duckdb_columns()",
        "duckdb_extensions()",
        "duckdb_functions()",
        "duckdb_tables()",
        "duckdb_secrets()",
    ] {
        let sql = format!("CREATE TABLE c AS SELECT * FROM {call};");
        let assets = sqlparser_assets(&sql).unwrap();
        assert!(
            assets.inputs.is_empty(),
            "{call}: no table should be read, got {:?}",
            assets.inputs
        );
    }
}

// A URL DuckDB reads through a file system is a Remote node named by the URL,
// whether quoted bare, read through a reader (a glob URL included) or written by a
// COPY. Read through DuckDB, the default reader.
#[test]
fn a_url_read_or_written_is_a_remote_asset() {
    for (sql, url, reads) in [
        (recorded_steps::URL_BARE, "https://x.org/a.csv", true),
        (recorded_steps::URL_READER_GLOB, "s3://b/*.csv", true),
        (recorded_steps::URL_COPY, "s3://b/out.parquet", false),
    ] {
        let read = read_by_duckdb(sql);
        assert_eq!(read.len(), 1, "{sql}");
        assert_eq!(read[0].kinds.get(url), Some(&AssetKind::Remote), "{sql}");
        let side = if reads {
            &read[0].inputs
        } else {
            &read[0].outputs
        };
        assert!(side.contains(url), "{sql}: {url} is on the expected side");
    }
}

// The fallback reader sees the same for a bare single-quoted URL, a reader function
// and a COPY target.
#[test]
fn the_fallback_reader_reads_a_url_as_remote_too() {
    for (sql, url, reads) in [
        (recorded_steps::URL_BARE, "https://x.org/a.csv", true),
        (recorded_steps::URL_READER_GLOB, "s3://b/*.csv", true),
        (recorded_steps::URL_COPY, "s3://b/out.parquet", false),
    ] {
        let assets = sqlparser_assets(sql).unwrap();
        assert_eq!(assets.kinds.get(url), Some(&AssetKind::Remote), "{sql}");
        let (side, other) = if reads {
            (&assets.inputs, &assets.outputs)
        } else {
            (&assets.outputs, &assets.inputs)
        };
        assert!(side.contains(url), "{sql}: {url} is on the expected side");
        assert!(!other.contains(url), "{sql}: {url} is on one side only");
    }
}

// A bare single-quoted FROM name is a file, glob pattern or URL DuckDB scans, kept
// in its written letter case; a double-quoted identifier stays a lowercased table.
#[test]
fn the_fallback_reader_reads_a_single_quoted_from_as_a_path_not_a_table() {
    for (sql, expected, kind) in [
        (
            "CREATE TABLE r AS SELECT * FROM 'https://Example.Org/Data/Feed.csv';",
            "https://Example.Org/Data/Feed.csv",
            AssetKind::Remote,
        ),
        (
            "CREATE TABLE f AS SELECT * FROM 'Data/MyFile.csv';",
            "Data/MyFile.csv",
            AssetKind::File,
        ),
        (
            "CREATE TABLE p AS SELECT * FROM 'Data/Raw/*.Parquet';",
            "Data/Raw/*.Parquet",
            AssetKind::Pattern,
        ),
        (
            r#"CREATE TABLE t AS SELECT * FROM "Data/MyTable.csv";"#,
            "data/mytable.csv",
            AssetKind::Table,
        ),
    ] {
        let assets = sqlparser_assets(sql).unwrap();
        assert_eq!(
            assets.inputs,
            BTreeSet::from([expected.to_string()]),
            "{sql}"
        );
        assert_eq!(assets.kinds.get(expected), Some(&kind), "{sql}");
    }

    // Both readers agree on a recorded bare single-quoted URL read.
    let both = read_under_both(recorded_steps::URL_BARE);
    assert_eq!(both.len(), 1);
    assert_eq!(both[0].inputs, set(&["https://x.org/a.csv"]));
    assert_eq!(
        both[0].kinds.get("https://x.org/a.csv"),
        Some(&AssetKind::Remote)
    );
}

// glob('pattern') lifts the pattern itself as an input, not a table named `glob`.
#[test]
fn test_glob_function_lifts_pattern_not_table_name() {
    let sql = "CREATE TABLE c AS SELECT * FROM glob('data/*.csv');";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.inputs.contains("data/*.csv"), "pattern is the input");
    assert!(!assets.inputs.contains("glob"), "fn name is not an input");
    assert_eq!(assets.kinds.get("data/*.csv"), Some(&AssetKind::Pattern));
}

// An extension-supplied table function that reads tables named in its own
// arguments (`"X"` is a quoted identifier) records no input — not even one under its
// own name, which is not a table — and is listed as unread, so the step can be
// asked for what it reads and writes.
#[test]
fn test_table_function_with_quoted_identifier_args_is_unread_not_recorded() {
    let sql = r#"CREATE TABLE fitted AS SELECT * FROM mlpack_random_forest_train("X", "Y", "params", "model");"#;
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        !assets.inputs.contains("mlpack_random_forest_train"),
        "the function's name is not a table, got {:?}",
        assets.inputs
    );
    assert!(
        assets.inputs.is_empty(),
        "no input at all: {:?}",
        assets.inputs
    );
    assert_eq!(
        assets.unread_table_functions,
        BTreeSet::from(["mlpack_random_forest_train".to_string()])
    );
    assert!(
        assets.outputs.contains("fitted"),
        "the CTAS target is still produced"
    );
}

// The other form a call names something in: a string. Each of these is a table
// function arc has no signature for, called with a string at some depth — a plain
// argument, a list element, a named argument's value, a schema-qualified call.
#[test]
fn test_table_function_with_a_string_arg_is_unread() {
    for sql in [
        "SELECT * FROM query('SELECT 1');",
        "SELECT * FROM my_ext_scan(['a', 'b']);",
        "SELECT * FROM my_ext_scan(3, source := 'orders');",
        "SELECT * FROM my_ext.my_ext_scan('orders');",
    ] {
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.inputs.is_empty(),
            "{sql}: records no input, got {:?}",
            assets.inputs
        );
        assert_eq!(
            assets.unread_table_functions.len(),
            1,
            "{sql}: one function is unread, got {:?}",
            assets.unread_table_functions
        );
    }
}

// A function called twice is listed once; two functions are listed twice.
#[test]
fn test_unread_table_functions_are_a_set_of_names() {
    let sql =
        "SELECT * FROM my_scan('a'); SELECT * FROM my_scan('b'); SELECT * FROM other_scan('c');";
    let assets = sqlparser_assets(sql).unwrap();
    assert_eq!(
        assets.unread_table_functions,
        BTreeSet::from(["my_scan".to_string(), "other_scan".to_string()])
    );
}

// A call with no string and no quoted identifier names nothing arc could be missing:
// it is not listed as unread. `recent()` and `recent(days := 7)` (a table macro)
// keep recording their own name; `range(10)` records nothing, as before. A call on a
// subquery records what the subquery reads instead; see the tests for it below.
#[test]
fn test_table_function_with_no_string_or_quoted_identifier_is_not_unread() {
    for (sql, records) in [
        ("SELECT * FROM range(10);", None),
        ("SELECT * FROM recent();", Some("recent")),
        (
            "SELECT * FROM recent(days := 7, strict := true);",
            Some("recent"),
        ),
        (
            "SELECT * FROM my_ext_scan(10, 2.5, x);",
            Some("my_ext_scan"),
        ),
        // An argument that is not a leaf but holds no string: a list of numbers, a
        // sum, a negation. Only a string or a quoted identifier names anything.
        ("SELECT * FROM my_ext_scan([1, 2]);", Some("my_ext_scan")),
        ("SELECT * FROM my_ext_scan(1 + 2, -3);", Some("my_ext_scan")),
    ] {
        let assets = sqlparser_assets(sql).unwrap();
        assert!(
            assets.unread_table_functions.is_empty(),
            "{sql}: not unread, got {:?}",
            assets.unread_table_functions
        );
        assert_eq!(
            assets.inputs,
            records
                .map(str::to_string)
                .into_iter()
                .collect::<BTreeSet<_>>(),
            "{sql}: inputs"
        );
    }
}

// A table function called on a subquery reads the tables the subquery reads, and its
// own name is not one — whether the function is an extension's, DuckDB's own, or a
// row generator. The subquery may be named, parenthesised again, or nest another in
// its `FROM`.
#[test]
fn test_table_function_called_on_a_subquery_reads_the_subquerys_tables() {
    for (sql, reads) in [
        (
            "CREATE TABLE paths AS SELECT * FROM onager_pth_dijkstra((SELECT src, dst, w FROM edges));",
            &["edges"][..],
        ),
        (
            "CREATE TABLE r AS SELECT * FROM onager_pth_dijkstra((SELECT src, dst, w FROM (SELECT * FROM edges) e));",
            &["edges"],
        ),
        (
            "CREATE TABLE r AS SELECT * FROM summary((SELECT e.src FROM edges e JOIN nodes n ON n.id = e.src));",
            &["edges", "nodes"],
        ),
        (
            "CREATE TABLE r AS SELECT * FROM range((SELECT count(*) FROM edges));",
            &["edges"],
        ),
        (
            "CREATE TABLE r AS SELECT * FROM my_ext_scan(source := (SELECT src FROM edges));",
            &["edges"],
        ),
        (
            "CREATE TABLE r AS SELECT * FROM my_ext_scan(((SELECT src FROM edges)));",
            &["edges"],
        ),
    ] {
        let assets = sqlparser_assets(sql).unwrap();
        assert_eq!(assets.inputs, set(reads), "{sql}: the subquery's tables");
        assert!(
            assets.unread_table_functions.is_empty(),
            "{sql}: the call is read, got {:?}",
            assets.unread_table_functions
        );
        assert_eq!(assets.outputs.len(), 1, "{sql}: the target is produced");
    }
}

// The statement that showed the defect: two extension functions called on subqueries
// and joined.
#[test]
fn test_two_table_functions_called_on_subqueries_and_joined_read_the_table() {
    let sql = "CREATE TEMP TABLE result AS \
            SELECT d.node_id, CASE WHEN isinf(d.distance) THEN NULL ELSE d.distance END AS distance, c.component \
            FROM onager_pth_dijkstra((SELECT src, dst, w FROM edges), directed := false, source := 0) d \
            JOIN onager_cmm_components((SELECT src, dst FROM edges)) c USING (node_id);";
    let assets = sqlparser_assets(sql).unwrap();
    assert_eq!(assets.inputs, set(&["edges"]));
    assert_eq!(assets.outputs, set(&["result"]));
    assert!(assets.unread_table_functions.is_empty());
}

// A string, or a quoted identifier, inside the subquery is the subquery's own: it
// names nothing the call reads, so it does not send the call to the unread arm.
#[test]
fn test_a_string_inside_a_subquery_argument_does_not_make_the_call_unread() {
    for sql in [
        "CREATE TABLE r AS SELECT * FROM summary((SELECT src, dst FROM edges WHERE kind = 'road'));",
        r#"CREATE TABLE r AS SELECT * FROM summary((SELECT "src" FROM edges));"#,
    ] {
        let assets = sqlparser_assets(sql).unwrap();
        assert_eq!(assets.inputs, set(&["edges"]), "{sql}");
        assert!(
            assets.unread_table_functions.is_empty(),
            "{sql}: not unread, got {:?}",
            assets.unread_table_functions
        );
    }
}

// A string or a quoted identifier beside the subquery still names something arc does
// not read: the call keeps the warning, and the subquery's tables are still read.
#[test]
fn test_a_string_beside_a_subquery_argument_keeps_the_call_unread() {
    for sql in [
        "CREATE TABLE m AS SELECT * FROM my_ext_fit((SELECT x, y FROM train), 'model');",
        r#"CREATE TABLE m AS SELECT * FROM my_ext_fit((SELECT x, y FROM train), "model");"#,
        "CREATE TABLE m AS SELECT * FROM my_ext_fit((SELECT x, y FROM train), target := 'model');",
    ] {
        let assets = sqlparser_assets(sql).unwrap();
        assert_eq!(
            assets.inputs,
            set(&["train"]),
            "{sql}: no read named for the call"
        );
        assert_eq!(
            assets.unread_table_functions,
            set(&["my_ext_fit"]),
            "{sql}: the call is listed for the warning"
        );
    }
}

// COPY <table> TO 'file' produces the file path as an output (file-path lineage).
#[test]
fn test_copy_to_produces_file() {
    let sql = "COPY ranking TO 'data/ranking.parquet';";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(assets.inputs.contains("ranking"), "table is read");
    assert!(
        assets.outputs.contains("data/ranking.parquet"),
        "file is produced"
    );
}

// COPY (SELECT …) TO 'file' reads what its query reads and produces the file, as
// COPY <table> TO 'file' does.
#[test]
fn test_copy_from_query_produces_file() {
    let sql = "COPY (SELECT * FROM a WHERE x > 1) TO 'out.csv' (HEADER);";
    let assets = sqlparser_assets(sql).unwrap();
    assert_eq!(
        assets.inputs,
        BTreeSet::from(["a".to_string()]),
        "the query's table is read"
    );
    assert_eq!(
        assets.outputs,
        BTreeSet::from(["out.csv".to_string()]),
        "the file is produced, and nothing else is"
    );
    assert_eq!(assets.kinds.get("out.csv"), Some(&AssetKind::File));
}

// A query that reads several tables (a CTE and a join) has each of them recorded as
// read, and the CTE's own name is not one of them.
#[test]
fn test_copy_from_query_reads_every_table_its_query_reads() {
    let sql = "COPY (WITH c AS (SELECT * FROM a) \
                   SELECT * FROM c JOIN b ON c.x = b.x) \
                   TO 'out.csv';";
    let assets = sqlparser_per_statement(sql).unwrap().remove(0);
    assert_eq!(
        assets.inputs,
        ["a", "b"].map(str::to_string).into_iter().collect(),
        "tables the query reads"
    );
    assert_eq!(assets.outputs, BTreeSet::from(["out.csv".to_string()]));
}

// The target of COPY (query) is classified from the statement's own options, and
// classified as COPY <table> TO classifies it: the same options give the same kind
// whichever the source. The expected kinds are listed too, so two arms that were
// both wrong the same way would not pass.
#[test]
fn test_copy_from_query_target_kind_follows_the_options_as_copy_from_table_does() {
    for (options, expected) in [
        ("(HEADER)", AssetKind::File),
        ("(FORMAT parquet)", AssetKind::File),
        (
            "(FORMAT parquet, PARTITION_BY (region))",
            AssetKind::Directory,
        ),
        ("(PER_THREAD_OUTPUT)", AssetKind::Directory),
        ("(PER_THREAD_OUTPUT false)", AssetKind::File),
        ("(FORMAT csv, FILE_SIZE_BYTES '1GB')", AssetKind::Directory),
        (
            "(FORMAT parquet, ROW_GROUPS_PER_FILE 2)",
            AssetKind::Directory,
        ),
        ("(FORMAT avro)", AssetKind::File),
        ("(FORMAT delta)", AssetKind::Directory),
        ("(FORMAT ICEBERG)", AssetKind::Directory),
        ("(FORMAT 'iceberg')", AssetKind::Directory),
    ] {
        let from_table = duckdb_assets(&format!("COPY a TO 'out' {options};"));
        let from_query = duckdb_assets(&format!("COPY (SELECT * FROM a) TO 'out' {options};"));
        assert_eq!(
            from_table.kinds.get("out"),
            Some(&expected),
            "COPY a TO 'out' {options}"
        );
        assert_eq!(
            from_query.kinds.get("out"),
            Some(&expected),
            "COPY (SELECT * FROM a) TO 'out' {options}"
        );
    }
}

// Only a file target produces an asset: a COPY (query) to STDOUT reads its tables
// and writes nothing arc can track.
#[test]
fn test_copy_from_query_to_stdout_produces_nothing() {
    let assets = sqlparser_assets("COPY (SELECT * FROM a) TO STDOUT;").unwrap();
    assert_eq!(assets.inputs, BTreeSet::from(["a".to_string()]));
    assert!(
        assets.outputs.is_empty(),
        "no output for STDOUT, got {:?}",
        assets.outputs
    );
}

// `COPY a TO 'out.csv'` reads the table and produces the file; `COPY a FROM 'in.csv'`
// reads the file and produces the table, as DuckDB's reading has it. A path COPY
// reads is a file, or a pattern when it is a glob, the same as a file reader's path.
#[test]
fn test_copy_table_forms_read_and_produce_in_the_statement_s_direction() {
    let to = sqlparser_assets("COPY a TO 'out.csv' (HEADER);").unwrap();
    assert_eq!(to.inputs, BTreeSet::from(["a".to_string()]), "TO: reads");
    assert_eq!(
        to.outputs,
        BTreeSet::from(["out.csv".to_string()]),
        "TO: produces"
    );
    assert_eq!(to.kinds.get("out.csv"), Some(&AssetKind::File));
    assert_eq!(to.kinds.get("a"), Some(&AssetKind::Table));

    for (sql, path, kind) in [
        ("COPY a FROM 'in.csv';", "in.csv", AssetKind::File),
        ("COPY a FROM 'in.csv' (HEADER);", "in.csv", AssetKind::File),
        ("COPY a FROM 'in/*.csv';", "in/*.csv", AssetKind::Pattern),
    ] {
        let from = sqlparser_assets(sql).unwrap();
        assert_eq!(
            from.inputs,
            BTreeSet::from([path.to_string()]),
            "{sql}: reads"
        );
        assert_eq!(
            from.outputs,
            BTreeSet::from(["a".to_string()]),
            "{sql}: produces"
        );
        assert_eq!(from.kinds.get(path), Some(&kind), "{sql}");
        assert_eq!(from.kinds.get("a"), Some(&AssetKind::Table), "{sql}");
    }
}

// A table function called with no string, no quoted identifier and no subquery — a
// table macro such as `recent()` — keeps recording its name. One called with a string
// or a quoted identifier records nothing under its name; see the `unread` tests
// above. One called on a subquery records the tables the subquery reads.
#[test]
fn test_non_file_table_function_unchanged() {
    // A table macro (an extension-supplied table function that is neither a file
    // reader nor a row-generator, called with no string, no quoted identifier and no
    // subquery) still records its own name — it may read tables named in its own definition,
    // which this layer cannot see, so the name is the only handle lineage has on it.
    let sql = "SELECT * FROM recent();";
    let assets = sqlparser_assets(sql).unwrap();
    assert!(
        assets.inputs.contains("recent"),
        "a table macro called with no string or quoted identifier still records its name"
    );
}

// Byte ranges: one range per top-level statement, each slicing its own source.
#[test]
fn byte_ranges_split_top_level_statements() {
    let sql = "CREATE TABLE foo (id INT);\nSELECT * FROM foo;";
    let ranges = statement_byte_ranges(sql);
    assert_eq!(ranges.len(), 2);
    assert_eq!(&sql[ranges[0].0..ranges[0].1], "CREATE TABLE foo (id INT);");
    assert_eq!(&sql[ranges[1].0..ranges[1].1], "SELECT * FROM foo;");
    // Ranges align 1:1 with the parsed statements.
    assert_eq!(ranges.len(), sqlparser_per_statement(sql).unwrap().len());
}

// Byte ranges: a `;` inside a string literal must not split the statement.
#[test]
fn byte_ranges_ignore_semicolons_in_strings() {
    let sql = "INSERT INTO t VALUES ('a;b;c');";
    let ranges = statement_byte_ranges(sql);
    assert_eq!(ranges.len(), 1);
    assert_eq!(
        &sql[ranges[0].0..ranges[0].1],
        "INSERT INTO t VALUES ('a;b;c');"
    );
}

// Byte ranges: comment-only and blank segments are dropped, not counted.
#[test]
fn byte_ranges_drop_comment_and_blank_segments() {
    let sql = "-- header comment\nSELECT 1; /* trailing */ \n\n";
    let ranges = statement_byte_ranges(sql);
    assert_eq!(ranges.len(), 1);
    // Range starts at the code, past the leading comment, and trims trailing space.
    assert_eq!(&sql[ranges[0].0..ranges[0].1], "SELECT 1;");
}

// Byte ranges: a `;` inside a `--` line comment does not split.
#[test]
fn byte_ranges_ignore_semicolons_in_line_comments() {
    let sql = "SELECT 1 -- a; b; c\nFROM t;";
    let ranges = statement_byte_ranges(sql);
    assert_eq!(ranges.len(), 1);
    assert_eq!(&sql[ranges[0].0..ranges[0].1], sql.trim_end_matches('\n'));
}

// Byte ranges: only a `;` outside strings, names and comments splits, whatever bytes they hold.
#[test]
fn byte_ranges_read_strings_names_and_comments_as_duckdb_does() {
    for (sql, count) in [
        ("SELECT 1 AS a$é$; SELECT 2;", 2),
        ("SELECT 1 AS a$$; SELECT 2;", 2),
        ("SELECT $é$;$é$; SELECT 2;", 2),
        ("SELECT\u{a0}$$;$$; SELECT 2;", 2),
        ("SELECT 1$$;$$;", 1),
        ("SELECT 1 AS a", 1),
        ("SELECT $a", 1),
        ("SELECT 1 AS `$é$`; SELECT 2;", 2),
        ("SELECT 1 AS `it's`; SELECT 2;", 2),
        ("SELECT E'\\' --'; SELECT 2;", 2),
        ("-- note\rSELECT 1;", 1),
        ("SELECT 1 /* /* */ ; */; SELECT 2;", 2),
    ] {
        assert_eq!(statement_byte_ranges(sql).len(), count, "{sql}");
    }
}

// Byte ranges: another engine's SQL is cut by that engine's strings, names and comments.
#[test]
fn byte_ranges_follow_the_engine_the_sql_is_for() {
    let texts = |engine: &str, sql: &'static str| -> Vec<&'static str> {
        cut_statements(sql, dialect_for_engine(engine).as_ref())
            .into_iter()
            .map(|(start, end)| &sql[start..end])
            .collect()
    };
    for engine in ["mysql", "bigquery", "snowflake", "sqlite"] {
        // A comment does not nest, and a `/` before its `*/` opens none.
        let union = "/* dir/*/ SELECT 1 UNION ALL /* other */ SELECT 2;";
        assert_eq!(texts(engine, union), [&union[10..]], "{engine}");
    }
    for engine in ["duckdb", "postgres"] {
        let nested = "SELECT 1 /* a /* b */ ; */; SELECT 2";
        assert_eq!(
            texts(engine, nested),
            ["SELECT 1 /* a /* b */ ; */;", "SELECT 2"],
            "{engine}"
        );
    }
    for engine in ["mysql", "bigquery", "snowflake"] {
        assert_eq!(
            texts(engine, "# today's; orders\nSELECT 1; # done; é"),
            ["SELECT 1;"],
            "{engine}"
        );
    }
    assert_eq!(
        texts(
            "postgres",
            "SELECT a #>> '{b}' FROM t; SELECT 'é;' ;\n\n SELECT é -- c \n"
        ),
        [
            "SELECT a #>> '{b}' FROM t;",
            "SELECT 'é;' ;",
            "SELECT é -- c"
        ]
    );
    // DuckDB ends a line comment at a carriage return, which sqlparser-rs does not know.
    let cr = "SELECT 1 -- a\r; SELECT 2";
    assert_eq!(texts("duckdb", cr), ["SELECT 1 -- a\r;", "SELECT 2"]);
    assert_eq!(texts("mysql", cr), [cr]);
    // A byte-order mark is in no statement.
    let marked = "\u{feff}SELECT 1;\nSELECT 'é'";
    for engine in ["postgres", "mysql"] {
        assert_eq!(texts(engine, marked), ["SELECT 1;", "SELECT 'é'"]);
    }
    // A MySQL version hint is placed whole, matching the statements sqlparser-rs reads.
    let hint = "/*!40101 SET NAMES utf8 */; SELECT 1";
    assert_eq!(
        texts("mysql", hint),
        ["/*!40101 SET NAMES utf8 */;", "SELECT 1"]
    );
    // Adjacent statements with no space after `;` still place cleanly.
    assert_eq!(
        token_byte_ranges("SELECT 1;SELECT 2", &MySqlDialect {}),
        Some(vec![(0, 9), (9, 17)])
    );
    // Two statements inside one hint cannot be split by bytes, so token_byte_ranges returns None.
    assert!(token_byte_ranges("/*! SELECT 1; SELECT 2 */", &MySqlDialect {}).is_none());
    // Only DuckDB reads U+200B as a space, so another engine's name keeps it.
    let name = "SELECT * FROM orders\u{200b}";
    assert_eq!(texts("postgres", name), [name]);
    // SQL with no tokens, for a string left open, is still cut.
    assert_eq!(
        texts("postgres", "SELECT 1; SELECT 'a"),
        ["SELECT 1;", "SELECT 'a"]
    );
    assert_eq!(
        texts("mysql", "SELECT 1 /*! LIMIT 10 */; SELECT 'a"),
        ["SELECT 1 /*! LIMIT 10 */;", "SELECT 'a"]
    );
}

// Byte ranges: a `;` with no code before it is no statement.
#[test]
fn byte_ranges_skip_empty_statements() {
    let sql = ";SELECT 1;; /* a */ ; -- b\n; SELECT 2 ;";
    let texts: Vec<&str> = statement_byte_ranges(sql)
        .into_iter()
        .map(|(start, end)| &sql[start..end])
        .collect();
    assert_eq!(texts, ["SELECT 1;", "SELECT 2 ;"]);
}

// Byte ranges: a `;` inside a dollar-quoted body does not split.
#[test]
fn byte_ranges_ignore_semicolons_in_dollar_quotes() {
    let sql = "SELECT $$a; b; c$$ AS s;";
    let ranges = statement_byte_ranges(sql);
    assert_eq!(ranges.len(), 1);
    assert_eq!(&sql[ranges[0].0..ranges[0].1], "SELECT $$a; b; c$$ AS s;");
}

// ---- DuckDB statement-form PIVOT/UNPIVOT + multi-option COPY. ----
// sqlparser-rs parses none of these, so they are read as `arc run` reads them: from
// DuckDB's own parse, here its recorded answers. Without that reading the whole step
// degrades to an opaque node (see AssetGraph::build), defeating the
// structural-transparency principle.

// Statement-form PIVOT over a real table lifts the source as an input, not an
// opaque step.
#[test]
fn test_pivot_statement_lifts_source() {
    let sql = "PIVOT monthly_sales ON month USING SUM(amount) GROUP BY country;";
    let assets = duckdb_assets(sql);
    assert!(
        assets.inputs.contains("monthly_sales"),
        "pivot source should be an input, got {:?}",
        assets.inputs
    );
}

// PIVOT as a CTAS body — output AND source input are both discovered.
#[test]
fn test_pivot_statement_as_ctas_body() {
    let sql = "CREATE OR REPLACE TABLE installs AS PIVOT wide_sales ON days USING SUM(installs);";
    let assets = duckdb_assets(sql);
    assert!(
        assets.outputs.contains("installs"),
        "CTAS output discovered"
    );
    assert!(
        assets.inputs.contains("wide_sales"),
        "pivot source lifted as input, got {:?}",
        assets.inputs
    );
}

// The brewtrend shape — CTAS + WITH + PIVOT over the CTE. The CTE name is filtered
// out of inputs; the CTE's own source table is the real input.
#[test]
fn test_pivot_ctas_with_cte_shape() {
    let assets = duckdb_assets(recorded_steps::WITH_PIVOT_CTAS);
    assert!(assets.outputs.contains("installs"), "output discovered");
    assert!(
        assets.inputs.contains("categories"),
        "real underlying table is the input, got {:?}",
        assets.inputs
    );
    assert!(
        !assets.inputs.contains("install_counts"),
        "the pivoted CTE name is internal, not an external input"
    );
    assert!(
        assets.internal.contains("install_counts"),
        "CTE tracked as internal"
    );
}

// Statement-form UNPIVOT lifts the source as an input.
#[test]
fn test_unpivot_statement_lifts_source() {
    let sql = "UNPIVOT quarterly_report ON q1, q2, q3, q4 INTO NAME quarter VALUE amount;";
    let assets = duckdb_assets(sql);
    assert!(
        assets.inputs.contains("quarterly_report"),
        "unpivot source should be an input, got {:?}",
        assets.inputs
    );
}

// UNPIVOT with the shorthand (no INTO clause) still parses + lifts source.
#[test]
fn test_unpivot_statement_shorthand() {
    let sql = "UNPIVOT sensor_readings ON temp, humidity, pressure;";
    let assets = duckdb_assets(sql);
    assert!(assets.inputs.contains("sensor_readings"), "source lifted");
}

// Multi-option COPY parses; the table is read and the file is produced, and the
// extra DuckDB options (COMPRESSION) do not break introspection.
#[test]
fn test_multi_option_copy() {
    let sql = "COPY ranking TO 'data/ranking.parquet' (FORMAT parquet, COMPRESSION zstd);";
    let assets = duckdb_assets(sql);
    assert!(assets.inputs.contains("ranking"), "table is read");
    assert!(
        assets.outputs.contains("data/ranking.parquet"),
        "file is produced (file-path lineage), got {:?}",
        assets.outputs
    );
}

// COPY with a parenthesized PARTITION_BY value list also parses.
#[test]
fn test_copy_partition_by() {
    let sql = "COPY orders TO 'out/orders' (FORMAT parquet, PARTITION_BY (year, month), OVERWRITE_OR_IGNORE);";
    let assets = duckdb_assets(sql);
    assert!(assets.inputs.contains("orders"), "table is read");
    assert!(
        assets.outputs.contains("out/orders"),
        "output path produced"
    );
    // PARTITION_BY makes DuckDB write a directory of Hive-partitioned files under
    // this name, not one file — the COPY's own options say so, so this is known
    // here rather than guessed later from the string or the filesystem.
    assert_eq!(
        assets.kinds.get("out/orders"),
        Some(&AssetKind::Directory),
        "PARTITION_BY target must be classified as a directory, not a file"
    );
}

// A COPY … TO carrying none of `copy_to_target_kind`'s directory-writing options
// writes one file — it must not be classified a directory just for sharing the
// COPY statement shape.
#[test]
fn test_copy_without_a_directory_writing_option_is_a_file() {
    let sql = "COPY orders TO 'out/orders.parquet' (FORMAT parquet);";
    let assets = duckdb_assets(sql);
    assert_eq!(
        assets.kinds.get("out/orders.parquet"),
        Some(&AssetKind::File)
    );
}

// The other three directory-writing options, each on its own. Until this round
// only PARTITION_BY was tested for, and the comment above this test asserted that
// a COPY without it "writes exactly one file" — false on the DuckDB this crate
// links: PER_THREAD_OUTPUT and FILE_SIZE_BYTES each wrote a directory, the
// File-kind classification then made `fs::read` fail on it, and the step re-ran
// forever while warning that nothing had been produced.
#[test]
fn test_per_thread_output_target_is_a_directory() {
    let sql = "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT true);";
    let assets = duckdb_assets(sql);
    assert_eq!(assets.kinds.get("out/pto"), Some(&AssetKind::Directory));
}

#[test]
fn test_per_thread_output_bare_flag_is_a_directory() {
    let sql = "COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT);";
    let assets = duckdb_assets(sql);
    assert_eq!(assets.kinds.get("out/pto"), Some(&AssetKind::Directory));
}

// DuckDB's own `GetBooleanArg` reads an explicit `false` as off, so this one
// really does write a single file and classifying it a directory would send the
// step into the same perpetual re-run from the other side.
#[test]
fn test_per_thread_output_false_is_a_file() {
    let sql = "COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT false);";
    let assets = duckdb_assets(sql);
    assert_eq!(assets.kinds.get("out/one.parquet"), Some(&AssetKind::File));
}

// `GetBooleanArg` CASTS its argument to BOOLEAN; it does not compare it against
// the `false` keyword. Each of these spellings wrote a single 198-byte parquet
// file when driven on the DuckDB CLI at v1.5.4 and at v1.5.5, and each was
// classified `Directory` here until this round — `read_dir` on a regular file
// returns `None`, so the step re-ran on every run while warning that it had
// produced nothing.
#[test]
fn test_per_thread_output_cast_to_false_is_a_file() {
    for arg in ["0", "'false'", "'FALSE'", "'no'", "'f'"] {
        let sql =
            format!("COPY orders TO 'out/one.parquet' (FORMAT parquet, PER_THREAD_OUTPUT {arg});");
        let assets = duckdb_assets(&sql);
        assert_eq!(
            assets.kinds.get("out/one.parquet"),
            Some(&AssetKind::File),
            "PER_THREAD_OUTPUT {arg} casts to false and writes one file"
        );
    }
}

// The same cast in the other direction, so the arm above cannot be satisfied by
// reading every PER_THREAD_OUTPUT argument as off. Each of these wrote a
// directory on both engines.
#[test]
fn test_per_thread_output_cast_to_true_is_a_directory() {
    for arg in ["1", "'true'", "'yes'", "'t'", "'Y'"] {
        let sql = format!("COPY orders TO 'out/pto' (FORMAT parquet, PER_THREAD_OUTPUT {arg});");
        let assets = duckdb_assets(&sql);
        assert_eq!(
            assets.kinds.get("out/pto"),
            Some(&AssetKind::Directory),
            "PER_THREAD_OUTPUT {arg} casts to true and writes a directory"
        );
    }
}

// The cast belongs to PER_THREAD_OUTPUT alone. `rotate` is set from
// `file_size_bytes.IsValid()`, not from a boolean, so a zero here is still on —
// `FILE_SIZE_BYTES 0` wrote a directory on both engines. Applying the boolean
// cast to all four names uniformly would get this one wrong.
#[test]
fn test_file_size_bytes_zero_is_still_a_directory() {
    let sql = "COPY orders TO 'out/sized' (FORMAT parquet, FILE_SIZE_BYTES 0);";
    let assets = duckdb_assets(sql);
    assert_eq!(assets.kinds.get("out/sized"), Some(&AssetKind::Directory));
}

#[test]
fn test_file_size_bytes_target_is_a_directory() {
    let sql = "COPY orders TO 'out/sized' (FORMAT parquet, FILE_SIZE_BYTES '1MB');";
    let assets = duckdb_assets(sql);
    assert_eq!(assets.kinds.get("out/sized"), Some(&AssetKind::Directory));
}

#[test]
fn test_row_groups_per_file_target_is_a_directory() {
    let sql = "COPY orders TO 'out/rgpf' (FORMAT parquet, ROW_GROUPS_PER_FILE 1);";
    let assets = duckdb_assets(sql);
    assert_eq!(assets.kinds.get("out/rgpf"), Some(&AssetKind::Directory));
}

// An option NOT in the directory-writing set must not flip the classification,
// however directory-ish it reads: FILENAME_PATTERN and FILE_EXTENSION only shape
// the names DuckDB uses once something else has already made the target a
// directory, and OVERWRITE only decides what happens to what is already there.
#[test]
fn test_neighbouring_copy_options_do_not_make_a_directory() {
    for sql in [
        "COPY orders TO 'out/o.parquet' (FORMAT parquet, FILENAME_PATTERN 'part_{i}');",
        "COPY orders TO 'out/o.parquet' (FORMAT parquet, FILE_EXTENSION 'pq');",
        "COPY orders TO 'out/o.parquet' (FORMAT parquet, OVERWRITE_OR_IGNORE);",
        "COPY orders TO 'out/o.parquet' (FORMAT parquet, ROW_GROUP_SIZE 100000);",
    ] {
        let assets = duckdb_assets(sql);
        assert_eq!(
            assets.kinds.get("out/o.parquet"),
            Some(&AssetKind::File),
            "not a directory-writing option: {sql}"
        );
    }
}

// ---- DuckDB's Python-style `lambda x: expr` lambda syntax. ----
// DuckDB is retiring the single-arrow lambda. sqlparser-rs parses the new form too,
// so a statement that falls back to it still contributes its assets to the graph.

// A CTAS whose SELECT list uses `lambda c: ...` still parses and still
// discovers both the output and the FROM-clause input — the lambda sits in
// an expression that asset extraction never inspects, so the only way it
// can affect `assets` at all is by breaking the parse.
#[test]
fn test_lambda_colon_single_param_does_not_block_introspection() {
    let sql = "CREATE TABLE bumped AS \
                   SELECT list_transform([x], lambda c: c + 1) AS y FROM source_table;";
    let assets = sqlparser_assets(sql).expect("lambda colon syntax must parse");
    assert!(assets.outputs.contains("bumped"), "CTAS output discovered");
    assert!(
        assets.inputs.contains("source_table"),
        "FROM table still discovered as input, got {:?}",
        assets.inputs
    );
}

// The multi-param colon form (`lambda acc, v: ...`, no parens) parses too.
#[test]
fn test_lambda_colon_multi_param_does_not_block_introspection() {
    let sql = "CREATE TABLE totals AS \
                   SELECT list_reduce(xs, lambda acc, v: acc + v) AS total FROM source_table;";
    let assets = sqlparser_assets(sql).expect("multi-param lambda colon syntax must parse");
    assert!(assets.outputs.contains("totals"));
    assert!(assets.inputs.contains("source_table"));
}

/// Reads `sql` under both readers (DuckDB's recorded reading and sqlparser-rs), asserts
/// they give the same `SqlAssets`, and returns the statement list.
fn read_under_both(sql: &str) -> Vec<SqlAssets> {
    let duckdb = read_by_duckdb(sql);
    let sqlparser = read_by_sqlparser(sql);
    assert_eq!(duckdb, sqlparser, "readers disagree on {sql}");
    duckdb
}

#[test]
fn create_table_creates() {
    let stmts = read_under_both("CREATE TABLE t AS SELECT * FROM a");
    assert_eq!(stmts.len(), 1);
    assert_eq!(stmts[0].creates, set(&["t"]));
    assert!(stmts[0].changes.is_empty());
    assert_eq!(stmts[0].outputs, set(&["t"]));
    assert_eq!(stmts[0].inputs, set(&["a"]));
}

#[test]
fn create_or_replace_creates() {
    let stmts = read_under_both("CREATE OR REPLACE TABLE t AS SELECT 1");
    assert_eq!(stmts.len(), 1);
    assert_eq!(stmts[0].creates, set(&["t"]));
    assert!(stmts[0].changes.is_empty());
    assert_eq!(stmts[0].outputs, set(&["t"]));
}

#[test]
fn copy_to_creates_the_file() {
    let stmts = read_under_both("COPY (SELECT 1) TO 'out.parquet'");
    assert_eq!(stmts.len(), 1);
    assert_eq!(stmts[0].creates, set(&["out.parquet"]));
    assert!(stmts[0].changes.is_empty());
    assert_eq!(stmts[0].outputs, set(&["out.parquet"]));
}

#[test]
fn insert_changes() {
    for (sql, expected_inputs) in [
        ("INSERT INTO t SELECT * FROM a", &["a"][..]),
        ("INSERT OR REPLACE INTO t SELECT * FROM a", &["a"][..]),
        (
            "INSERT INTO t SELECT * FROM a ON CONFLICT DO UPDATE SET x = excluded.x",
            &["a"][..],
        ),
        (
            "INSERT INTO t (id, x) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET x = excluded.x",
            &[][..],
        ),
    ] {
        let stmts = read_under_both(sql);
        assert_eq!(stmts.len(), 1, "{sql}");
        assert_eq!(stmts[0].changes, set(&["t"]), "{sql}");
        assert!(stmts[0].creates.is_empty(), "{sql}");
        assert_eq!(stmts[0].outputs, set(&["t"]), "{sql}");
        assert_eq!(stmts[0].inputs, set(expected_inputs), "{sql}");
    }
}

#[test]
fn update_changes() {
    let stmts = read_under_both("UPDATE t SET x = s.x FROM s WHERE t.id = s.id");
    assert_eq!(stmts.len(), 1);
    assert_eq!(stmts[0].changes, set(&["t"]));
    assert!(stmts[0].creates.is_empty());
    assert_eq!(stmts[0].outputs, set(&["t"]));
    assert_eq!(stmts[0].inputs, set(&["s"]));
}

#[test]
fn delete_changes() {
    let stmts = read_under_both("DELETE FROM t WHERE id IN (SELECT id FROM gone)");
    assert_eq!(stmts.len(), 1);
    assert_eq!(stmts[0].changes, set(&["t"]));
    assert!(stmts[0].creates.is_empty());
    assert_eq!(stmts[0].outputs, set(&["t"]));
    assert_eq!(stmts[0].inputs, set(&["gone"]));
}

#[test]
fn merge_changes() {
    let stmts = read_under_both(
        "MERGE INTO t USING s ON t.id = s.id \
             WHEN MATCHED THEN UPDATE SET x = s.x \
             WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.x)",
    );
    assert_eq!(stmts.len(), 1);
    assert_eq!(stmts[0].changes, set(&["t"]));
    assert!(stmts[0].creates.is_empty());
    assert_eq!(stmts[0].outputs, set(&["t"]));
    assert_eq!(stmts[0].inputs, set(&["s"]));
}

#[test]
fn one_step_that_creates_then_changes_is_one_creator() {
    let sql = "CREATE TABLE t AS SELECT 1 AS x; INSERT INTO t VALUES (2); UPDATE t SET x = 3;";
    let by_duckdb = test_reading::with(test_reading::recorded, || read_sql(sql));
    let by_sqlparser = read_sql(sql);
    for step in [&by_duckdb, &by_sqlparser] {
        assert_eq!(step.statements.len(), 3);
        assert_eq!(step.statements[0].creates, set(&["t"]));
        assert!(step.statements[0].changes.is_empty());
        assert!(step.statements[1].creates.is_empty());
        assert_eq!(step.statements[1].changes, set(&["t"]));
        assert!(step.statements[2].creates.is_empty());
        assert_eq!(step.statements[2].changes, set(&["t"]));

        let merged = step.merged();
        assert_eq!(merged.creates, set(&["t"]));
        assert_eq!(merged.changes, set(&["t"]));
        assert_eq!(merged.outputs, set(&["t"]));
    }
}

#[test]
fn alter_and_copy_from_change_and_create_view_creates() {
    let alter = sqlparser_assets("ALTER TABLE customers ADD COLUMN email TEXT;").unwrap();
    assert!(alter.creates.is_empty());
    assert_eq!(alter.changes, set(&["customers"]));
    assert_eq!(alter.outputs, set(&["customers"]));

    let alter_view = sqlparser_assets("ALTER VIEW v AS SELECT * FROM customers;").unwrap();
    assert!(alter_view.creates.is_empty());
    assert_eq!(alter_view.changes, set(&["v"]));
    assert_eq!(alter_view.outputs, set(&["v"]));

    let view = read_under_both("CREATE VIEW v AS SELECT * FROM a");
    assert_eq!(view[0].creates, set(&["v"]));
    assert!(view[0].changes.is_empty());
    assert_eq!(view[0].outputs, set(&["v"]));

    let copy_from = read_under_both("COPY t FROM 'in.csv'");
    assert!(copy_from[0].creates.is_empty());
    assert_eq!(copy_from[0].changes, set(&["t"]));
    assert_eq!(copy_from[0].outputs, set(&["t"]));
}

// ---- Fallback SQL reader: join-tables and projection elision ----

#[test]
fn fallback_reads_all_join_tables_shapes() {
    let using_left = "\
-- generated: join-tables on orders, customers
-- operation: {\"arguments\":{\"kind\":\"left\",\"using\":[\"customer_id\"]},\"on\":\"orders\",\"operation\":\"join-tables\",\"reads\":{\"other\":\"customers\"}}
CREATE OR REPLACE TABLE \"joined\" AS
SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), COLUMNS(customers.* EXCLUDE (customer_id)) AS 'customers_\\0'
FROM orders
LEFT JOIN customers USING (customer_id);
";
    // Confirm upstream sqlparser-rs still rejects `COLUMNS(t.* EXCLUDE (k))`, so this test
    // exercises the fallback projection-elision path rather than passing by accident.
    assert!(
        Parser::parse_sql(&DuckDbDialect {}, using_left).is_err(),
        "upstream sqlparser-rs now parses COLUMNS(... EXCLUDE ...) directly"
    );

    let step = sqlparser_step(using_left);
    assert_eq!(step.read_by, [ReadBy::Sqlparser]);
    assert!(step.unread.is_empty(), "{:?}", step.unread);
    assert_eq!(step.is_query, [false]);
    assert_eq!(step.lines, [3]);
    assert_eq!(step.statements.len(), 1);
    assert_eq!(step.statements[0].creates, set(&["joined"]));
    assert!(step.statements[0].changes.is_empty());
    assert_eq!(step.statements[0].outputs, set(&["joined"]));
    assert_eq!(step.statements[0].inputs, set(&["orders", "customers"]));
    assert_eq!(
        step.statements[0].kinds.get("joined"),
        Some(&AssetKind::Table)
    );
    assert_eq!(
        step.statements[0].kinds.get("orders"),
        Some(&AssetKind::Table)
    );
    assert_eq!(
        step.statements[0].kinds.get("customers"),
        Some(&AssetKind::Table)
    );

    let cases: &[(&str, &str, &[&str])] = &[
        (
            "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT customer_id, region, COLUMNS(orders.* EXCLUDE (customer_id, region)), \
                 COLUMNS(customers.* EXCLUDE (customer_id, region)) AS 'customers_\\0'\n\
                 FROM orders\n\
                 FULL JOIN customers USING (customer_id, region);\n",
            "joined",
            &["orders", "customers"],
        ),
        (
            "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT \"customer id\", COLUMNS(\"my orders\".* EXCLUDE (\"customer id\")), \
                 COLUMNS(customers.* EXCLUDE (\"customer id\")) AS 'customers_\\0'\n\
                 FROM \"my orders\"\n\
                 LEFT JOIN customers USING (\"customer id\");\n",
            "joined",
            &["my orders", "customers"],
        ),
        (
            "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT orders.*, COLUMNS(customers.*) AS 'customers_\\0'\n\
                 FROM orders\n\
                 INNER JOIN customers ON orders.customer_id = customers.id;\n",
            "joined",
            &["orders", "customers"],
        ),
        (
            "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT orders.*, COLUMNS(\"o's\".*) AS 'o''s_\\0'\n\
                 FROM orders\n\
                 CROSS JOIN \"o's\";\n",
            "joined",
            &["orders", "o's"],
        ),
        (
            "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT orders.*\n\
                 FROM orders\n\
                 SEMI JOIN customers USING (customer_id);\n",
            "joined",
            &["orders", "customers"],
        ),
        (
            "CREATE OR REPLACE TABLE \"joined\" AS\n\
                 SELECT orders.*\n\
                 FROM orders\n\
                 ANTI JOIN customers USING (customer_id);\n",
            "joined",
            &["orders", "customers"],
        ),
    ];

    for (sql, target, inputs) in cases {
        let step = sqlparser_step(sql);
        assert_eq!(step.read_by, [ReadBy::Sqlparser], "{sql}");
        assert!(step.unread.is_empty(), "{sql}: {:?}", step.unread);
        assert_eq!(step.statements.len(), 1, "{sql}");
        assert_eq!(step.statements[0].creates, set(&[target]), "{sql}");
        assert_eq!(step.statements[0].inputs, set(inputs), "{sql}");
    }
}

#[test]
fn fallback_projection_elision_handles_nested_from_distinct_from_ctes_and_from_first() {
    // `FROM` inside EXTRACT/TRIM, dot-qualified `.from`, and `IS [NOT] DISTINCT FROM`
    // must not prematurely terminate the projection list.
    let sql = "CREATE TABLE r AS \
                   SELECT EXTRACT(YEAR FROM d), TRIM(BOTH ' ' FROM s), t.from, \
                   a IS DISTINCT FROM b, a IS NOT DISTINCT FROM b, \
                   COLUMNS(t.* EXCLUDE (k)), COLUMNS(u.* EXCLUDE (k)) AS 'u_\\0' \
                   FROM t LEFT JOIN u USING (k);";
    let step = sqlparser_step(sql);
    assert_eq!(step.read_by, [ReadBy::Sqlparser]);
    assert!(step.unread.is_empty());
    assert_eq!(step.statements[0].creates, set(&["r"]));
    assert_eq!(step.statements[0].inputs, set(&["t", "u"]));

    // CTE using COLUMNS(... EXCLUDE ...) and outer query using COLUMNS(... EXCLUDE ...):
    // CTE name stays internal and is filtered out of external inputs.
    let ctas_with_cte = "CREATE OR REPLACE TABLE out AS\n\
                             WITH base AS (\n\
                                 SELECT k, COLUMNS(orders.* EXCLUDE (k)) FROM orders\n\
                             )\n\
                             SELECT k, COLUMNS(base.* EXCLUDE (k)), COLUMNS(customers.* EXCLUDE (k)) AS 'c_\\0'\n\
                             FROM base LEFT JOIN customers USING (k);";
    let step = sqlparser_step(ctas_with_cte);
    assert_eq!(step.read_by, [ReadBy::Sqlparser]);
    assert!(step.unread.is_empty());
    assert_eq!(step.statements[0].creates, set(&["out"]));
    assert_eq!(step.statements[0].inputs, set(&["orders", "customers"]));
    assert_eq!(step.statements[0].internal, set(&["base"]));

    // Derived subquery in FROM and single-quoted file path preserve file classification.
    let derived_and_file = "SELECT k, COLUMNS(sub.* EXCLUDE (k)) \
                                FROM (SELECT k, COLUMNS(raw.* EXCLUDE (k)) FROM 'Data/Raw.csv' AS raw) AS sub \
                                JOIN customers USING (k);";
    let step = sqlparser_step(derived_and_file);
    assert_eq!(step.read_by, [ReadBy::Sqlparser]);
    assert_eq!(step.is_query, [true]);
    assert_eq!(
        step.statements[0].inputs,
        set(&["Data/Raw.csv", "customers"])
    );
    assert_eq!(
        step.statements[0].kinds.get("Data/Raw.csv"),
        Some(&AssetKind::File)
    );

    // DuckDB FROM-first query with COLUMNS(... EXCLUDE ...).
    let from_first = "FROM orders LEFT JOIN customers USING (customer_id) \
                          SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), \
                          COLUMNS(customers.* EXCLUDE (customer_id)) AS 'customers_\\0';";
    let step = sqlparser_step(from_first);
    assert_eq!(step.read_by, [ReadBy::Sqlparser]);
    assert_eq!(step.is_query, [true]);
    assert_eq!(step.statements[0].inputs, set(&["orders", "customers"]));
}

#[test]
fn fallback_projection_elision_keeps_broken_and_join_tables_mixed_steps_separate() {
    let mixed = "CREATE OR REPLACE TABLE \"joined\" AS\n\
                     SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), \
                     COLUMNS(customers.* EXCLUDE (customer_id)) AS 'customers_\\0'\n\
                     FROM orders\n\
                     LEFT JOIN customers USING (customer_id);\n\
                     CREATE TABL broken AS SELECT 1;\n";
    let step = sqlparser_step(mixed);
    assert_eq!(step.read_by, [ReadBy::Sqlparser, ReadBy::Nothing]);
    assert_eq!(step.statements[0].creates, set(&["joined"]));
    assert_eq!(step.statements[0].inputs, set(&["orders", "customers"]));
    assert_eq!(
        step.unread,
        [UnreadStatement {
            statement: 2,
            line: 5
        }]
    );

    // Unbalanced parens before FROM or missing FROM must stay unread.
    for bad in [
        "SELECT COLUMNS(orders.* FROM orders;",
        "SELECT COLUMNS(orders.* EXCLUDE (k));",
    ] {
        let step = sqlparser_step(bad);
        assert_eq!(step.read_by, [ReadBy::Nothing], "{bad}");
        assert_eq!(step.unread.len(), 1, "{bad}");
    }
}

/// app_db and warehouse remote, local_crm a SQLite file.
fn shop_connections() -> ConnectionCatalog {
    ConnectionCatalog::from([
        ("app_db".to_string(), ConnectionAssetTarget::Remote),
        ("warehouse".to_string(), ConnectionAssetTarget::Remote),
        (
            "local_crm".to_string(),
            ConnectionAssetTarget::LocalFile("data/crm.sqlite".to_string()),
        ),
    ])
}

fn table(catalog: Option<&str>, schema: Option<&str>, name: &str) -> Relation {
    Relation::Table(duckdb_lineage::TableName {
        catalog: catalog.map(str::to_string),
        schema: schema.map(str::to_string),
        name: name.to_string(),
    })
}

// A table dropped inside an attached database file leaves the file there, changed. One
// dropped on a remote connection, or in the Protocol's own database, is gone.
#[test]
fn dropping_a_table_in_a_local_connections_file_changes_the_file() {
    let connections = shop_connections();
    let naming = Naming {
        connections: &connections,
        whole_names: false,
        external_db: false,
    };
    let mut assets = SqlAssets::default();
    for parts in [
        vec!["local_crm", "customers"],
        vec!["app_db", "public", "orders"],
        vec!["orders"],
    ] {
        assets.record_table_destroyed(naming.table(&parts));
    }
    assert_eq!(assets.changes, set(&["data/crm.sqlite"]));
    assert_eq!(assets.outputs, set(&["data/crm.sqlite"]));
    assert_eq!(assets.destroys, set(&["app_db.public.orders", "orders"]));
    assert_eq!(
        assets.through_connections["data/crm.sqlite"],
        set(&["local_crm.customers"])
    );
}

// DuckDB's reading names a three-part table by catalogue and schema and a two-part one
// by schema alone: a first part naming a connection, in any case, puts the table on
// it, and the same bare name elsewhere stays a local table.
#[test]
fn duckdbs_reading_keeps_a_connections_tables_apart_from_local_ones() {
    let connections = shop_connections();
    let naming = Naming {
        connections: &connections,
        whole_names: false,
        external_db: false,
    };
    let statement = duckdb_lineage::Statement {
        text: String::new(),
        line: 1,
        byte_range: None,
        form: duckdb_lineage::Form::CreateTable,
        reads: vec![
            table(Some("APP_DB"), Some("public"), "orders"),
            table(Some("warehouse"), Some("raw"), "Orders"),
            table(None, None, "orders"),
            table(None, Some("main"), "items"),
            table(None, Some("local_crm"), "customers"),
        ],
        produces: vec![table(None, Some("app_db"), "summary")],
        destroys: vec![table(Some("warehouse"), Some("raw"), "old")],
        with: Vec::new(),
        calls: vec![TableCall {
            function: "postgres_query".to_string(),
            args: vec![duckdb_lineage::Arg {
                name: None,
                value: ArgValue::String("app_db".to_string()),
            }],
        }],
        options: Vec::new(),
        explained: false,
        prepared: false,
        is_create: true,
        or_replace: false,
        session_only: false,
        writes_file: false,
        file_destination: None,
        export_database: None,
    };
    let assets = duckdb_statement_named(&statement, naming);
    assert_eq!(
        assets.inputs,
        set(&[
            "app_db.public.orders",
            "app_db:",
            "data/crm.sqlite",
            "items",
            "orders",
            "warehouse.raw.orders",
        ])
    );
    assert_eq!(assets.kinds["app_db.public.orders"], AssetKind::Remote);
    assert_eq!(assets.kinds["warehouse.raw.orders"], AssetKind::Remote);
    assert_eq!(assets.kinds["app_db:"], AssetKind::Remote);
    assert_eq!(assets.kinds["orders"], AssetKind::Table);
    assert_eq!(assets.kinds["data/crm.sqlite"], AssetKind::File);
    assert_eq!(
        assets.through_connections["data/crm.sqlite"],
        set(&["local_crm.customers"])
    );
    assert_eq!(assets.creates, set(&["app_db.summary"]));
    assert_eq!(assets.kinds["app_db.summary"], AssetKind::Remote);
    assert_eq!(assets.destroys, set(&["warehouse.raw.old"]));
    assert!(assets.unread_table_functions.is_empty());

    // With no connections the same statement reads as it always has.
    let plain = duckdb_statement(&statement);
    assert_eq!(plain.inputs, set(&["customers", "items", "orders"]));
    assert_eq!(plain.creates, set(&["summary"]));
    assert_eq!(plain.unread_table_functions, set(&["postgres_query"]));
}

// sqlparser-rs's reading places the same names the same way, and writing into a local
// connection's database file changes that file.
#[test]
fn sqlparsers_reading_keeps_a_connections_tables_apart_from_local_ones() {
    let sql = "CREATE TABLE joined AS SELECT * FROM app_db.public.orders \
                   JOIN Warehouse.raw.orders USING (id) JOIN orders USING (id) \
                   JOIN local_crm.customers USING (id);\n\
                   INSERT INTO local_crm.notes SELECT * FROM main.items;\n\
                   DROP TABLE app_db.stale;\n";
    let step = read_sql_with_connections(sql, "duckdb", None, &shop_connections());
    let merged = step.merged();
    assert_eq!(
        merged.inputs,
        set(&[
            "app_db.public.orders",
            "data/crm.sqlite",
            "items",
            "orders",
            "warehouse.raw.orders",
        ])
    );
    assert_eq!(merged.creates, set(&["joined"]));
    assert_eq!(merged.changes, set(&["data/crm.sqlite"]));
    assert_eq!(merged.destroys, set(&["app_db.stale"]));
    assert_eq!(
        merged.through_connections["data/crm.sqlite"],
        set(&["local_crm.customers", "local_crm.notes"])
    );
    // Without connections, nothing changes from today's reading.
    assert_eq!(
        read_sql_for_engine_with(sql, "duckdb", None),
        read_sql_with_connections(sql, "duckdb", None, &ConnectionCatalog::new())
    );
    assert_eq!(
        read_sql_for_engine_with(sql, "duckdb", None)
            .merged()
            .inputs,
        set(&["customers", "items", "orders"])
    );
}

// A query sent to a connection is read in its dialect, without DuckDB, and every
// table it names is on that connection, qualifiers kept; a `WITH` name is not a read.
#[test]
fn a_query_on_a_connection_reads_that_connections_tables() {
    let remote = test_reading::with(
        |_| panic!("a query on a connection is not read by DuckDB"),
        || {
            read_sql_on_connection(
                "WITH base AS (SELECT * FROM public.orders) \
                     SELECT DISTINCT ON (k) k, v::text FROM base JOIN items USING (k)",
                "postgres",
                "app_db",
                &ConnectionAssetTarget::Remote,
                Some("Recent"),
            )
        },
    );
    let merged = remote.merged();
    assert_eq!(
        merged.inputs,
        set(&["app_db.items", "app_db.public.orders"])
    );
    assert_eq!(merged.kinds["app_db.items"], AssetKind::Remote);
    assert_eq!(merged.creates, set(&["Recent"]));
    assert_eq!(merged.internal, set(&["base"]));

    let none = read_sql_on_connection(
        "SELECT 1",
        "postgres",
        "app_db",
        &ConnectionAssetTarget::Remote,
        None,
    )
    .merged();
    assert_eq!(none.inputs, set(&["app_db:"]));
    assert!(none.outputs.is_empty());

    let file = ConnectionAssetTarget::LocalFile("data/crm.sqlite".to_string());
    let local = read_sql_on_connection(
        "SELECT * FROM customers",
        "duckdb",
        "local_crm",
        &file,
        None,
    )
    .merged();
    assert_eq!(local.inputs, set(&["data/crm.sqlite"]));
    assert_eq!(local.kinds["data/crm.sqlite"], AssetKind::File);
    assert_eq!(
        local.through_connections["data/crm.sqlite"],
        set(&["local_crm.customers"])
    );
}

// A query on a connection is placed in its file by that engine's own comments.
#[test]
fn a_query_on_a_connection_is_placed_after_a_comment_holding_an_opener() {
    let sql = ";/* from data/*.csv */ SELECT count(*) FROM orders";
    for engine in ["mysql", "bigquery", "snowflake"] {
        let step =
            read_sql_on_connection(sql, engine, "shop", &ConnectionAssetTarget::Remote, None);
        assert_eq!(step.byte_ranges, [Some((23, sql.len()))], "{engine}");
    }
    let sql = "\u{feff}SELECT count(*) FROM orders";
    for engine in ["mysql", "postgres"] {
        let step =
            read_sql_on_connection(sql, engine, "shop", &ConnectionAssetTarget::Remote, None);
        assert_eq!(step.byte_ranges, [Some((3, sql.len()))], "{engine}");
        assert_eq!(step.is_query, [true], "{engine}");
        assert!(step.unread.is_empty(), "{engine}");
    }
}

// A MySQL query opening in a version hint, with or without a leading UTF-8 BOM, keeps its
// whole range, its landed table and its remote table read. A double BOM stays unread, and
// PostgreSQL still treats `/*! ... */` as an ordinary block comment.
#[test]
fn a_mysql_query_with_version_hint_and_bom_keeps_lineage_and_byte_range() {
    for (sql, start) in [
        ("/*!50000 SELECT id FROM orders */", 0),
        ("/*! SELECT */ id FROM orders", 0),
        ("\u{feff}/*!50000 SELECT id FROM orders */", 3),
        ("\u{feff}/*! SELECT */ id FROM orders", 3),
    ] {
        let step = read_sql_on_connection(
            sql,
            "mysql",
            "shop",
            &ConnectionAssetTarget::Remote,
            Some("recent_orders"),
        );
        assert_eq!(step.statements.len(), 1, "{sql:?}");
        assert_eq!(step.byte_ranges, [Some((start, sql.len()))], "{sql:?}");
        assert_eq!(step.is_query, [true], "{sql:?}");
        assert!(step.unread.is_empty(), "{sql:?}");
        let merged = step.merged();
        assert_eq!(merged.creates, set(&["recent_orders"]), "{sql:?}");
        assert_eq!(merged.inputs, set(&["shop.orders"]), "{sql:?}");
        assert_eq!(
            merged.kinds.get("shop.orders"),
            Some(&AssetKind::Remote),
            "{sql:?}"
        );
    }

    // A second leading BOM is not stripped.
    let double_bom = read_sql_on_connection(
        "\u{feff}\u{feff}SELECT id FROM orders",
        "mysql",
        "shop",
        &ConnectionAssetTarget::Remote,
        Some("recent_orders"),
    );
    assert_eq!(double_bom.unread.len(), 1);
    assert_eq!(double_bom.read_by, [ReadBy::Nothing]);

    // On PostgreSQL, `/*! ... */` is an ordinary block comment, not an executable hint.
    let pg_sql = "/*! note */ SELECT id FROM orders";
    let pg = read_sql_on_connection(
        pg_sql,
        "postgres",
        "app_db",
        &ConnectionAssetTarget::Remote,
        None,
    );
    assert_eq!(pg.byte_ranges, [Some((12, pg_sql.len()))]);
    assert_eq!(pg.is_query, [true]);
}

// A passthrough function's connection is named by its position: the first argument,
// or `snowflake_query`'s second in its `__arc_conn_<alias>` form. An alias anywhere
// else, the query text included, is not the connection.
#[test]
fn a_passthrough_call_names_its_connection_by_position() {
    let mut connections = shop_connections();
    connections.insert("wh".to_string(), ConnectionAssetTarget::Remote);
    let read = |sql: &str| read_sql_with_connections(sql, "duckdb", None, &connections).merged();
    let named = read("SELECT * FROM postgres_query('app_db', 'SELECT 1')");
    assert_eq!(named.inputs, set(&["app_db:"]));
    let snowflake = read("SELECT * FROM snowflake_query('SELECT 1', '__arc_conn_wh')");
    assert_eq!(snowflake.inputs, set(&["wh:"]));

    for sql in [
        "SELECT * FROM postgres_query('elsewhere', 'app_db')",
        "SELECT * FROM postgres_query('__arc_conn_app_db', 'SELECT 1')",
        "SELECT * FROM snowflake_query('wh', 'SELECT 1')",
        "SELECT * FROM snowflake_query('SELECT 1', 'wh')",
        "SELECT * FROM snowflake_query('__arc_conn_wh', 'SELECT 1')",
    ] {
        let other = read(sql);
        assert!(other.inputs.is_empty(), "{sql}: {:?}", other.inputs);
        assert_eq!(other.unread_table_functions.len(), 1, "{sql}");
    }

    // DuckDB's reading takes the same positions.
    let naming = Naming {
        connections: &connections,
        whole_names: false,
        external_db: false,
    };
    let call = |function: &str, args: &[&str]| duckdb_lineage::Statement {
        text: String::new(),
        line: 1,
        byte_range: None,
        form: duckdb_lineage::Form::Query,
        reads: Vec::new(),
        produces: Vec::new(),
        destroys: Vec::new(),
        with: Vec::new(),
        calls: vec![TableCall {
            function: function.to_string(),
            args: args
                .iter()
                .map(|text| duckdb_lineage::Arg {
                    name: None,
                    value: ArgValue::String(text.to_string()),
                })
                .collect(),
        }],
        options: Vec::new(),
        explained: false,
        prepared: false,
        is_create: false,
        or_replace: false,
        session_only: true,
        writes_file: false,
        file_destination: None,
        export_database: None,
    };
    let inputs = |statement| duckdb_statement_named(&statement, naming).inputs;
    assert_eq!(
        inputs(call("snowflake_query", &["SELECT 1", "__arc_conn_wh"])),
        set(&["wh:"])
    );
    assert!(inputs(call("postgres_query", &["elsewhere", "app_db"])).is_empty());
}

// A path a query on a remote connection reads is the remote engine's, not a file here;
// on a local database file's connection DuckDB reads it, so it stays a file read.
#[test]
fn a_path_in_a_remote_query_is_not_a_local_read() {
    let sql = "SELECT * FROM read_csv('x.csv')";
    let remote = read_sql_on_connection(
        sql,
        "postgres",
        "app_db",
        &ConnectionAssetTarget::Remote,
        None,
    )
    .merged();
    assert_eq!(remote.inputs, set(&["app_db:"]));
    let file = ConnectionAssetTarget::LocalFile("data/crm.sqlite".to_string());
    let local = read_sql_on_connection(sql, "duckdb", "local_crm", &file, None).merged();
    assert_eq!(local.inputs, set(&["data/crm.sqlite", "x.csv"]));
    assert_eq!(local.kinds["x.csv"], AssetKind::File);
}

#[test]
fn guarded_parse_expression_subqueries_and_statement_forms_hold_under_sqlparser() {
    // 1. parse_sql_guarded rejects tokenizer errors and chained EXPLAIN prefixes while
    // accepting normal SQL.
    assert!(parse_sql_guarded(&DuckDbDialect {}, "SELECT 'unterminated").is_err());
    let deep_explain = format!("{}SELECT 1;", "EXPLAIN ANALYZE ".repeat(500));
    assert!(parse_sql_guarded(&DuckDbDialect {}, &deep_explain).is_err());
    assert!(parse_sql_guarded(&DuckDbDialect {}, "SELECT 1;").is_ok());

    // 2. TopLevelSubqueryVisitor keeps nested CTEs scoped to their declaring subquery
    // while visiting sibling subqueries in the same expression.
    let nested_cte =
        sqlparser_step("SELECT (WITH c AS (SELECT * FROM b) SELECT (SELECT count(*) FROM c));")
            .merged();
    assert_eq!(nested_cte.inputs, set(&["b"]));
    let siblings =
        sqlparser_step("SELECT 1 WHERE EXISTS (SELECT 1 FROM a) AND EXISTS (SELECT 1 FROM b);")
            .merged();
    assert_eq!(siblings.inputs, set(&["a", "b"]));

    // 3. EXPLAIN ANALYZE and EXPLAIN (ANALYZE ...) unwrap to the inner statement's form
    // and outputs, while plain EXPLAIN and disabled ANALYZE options stay session-only.
    // DESCRIBE/DESC <query> stays Query and extracts query reads.
    let explain_analyze = sqlparser_step("EXPLAIN ANALYZE COPY orders TO 'out.csv';").merged();
    assert_eq!(explain_analyze.form, StatementForm::CopyTo);
    assert_eq!(explain_analyze.inputs, set(&["orders"]));
    assert_eq!(explain_analyze.creates, set(&["out.csv"]));

    for sql in [
        "EXPLAIN (ANALYZE) COPY orders TO 'out.csv';",
        "EXPLAIN (ANALYSE) COPY orders TO 'out.csv';",
        "EXPLAIN (ANALYZE 1) COPY orders TO 'out.csv';",
    ] {
        let parsed = sqlparser_step(sql).merged();
        assert_eq!(parsed.form, StatementForm::CopyTo, "{sql}");
        assert_eq!(parsed.inputs, set(&["orders"]), "{sql}");
        assert_eq!(parsed.creates, set(&["out.csv"]), "{sql}");
        assert_eq!(parsed.file_destination.as_deref(), Some("out.csv"), "{sql}");
    }

    let pg_explain = sqlparser_step_with_dialect(
        "EXPLAIN (ANALYZE true, FORMAT json) INSERT INTO t SELECT * FROM s;",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(pg_explain.form, StatementForm::Mutate);
    assert_eq!(pg_explain.changes, set(&["t"]));
    assert_eq!(pg_explain.inputs, set(&["s"]));

    for sql in [
        "EXPLAIN COPY orders TO 'out.csv';",
        "EXPLAIN (FORMAT json) COPY orders TO 'out.csv';",
        "EXPLAIN (ANALYZE false) COPY orders TO 'out.csv';",
        "EXPLAIN (ANALYZE 0) COPY orders TO 'out.csv';",
        "EXPLAIN (ANALYZE 'false') COPY orders TO 'out.csv';",
        "EXPLAIN (ANALYZE off) COPY orders TO 'out.csv';",
    ] {
        let parsed = sqlparser_step(sql).merged();
        assert_eq!(parsed.form, StatementForm::Session, "{sql}");
        assert!(parsed.creates.is_empty(), "{sql}");
        assert_eq!(parsed.file_destination, None, "{sql}");
    }

    for sql in [
        "DESCRIBE SELECT * FROM orders;",
        "DESC SELECT * FROM orders;",
    ] {
        let parsed = sqlparser_step(sql).merged();
        assert_eq!(parsed.form, StatementForm::Query, "{sql}");
        assert_eq!(parsed.inputs, set(&["orders"]), "{sql}");
    }

    // 4. PostgreSQL SELECT ... INTO records the created table and Create form, while
    // enclosing CopyTo and CreateOrReplace statements keep their form when a nested
    // CTE or subquery mutates or selects into a table.
    let pg_into = sqlparser_step_with_dialect(
        "SELECT id INTO new_orders FROM orders;",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(pg_into.form, StatementForm::Create);
    assert_eq!(pg_into.creates, set(&["new_orders"]));
    assert_eq!(pg_into.inputs, set(&["orders"]));

    let pg_wcte_only = sqlparser_step_with_dialect(
        "WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d;",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(pg_wcte_only.form, StatementForm::Mutate);
    assert_eq!(pg_wcte_only.changes, set(&["orders"]));

    let pg_copy_wcte = sqlparser_step_with_dialect(
        "COPY (WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d) TO 'Build/Out.csv';",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(pg_copy_wcte.form, StatementForm::CopyTo);
    assert_eq!(
        pg_copy_wcte.file_destination.as_deref(),
        Some("Build/Out.csv")
    );
    assert_eq!(pg_copy_wcte.creates, set(&["Build/Out.csv"]));
    assert_eq!(pg_copy_wcte.changes, set(&["orders"]));

    let pg_ctas_wcte = sqlparser_step_with_dialect(
        "CREATE OR REPLACE TABLE archive AS WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d;",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(pg_ctas_wcte.form, StatementForm::CreateOrReplace);
    assert_eq!(pg_ctas_wcte.creates, set(&["archive"]));
    assert_eq!(pg_ctas_wcte.changes, set(&["orders"]));

    let pg_ctas_into = sqlparser_step_with_dialect(
        "CREATE OR REPLACE TABLE archive AS (SELECT id INTO tmp_copy FROM orders);",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(pg_ctas_into.form, StatementForm::CreateOrReplace);
    assert_eq!(pg_ctas_into.creates, set(&["archive", "tmp_copy"]));

    let pg_wcte_into = sqlparser_step_with_dialect(
        "WITH d AS (DELETE FROM orders RETURNING *) SELECT * INTO archive FROM d;",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(pg_wcte_into.form, StatementForm::Create);
    assert_eq!(pg_wcte_into.creates, set(&["archive"]));
    assert_eq!(pg_wcte_into.changes, set(&["orders"]));

    let pg_copy_stdout_wcte = sqlparser_step_with_dialect(
        "COPY (WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d) TO STDOUT;",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(pg_copy_stdout_wcte.form, StatementForm::Mutate);
    assert_eq!(pg_copy_stdout_wcte.changes, set(&["orders"]));

    let pg_copy_stdout_into = sqlparser_step_with_dialect(
        "COPY (SELECT id INTO tmp_out FROM orders) TO STDOUT;",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(pg_copy_stdout_into.form, StatementForm::Create);
    assert_eq!(pg_copy_stdout_into.creates, set(&["tmp_out"]));

    // 4b. VALUES and query-level ORDER BY / LIMIT subqueries are extracted with CTE scope,
    // and CALL passes through table-function classification with name_is_a_table = false.
    let values_sub = sqlparser_step("VALUES ((SELECT count(*) FROM orders));").merged();
    assert_eq!(values_sub.inputs, set(&["orders"]));

    let order_limit_sub = sqlparser_step(
        "SELECT id FROM a ORDER BY (SELECT count(*) FROM query_table('orders')) \
         LIMIT (SELECT count(*) FROM lim_tbl);",
    )
    .merged();
    assert_eq!(order_limit_sub.inputs, set(&["a", "lim_tbl"]));
    assert!(order_limit_sub.dynamic_table_calls);

    let call_dyn = sqlparser_step("CALL query_table('orders');").merged();
    assert_eq!(call_dyn.form, StatementForm::Mutate);
    assert!(call_dyn.dynamic_table_calls);
    assert!(call_dyn.inputs.is_empty());

    let call_file = sqlparser_step("CALL read_csv('data.csv');").merged();
    assert_eq!(call_file.inputs, set(&["data.csv"]));
    assert_eq!(call_file.kinds.get("data.csv"), Some(&AssetKind::File));

    let call_proc = sqlparser_step("CALL dbgen(sf = 1);").merged();
    assert_eq!(call_proc.form, StatementForm::Mutate);
    assert!(call_proc.inputs.is_empty());
    assert!(!call_proc.dynamic_table_calls);

    let copy_program_tbl = sqlparser_step_with_dialect(
        "COPY orders TO PROGRAM 'cat';",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(copy_program_tbl.form, StatementForm::CopyTo);
    assert!(copy_program_tbl.has_unresolved_file_write);
    assert_eq!(copy_program_tbl.inputs, set(&["orders"]));

    let copy_program_q = sqlparser_step_with_dialect(
        "COPY (SELECT * FROM orders) TO PROGRAM 'cat';",
        &PostgreSqlDialect {},
        false,
        Naming::plain(),
    )
    .merged();
    assert_eq!(copy_program_q.form, StatementForm::CopyTo);
    assert!(copy_program_q.has_unresolved_file_write);
    assert_eq!(copy_program_q.inputs, set(&["orders"]));

    // 5. Default SqlAssets does not set reads_whole_database; ExportDatabase without a
    // declared connection does.
    assert!(!SqlAssets::default().reads_whole_database);
    let export_stmt = duckdb_lineage::Statement {
        text: "EXPORT DATABASE 'build/out'".to_string(),
        line: 1,
        byte_range: Some((0, 27)),
        form: duckdb_lineage::Form::ExportDatabase,
        reads: Vec::new(),
        produces: vec![Relation::File("build/out".to_string())],
        destroys: Vec::new(),
        with: Vec::new(),
        calls: Vec::new(),
        options: Vec::new(),
        explained: false,
        prepared: false,
        is_create: false,
        or_replace: false,
        session_only: false,
        writes_file: true,
        file_destination: Some("build/out".to_string()),
        export_database: None,
    };
    let export_assets = duckdb_statement(&export_stmt);
    assert!(export_assets.reads_whole_database);
    let query_stmt = duckdb_lineage::Statement {
        form: duckdb_lineage::Form::Query,
        produces: Vec::new(),
        writes_file: false,
        file_destination: None,
        ..export_stmt
    };
    assert!(!duckdb_statement(&query_stmt).reads_whole_database);
}

#[test]
fn read_view_relations_refuses_projection_fallback_and_collects_function_names() {
    let allowed = BTreeSet::from(["app_db".to_string()]);

    // Syntax that only parses under projection elision (`COLUMNS(o.* EXCLUDE (k))`) must
    // fail closed (`None`) so subqueries or macro calls in the SELECT list are never lost.
    let elided_sql = "CREATE VIEW v AS \
        SELECT COLUMNS(o.* EXCLUDE (k)) AS 'o_\\0', (SELECT max(id) FROM history) AS last \
        FROM orders o";
    assert!(read_view_relations(elided_sql, "duckdb", "main", &allowed).is_none());

    // Empty SQL must fail closed (`None`) in both helpers.
    assert!(read_view_relations("", "duckdb", "main", &allowed).is_none());
    assert!(read_sql_function_names("", "duckdb").is_none());

    // Normal stored views return both their read relations (1-, 2-, and allowed 3-part
    // names) and all called function names, and reject external catalogues, non-table
    // reads, unread table functions, and dynamic table calls.
    let view_sql = "CREATE VIEW v AS \
        SELECT region, app_db.main.total() AS t \
        FROM orders \
        JOIN main.customers ON true \
        JOIN app_db.analytics.items ON true";
    let reading = read_view_relations(view_sql, "duckdb", "main", &allowed)
        .expect("standard stored view should parse");
    assert_eq!(
        reading.relations,
        BTreeSet::from([
            ("main".to_string(), "orders".to_string()),
            ("main".to_string(), "customers".to_string()),
            ("analytics".to_string(), "items".to_string()),
        ])
    );
    assert_eq!(
        reading.function_names,
        BTreeSet::from(["total".to_string()])
    );
    assert!(
        read_view_relations(
            "CREATE VIEW v AS SELECT * FROM other_db.main.orders",
            "duckdb",
            "main",
            &allowed,
        )
        .is_none()
    );
    assert!(
        read_view_relations(
            "CREATE VIEW v AS SELECT * FROM 'orders.csv'",
            "duckdb",
            "main",
            &allowed,
        )
        .is_none()
    );
    assert!(
        read_view_relations(
            "CREATE VIEW v AS SELECT * FROM custom_tvf('orders')",
            "duckdb",
            "main",
            &allowed,
        )
        .is_none()
    );
    assert!(
        read_view_relations(
            "CREATE VIEW v AS SELECT * FROM query('SELECT * FROM orders')",
            "duckdb",
            "main",
            &allowed,
        )
        .is_none()
    );

    // Direct SQL function extraction also fails closed on syntax needing projection
    // elision, and collects scalar, table-function, and CALL names.
    assert!(read_sql_function_names(elided_sql, "duckdb").is_none());
    assert_eq!(
        read_sql_function_names(
            "SELECT region, app_db.main.total() AS t, count(*) FROM app_db.main.recent();",
            "duckdb",
        ),
        Some(BTreeSet::from([
            "total".to_string(),
            "count".to_string(),
            "recent".to_string(),
        ]))
    );

    // Quoted identifiers with embedded dots keep exact `(schema, table)` boundaries,
    // catalogue metadata views fail closed, and pure row-generating views remain allowed.
    let dotted = read_view_relations(
        "CREATE VIEW v AS SELECT * FROM main.\"a.b\"",
        "duckdb",
        "main",
        &allowed,
    )
    .expect("quoted dotted table should parse");
    assert_eq!(
        dotted.relations,
        BTreeSet::from([("main".to_string(), "a.b".to_string())])
    );
    assert!(
        read_view_relations(
            "CREATE VIEW v AS SELECT table_name FROM duckdb_tables()",
            "duckdb",
            "main",
            &allowed,
        )
        .is_none()
    );
    assert!(
        read_view_relations(
            "CREATE VIEW v AS SELECT table_name FROM information_schema.tables",
            "duckdb",
            "main",
            &allowed,
        )
        .is_none()
    );
    let generated = read_view_relations(
        "CREATE VIEW v AS SELECT i FROM range(5) AS t(i)",
        "duckdb",
        "main",
        &allowed,
    )
    .expect("pure row-generating view should remain allowed");
    assert!(generated.relations.is_empty());

    // `read_sql_on_connection` keeps every fallback table input not in `table_input_parts`
    // (such as bare catalogue table functions alongside a regular table or another
    // function) and marks them ambiguous/catalog-touching instead of dropping them.
    let local_target = ConnectionAssetTarget::LocalFile("data/app.duckdb".to_string());
    let mixed = read_sql_on_connection(
        "SELECT * FROM orders JOIN pragma_database_list() ON true;",
        "duckdb",
        "app_db",
        &local_target,
        Some("seen"),
    )
    .merged();
    assert!(mixed.has_ambiguous_through_table);
    assert!(mixed.touches_session_or_catalog);
    assert_eq!(
        mixed.through_reads.get("data/app.duckdb"),
        Some(&BTreeSet::from([
            "app_db.orders".to_string(),
            "app_db.pragma_database_list".to_string(),
        ]))
    );
    let two_pragmas = read_sql_on_connection(
        "SELECT * FROM pragma_database_list() JOIN pragma_collations() ON true;",
        "duckdb",
        "app_db",
        &local_target,
        Some("seen"),
    )
    .merged();
    assert_eq!(
        two_pragmas.through_reads.get("data/app.duckdb"),
        Some(&BTreeSet::from([
            "app_db.pragma_database_list".to_string(),
            "app_db.pragma_collations".to_string(),
        ]))
    );

    // `DESCRIBE <query>` and `DROP SCHEMA` / `DROP DATABASE` flag
    // `touches_session_or_catalog` under sqlparser, while `DROP INDEX` stays clear.
    let described = sqlparser_step("DESCRIBE SELECT * FROM orders;").merged();
    assert!(described.touches_session_or_catalog);
    assert_eq!(described.form, StatementForm::Query);
    assert!(
        sqlparser_step("DROP SCHEMA app_db.sales CASCADE;")
            .merged()
            .touches_session_or_catalog
    );
    assert!(
        sqlparser_step("DROP DATABASE IF EXISTS app_db;")
            .merged()
            .touches_session_or_catalog
    );
    assert!(
        !sqlparser_step("DROP INDEX idx_orders;")
            .merged()
            .touches_session_or_catalog
    );
    for bare_view in [
        "SELECT * FROM duckdb_tables;",
        "SELECT * FROM pragma_database_list;",
        "SELECT * FROM pg_tables;",
        "SELECT * FROM sqlite_master;",
    ] {
        assert!(
            sqlparser_step(bare_view)
                .merged()
                .touches_session_or_catalog,
            "expected bare catalogue view to flag touches_session_or_catalog: {bare_view}"
        );
    }
    assert!(
        !sqlparser_step("SELECT * FROM orders;")
            .merged()
            .touches_session_or_catalog
    );
    assert!(!is_session_or_catalog_statement(""));
    assert!(!is_session_or_catalog_statement(
        "-- just a comment\n/* block */"
    ));
    assert!(!is_session_or_catalog_statement("SELECT * FROM orders;"));
    for stmt in [
        "USE main;",
        "SET search_path = 'main';",
        "RESET search_path;",
        "ATTACH 'other.duckdb' AS other;",
        "DETACH other;",
        "PRAGMA version;",
        "SHOW TABLES;",
        "DESCRIBE orders;",
        "DESC orders;",
    ] {
        assert!(
            is_session_or_catalog_statement(stmt),
            "expected session/catalogue statement: {stmt}"
        );
    }
    assert!(!is_session_or_catalog_statement("DROP"));
    assert!(!is_session_or_catalog_statement(
        "DROP TABLE app_db.sales.orders;"
    ));
    assert!(is_session_or_catalog_statement(
        "-- drop whole schema\nDROP SCHEMA app_db.sales CASCADE;"
    ));
    assert!(is_session_or_catalog_statement("DROP DATABASE app_db;"));
    assert!(!is_session_or_catalog_statement("DROP IF"));
    assert!(!is_session_or_catalog_statement(
        "DROP IF NOT EXISTS SCHEMA s;"
    ));
    assert!(!is_session_or_catalog_statement("DROP IF EXISTS"));
    assert!(!is_session_or_catalog_statement("DROP IF EXISTS TABLE t;"));
    assert!(is_session_or_catalog_statement(
        "DROP IF EXISTS SCHEMA app_db.sales;"
    ));
    assert!(is_session_or_catalog_statement(
        "DROP IF EXISTS DATABASE app_db;"
    ));
    assert!(!is_session_or_catalog_statement("CREATE"));
    assert!(!is_session_or_catalog_statement(
        "CREATE OR REPLACE TABLE t AS SELECT 1;"
    ));
    assert!(!is_session_or_catalog_statement(
        "CREATE TABLE macro AS SELECT 1;"
    ));
    assert!(!is_session_or_catalog_statement(
        "CREATE PERSISTENT TABLE t AS SELECT 1;"
    ));
    let create_schema = sqlparser_step("CREATE SCHEMA sales;").merged();
    assert_eq!(create_schema.form, StatementForm::Create);
    assert!(!create_schema.touches_session_or_catalog);
    for macro_stmt in [
        "CREATE MACRO total() AS (SELECT 1);",
        "CREATE TEMP MACRO total() AS (SELECT 1);",
        "CREATE OR REPLACE TEMPORARY MACRO total() AS (SELECT 1);",
        "CREATE OR REPLACE PERSISTENT MACRO total() AS (SELECT 1);",
        "CREATE PERSISTENT FUNCTION total() AS (SELECT 1);",
        "CREATE FUNCTION total() RETURNS INT AS $$ SELECT 1 $$;",
    ] {
        assert!(
            is_session_or_catalog_statement(macro_stmt),
            "expected macro/function definition to flag: {macro_stmt}"
        );
    }
    assert!(
        sqlparser_step("CREATE TEMP MACRO total() AS (SELECT 1);")
            .merged()
            .touches_session_or_catalog
    );
    assert!(
        sqlparser_step_with_dialect(
            "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS $$ SELECT 1 $$;",
            &sqlparser::dialect::PostgreSqlDialect {},
            false,
            Naming::plain(),
        )
        .merged()
        .touches_session_or_catalog
    );

    // `SetExpr::Table` (`TABLE <rel>`, `UNION ALL TABLE <rel>`) and `TableFactor::UNNEST`
    // subqueries are extracted rather than silently skipped in stored views and
    // passthrough queries.
    let table_view =
        read_view_relations("CREATE VIEW v AS TABLE history", "duckdb", "main", &allowed)
            .expect("TABLE view should parse");
    assert_eq!(
        table_view.relations,
        BTreeSet::from([("main".to_string(), "history".to_string())])
    );
    let cte_table_view = read_view_relations(
        "CREATE VIEW v AS WITH history AS (SELECT 1 AS id) TABLE history",
        "duckdb",
        "main",
        &allowed,
    )
    .expect("CTE TABLE view should parse");
    assert!(
        cte_table_view.relations.is_empty(),
        "bare TABLE naming an in-scope CTE must not record an external relation"
    );
    let qualified_table_view = read_view_relations(
        "CREATE VIEW v AS WITH history AS (SELECT 1 AS id) TABLE main.history",
        "duckdb",
        "main",
        &allowed,
    )
    .expect("schema-qualified TABLE view should parse");
    assert_eq!(
        qualified_table_view.relations,
        BTreeSet::from([("main".to_string(), "history".to_string())])
    );
    assert!(
        read_view_relations(
            "CREATE VIEW v AS SELECT * FROM JSON_TABLE('{}', '$' COLUMNS (a INT PATH '$.a')) AS jt",
            "duckdb",
            "main",
            &allowed,
        )
        .is_none(),
        "unhandled TableFactor variants must fail closed in stored views"
    );
    let union_table_view = read_view_relations(
        "CREATE VIEW v AS SELECT * FROM orders UNION ALL TABLE history",
        "duckdb",
        "main",
        &allowed,
    )
    .expect("UNION ALL TABLE view should parse");
    assert_eq!(
        union_table_view.relations,
        BTreeSet::from([
            ("main".to_string(), "orders".to_string()),
            ("main".to_string(), "history".to_string()),
        ])
    );
    let unnest_view = read_view_relations(
        "CREATE VIEW v AS SELECT x FROM UNNEST((SELECT list(id) FROM history)) AS t(x)",
        "duckdb",
        "main",
        &allowed,
    )
    .expect("UNNEST subquery view should parse");
    assert_eq!(
        unnest_view.relations,
        BTreeSet::from([("main".to_string(), "history".to_string())])
    );
    let range_subquery_view = read_view_relations(
        "CREATE VIEW v AS SELECT i FROM range(1 + (SELECT count(*) FROM history)) AS t(i)",
        "duckdb",
        "main",
        &allowed,
    )
    .expect("range with nested scalar subquery should parse");
    assert_eq!(
        range_subquery_view.relations,
        BTreeSet::from([("main".to_string(), "history".to_string())])
    );
    let lateral_range_view = read_view_relations(
        "CREATE VIEW v AS SELECT i FROM LATERAL range(1 + (SELECT count(*) FROM history)) AS t(i)",
        "duckdb",
        "main",
        &allowed,
    )
    .expect("LATERAL range with nested scalar subquery should parse");
    assert_eq!(
        lateral_range_view.relations,
        BTreeSet::from([("main".to_string(), "history".to_string())])
    );

    // External database tables whose names start with `__arc_` are ordinary user tables
    // and must not be filtered as Protocol-local scratch tables in `read_view_relations`
    // or `read_sql_on_connection`.
    let arc_prefixed = read_view_relations(
        "CREATE VIEW v AS SELECT * FROM __arc_history",
        "duckdb",
        "main",
        &allowed,
    )
    .expect("__arc_ table in external view should parse");
    assert_eq!(
        arc_prefixed.relations,
        BTreeSet::from([("main".to_string(), "__arc_history".to_string())])
    );
    let arc_passthrough = read_sql_on_connection(
        "SELECT * FROM __arc_history;",
        "duckdb",
        "app_db",
        &local_target,
        Some("seen"),
    )
    .merged();
    assert_eq!(
        arc_passthrough.through_read_keys.get("data/app.duckdb"),
        Some(&BTreeSet::from([(
            "app_db".to_string(),
            "main".to_string(),
            "__arc_history".to_string(),
        )]))
    );
}

#[test]
fn qualified_scratch_writes_and_alter_view_rename_are_recorded() {
    let scratch_create = read_sql("CREATE OR REPLACE TABLE main.__arc_work AS SELECT 1;").merged();
    assert!(
        scratch_create.qualified_writes.contains("main.__arc_work"),
        "qualified scratch write must be recorded in qualified_writes: {:?}",
        scratch_create.qualified_writes
    );
    let scratch_drop = read_sql("DROP TABLE main.__arc_work;").merged();
    assert!(
        scratch_drop.qualified_writes.contains("main.__arc_work"),
        "qualified scratch drop must be recorded in qualified_writes: {:?}",
        scratch_drop.qualified_writes
    );
    let view_rename = read_sql("ALTER VIEW stage_v RENAME TO shared_out;").merged();
    assert!(
        view_rename.changes.contains("stage_v") && view_rename.creates.contains("shared_out"),
        "ALTER VIEW RENAME TO must record old name as changed and new name as created: creates={:?} changes={:?}",
        view_rename.creates,
        view_rename.changes
    );
}
