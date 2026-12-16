# Extension-backed catalogue operations: columnar read, XML parse, and text tokenise

## Goals

1. Admit `orc` and `nanoarrow` to `src/vetted_extensions.json` and `docs/VETTED_EXTENSIONS.md` for DuckDB `v2.0.1` after verifying dual-platform (`linux_amd64`, `osx_arm64`) builds, permissive licences, and passing proofs on DuckDB v2.0.1 (`osx_arm64` locally and `linux_amd64` via the CI test added in Task 3).
2. Extend `is_file_reader` in `src/introspect.rs` with `read_avro`, `read_orc`, `read_arrow`, `iceberg_scan`, and `delta_scan` so both SQL lineage readers lift file, directory, glob, and remote paths as asset inputs rather than opaque table function names.
3. Add three extension-backed DuckDB SQL operations to `CATALOGUE` via a new private submodule `src/record/extension_ops.rs` (wired through CLI, `arcform::spec::operation_model`, `arcform::words`, `src/operations.json`, and `arc mcp`), declaring required non-static extensions through `Operation.extensions` / `Operation.extension_hint` and emitting `LOAD`-only SQL via `load_extensions_sql`:
   - `read-columnar` (`Stage::Connect`): read Parquet, Avro, ORC, Arrow IPC, Delta Lake, and Apache Iceberg tables.
   - `parse-xml` (`Stage::Shape`): extract text, elements, attributes, JSON conversions, and validity flags from XML columns using `webbed`.
   - `tokenise-text` (`Stage::Model`): tokenise text into word tokens, n-grams, scalar stems, or per-document TF-IDF term weights using DuckDB core SQL and the core `fts` extension.
4. Prove all three operations offline (schema admission, refusals, generated `LOAD`-only SQL, `step.extensions` manifest splicing, `operation_model` byte parity, `operation_describe` extension hints, `operation_read`, `rewrite_sql`, lineage lifting, and pure-core execution on DuckDB) and live against DuckDB v2.0.1 with real `avro`, `delta`, `iceberg`, `orc`, `nanoarrow`, `webbed`, and `fts` extensions.

## Non-goals

- Reading XML or HTML files directly from disk (`read-xml` / `read-html-table` belong to the XML file-reader operation class, not column-level `parse-xml`).
- Adding new Rust operators, external subprocess runtimes, or network-calling extensions.
- Adding SQL recognisers for these three operations (only `filter-rows` carries a recogniser today).
- Adding Apache Hudi support or admitting `hudi` to the vetted list (outside the five named columnar formats plus Parquet).
- Modifying `arcform::spec`'s public Rust API surface beyond the existing `operation_model`, `OperationModel`, `vetted_extensions`, and `words` exports (only adding `"record/extension_ops.rs"` to the internal file list checked by `tests/public_surface.rs`).

## Calls made on Hugh's behalf

All calls below are reversible and stay strictly within existing project architecture and accepted extension rulings:

