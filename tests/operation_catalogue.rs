//! `arc operation list` and `arc operation describe`: the operations arc holds,
//! and what one of them or one of arc's operators takes, asked of the real `arc`
//! binary.
//!
//! An agent or a second application that wants to write a step asks arc which
//! operations exist and what one takes, rather than reading another tool's code.
//! These tests are that question, asked through the command line:
//!
//!   1. **list** — each SQL operation followed by each explorer-facing operator
//!      (omitting the internal helpers `html_link_discover`, `ducklake_write`,
//!      and `lake_descriptor`), with one line saying what it does as text and
//!      as a JSON array carrying `kind` (`operation` or `operator`);
//!   2. **describe** — the long name, `kind`, `stage`, one sentence saying what
//!      the operation does, catalogue words (`title`, `sentence`, `aliases`),
//!      what its step reads (a table, then a column of that table) and writes
//!      (the table it makes), each role with a sentence, and a `parameters`
//!      JSON Schema that requires `where`, admits nothing else, and offers the
//!      comparisons a condition is written with without holding the condition
//!      to them;
//!   3. **describe an operator** — each operator the build holds, carrying
//!      `kind: "operator"`, `stage`, `version`, `with_schema`, what its step
//!      reads and writes by role, its `with:` schema less those roles as
//!      `parameters`, `wraps`, `example`, and (for explorer-facing operators)
//!      catalogue `title`, `sentence`, and `aliases`;
//!   4. **operator check** — `arc operator check <operator> --with '<json>'`
//!      exits 0 with resolved reads/produces assets on valid input, and exits 1
//!      with structured faults (or semver refusal) on invalid input;
//!   5. **refuse** — a name arc holds neither as an operation nor as an operator
//!      exits non-zero with nothing on stdout, and the message points at
//!      `arc operation list`;
//!   6. **help** — `arc --help` lists `operation`, `arc operation --help` lists
//!      both verbs, and `describe`'s help says it describes an operator too.
//!
//! Neither verb reads a protocol, so every run happens in an empty directory.

use std::process::{Command, Output};

use serde_json::{Value, json};

/// The long names the catalogue holds its operations under.
const FILTER_ROWS: &str = "filter-rows";
const SORT_ROWS: &str = "sort-rows";
const HIDE_COLUMN: &str = "hide-column";
const RENAME_COLUMN: &str = "rename-column";
const DERIVE_COLUMN: &str = "derive-column";
const CAST_COLUMN: &str = "cast-column";
const SUMMARISE_ROWS: &str = "summarise-rows";
const DEDUPE_ROWS: &str = "dedupe-rows";
const LIMIT_ROWS: &str = "limit-rows";
const SAMPLE_ROWS: &str = "sample-rows";
const NUMBER_ROWS: &str = "number-rows";
const FILL_ROWS: &str = "fill-rows";
const EXPAND_ROWS: &str = "expand-rows";
const PATCH_ROWS: &str = "patch-rows";
const FILL_NULLS: &str = "fill-nulls";
const JOIN_TABLES: &str = "join-tables";
const APPEND_ROWS: &str = "append-rows";
const JOIN_POSITIONAL: &str = "join-positional";
const SET_OPERATION: &str = "set-operation";
const COMPARE_TABLES: &str = "compare-tables";
const JOIN_RANGE: &str = "join-range";
const JOIN_FUZZY: &str = "join-fuzzy";
const GROUP_MATCHES: &str = "group-matches";
const MERGE_TABLES: &str = "merge-tables";
const PICK_SURVIVOR: &str = "pick-survivor";
const READ_FILE: &str = "read-file";
const PIVOT_TABLE: &str = "pivot-table";
const UNPIVOT_TABLE: &str = "unpivot-table";
const TRANSPOSE_TABLE: &str = "transpose-table";
const ROLLUP_ROWS: &str = "rollup-rows";
const WINDOW_COLUMN: &str = "window-column";
const NORMALISE_TABLE: &str = "normalise-table";
const SPLIT_TABLE: &str = "split-table";
const CORRELATE_COLUMNS: &str = "correlate-columns";
const REORDER_COLUMNS: &str = "reorder-columns";
const SPLIT_COLUMN: &str = "split-column";
const PROMOTE_HEADERS: &str = "promote-headers";
const SET_COLUMN_METADATA: &str = "set-column-metadata";
const ENCODE_COLUMN: &str = "encode-column";
const SCALE_COLUMN: &str = "scale-column";
const MAP_SCHEMA: &str = "map-schema";
const CLUSTER_VALUES: &str = "cluster-values";
const FIND_SIMILAR: &str = "find-similar";
const FIND_OUTLIERS: &str = "find-outliers";
const FIND_ITEMSETS: &str = "find-itemsets";
const EVALUATE_MODEL: &str = "evaluate-model";
const BUILD_FEATURES: &str = "build-features";
const WALK_GRAPH: &str = "walk-graph";
const FIT_REGRESSION: &str = "fit-regression";
const CLASSIFY_NEIGHBOURS: &str = "classify-neighbours";
const RESAMPLE_SERIES: &str = "resample-series";
const READ_DELIMITED: &str = "read-delimited";
const LIST_FILES: &str = "list-files";
const GENERATE_ROWS: &str = "generate-rows";
const MANAGE_DDL: &str = "manage-ddl";
const READ_COLUMNAR: &str = "read-columnar";
const READ_ELEMENTS: &str = "read-elements";
const PARSE_XML: &str = "parse-xml";
const TOKENISE_TEXT: &str = "tokenise-text";
const TRAIN_LINEAR_MODEL: &str = "train-linear-model";
const APPLY_MODEL: &str = "apply-model";
const CALIBRATE_CONFIDENCE: &str = "calibrate-confidence";
const CLUSTER_ROWS: &str = "cluster-rows";
const TEST_MEANS: &str = "test-means";
const TEST_GROUPS: &str = "test-groups";
const TEST_COUNTS: &str = "test-counts";
const SIMULATE_ROWS: &str = "simulate-rows";
const FIT_SURVIVAL: &str = "fit-survival";
const EVALUATE_DISTRIBUTION: &str = "evaluate-distribution";
const ESTIMATE_DENSITY: &str = "estimate-density";
const PARSE_ADDRESS: &str = "parse-address";
const EMBED_TEXT: &str = "embed-text";
const TRAIN_TEXT_CLASSIFIER: &str = "train-text-classifier";
const CLASSIFY_TEXT: &str = "classify-text";
const SEARCH_TEXT: &str = "search-text";
const WRITE_FILE: &str = "write-file";
const WRITE_DELIMITED: &str = "write-delimited";
const WRITE_JSON: &str = "write-json";
const WRITE_COLUMNAR: &str = "write-columnar";
const READ_YAML: &str = "read-yaml";
const READ_LOG: &str = "read-log";
const READ_ODS: &str = "read-ods";
const READ_GOOGLE_SHEET: &str = "read-google-sheet";
const READ_XML: &str = "read-xml";
const READ_HTML_TABLE: &str = "read-html-table";
const WRITE_XLSX: &str = "write-xlsx";
const WRITE_XML: &str = "write-xml";
const WRITE_HTML_TABLE: &str = "write-html-table";
const WRITE_FEED: &str = "write-feed";
const WRITE_MAP: &str = "write-map";
const MAKE_GEOMETRY: &str = "make-geometry";
const MEASURE_GEOMETRY: &str = "measure-geometry";
const BUFFER_GEOMETRY: &str = "buffer-geometry";
const TRANSFORM_GEOMETRY: &str = "transform-geometry";
const OVERLAY_GEOMETRY: &str = "overlay-geometry";
const TEST_GEOMETRY_RELATION: &str = "test-geometry-relation";
const GEOCODE_ADDRESS: &str = "geocode-address";
const GRID_CELL: &str = "grid-cell";
const ROUTE_NETWORK: &str = "route-network";
const JOIN_SPATIAL: &str = "join-spatial";
const READ_TABLE: &str = "read-table";
const QUERY_IN_DATABASE: &str = "query-in-database";