1. **Long names**: `read-columnar`, `parse-xml`, and `tokenise-text`, following the existing lowercase verb-first hyphenated convention and British spelling (`normalise-table`, `summarise-rows`).
2. **Submodule layout**: Place the three operations in a new private submodule `src/record/extension_ops.rs` (mirroring `src/record/table_ops.rs`, `src/record/model_ops.rs`, and `src/record/acquire_ddl_ops.rs`) and register them at the end of `CATALOGUE`. Remove `#[allow(dead_code)]` from `ExtensionHint` and `load_extensions_sql` now that non-test code uses them.
3. **Include `parquet` alongside the five extension-backed formats in `read-columnar`**: `format` accepts `parquet`, `avro`, `orc`, `arrow`, `delta`, and `iceberg`. `parquet` uses statically linked `read_parquet` with empty `extensions: []`, while the other five declare `avro`, `orc`, `nanoarrow`, `delta`, and `iceberg` respectively (`ExtensionHint::ByArgument(&["avro", "delta", "iceberg", "nanoarrow", "orc"])`). This covers the full columnar-read class in one uniform form while letting `parquet` declare zero extra extensions.
4. **No `httpfs` auto-declaration in `read-columnar`**: Match `read-file` and `read-delimited` by keeping `read-columnar`'s extension list strictly a function of `format` and sharing `read_file_notes` for live URL and outside-folder notes.
5. **XML namespace bindings as an array of `{prefix, uri}` objects**: `typed_arguments` already supports `array` of `object` (`list_of_objects`) and `Operation::admit_object` validates closed object schemas, so `namespaces: [{"prefix": "ns", "uri": "..."}]` works identically on CLI `--arg`, MCP JSON, and `operation_model` without adding a new CLI coercion rule.
6. **NULL and malformed-XML preservation in `parse-xml`**: Verified live on DuckDB v2.0.1 that `webbed`'s `xml_extract_text(col, xpath)` and `xml_extract_attributes(col, xpath)` return `[]` on a `NULL` column value and `xml_to_json('<broken')` returns `'{}'`. Generated SQL guards `CASE WHEN <col> IS NULL THEN NULL ELSE ... END` (and `WHEN NOT xml_valid(<col>) THEN NULL` in `to_json`) so `NULL` stays `NULL` and malformed XML never silently produces `{}`.
7. **Argument-dependent `fts` declaration in `tokenise-text`**: Default `tokenizer` is `"standard"` (`fts_tokenize_opensearch_standard`, requiring `fts`), with `"whitespace"` and `"regex"` alternatives. `mode = "stem"` always requires `fts`; `tokens`, `ngrams`, and `tfidf` require `fts` when `tokenizer == "standard"` or `stemmer` is set to a non-`"none"` value, and require no non-static extension otherwise (`ExtensionHint::ByArgument(&["fts"])`).
8. **DuckDB v2.0.1 lambda syntax**: Verified live on DuckDB v2.0.1 that `->` lambdas raise a Binder Error (`Deprecated lambda arrow (->) detected`). All generated SQL uses `lambda <var>: <expr>`.
9. **Test split for CI vs live external registries**: Offline tests (recording, schema admission/refusals, `step.extensions` splicing, `operation_model` byte parity, `operation_describe` extension hints, `operation_read`, `rewrite_sql`, lineage lifting, and real DuckDB execution of `read-columnar` `parquet` and `tokenise-text` core SQL modes) run unconditionally in `cargo test --workspace`. Live tests that install `avro`, `delta`, `iceberg`, `orc`, `nanoarrow`, `webbed`, and `fts` over the network carry `#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's build job runs it"]` and are wired into `.github/workflows/ci.yml`'s DuckDB 2.0.1 step (running on `linux_amd64`), as well as run locally on `osx_arm64` with `-- --include-ignored`.

## Detailed design

### 1. Vetted extensions (`orc` and `nanoarrow`) and SQL lineage

#### `src/vetted_extensions.json` and `docs/VETTED_EXTENSIONS.md`

Add two `community` entries in alphabetical order by `name`, and refresh the top-level probe metadata (`registry_commit: "ee95adbcaaf2"`, `probed: "2026-12-17"`):

| name | source | licence | repository | duckdb_versions | proof |
|---|---|---|---|---|---|
| `nanoarrow` | `community` | `MIT` | `paleolimbot/duckdb-nanoarrow` | `["v2.0.1"]` | `read an Arrow IPC file, stream and hive-partitioned dataset` |
| `orc` | `community` | `MIT` | `alitrack/duckdb_orc` | `["v2.0.1"]` | `read an Apache ORC file` |

Both were probed against `https://community-extensions.duckdb.org/v2.0.1/{linux_amd64,osx_arm64}/{orc,nanoarrow}.duckdb_extension.gz` (HTTP 200 on both platforms) and executed with result-asserting proofs on DuckDB v2.0.1 on `osx_arm64` (with `linux_amd64` v2.0.1 executed in CI once Task 3 adds `extension_operations -- --include-ignored` to `.github/workflows/ci.yml`). `nanoarrow` carries an MIT `LICENSE` at its registry ref `e390b9b4f8a41e64e41488888defb27d8f1e1421`; `orc` declares `MIT` in its registry descriptor at ref `e2bb83eb1f50531dddf3074b14eb56d85401b8f3` (admitted under the documented rule that a permissive registry declaration stands when no licence file sits at the probed ref). Update the matching prose and table in `docs/VETTED_EXTENSIONS.md` and update `tests/vetted_extensions.rs` (raising the list count from 12 to 14 and adding `orc` and `nanoarrow` to `each_extension_the_proofs_added_starts_its_step`).

#### `src/introspect.rs`

Add `"read_avro"`, `"read_orc"`, `"read_arrow"`, `"iceberg_scan"`, and `"delta_scan"` to `is_file_reader` (shared by both the DuckDB lineage reader and the `sqlparser-rs` fallback reader). Local non-glob paths passed to `delta_scan`, and local non-glob paths passed to `iceberg_scan` that do not end in `.json`, classify as `AssetKind::Directory` (so `hash_directory_contents` hashes them cleanly and unchanged re-runs skip); `iceberg_scan` on `.json` metadata files and `read_avro`/`read_orc`/`read_arrow` classify as `File`, globs as `Pattern`, and URLs as `Remote`.

### 2. `read-columnar` (`Stage::Connect`)

- **Reads**: `&[]`
- **Writes**: `&[STEP_TABLE]`
- **Notes**: `Some(read_file_notes)`
- **Extensions**:
  - `parquet` -> `[]`
  - `avro` -> `["avro"]`
  - `orc` -> `["orc"]`
  - `arrow` -> `["nanoarrow"]`
  - `delta` -> `["delta"]`
  - `iceberg` -> `["iceberg"]`
- **Extension hint**: `Some(ExtensionHint::ByArgument(&["avro", "delta", "iceberg", "nanoarrow", "orc"]))`
- **Parameters** (`additionalProperties: false`, `required: ["path", "format"]`):
  - `path`: `string`, `x-kind: "path"` — file path, glob, URL, table directory (`delta`, `iceberg`), or metadata file (`iceberg`).
  - `format`: `string`, enum `["parquet", "avro", "orc", "arrow", "delta", "iceberg"]`.
  - `filename`: `boolean` (default `false`) — add source filename column (`parquet`, `avro`, `arrow`, `delta`, `iceberg`; refused on `orc`).
  - `hive_partitioning`: `boolean` — parse Hive `key=value` directory segments (`parquet`, `avro`, `arrow`, `delta`, `iceberg`; refused on `orc`).
  - `union_by_name`: `boolean` — align schemas by column name across files (`parquet`, `avro`, `arrow`, `delta`, `iceberg`; refused on `orc`).
  - `file_row_number`: `boolean` (default `false`) — add 0-based row number per source file (`parquet` and `delta` only; refused on `avro`, `arrow`, `iceberg`, and `orc` — verified live on DuckDB v2.0.1 that `read_avro` and `read_arrow` reject `file_row_number` with a Binder Error and `iceberg_scan` fails with an INTERNAL Error).
  - `version`: `integer`, minimum `0`, maximum `i64::MAX` — Delta Lake version (`version = <n>`); admitted only for `format = "delta"`. Mutually exclusive with `timestamp`.
  - `timestamp`: `string` — non-empty, control-free ISO-8601 timestamp string for time travel (`timestamp = '<ts>'::TIMESTAMPTZ` for `delta`, `snapshot_from_timestamp = '<ts>'::TIMESTAMPTZ` for `iceberg`); admitted only for `delta` and `iceberg`. Mutually exclusive with `version` and `snapshot_id`.
  - `snapshot_id`: `integer`, minimum `0`, maximum `i64::MAX` — Iceberg snapshot ID (`snapshot_from_id = <n>`); admitted only for `format = "iceberg"`. Mutually exclusive with `timestamp`.
  - `allow_moved_paths`: `boolean` — set `allow_moved_paths = true|false` in `iceberg_scan`; admitted only for `format = "iceberg"`.
- **SQL shape**:
  ```sql
  LOAD <ext>; -- omitted for parquet
  CREATE OR REPLACE TABLE <step> AS
  SELECT *
  FROM <fn>('<escaped_path>'[, <named options...>]);
  ```
  where `<fn>` is `read_parquet`, `read_avro`, `read_orc`, `read_arrow`, `delta_scan`, or `iceberg_scan`.