/// The operators every build holds, whether or not it can run them: a transport
/// feature gates only running `http_fetch`, `html_link_discover`, `ducklake_write`,
/// `lake_descriptor`, `reconcile`, `google_sheets_write`, `stata_write`, `statistics_read`, `pdf_read`,
/// `evtx_read` and the `opendal_*` operators,
/// `libpostal` only running `parse_international_address`, and `reduce-columns` only
/// running `reduce_columns`.
const OPERATORS: [&str; 49] = [
    "parquet_export",
    "archive_extract",
    "datapackage_describe",
    "finetype_validate",
    "frictionless_validate",
    "splink",
    "ydf",
    "ydf_analyze",
    "ydf_apply",
    "sklearn_linear",
    "model_store",
    "statsforecast",
    "surprise",
    "hmmlearn",
    "highs",
    "sklearn_mlp",
    "rules",
    "dlt",
    "umap_project",
    "uv",
    "bun",
    "uvr",
    "ducklake_publish",
    "http_fetch",
    "html_link_discover",
    "ducklake_write",
    "lake_descriptor",
    "opendal_fetch",
    "opendal_list",
    "opendal_put",
    "run_protocol",
    "convert_charset",
    "encrypt_column",
    "describe_write",
    "statistics_read",
    "pdf_read",
    "evtx_read",
    "standardise_contact",
    "parse_international_address",
    "reconcile",
    "archive_create",
    "stata_write",
    "google_sheets_write",
    "database_write",
    "mongodb_read",
    "image_embed",
    "analyse_text",
    "find_topics",
    "reduce_columns",
];

/// Internal publishing/discovery operators that remain resolvable by exact name
/// via `arc operation describe`, `arc operator describe`, and `arc operator check`,
/// but are omitted from default explorer-facing listings and searches.
const INTERNAL_OPERATORS: [&str; 3] = ["html_link_discover", "ducklake_write", "lake_descriptor"];

/// Explorer-facing operators listed in `arc operation list`, in catalogue order.
const EXPLORER_OPERATORS: [&str; 46] = [
    "parquet_export",
    "http_fetch",
    "opendal_fetch",
    "opendal_list",
    "opendal_put",
    "archive_extract",
    "datapackage_describe",
    "finetype_validate",
    "frictionless_validate",
    "splink",
    "ydf",
    "ydf_analyze",
    "ydf_apply",
    "sklearn_linear",
    "model_store",
    "statsforecast",
    "surprise",
    "hmmlearn",
    "highs",
    "sklearn_mlp",
    "rules",
    "dlt",
    "umap_project",
    "reduce_columns",
    "uv",
    "bun",
    "uvr",
    "ducklake_publish",
    "run_protocol",
    "convert_charset",
    "encrypt_column",
    "describe_write",
    "statistics_read",
    "pdf_read",
    "evtx_read",
    "standardise_contact",
    "parse_international_address",
    "reconcile",
    "archive_create",
    "stata_write",
    "google_sheets_write",
    "database_write",
    "mongodb_read",
    "image_embed",
    "analyse_text",
    "find_topics",
];

/// Every operator this build holds: [`OPERATORS`].
fn operators() -> Vec<&'static str> {
    OPERATORS.to_vec()
}

/// The keys an operation's description holds, sorted: the five every
/// description holds, its `kind` (`"operation"`), its `stage`, and the
/// catalogue's `title`, `sentence` and `aliases`.
const DESCRIPTION_KEYS: [&str; 10] = [
    "aliases",
    "kind",
    "long_name",
    "parameters",
    "reads",
    "sentence",
    "stage",
    "summary",
    "title",
    "writes",
];

/// The keys an extension-backed operation's description holds, sorted:
/// [`DESCRIPTION_KEYS`] plus its `extensions` hint.
const DESCRIPTION_KEYS_WITH_EXTENSIONS: [&str; 11] = [
    "aliases",
    "extensions",
    "kind",
    "long_name",
    "parameters",
    "reads",
    "sentence",
    "stage",
    "summary",
    "title",
    "writes",
];

/// The keys an explorer-facing operator's description holds, sorted.
const EXPLORER_OPERATOR_DESCRIPTION_KEYS: [&str; 14] = [
    "aliases",
    "example",
    "kind",
    "long_name",
    "parameters",
    "reads",
    "sentence",
    "stage",
    "summary",
    "title",
    "version",
    "with_schema",
    "wraps",
    "writes",
];

/// The keys an internal operator's description holds, sorted (omits catalogue
/// `title`, `sentence`, and `aliases`).
const INTERNAL_OPERATOR_DESCRIPTION_KEYS: [&str; 11] = [
    "example",
    "kind",
    "long_name",
    "parameters",
    "reads",
    "stage",
    "summary",
    "version",
    "with_schema",
    "wraps",
    "writes",
];

/// The role called `name` in `description[direction]`, or a failure that shows the
/// description.
fn role<'d>(description: &'d Value, direction: &str, name: &str) -> &'d Value {
    description[direction]
        .as_array()
        .unwrap_or_else(|| panic!("`{direction}` is not a list:\n{description}"))
        .iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("`{direction}` holds no role `{name}`:\n{description}"))
}

/// Each role in `description[direction]`, in order, as (name, kind, of).
fn roles(description: &Value, direction: &str) -> Vec<(String, String, Option<String>)> {
    description[direction]
        .as_array()
        .unwrap_or_else(|| panic!("`{direction}` is not a list:\n{description}"))
        .iter()
        .map(|e| {
            (
                e["name"].as_str().unwrap_or("<no name>").to_string(),
                e["kind"].as_str().unwrap_or("<no kind>").to_string(),
                e.get("of")
                    .map(|of| of.as_str().unwrap_or("<not a string>").to_string()),
            )
        })
        .collect()
}

/// `(name, kind, of)` as [`roles`] reads it, from string slices.
fn entry(name: &str, kind: &str, of: Option<&str>) -> (String, String, Option<String>) {
    (name.to_string(), kind.to_string(), of.map(String::from))
}