### 3. `parse-xml` (`Stage::Shape`)

- **Reads**: `table` (required `table`), `column` (optional `column` of `table`)
- **Writes**: `&[STEP_TABLE]`
- **Extensions**: always `["webbed"]`
- **Extension hint**: `Some(ExtensionHint::Fixed(&["webbed"]))`
- **Parameters** (`additionalProperties: false`, `required: ["column"]`):
  - `column`: `string`, `x-kind: "column"`, `x-of: ["table"]` — source XML or text column.
  - `mode`: `string`, default `"extract"`, enum `["extract", "extract_all", "extract_elements", "attributes", "to_json", "validate"]`.
  - `xpath`: `string` — XPath expression (non-empty, no control chars). Required for `extract_all`, `extract_elements`, `attributes`, and for `extract` when `fields` is omitted; forbidden on `to_json`, `validate`, and when `fields` is supplied.
  - `into`: `string`, `x-kind: "column"`, `x-new: true` — output column name. Required for `extract_all`, `extract_elements`, `attributes`, `to_json`, `validate`, and for `extract` when `fields` is omitted; forbidden when `fields` is supplied.
  - `type`: `string`, `x-kind: "type"` — optional DuckDB type to cast the extracted scalar text to (`CAST(nullif(..., '') AS <type>)`) in single-field `extract` mode; forbidden on other modes and when `fields` is supplied.
  - `fields`: `array` (`minItems: 1`) of `{ "name": string (x-kind: column, x-new: true), "xpath": string, "type"?: string (x-kind: type) }` (`additionalProperties: false`, `required: ["name", "xpath"]`) — multi-field scalar extraction in `extract` mode; mutually exclusive with `xpath`, `into`, and `type`, forbidden on other modes. Duplicate `name`s (case-insensitive) are refused.
  - `namespaces`: `array` (`minItems: 1`) of `{ "prefix": string, "uri": string }` (`additionalProperties: false`, `required: ["prefix", "uri"]`) — XML namespace bindings passed as `MAP {'<prefix>': '<uri>', ...}` to `webbed` functions. Allowed on XPath modes (`extract`, `extract_all`, `extract_elements`, `attributes`); forbidden on `to_json` and `validate`. Empty/blank/control-char values and duplicate prefixes are refused.
  - `keep_source`: `boolean`, default `true` — keep source `column` (`SELECT *, ...`) or drop it (`SELECT * EXCLUDE (<col>), ...`).
- **SQL shape**:
  Opens with `LOAD webbed;\n`, followed by a transactional `CREATE OR REPLACE TABLE` + `ALTER TABLE ... RENAME COLUMN` using temporary column names (`__arc_xml_0`, `__arc_xml_1`, ... or `__arc_xml` for a single column) so clashes with existing columns fail cleanly instead of silently suffixing `_1`:
  - `extract` (per field):
    - untyped: `CASE WHEN <col> IS NULL THEN NULL ELSE xml_extract_text(<col>, '<xpath>'[, MAP {...}])[1] END`
    - typed: `CASE WHEN <col> IS NULL THEN NULL ELSE CAST(nullif(xml_extract_text(<col>, '<xpath>'[, MAP {...}])[1], '') AS <type>) END`
  - `extract_all`: `CASE WHEN <col> IS NULL THEN NULL ELSE xml_extract_text(<col>, '<xpath>'[, MAP {...}]) END`
  - `extract_elements`: `CASE WHEN <col> IS NULL THEN NULL ELSE nullif(xml_extract_elements_string(<col>, '<xpath>'[, MAP {...}]), '') END`
  - `attributes`: `CASE WHEN <col> IS NULL THEN NULL ELSE xml_extract_attributes(<col>, '<xpath>'[, MAP {...}]) END`
  - `to_json`: `CASE WHEN <col> IS NULL OR NOT xml_valid(<col>) THEN NULL ELSE xml_to_json(<col>) END`
  - `validate`: `CASE WHEN <col> IS NULL THEN NULL ELSE xml_valid(<col>) END`

### 4. `tokenise-text` (`Stage::Model`)

- **Reads**: `table` (required `table`), `column` (optional `column` of `table`)
- **Writes**: `&[STEP_TABLE]`
- **Extensions**:
  - `["fts"]` when `mode == "stem"`, OR `tokenizer == "standard"` (the default for `tokens`/`ngrams`/`tfidf`), OR `stemmer` is present and not `"none"`.
  - `[]` otherwise (e.g. `tokens`/`ngrams`/`tfidf` with `tokenizer` in `["whitespace", "regex"]` and no stemmer).
- **Extension hint**: `Some(ExtensionHint::ByArgument(&["fts"]))`
- **Closed Snowball stemmer list** (verified against DuckDB v2.0.1 `fts`):
  `none` plus the 36 supported stemmers (`arabic`, `armenian`, `basque`, `catalan`, `czech`, `danish`, `dutch`, `dutch_porter`, `english`, `esperanto`, `estonian`, `finnish`, `french`, `german`, `greek`, `hindi`, `hungarian`, `indonesian`, `irish`, `italian`, `lithuanian`, `nepali`, `norwegian`, `persian`, `polish`, `porter`, `portuguese`, `romanian`, `russian`, `serbian`, `sesotho`, `spanish`, `swedish`, `tamil`, `turkish`, `yiddish`).
- **Parameters** (`additionalProperties: false`, `required: ["column"]`):
  - `column`: `string`, `x-kind: "column"`, `x-of: ["table"]` — source text column.
  - `mode`: `string`, default `"tokens"`, enum `["tokens", "stem", "ngrams", "tfidf"]`.
  - `tokenizer`: `string`, default `"standard"`, enum `["standard", "whitespace", "regex"]` — admitted on `tokens`, `ngrams`, `tfidf`; forbidden on `stem`.
  - `pattern`: `string` — non-empty, control-free regex pattern for `regexp_extract_all`; required when `tokenizer == "regex"`, forbidden otherwise.
  - `lowercase`: `boolean`, default `true` — lowercase text before tokenising/stemming.
  - `strip_accents`: `boolean`, default `false` — strip diacritics with `strip_accents(...)` before tokenising/stemming.
  - `stemmer`: `string`, enum of `"none"` + 36 Snowball stemmers. Optional (default `"none"`) on `tokens`, `ngrams`, `tfidf`; required and must not be `"none"` on `stem`.
  - `stop_words`: `array` (`minItems: 1`) of non-empty strings — drop matching tokens (after lowercasing/accent-stripping, before stemming). Admitted on `tokens`, `ngrams`, `tfidf`; forbidden on `stem`.
  - `min_length`: `integer`, minimum `1`, maximum `i64::MAX` — drop tokens shorter than `min_length` characters (applied before stemming/n-grams). Admitted on `tokens`, `ngrams`, `tfidf`; forbidden on `stem`.
  - `n`: `integer`, minimum `2`, maximum `10`, default `2` — n-gram size; admitted only on `ngrams`.
  - `id_column`: `string`, `x-kind: "column"`, `x-of: ["table"]` — document identifier column; required on `tfidf`, forbidden on other modes.
  - `into`: `string`, `x-kind: "column"`, `x-new: true` — output column name for `stem` mode (required on `stem`, forbidden on other modes).
  - `keep_source`: `boolean`, default `true` — keep or exclude source `column` in `stem` mode; forbidden on other modes.
  - `token_column`: `string`, `x-kind: "column"`, `x-new: true`, default `"token"` — output token/n-gram/term column name on `tokens`, `ngrams`, `tfidf`; forbidden on `stem`.
  - `position_column`: `string`, `x-kind: "column"`, `x-new: true`, default `"position"` — 1-based position column name on `tokens` and `ngrams`; forbidden on `stem` and `tfidf`. Must differ case-insensitively from `token_column`.
  - `keep_empty`: `boolean`, default `false` — preserve rows with `NULL` or zero tokens/n-grams as one row with `NULL` token and position on `tokens` and `ngrams`; forbidden on `stem` and `tfidf`.