/// Run the real `arc` binary with `args`, in a directory that holds no protocol.
fn arc(args: &[&str]) -> Output {
    let dir = tempfile::tempdir().expect("tempdir");
    Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir.path())
        .args(args)
        .output()
        .expect("spawn arc")
}

/// Run the binary, demand success, and return its stdout.
fn arc_ok(args: &[&str]) -> String {
    let out = arc(args);
    assert!(
        out.status.success(),
        "arc {args:?} failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("stdout is UTF-8")
}

/// Run the binary and parse its stdout, all of it, as one JSON document.
fn arc_json(args: &[&str]) -> Value {
    let stdout = arc_ok(args);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("arc {args:?} stdout is not JSON ({e}):\n{stdout}"))
}

/// `text` is one sentence: it opens with a capital, ends at its one full stop,
/// and holds no line break. A panel prints it on its own line.
fn is_one_sentence(text: &str) -> bool {
    let Some(body) = text.strip_suffix('.') else {
        return false;
    };
    text.chars().next().is_some_and(char::is_uppercase)
        && !text.contains('\n')
        && !body.contains(['.', '?', '!'])
}

/// The line of `text` that opens with `word` as its own word, or a failure that
/// shows the whole text.
fn line_opening_with<'a>(text: &'a str, word: &str) -> &'a str {
    let mut matching = text.lines().filter(|line| {
        line.trim_start()
            .strip_prefix(word)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    });
    let line = matching
        .next()
        .unwrap_or_else(|| panic!("no line opens with `{word}`:\n{text}"));
    assert!(
        matching.next().is_none(),
        "more than one line opens with `{word}`:\n{text}"
    );
    line
}

/// What follows `word` on `line`, trimmed: the line's description of it.
fn description_after<'a>(line: &'a str, word: &str) -> &'a str {
    line.trim_start()
        .strip_prefix(word)
        .expect("the line opens with the word")
        .trim()
}

#[test]
fn list_prints_the_long_name_with_one_line_saying_what_it_does() {
    let stdout = arc_ok(&["operation", "list"]);

    let line = line_opening_with(&stdout, FILTER_ROWS);
    assert!(
        !description_after(line, FILTER_ROWS).is_empty(),
        "`{FILTER_ROWS}` has no description on its line:\n{stdout}"
    );
    assert!(
        stdout.lines().all(|l| !l.trim().is_empty()),
        "the listing carries a blank line:\n{stdout:?}"
    );
}

#[test]
fn list_json_is_an_array_whose_entry_holds_the_long_name() {
    let listing = arc_json(&["operation", "list", "--json"]);

    let entries = listing.as_array().expect("the listing is a JSON array");
    let entry = entries
        .iter()
        .find(|e| e["long_name"] == FILTER_ROWS)
        .unwrap_or_else(|| panic!("no entry holds `{FILTER_ROWS}`:\n{listing}"));
    assert!(
        entry["summary"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty()),
        "the entry has no summary:\n{entry}"
    );
}

#[test]
fn the_text_listing_and_the_json_listing_say_the_same_thing() {
    let text = arc_ok(&["operation", "list"]);
    let listing = arc_json(&["operation", "list", "--json"]);

    let entry = listing
        .as_array()
        .expect("the listing is a JSON array")
        .iter()
        .find(|e| e["long_name"] == FILTER_ROWS)
        .expect("the listing holds the operation");
    let summary = entry["summary"].as_str().expect("summary is a string");
    assert_eq!(
        description_after(line_opening_with(&text, FILTER_ROWS), FILTER_ROWS),
        summary,
        "the two listings disagree about what `{FILTER_ROWS}` does"
    );
}