- **SQL shapes**:
  - Prepends `load_extensions_sql(&exts)` (`LOAD fts;\n` when `fts` is required, empty otherwise).
  - **`stem`**: Transactional `CREATE OR REPLACE TABLE` + `ALTER TABLE ... RENAME COLUMN __arc_stem TO <into>` computing `stem(<preproc>, '<stemmer>')` (preserving `NULL -> NULL`, `'' -> ''`).
  - **`tokens` and `ngrams`**: CTE `__arc_tok` builds the preprocessed, filtered, optionally stemmed token list `__arc_tokens` (and for `ngrams`, transforms into consecutive `n`-grams with `list_transform(range(1, len(__arc_tokens) - <n> + 2), lambda __i: array_to_string(__arc_tokens[__i:__i + <n> - 1], ' '))`, preserving `NULL` when input is `NULL`). Then unnests via transactional `CREATE OR REPLACE TABLE` + `ALTER TABLE ... RENAME COLUMN __arc_pos TO <position_column>` + `ALTER TABLE ... RENAME COLUMN __arc_tok_val TO <token_column>` (`LEFT JOIN` / `CASE WHEN len(...) = 0` when `keep_empty: true`, or `unnest` + `generate_subscripts` when `keep_empty: false`, ensuring every kept row carries its original columns plus the renamed position and token columns without silent `_1` suffixing!).
  - **`tfidf`**: Computes distinct document count `total_docs` from `<on>` (using `count(DISTINCT <id_column>)` on non-null document IDs, filtering out `NULL` `id_column` rows), tokenises each document, aggregates `(id_column, token)` to `term_count` (handling multiple rows with the same `id_column` naturally by summing across them), and outputs `<id_column>`, `<token_column>`, `term_count`, `tf` (`term_count::DOUBLE / sum(term_count) OVER (PARTITION BY <id_column>)`), `df` (`count(*) OVER (PARTITION BY <token_column>)`), `idf` (`ln(__arc_doc_count.n::DOUBLE / count(*) OVER (PARTITION BY <token_column>))`), and `tfidf` (`tf * idf`), ordered by `<id_column>, <token_column>`. Refuses `token_column` clashing with `id_column` or fixed metric column names (`term_count`, `tf`, `df`, `idf`, `tfidf`).

### 5. Catalogue words, tests, and documentation

- `src/operations.json`: Add entries for `read-columnar`, `parse-xml`, and `tokenise-text` with plain titles, one-sentence descriptions, and open-source/standard aliases.
- `src/words.rs`: Update `each_operation_declares_its_stage` test (`read-columnar` -> `Stage::Connect`, `parse-xml` -> `Stage::Shape`, `tokenise-text` -> `Stage::Model`).
- `src/record.rs`: Add `mod extension_ops;`, append `READ_COLUMNAR_OP`, `PARSE_XML_OP`, `TOKENISE_TEXT_OP` to `CATALOGUE`, update `new_ones` unit test for the new `x-new` columns (`parse-xml`: `["into"]`; `tokenise-text`: `["into", "position_column", "token_column"]`; `read-columnar`: `[]`), remove `#[allow(dead_code)]` on `ExtensionHint` and `load_extensions_sql`.
- `tests/public_surface.rs`: Add `"record/extension_ops.rs"` to the checked source file list.
- `tests/operation_catalogue.rs`: Add constants and assertions for the three operations, allowing the `"extensions"` description key on extension-backed operations (`DESCRIPTION_KEYS_WITH_EXTENSIONS`) and verifying the exact `extensions` hints returned by `arc operation describe`.
- `tests/mcp_operation_describe.rs`: Add the three operation names to the listing and describe parity checks.
- `tests/operation_model.rs`: Add byte-for-byte parity cases (including `extensions` field parity!) for `read-columnar`, `parse-xml`, and `tokenise-text`.
- `tests/extension_operations.rs`: Comprehensive offline + live integration test suite covering all formats, modes, edge cases, refusals, manifest `extensions:` splicing, `rewrite_sql`, and live DuckDB v2.0.1 execution.
- Fold final design summary and rulings into `docs/ARCHITECTURE.md`, `docs/VETTED_EXTENSIONS.md`, and `CHANGELOG.md` before PR closeout.