#[test]
fn list_prints_each_operation_with_a_sentence() {
    let text = arc_ok(&["operation", "list"]);
    for op in [
        FILTER_ROWS,
        SORT_ROWS,
        HIDE_COLUMN,
        RENAME_COLUMN,
        DERIVE_COLUMN,
        CAST_COLUMN,
        SUMMARISE_ROWS,
        DEDUPE_ROWS,
        LIMIT_ROWS,
        SAMPLE_ROWS,
        NUMBER_ROWS,
        FILL_ROWS,
        EXPAND_ROWS,
        PATCH_ROWS,
        FILL_NULLS,
        JOIN_TABLES,
        APPEND_ROWS,
        JOIN_POSITIONAL,
        SET_OPERATION,
        COMPARE_TABLES,
        JOIN_RANGE,
        JOIN_FUZZY,
        GROUP_MATCHES,
        MERGE_TABLES,
        PICK_SURVIVOR,
        READ_FILE,
        PIVOT_TABLE,
        UNPIVOT_TABLE,
        TRANSPOSE_TABLE,
        ROLLUP_ROWS,
        WINDOW_COLUMN,
        NORMALISE_TABLE,
        SPLIT_TABLE,
        CORRELATE_COLUMNS,
        REORDER_COLUMNS,
        SPLIT_COLUMN,
        PROMOTE_HEADERS,
        SET_COLUMN_METADATA,
        ENCODE_COLUMN,
        SCALE_COLUMN,
        MAP_SCHEMA,
        CLUSTER_VALUES,
        FIND_SIMILAR,
        FIND_OUTLIERS,
        FIND_ITEMSETS,
        EVALUATE_MODEL,
        BUILD_FEATURES,
        WALK_GRAPH,
        FIT_REGRESSION,
        CLASSIFY_NEIGHBOURS,
        RESAMPLE_SERIES,
        READ_DELIMITED,
        LIST_FILES,
        GENERATE_ROWS,
        MANAGE_DDL,
        READ_COLUMNAR,
        READ_ELEMENTS,
        PARSE_XML,
        TOKENISE_TEXT,
        TRAIN_LINEAR_MODEL,
        APPLY_MODEL,
        CALIBRATE_CONFIDENCE,
        CLUSTER_ROWS,
        TEST_MEANS,
        TEST_GROUPS,
        TEST_COUNTS,
        SIMULATE_ROWS,
        FIT_SURVIVAL,
        EVALUATE_DISTRIBUTION,
        ESTIMATE_DENSITY,
        PARSE_ADDRESS,
        EMBED_TEXT,
        TRAIN_TEXT_CLASSIFIER,
        CLASSIFY_TEXT,
        SEARCH_TEXT,
        WRITE_FILE,
        WRITE_DELIMITED,
        WRITE_JSON,
        WRITE_COLUMNAR,
        READ_YAML,
        READ_LOG,
        READ_ODS,
        READ_GOOGLE_SHEET,
        READ_XML,
        READ_HTML_TABLE,
        WRITE_XLSX,
        WRITE_XML,
        WRITE_HTML_TABLE,
        WRITE_FEED,
        WRITE_MAP,
        MAKE_GEOMETRY,
        MEASURE_GEOMETRY,
        BUFFER_GEOMETRY,
        TRANSFORM_GEOMETRY,
        OVERLAY_GEOMETRY,
        TEST_GEOMETRY_RELATION,
        GEOCODE_ADDRESS,
        GRID_CELL,
        ROUTE_NETWORK,
        JOIN_SPATIAL,
        READ_TABLE,
        QUERY_IN_DATABASE,
    ] {
        let line = line_opening_with(&text, op);
        assert!(
            !description_after(line, op).is_empty(),
            "`{op}` has no description on its line:\n{text}"
        );
    }

    let listing = arc_json(&["operation", "list", "--json"]);
    let entries = listing.as_array().expect("the listing is a JSON array");
    for op in [
        FILTER_ROWS,
        SORT_ROWS,
        HIDE_COLUMN,
        RENAME_COLUMN,
        DERIVE_COLUMN,
        CAST_COLUMN,
        SUMMARISE_ROWS,
        DEDUPE_ROWS,
        LIMIT_ROWS,
        SAMPLE_ROWS,
        NUMBER_ROWS,
        FILL_ROWS,
        EXPAND_ROWS,
        PATCH_ROWS,
        FILL_NULLS,
        JOIN_TABLES,
        APPEND_ROWS,
        JOIN_POSITIONAL,
        SET_OPERATION,
        COMPARE_TABLES,
        JOIN_RANGE,
        JOIN_FUZZY,
        GROUP_MATCHES,
        MERGE_TABLES,
        PICK_SURVIVOR,
        READ_FILE,
        PIVOT_TABLE,
        UNPIVOT_TABLE,
        TRANSPOSE_TABLE,
        ROLLUP_ROWS,
        WINDOW_COLUMN,
        NORMALISE_TABLE,
        SPLIT_TABLE,
        CORRELATE_COLUMNS,
        REORDER_COLUMNS,
        SPLIT_COLUMN,
        PROMOTE_HEADERS,
        SET_COLUMN_METADATA,
        ENCODE_COLUMN,
        SCALE_COLUMN,
        MAP_SCHEMA,
        CLUSTER_VALUES,
        FIND_SIMILAR,
        FIND_OUTLIERS,
        FIND_ITEMSETS,
        EVALUATE_MODEL,
        BUILD_FEATURES,
        WALK_GRAPH,
        FIT_REGRESSION,
        CLASSIFY_NEIGHBOURS,
        RESAMPLE_SERIES,
        READ_DELIMITED,
        LIST_FILES,
        GENERATE_ROWS,
        MANAGE_DDL,
        READ_COLUMNAR,
        READ_ELEMENTS,
        PARSE_XML,
        TOKENISE_TEXT,
        TRAIN_LINEAR_MODEL,
        APPLY_MODEL,
        CALIBRATE_CONFIDENCE,
        CLUSTER_ROWS,
        TEST_MEANS,
        TEST_GROUPS,
        TEST_COUNTS,
        SIMULATE_ROWS,
        FIT_SURVIVAL,
        EVALUATE_DISTRIBUTION,
        ESTIMATE_DENSITY,
        PARSE_ADDRESS,
        EMBED_TEXT,
        TRAIN_TEXT_CLASSIFIER,
        CLASSIFY_TEXT,
        SEARCH_TEXT,
        WRITE_FILE,
        WRITE_DELIMITED,
        WRITE_JSON,
        WRITE_COLUMNAR,
        READ_YAML,
        READ_LOG,
        READ_ODS,
        READ_GOOGLE_SHEET,
        READ_XML,
        READ_HTML_TABLE,
        WRITE_XLSX,
        WRITE_XML,
        WRITE_HTML_TABLE,
        WRITE_FEED,
        WRITE_MAP,
        MAKE_GEOMETRY,
        MEASURE_GEOMETRY,
        BUFFER_GEOMETRY,
        TRANSFORM_GEOMETRY,
        OVERLAY_GEOMETRY,
        TEST_GEOMETRY_RELATION,
        GEOCODE_ADDRESS,
        GRID_CELL,
        ROUTE_NETWORK,
        JOIN_SPATIAL,
        READ_TABLE,
        QUERY_IN_DATABASE,
    ] {
        let entry = entries
            .iter()
            .find(|e| e["long_name"] == op)
            .unwrap_or_else(|| panic!("no entry holds `{op}`:\n{listing}"));
        assert!(
            entry["summary"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "the entry for `{op}` has no summary:\n{entry}"
        );
    }
}

#[test]
fn describe_sort_rows_returns_the_ordered_shape() {
    let description = arc_json(&["operation", "describe", SORT_ROWS]);

    assert_eq!(description["long_name"], SORT_ROWS);
    assert!(
        description["summary"].as_str().is_some_and(is_one_sentence),
        "the summary is not one sentence saying what the operation does:\n{description}"
    );

    // Reads a table, then a column of that table, and writes the table its step
    // makes, each with a sentence.
    assert_eq!(
        roles(&description, "reads"),
        [
            entry("table", "table", None),
            entry("column", "column", Some("table"))
        ],
        "`{SORT_ROWS}` reads a table, then a column of that table:\n{description}"
    );
    assert_eq!(
        roles(&description, "writes"),
        [entry("out", "table", None)],
        "`{SORT_ROWS}` writes the table its step makes:\n{description}"
    );
    for direction in ["reads", "writes"] {
        for entry in description[direction].as_array().expect("a list") {
            assert!(
                entry["description"].as_str().is_some_and(is_one_sentence),
                "`{}` has no one-sentence description:\n{entry}",
                entry["name"]
            );
        }
    }

    // Parameters: closed, one required string `order_by`, holding exactly the
    // four keys the shape names — no `title`, `enum` or `pattern`.
    let schema = &description["parameters"];
    assert_eq!(schema["type"], "object");
    assert_eq!(
        schema["required"],
        json!(["order_by"]),
        "`order_by` is the one required parameter"
    );
    assert_eq!(
        schema["additionalProperties"],
        Value::Bool(false),
        "the schema must be closed to any other key"
    );
    let properties = schema["properties"]
        .as_object()
        .expect("`properties` is an object");
    assert_eq!(
        properties.keys().collect::<Vec<_>>(),
        ["order_by"],
        "`order_by` is the one parameter the schema declares"
    );
    let order_by = &properties["order_by"];
    assert_eq!(order_by["type"], "string");
    assert_eq!(
        order_by["x-kind"], "order",
        "`order_by` does not say its value is an order:\n{order_by}"
    );
    assert_eq!(
        order_by["x-directions"],
        json!([
            { "word": "ascending", "sign": "asc" },
            { "word": "descending", "sign": "desc" },
        ]),
        "the directions offered, in order, as a word and a sign"
    );
    assert!(
        order_by["description"]
            .as_str()
            .is_some_and(|d| !d.trim().is_empty()),
        "`order_by` has no description:\n{order_by}"
    );
    let mut keys: Vec<&str> = order_by
        .as_object()
        .expect("`order_by` is an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["description", "type", "x-directions", "x-kind"],
        "`order_by` holds a key the shape does not name:\n{order_by}"
    );
}

#[test]
fn describe_holds_the_long_name_a_sentence_what_it_reads_and_writes_and_its_parameters() {
    let description = arc_json(&["operation", "describe", FILTER_ROWS]);

    let mut keys: Vec<&str> = description
        .as_object()
        .expect("a description is an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys, DESCRIPTION_KEYS,
        "the description holds a key the shape does not name:\n{description}"
    );
    assert_eq!(description["long_name"], FILTER_ROWS);
    assert!(
        description["summary"].as_str().is_some_and(is_one_sentence),
        "the summary is not one sentence saying what the operation does:\n{description}"
    );
    assert!(
        description["parameters"].is_object(),
        "`parameters` is not a JSON Schema object:\n{description}"
    );
}

#[test]
fn describe_reads_the_filters_table_then_a_column_of_it_and_writes_a_table() {
    let description = arc_json(&["operation", "describe", FILTER_ROWS]);

    // Each role as (name, kind, of), in order: the table, then its column.
    assert_eq!(
        roles(&description, "reads"),
        [
            entry("table", "table", None),
            entry("column", "column", Some("table"))
        ],
        "`{FILTER_ROWS}` reads a table, then a column of that table:\n{description}"
    );
    assert_eq!(
        roles(&description, "writes"),
        [entry("out", "table", None)],
        "`{FILTER_ROWS}` writes one table, the one its step makes:\n{description}"
    );
    assert_eq!(
        role(&description, "reads", "table")["required"],
        true,
        "a filter is recorded on a table:\n{description}"
    );
    assert_eq!(
        role(&description, "writes", "out")["required"],
        true,
        "a filter's step always makes its table:\n{description}"
    );
    for direction in ["reads", "writes"] {
        for entry in description[direction].as_array().expect("a list") {
            assert!(
                entry["description"].as_str().is_some_and(is_one_sentence),
                "`{}` has no one-sentence description:\n{entry}",
                entry["name"]
            );
            let mut keys: Vec<&str> = entry
                .as_object()
                .expect("an entry is an object")
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            let expected: &[&str] = if entry.get("of").is_some() {
                &["description", "kind", "list", "name", "of", "required"]
            } else {
                &["description", "kind", "list", "name", "required"]
            };
            assert_eq!(
                keys, expected,
                "an entry holds a key the shape does not name:\n{entry}"
            );
        }
    }
}

#[test]
fn describe_prints_each_operator_and_each_operation_in_its_own_keys() {
    let operators = operators();
    for op in operators.iter().copied().chain([
        FILTER_ROWS,
        SORT_ROWS,
        HIDE_COLUMN,
        RENAME_COLUMN,
        DERIVE_COLUMN,
        CAST_COLUMN,
        SUMMARISE_ROWS,
        DEDUPE_ROWS,
        LIMIT_ROWS,
        SAMPLE_ROWS,
        NUMBER_ROWS,
        FILL_ROWS,
        EXPAND_ROWS,
        PATCH_ROWS,
        FILL_NULLS,
        JOIN_TABLES,
        APPEND_ROWS,
        JOIN_POSITIONAL,
        SET_OPERATION,
        COMPARE_TABLES,
        JOIN_RANGE,
        JOIN_FUZZY,
        GROUP_MATCHES,
        MERGE_TABLES,
        PICK_SURVIVOR,
        READ_FILE,
        PIVOT_TABLE,
        UNPIVOT_TABLE,
        TRANSPOSE_TABLE,
        ROLLUP_ROWS,
        WINDOW_COLUMN,
        NORMALISE_TABLE,
        SPLIT_TABLE,
        CORRELATE_COLUMNS,
        REORDER_COLUMNS,
        SPLIT_COLUMN,
        PROMOTE_HEADERS,
        SET_COLUMN_METADATA,
        ENCODE_COLUMN,
        SCALE_COLUMN,
        MAP_SCHEMA,
        CLUSTER_VALUES,
        FIND_SIMILAR,
        FIND_OUTLIERS,
        FIND_ITEMSETS,
        EVALUATE_MODEL,
        BUILD_FEATURES,
        WALK_GRAPH,
        FIT_REGRESSION,
        CLASSIFY_NEIGHBOURS,
        RESAMPLE_SERIES,
        READ_DELIMITED,
        LIST_FILES,
        GENERATE_ROWS,
        MANAGE_DDL,
        READ_COLUMNAR,
        READ_ELEMENTS,
        PARSE_XML,
        TOKENISE_TEXT,
        TRAIN_LINEAR_MODEL,
        APPLY_MODEL,
        CALIBRATE_CONFIDENCE,
        CLUSTER_ROWS,
        TEST_MEANS,
        TEST_GROUPS,
        TEST_COUNTS,
        SIMULATE_ROWS,
        FIT_SURVIVAL,
        EVALUATE_DISTRIBUTION,
        ESTIMATE_DENSITY,
        PARSE_ADDRESS,
        EMBED_TEXT,
        TRAIN_TEXT_CLASSIFIER,
        CLASSIFY_TEXT,
        SEARCH_TEXT,
        WRITE_FILE,
        WRITE_DELIMITED,
        WRITE_JSON,
        WRITE_COLUMNAR,
        READ_YAML,
        READ_LOG,
        READ_ODS,
        READ_GOOGLE_SHEET,
        READ_XML,
        READ_HTML_TABLE,
        WRITE_XLSX,
        WRITE_XML,
        WRITE_HTML_TABLE,
        WRITE_FEED,
        WRITE_MAP,
        MAKE_GEOMETRY,
        MEASURE_GEOMETRY,
        BUFFER_GEOMETRY,
        TRANSFORM_GEOMETRY,
        OVERLAY_GEOMETRY,
        TEST_GEOMETRY_RELATION,
        GEOCODE_ADDRESS,
        GRID_CELL,
        ROUTE_NETWORK,
        JOIN_SPATIAL,
        READ_TABLE,
        QUERY_IN_DATABASE,
    ]) {
        let out = arc(&["operation", "describe", op]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "`arc operation describe {op}` did not exit 0:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("stdout is UTF-8");
        let description: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("`{op}` printed no one JSON object ({e}):\n{stdout}"));
        let mut keys: Vec<&str> = description
            .as_object()
            .unwrap_or_else(|| panic!("`{op}` printed no JSON object:\n{stdout}"))
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        let expected: &[&str] = if INTERNAL_OPERATORS.contains(&op) {
            &INTERNAL_OPERATOR_DESCRIPTION_KEYS
        } else if operators.contains(&op) {
            &EXPLORER_OPERATOR_DESCRIPTION_KEYS
        } else if matches!(
            op,
            READ_COLUMNAR
                | READ_ELEMENTS
                | PARSE_XML
                | TOKENISE_TEXT
                | TRAIN_LINEAR_MODEL
                | CALIBRATE_CONFIDENCE
                | TEST_MEANS
                | TEST_GROUPS
                | TEST_COUNTS
                | EVALUATE_DISTRIBUTION
                | PARSE_ADDRESS
                | EMBED_TEXT
                | TRAIN_TEXT_CLASSIFIER
                | CLASSIFY_TEXT
                | SEARCH_TEXT
                | WRITE_COLUMNAR
                | WRITE_XLSX
                | WRITE_XML
                | WRITE_HTML_TABLE
                | WRITE_FEED
                | WRITE_MAP
                | READ_YAML
                | READ_ODS
                | READ_GOOGLE_SHEET
                | READ_XML
                | READ_HTML_TABLE
                | MAKE_GEOMETRY
                | MEASURE_GEOMETRY
                | BUFFER_GEOMETRY
                | TRANSFORM_GEOMETRY
                | OVERLAY_GEOMETRY
                | TEST_GEOMETRY_RELATION
                | GEOCODE_ADDRESS
                | GRID_CELL
                | ROUTE_NETWORK
                | JOIN_SPATIAL
        ) {
            &DESCRIPTION_KEYS_WITH_EXTENSIONS
        } else {
            &DESCRIPTION_KEYS
        };
        assert_eq!(
            keys, expected,
            "`{op}` is not described in its keys, and `applied_to` is not one:\n{description}"
        );
        assert_eq!(description["long_name"], op, "`{op}`:\n{description}");
        assert!(
            description["summary"].as_str().is_some_and(is_one_sentence),
            "`{op}` has no one-sentence summary:\n{description}"
        );
        assert_eq!(
            description["parameters"]["type"], "object",
            "`{op}`: `parameters` is not a JSON Schema object:\n{description}"
        );
    }
}

#[test]
fn an_operator_description_names_what_it_wraps_and_an_example_step() {
    for op in operators() {
        let description = arc_json(&["operation", "describe", op]);
        let wraps = description["wraps"]
            .as_array()
            .unwrap_or_else(|| panic!("`{op}`: `wraps` is not a list:\n{description}"));
        for w in wraps {
            for key in ["id", "name", "url", "use"] {
                assert!(
                    w[key].as_str().is_some_and(|v| !v.is_empty()),
                    "`{op}`: a `wraps` entry has no `{key}`:\n{description}"
                );
            }
            assert!(
                w["url"].as_str().unwrap().starts_with("https://"),
                "`{op}`:\n{description}"
            );
        }
        let example = description["example"]
            .as_str()
            .unwrap_or_else(|| panic!("`{op}`: `example` is not text:\n{description}"));
        assert!(
            example.contains(&format!("op: {op}@")),
            "`{op}`'s example does not run it:\n{example}"
        );
    }
    let splink = arc_json(&["operation", "describe", "splink"]);
    let ids: Vec<&str> = splink["wraps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w["id"].as_str())
        .collect();
    assert_eq!(ids, ["splink", "duckdb"], "{splink}");
}

#[test]
fn describe_names_what_each_operators_step_reads_and_writes_by_role() {
    let splink = arc_json(&["operation", "describe", "splink"]);
    assert_eq!(
        roles(&splink, "reads"),
        [
            entry("inputs.path", "file", None),
            entry("model", "file", None)
        ],
        "splink reads each `inputs.path`, then the `model`, each a file:\n{splink}"
    );
    assert_eq!(roles(&splink, "writes"), [entry("out", "file", None)]);
    for name in ["inputs.path", "model"] {
        assert_eq!(
            role(&splink, "reads", name)["required"],
            true,
            "splink's `{name}` is required:\n{splink}"
        );
    }

    let uv = arc_json(&["operation", "describe", "uv"]);
    for (direction, name) in [("reads", "reads"), ("writes", "produces")] {
        assert_eq!(roles(&uv, direction), [entry(name, "any", None)], "{uv}");
        let r = role(&uv, direction, name);
        assert_eq!(
            (&r["list"], &r["required"], &r["min_items"]),
            (&json!(true), &json!(true), &json!(1)),
            "uv's `{name}` is a required list of at least one:\n{r}"
        );
    }

    let umap = arc_json(&["operation", "describe", "umap_project"]);
    for direction in ["reads", "writes"] {
        let fit = role(&umap, direction, "fit");
        assert_eq!(
            (&fit["kind"], &fit["required"]),
            (&json!("file"), &json!(false)),
            "umap_project {direction} `fit`, a file it runs without:\n{fit}"
        );
    }
    let columns = role(&umap, "reads", "columns");
    assert_eq!(
        (
            &columns["kind"],
            &columns["of"],
            &columns["list"],
            &columns["required"],
            &columns["min_items"]
        ),
        (
            &json!("column"),
            &json!("input"),
            &json!(true),
            &json!(true),
            &json!(1)
        ),
        "umap_project reads `columns`, a required list of columns of `input`:\n{columns}"
    );
    assert!(
        umap["parameters"]["properties"].get("columns").is_none(),
        "`columns` is a role and stays in umap_project's `parameters`:\n{umap}"
    );

    let export = arc_json(&["operation", "describe", "parquet_export"]);
    assert_eq!(
        roles(&export, "reads"),
        [
            entry("input", "table", None),
            entry("descriptor", "file", None),
            entry("carry_created_from", "file", None)
        ],
        "{export}"
    );
    assert_eq!(
        roles(&export, "writes"),
        [
            entry("dest", "file", None),
            entry("descriptor_out", "file", None)
        ],
        "{export}"
    );

    let embed = arc_json(&["operation", "describe", "image_embed"]);
    let path_column = role(&embed, "reads", "column");
    assert_eq!(
        (
            &path_column["kind"],
            &path_column["of"],
            &path_column["list"]
        ),
        (&json!("column"), &json!("input"), &json!(false)),
        "image_embed reads `column`, one column of `input`:\n{path_column}"
    );
    assert!(
        embed["parameters"]["properties"].get("column").is_none(),
        "`column` is a role and stays in image_embed's `parameters`:\n{embed}"
    );

    let subflow = arc_json(&["operation", "describe", "run_protocol"]);
    assert_eq!(
        roles(&subflow, "reads"),
        [entry("inputs", "any", None)],
        "{subflow}"
    );
    assert_eq!(
        roles(&subflow, "writes"),
        [entry("outputs", "any", None)],
        "{subflow}"
    );
}

#[test]
fn a_fetcher_reads_nothing_and_a_check_or_a_publish_writes_nothing() {
    let http = arc_json(&["operation", "describe", "http_fetch"]);
    assert_eq!(
        roles(&http, "reads"),
        [entry("body_file", "file", None)],
        "`http_fetch` reads the file it sends as a request body, and nothing else:\n{http}"
    );
    assert_eq!(roles(&http, "writes"), [entry("out", "file", None)]);
    let fetchers = [
        "html_link_discover",
        "dlt",
        "lake_descriptor",
        "opendal_fetch",
        "opendal_list",
    ];
    for op in fetchers {
        let description = arc_json(&["operation", "describe", op]);
        assert_eq!(
            description["reads"],
            json!([]),
            "`{op}` starts a branch of the graph and reads nothing:\n{description}"
        );
        assert_ne!(
            description["writes"],
            json!([]),
            "`{op}` writes what it fetches:\n{description}"
        );
    }
    for op in [
        "finetype_validate",
        "frictionless_validate",
        "ducklake_publish",
        "ducklake_write",
    ] {
        let description = arc_json(&["operation", "describe", op]);
        assert_eq!(
            description["writes"],
            json!([]),
            "`{op}` writes nothing its protocol reads:\n{description}"
        );
    }
}

#[test]
fn the_parameters_schema_requires_a_where_condition_and_admits_nothing_else() {
    let description = arc_json(&["operation", "describe", FILTER_ROWS]);
    let schema = &description["parameters"];

    assert_eq!(schema["type"], "object");
    assert_eq!(
        schema["required"],
        json!(["where"]),
        "`where` is the one required parameter"
    );
    assert_eq!(
        schema["additionalProperties"],
        Value::Bool(false),
        "the schema must be closed to any other key, as the boolean `false`"
    );
    let properties = schema["properties"]
        .as_object()
        .expect("`properties` is an object");
    assert!(
        !properties.contains_key("column"),
        "the column is what the operation is applied to, not an argument:\n{schema}"
    );
    assert_eq!(
        properties.keys().collect::<Vec<_>>(),
        ["where"],
        "`where` is the one parameter the schema declares"
    );
    let where_ = &properties["where"];
    assert_eq!(where_["type"], "string");
    assert_eq!(
        where_["x-kind"], "condition",
        "`where` does not say its value is a condition:\n{where_}"
    );
    assert!(
        where_["description"]
            .as_str()
            .is_some_and(|d| !d.trim().is_empty()),
        "`where` has no description:\n{where_}"
    );
}

#[test]
fn where_offers_six_comparisons_by_word_and_sign_and_is_not_held_to_them() {
    let description = arc_json(&["operation", "describe", FILTER_ROWS]);
    let where_ = &description["parameters"]["properties"]["where"];

    assert_eq!(
        where_["x-comparisons"],
        json!([
            { "word": "is", "sign": "=" },
            { "word": "is not", "sign": "!=" },
            { "word": "over", "sign": ">" },
            { "word": "under", "sign": "<" },
            { "word": "between", "sign": "between" },
            { "word": "is null", "sign": "is null" },
        ]),
        "the comparisons offered, in order, as a word and a sign"
    );
    // A condition is any SQL condition, recorded as written. The comparisons
    // are offered by word and are not a limit, so nothing in `where` holds the
    // value to them, or to the column: its keys are the four the shape names.
    for constraint in ["enum", "pattern"] {
        assert!(
            where_.get(constraint).is_none(),
            "`where` holds `{constraint}`, which would hold the condition to it:\n{where_}"
        );
    }
    let mut keys: Vec<&str> = where_
        .as_object()
        .expect("`where` is an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["description", "type", "x-comparisons", "x-kind"],
        "`where` holds a key that constrains or ties the condition:\n{where_}"
    );
}

#[test]
fn describing_an_operation_arc_does_not_hold_is_refused_with_nothing_on_stdout() {
    let out = arc(&["operation", "describe", "no-such-operation"]);

    assert_eq!(
        out.status.code(),
        Some(1),
        "an operation arc does not hold exits 1, the code for `cannot run`"
    );
    assert!(
        out.stdout.is_empty(),
        "nothing goes to stdout on a refusal:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no-such-operation"),
        "the message does not name the operation asked for:\n{stderr}"
    );
    assert!(
        stderr.contains("`arc operation list` prints the operations arc holds"),
        "the message does not point at `arc operation list`:\n{stderr}"
    );
}

/// `opendal_fetch` is in the catalogue in every build: a build without `opendal`
/// cannot run it, but describes it as any other build does.
#[cfg(not(feature = "opendal"))]
#[test]
fn an_operator_the_build_cannot_run_is_still_described() {
    let out = arc(&["operation", "describe", "opendal_fetch"]);

    assert_eq!(
        out.status.code(),
        Some(0),
        "describing it succeeds:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let description: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("the description is JSON");
    assert_eq!(description["long_name"], "opendal_fetch", "{description}");
}

#[test]
fn list_prints_operations_and_explorer_facing_operators_only() {
    let text = arc_ok(&["operation", "list"]);
    let listed: Vec<&str> = text
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    let expected: Vec<&str> = [
        FILTER_ROWS,
        SORT_ROWS,
        HIDE_COLUMN,
        RENAME_COLUMN,
        DERIVE_COLUMN,
        CAST_COLUMN,
        SUMMARISE_ROWS,
        DEDUPE_ROWS,
        LIMIT_ROWS,
        SAMPLE_ROWS,
        NUMBER_ROWS,
        FILL_ROWS,
        EXPAND_ROWS,
        PATCH_ROWS,
        FILL_NULLS,
        JOIN_TABLES,
        APPEND_ROWS,
        JOIN_POSITIONAL,
        SET_OPERATION,
        COMPARE_TABLES,
        JOIN_RANGE,
        JOIN_FUZZY,
        GROUP_MATCHES,
        MERGE_TABLES,
        PICK_SURVIVOR,
        READ_FILE,
        PIVOT_TABLE,
        UNPIVOT_TABLE,
        TRANSPOSE_TABLE,
        ROLLUP_ROWS,
        WINDOW_COLUMN,
        NORMALISE_TABLE,
        SPLIT_TABLE,
        CORRELATE_COLUMNS,
        REORDER_COLUMNS,
        SPLIT_COLUMN,
        PROMOTE_HEADERS,
        SET_COLUMN_METADATA,
        ENCODE_COLUMN,
        SCALE_COLUMN,
        MAP_SCHEMA,
        CLUSTER_VALUES,
        FIND_SIMILAR,
        FIND_OUTLIERS,
        FIND_ITEMSETS,
        EVALUATE_MODEL,
        BUILD_FEATURES,
        WALK_GRAPH,
        FIT_REGRESSION,
        CLASSIFY_NEIGHBOURS,
        RESAMPLE_SERIES,
        READ_DELIMITED,
        LIST_FILES,
        GENERATE_ROWS,
        MANAGE_DDL,
        READ_COLUMNAR,
        READ_ELEMENTS,
        PARSE_XML,
        TOKENISE_TEXT,
        TRAIN_LINEAR_MODEL,
        APPLY_MODEL,
        CALIBRATE_CONFIDENCE,
        CLUSTER_ROWS,
        TEST_MEANS,
        TEST_GROUPS,
        TEST_COUNTS,
        SIMULATE_ROWS,
        FIT_SURVIVAL,
        EVALUATE_DISTRIBUTION,
        ESTIMATE_DENSITY,
        PARSE_ADDRESS,
        EMBED_TEXT,
        TRAIN_TEXT_CLASSIFIER,
        CLASSIFY_TEXT,
        SEARCH_TEXT,
        WRITE_FILE,
        WRITE_DELIMITED,
        WRITE_JSON,
        WRITE_COLUMNAR,
        READ_YAML,
        READ_LOG,
        READ_ODS,
        READ_GOOGLE_SHEET,
        READ_XML,
        READ_HTML_TABLE,
        WRITE_XLSX,
        WRITE_XML,
        WRITE_HTML_TABLE,
        WRITE_FEED,
        WRITE_MAP,
        MAKE_GEOMETRY,
        MEASURE_GEOMETRY,
        BUFFER_GEOMETRY,
        TRANSFORM_GEOMETRY,
        OVERLAY_GEOMETRY,
        TEST_GEOMETRY_RELATION,
        GEOCODE_ADDRESS,
        GRID_CELL,
        ROUTE_NETWORK,
        JOIN_SPATIAL,
        READ_TABLE,
        QUERY_IN_DATABASE,
    ]
    .into_iter()
    .chain(EXPLORER_OPERATORS)
    .collect();
    assert_eq!(
        listed, expected,
        "`arc operation list` prints SQL operations and explorer-facing operators only:\n{text}"
    );
    for internal in INTERNAL_OPERATORS {
        assert!(
            !listed.contains(&internal),
            "internal operator `{internal}` must not appear in `arc operation list`"
        );
    }

    let json_entries = arc_json(&["operation", "list", "--json"]);
    let entries = json_entries.as_array().expect("JSON array");
    assert_eq!(entries.len(), expected.len());
    for entry in entries {
        let name = entry["long_name"].as_str().unwrap();
        let expected_kind = if EXPLORER_OPERATORS.contains(&name) {
            "operator"
        } else {
            "operation"
        };
        assert_eq!(entry["kind"], expected_kind, "{entry}");
    }
}

#[test]
fn operator_check_cli_exits_0_on_valid_and_1_with_structured_faults_on_invalid() {
    let valid_out = arc(&[
        "operator",
        "check",
        "parquet_export@1",
        "--with",
        r#"{"input":"orders","dest":"build/orders.parquet"}"#,
        "--json",
    ]);
    assert_eq!(
        valid_out.status.code(),
        Some(0),
        "valid check should exit 0:\n{}",
        String::from_utf8_lossy(&valid_out.stderr)
    );
    let valid: Value = serde_json::from_slice(&valid_out.stdout).expect("valid JSON");
    assert_eq!(valid["valid"], true);
    assert_eq!(valid["faults"], json!([]));
    assert_eq!(
        valid["assets"],
        json!({
            "reads": [{ "name": "orders", "kind": "table" }],
            "produces": [{ "name": "build/orders.parquet", "kind": "file" }],
        })
    );

    let invalid_out = arc(&[
        "operator",
        "check",
        "splink@1",
        "--with",
        r#"{"inputs":[{"role":"a","path":"a.parquet"}],"model":"m.json","out":"o.parquet","threshold_match_probability":0.9,"threshold_match_weight":5.0}"#,
        "--json",
    ]);
    assert_eq!(
        invalid_out.status.code(),
        Some(1),
        "invalid check should exit 1"
    );
    let invalid: Value = serde_json::from_slice(&invalid_out.stdout).expect("fault JSON");
    assert_eq!(invalid["valid"], false);
    assert!(invalid["assets"].is_null());
    assert!(!invalid["faults"].as_array().unwrap().is_empty());

    let unsat_out = arc(&[
        "operator",
        "check",
        "parquet_export@99",
        "--with",
        "{}",
        "--json",
    ]);
    assert_eq!(unsat_out.status.code(), Some(1));
    assert!(unsat_out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&unsat_out.stderr).contains("not satisfied"),
        "{}",
        String::from_utf8_lossy(&unsat_out.stderr)
    );
}

#[test]
fn a_long_name_is_matched_exactly_not_searched_for() {
    // A long name is an identity. A near miss is an operation arc does not hold,
    // whatever it is close to, and it is refused the way an unknown name is.
    for near_miss in [
        "Filter-Rows",
        "filter",
        "filter-row",
        "filter-rows-",
        "filter_rows",
    ] {
        let out = arc(&["operation", "describe", near_miss]);
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "`{near_miss}` was answered as if it were `{FILTER_ROWS}`:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

/// The subcommand entry line in clap's `--help` output for `word`: clap indents
/// subcommands by two spaces (`  <name> ...`), whereas wrapped description
/// continuation lines sit much further right and must not be mistaken for a
/// second subcommand.
fn subcommand_line<'a>(help: &'a str, word: &str) -> &'a str {
    let prefix = format!("  {word}");
    let mut matching = help.lines().filter(|line| {
        line.strip_prefix(&prefix)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    });
    let line = matching
        .next()
        .unwrap_or_else(|| panic!("no subcommand line for `{word}`:\n{help}"));
    assert!(
        matching.next().is_none(),
        "more than one subcommand line for `{word}`:\n{help}"
    );
    line
}

#[test]
fn help_lists_operation_and_operation_help_lists_its_two_verbs() {
    let top = arc_ok(&["--help"]);
    assert!(
        !description_after(subcommand_line(&top, "operation"), "operation").is_empty(),
        "`arc --help` lists `operation` with no line saying what it is:\n{top}"
    );

    let operation = arc_ok(&["operation", "--help"]);
    for verb in ["list", "describe", "update"] {
        assert!(
            !description_after(subcommand_line(&operation, verb), verb).is_empty(),
            "`arc operation --help` lists `{verb}` with no line saying what it does:\n{operation}"
        );
    }
}

#[test]
fn describe_extension_backed_operations_carry_their_exact_extension_hints() {
    let read_columnar = arc_json(&["operation", "describe", READ_COLUMNAR]);
    assert_eq!(read_columnar["stage"], "connect");
    assert_eq!(read_columnar["reads"], json!([]));
    assert_eq!(
        roles(&read_columnar, "writes"),
        [entry("out", "table", None)]
    );
    assert_eq!(
        read_columnar["extensions"],
        json!({
            "by_argument": true,
            "candidates": ["avro", "delta", "iceberg", "nanoarrow", "orc"],
        }),
        "{read_columnar}"
    );

    let parse_xml = arc_json(&["operation", "describe", PARSE_XML]);
    assert_eq!(parse_xml["stage"], "shape");
    assert_eq!(
        roles(&parse_xml, "reads"),
        [
            entry("table", "table", None),
            entry("column", "column", Some("table")),
        ]
    );
    assert_eq!(roles(&parse_xml, "writes"), [entry("out", "table", None)]);
    assert_eq!(
        parse_xml["extensions"],
        json!({ "fixed": ["webbed"] }),
        "{parse_xml}"
    );

    let tokenise_text = arc_json(&["operation", "describe", TOKENISE_TEXT]);
    assert_eq!(tokenise_text["stage"], "model");
    assert_eq!(
        roles(&tokenise_text, "reads"),
        [
            entry("table", "table", None),
            entry("column", "column", Some("table")),
        ]
    );
    assert_eq!(
        roles(&tokenise_text, "writes"),
        [entry("out", "table", None)]
    );
    assert_eq!(
        tokenise_text["extensions"],
        json!({
            "by_argument": true,
            "candidates": ["fts"],
        }),
        "{tokenise_text}"
    );
}

#[test]
fn describe_help_says_it_describes_an_operator_as_well_as_an_operation() {
    let help = arc_ok(&["operation", "describe", "--help"]);
    let first = help.lines().next().unwrap_or_default();
    assert!(
        first.contains("an operation or an operator"),
        "`arc operation describe --help` does not open by saying it describes an operator \
         as well as an operation:\n{help}"
    );
}
