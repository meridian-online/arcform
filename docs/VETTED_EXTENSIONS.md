# Vetted extensions

A Protocol may declare required DuckDB extensions under a SQL step's or SQL hook's `extensions:` list, or install a third-party extension in SQL when the extension is on this list and is installed from its listed source repository (`FROM community`, or `FROM query_farm` with Query.Farm's pinned public keys). `arc run` validates every declared extension and reads the SQL of every step and hook before the first one runs, refusing the Protocol when a declaration or statement names an extension that is not on the list, registers an unvetted or unpinned repository, or names a setting that moves where DuckDB installs or trusts extensions. It reads each step's and hook's SQL file again just before that step or hook runs, and refuses the step or hook there when the file has changed since and holds what it refuses: see [Each file, read again](#each-file-read-again). The list says which extensions a Protocol may install, a Protocol's own `arcform.yaml` pins which build of each under top-level `extensions:` (see [The build each extension is](#the-build-each-extension-is)), and `arc extensions ensure` runs the same validation, installation and pin-check pass outside a run (see [Preparing extensions outside a run](#preparing-extensions-outside-a-run)).

The list arc enforces is `src/vetted_extensions.json`, compiled into the `arc` binary. This page shows the same list, and a test fails when the two differ.

## The list

Each extension below has a permissive licence, a build its listed source serves for `linux_amd64` and `osx_arm64`, and a statement that ran it on data and checked the result. The earlier `community` entries were first probed for DuckDB v2.0.0 on both platforms on 2026-10-23 and run on v2.0.0 on `osx_arm64`. All 12 earlier entries were installed and run again on DuckDB v2.0.1, on both platforms, on 2026-12-09, with the community registry's descriptors at commit `af8da9aee08b`. `nanoarrow` and `orc` were probed for DuckDB v2.0.1 on both `linux_amd64` and `osx_arm64` on 2026-12-17, with the community registry's descriptors at commit `ee95adbcaaf2`, and are verified on DuckDB v2.0.1 on `osx_arm64` locally and on `linux_amd64` in CI (`tests/extension_operations.rs`). `rusty_sheet` and `yaml` were probed for DuckDB v2.0.1 on both platforms on 2026-12-23, with the community registry's descriptors at commit `ea433252e23b`; the libraries they bundle are permissively licensed too, and both are verified on `osx_arm64` locally and on `linux_amd64` in CI (`tests/file_readers.rs`). `onager` was probed for DuckDB v2.0.1 on both platforms on 2026-12-23, built from its source commit `e7b2ce5f552f`, which the registry's descriptor at `ea433252e23b` names, and is run on both by `tests/spatial_operations.rs`, `osx_arm64` locally and `linux_amd64` in CI. `stats_duck` was probed for DuckDB v2.0.1 on both platforms on 2026-12-23, with the community registry's descriptors at commit `ea433252e23b`; `tests/ml_operations.rs` compares its answers with scikit-learn's and SciPy's. `mssql` was probed for DuckDB v2.0.1 on both `linux_amd64` and `osx_arm64` on 2026-12-29 (upstream v0.3.0 at commit `bfd347ffa89d`, registry descriptor at `5a340fb55c80`); its statically linked libraries (OpenSSL, Apache-2.0; simdutf, MIT) are permissively licensed too, and it is verified against a real SQL Server in `tests/live_services.rs` on `osx_arm64` locally and `linux_amd64` in CI (`osx_amd64` has no build, so on macOS SQL Server requires Apple silicon). `bigquery` was probed for DuckDB v2.0.1 on both `linux_amd64` and `osx_arm64` on 2026-12-29, with the community registry's descriptors at commit `e13b63f7cbed` (source commit `488b1a293748`), and verified against a real BigQuery project by `tests/cloud_databases.rs` (run by hand). `databricks` was probed for DuckDB v2.0.1 on both `linux_amd64` and `osx_arm64` on 2027-01-01 (upstream commit `6b287ac3cf`, registry descriptor at `2bd7a4b4aadd`); its statically linked libraries (Apache Arrow and OpenSSL, Apache-2.0; nlohmann/json, MIT; curl, under its own MIT-style licence) are permissively licensed too, and it is verified against a real workspace by `tests/cloud_databases.rs` (run by hand, on `osx_arm64`), and on `linux_amd64` in CI against a stand-in for the workspace, which answers its queries and receives its writes (`tests/extension_operations.rs`) (`osx_amd64` has no build, so on macOS Databricks requires Apple silicon). `snowflake` was probed for DuckDB v2.0.1 on both `linux_amd64` and `osx_arm64` on 2027-01-02 (upstream v0.7.0 at commit `2f9048cc2aa1`, registry descriptor at `2548ee29f7b9`), loads the pinned Arrow ADBC Snowflake driver v1.17.0 (Apache-2.0) as a local asset pack, and is verified against a real Snowflake account by `tests/cloud_databases.rs` (run by hand, on `osx_arm64`) (`osx_amd64` has no build, so on macOS Snowflake requires Apple silicon). `mlpack` stays off the list: its Linux builds need the processor instructions of the machine that built them, and training ends the DuckDB process on a machine without them. The five `query_farm` entries (`json_schema`, `minijinja`, `rapidfuzz`, `stochastic` and `textplot`) install from Query.Farm's repository (`https://duckdb-extensions.query.farm`), where from DuckDB 2.0 they are distributed instead of the community registry; each has an MIT licence at its source commit with permissive bundled libraries, v2.0.0 and v2.0.1 builds on both platforms, and a passing proof on each. `http_client` and `shellfs` are distributed from Query.Farm too and stay off the list. `dta` had no v2.0.0 build in the community registry; it was not probed on v2.0.1 and returns to the list only once it meets [Adding an extension](#adding-an-extension).

| extension | source | licence | repository | DuckDB version | what was run |
|---|---|---|---|---|---|
| `bigquery` | `community` | MIT | `hafenkran/duckdb-bigquery` | v2.0.1 | browse, estimate, sample, join and transactionally write tables in Google BigQuery |
| `databricks` | `community` | MIT | `altertable-ai/duckdb-databricks` | v2.0.1 | browse, sample, join, query and write tables in Databricks |
| `finetype` | `community` | MIT | `meridian-online/finetype` | v2.0.0, v2.0.1 | the semantic type of a column and of a value is inferred from what it holds |
| `h3` | `community` | Apache-2.0 | `isaacbrodsky/h3-duckdb` | v2.0.0, v2.0.1 | the hexagonal cell for a point |
| `json_schema` | `query_farm` | MIT | `query-farm/json_schema` | v2.0.0, v2.0.1 | validate JSON documents against a JSON Schema and report broken rules |
| `minijinja` | `query_farm` | MIT | `query-farm/minijinja` | v2.0.0, v2.0.1 | render a template once per row and once over all rows |
| `mssql` | `community` | MIT | `hugr-lab/mssql-extension` | v2.0.1 | browse, read, join, query and write tables in SQL Server |
| `nanoarrow` | `community` | MIT | `paleolimbot/duckdb-nanoarrow` | v2.0.1 | read an Arrow IPC file, stream and hive-partitioned dataset |
| `onager` | `community` | MIT OR Apache-2.0 | `CogitatorTech/onager` | v2.0.1 | the cheapest path over a small network of links |
| `orc` | `community` | MIT | `alitrack/duckdb_orc` | v2.0.1 | read an Apache ORC file |
| `rapidfuzz` | `query_farm` | MIT | `query-farm/rapidfuzz` | v2.0.0, v2.0.1 | a token-sort ratio between two strings |
| `rusty_sheet` | `community` | MIT | `redraiment/rusty-sheet` | v2.0.1 | read a sheet of an OpenDocument spreadsheet |
| `snowflake` | `community` | MIT | `iqea-ai/duckdb-snowflake` | v2.0.1 | browse, sample, join and query tables in Snowflake with browser OAuth |
| `splink_udfs` | `community` | MIT | `moj-analytical-services/splink_udfs` | v2.0.0, v2.0.1 | names are blocked by the soundex of the surname and compared without diacritics |
| `stats_duck` | `community` | Apache-2.0 | `KoliStat/the-stats-duck` | v2.0.1 | t-tests, a one-way analysis of variance, chi-square tests and regressions give SciPy's and scikit-learn's answers on the iris data |
| `stochastic` | `query_farm` | MIT | `query-farm/stochastic` | v2.0.0, v2.0.1 | the normal distribution at its known points |
| `subtoken` | `community` | MIT | `meridian-online/subtoken` | v2.0.0, v2.0.1 | embed text and rank by cosine similarity |
| `textplot` | `query_farm` | MIT | `query-farm/textplot` | v2.0.0, v2.0.1 | a text plot from SQL |
| `us_address_standardizer` | `community` | MIT | `ericmanning/duckdb-address-standardizer` | v2.0.0, v2.0.1 | a US address parsed into its parts |
| `webbed` | `community` | MIT | `teaguesterling/duckdb_webbed` | v2.0.0, v2.0.1 | parse XML into rows; write rows as XML |
| `yaml` | `community` | MIT | `teaguesterling/duckdb_yaml` | v2.0.1 | read a YAML file's documents and list items as rows |
| `zipfs` | `community` | MIT | `isaacbrodsky/duckdb-zipfs` | v2.0.0, v2.0.1 | read a file inside a zip archive |

### Query.Farm repository

DuckDB 2.0 keeps custom-repository extensions under `<extension_directory>/<version>/<platform>/repositories/query_farm/`, so a bare `LOAD <name>` does not find them. A step that installs and loads one of the five `query_farm` extensions enables custom repositories, registers `query_farm` with both of Query.Farm's pinned public keys (fingerprints `sha256:b293ba6145db8f51f301618f59a720cb8c0c21e7efc6119aab43ea5c708947b5` and `sha256:6959de1c16b783b14d4c904f69361811f737017d79ea7078729a74ec2f7f7753`), and uses `FROM query_farm` on both `INSTALL` and `LOAD`:

```sql
SET allow_extension_repositories = 'allowed';
CREATE OR REPLACE EXTENSION REPOSITORY query_farm
  WITH PREFIX 'https://duckdb-extensions.query.farm'
  USING PUBLIC KEY
    'MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAwDrhV7fERQExCTYqwcpyAGEVUeWZFGuC0x4+oZquZvd0u0Y+1jNedBSAk3j8zAiwDLpab3qpB8+XHXA4Xe/MJSOop97G1u5zlwUHz3N1upkl7mRbLF9fwzc+aPTprpnI9EoQAdHXrMWRFEGeStTR/GFsc2E2uwN47KkQuU8ZVQIFrQfo8XZjam/PW4lWFkBDCeEfmBOXmx58u9/xzOMHQElJua3gbyfXqm+BDQmQ6tmo+CU0B+l19Yt9aJx5rlDT7h4ymBdx6bczEx8dOfLswI+g9G+igjdCNmNimfvajJF39soN6s+t8Q7Ai/zV7In2F0hiP+JY9yZ76DmW79mKRwIDAQAB',
    'MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAmWRL7Nbf52fA+tthCdnEvkg3tZ3rbiGYbPp76W+sf+ys+hlIEaHKzs9Hu7l+OlDcmFQdtooFEmX836BV4cedEOQ0Y/8TuXOaGuDkpJiBfErQUn2M61kjDXw4nBXZqKeJwWK3remBUsSWdrgj3Dx654yQTzz/FthThtQWhAQ/izmkqPu4YgA58R9G0IFR7/n6UAWaIBmnvjH55fw43jOOUQtN/JsiI4Gs8pT6xUU0TzBnXB2+0AeR9jYZpnw6yFcrT+9RuDHMLAjcSXfCI+ftvCYZnZDqL9c719o58vBp6WsE/FKhxaZVjjxno1bdtEJYlKOLEtTmr3bfh5/QXrVfiQIDAQAB';
INSTALL textplot FROM query_farm;
LOAD textplot FROM query_farm;
```

### Pinned repositories

arc admits an extension repository other than DuckDB's own (`core`) and the community registry only through its table of pinned repositories, `PINNED_REPOSITORIES` in `src/engine/extension_scan.rs`. Each entry holds the repository's alias, its `WITH PREFIX` URL, every one of its full public keys and the oldest DuckDB release that installs from it, and arc registers it only under that alias with those keys, as above for Query.Farm, which is the table's one entry today. A repository is never registered by host name, which DuckDB 2.0.1 answers by fetching and trusting whatever keys that host serves.

## Declaring extensions on a step or hook

A SQL step (`sql:`, `check:`, or `measure:`) or SQL hook (`on_init`, `on_success`, `on_failure`, or `on_exit`) may declare the DuckDB extensions it needs under its own `extensions:` key in `arcform.yaml`:

```yaml
steps:
  - name: parse_xml
    sql: models/02_parse_xml.sql
    extensions:
      - webbed
```

- **Plain lowercase names only.** Each entry must match `[a-z][a-z0-9_]*` with no quotes, path separators, or repository prefixes (write `webbed` or `textplot`, never `community:webbed` or `query_farm:textplot`). Duplicates within a single step's or hook's list are refused when the manifest loads, and `extensions:` is refused on `command:` steps, command hooks, and `op:` steps.
- **Authoritative source classification.** `arc` resolves every declared name through one unified classifier: vetted third-party entries come from `src/vetted_extensions.json` (`community` or `query_farm`), known DuckDB core extensions come from DuckDB's static core set and `duckdb_extensions()` (`STATICALLY_LINKED`, `installed = false`, or `installed_from = 'core'`), and any other name is refused before step 1 even if an unvetted file was installed manually on disk.
- **Generated SQL stays `LOAD`-only.** Catalogue operations that require non-static extensions record `extensions:` on the step in `arcform.yaml` and emit `LOAD <name>;` (for `core` and `community`) or `LOAD <name> FROM query_farm;` (for `query_farm`) in the generated `.sql` file, with no `INSTALL`, `SET allow_extension_repositories`, or `CREATE EXTENSION REPOSITORY`. That keeps each `.sql` file runnable directly in `duckdb -f` once the extension is installed while letting `arc run` handle installation, Query.Farm pinned-key registration, static-link skipping, pin verification, and `-cmd` preloading outside step SQL.
- **Statically linked builds.** Before branching on source, `arc` checks `duckdb_extensions()` for `STATICALLY_LINKED` extensions. Any statically linked extension skips `INSTALL` without touching the network or disk. When a statically linked vetted third-party extension (such as `finetype` in a managed DuckDB build) also carries a top-level SHA-256 pin in `arcform.yaml`, `arc` warns once that no `.duckdb_extension` file exists on disk to hash and runs the compiled-in build rather than refusing.
- **Offline runs.** `arc run --offline` and `ARCFORM_OFFLINE=1` refuse any declared extension that is not already installed locally (or any `query_farm` extension whose repository definition is missing or does not match both pinned public keys) before step 1 without touching the network. `--no-download-assets` stays scoped to operator asset packs and does not block extension installation.

## Extensions a connection needs

A Protocol's `connections:` (see `docs/ARCHITECTURE.md`, "Connections to other databases") attach through DuckDB extensions, and each extension a connection needs goes through the same checks as an `INSTALL` in a step's SQL, before any step runs:

| connection type | extension | from | what `arc run` does today |
|---|---|---|---|
| `postgres` | `postgres` | `core` | installs and loads it |
| `mysql` | `mysql` | `core` | installs and loads it |
| `mssql` | `mssql` | `community` | installs and loads it (Apple silicon required on macOS) |
| `sqlite` | `sqlite` (`path:` is always a local file; a URL is refused) | `core` | installs and loads it |
| `ducklake` | `ducklake` (and `httpfs` when the catalogue path or `options.data_path` is an `s3://` or `http(s)://` URL, or when the connection declares `credentials:`) | `core` | installs and loads them |
| `motherduck` | `motherduck` | `core` | installs and loads it; refuses a connection with no token |
| `duckdb` | none (`httpfs` when `path:` is an `s3://` or `http(s)://` URL) | `core` | attaches the file, loading `httpfs` for a URL |
| `bigquery` | `bigquery` | `community` | installs and loads it |
| `databricks` | `databricks` | `community` | installs and loads it (Apple silicon required on macOS) |
| `snowflake` | `snowflake` | `community` | installs and loads it, fetching the pinned ADBC driver pack (Apple silicon required on macOS) |
| `athena` | `athena` | AWS's extension repository | refuses: no key pinned |
| `redshift` | `redshift` | AWS's extension repository | refuses: no key pinned |

A `community` connection extension joins the list as any other does (below). Once it is on the list, a pin under `extensions:` is checked as for any vetted extension, and a missing pin only warns. While it is not on the list, the run is refused naming it:

```
connection 'wh' needs the snowflake extension from community, and snowflake is not on the vetted list as a community extension
```

`athena` and `redshift` come from AWS's own signed repository, which needs DuckDB 2.0.1 or later and an entry in the pinned repository table. arc has pinned no key for it yet, so a connection of either type is refused on every DuckDB version. On DuckDB 2.0.0 the refusal names the version:

```
connection 'wh' needs the athena extension from the AWS extension repository, which needs DuckDB >=2.0.1, and this engine is DuckDB 2.0.0
```

and on 2.0.1 or later, the key:

```
connection 'wh' needs the athena extension, and arc has pinned no public key for the AWS extension repository yet, so it cannot install from it
```

The repository joins the table, and the two types become runnable, once its keys are pinned in full and an extension from it has been run on data as the list's entries were.

The session prelude's `INSTALL` is skipped for an extension the DuckDB command line has linked in, and is not listed under `skipped_installs`, which records only statements in the Protocol's own files. What the prelude loads is listed under `extensions` in the run log like any other loaded extension. `arc sql query` and `arc table describe` install nothing: they load a connection's extension only when it is already installed and `arc run` would admit it, and otherwise leave that connection unattached with the reason.

## What `arc run` refuses

- `INSTALL <name> FROM community` or `LOAD <name> FROM community`, when `<name>` is not on the list with source `community`.
- `INSTALL <name> FROM query_farm` or `LOAD <name> FROM query_farm`, when `<name>` is not on the list with source `query_farm` (`http_client` and `shellfs` among them).
- `CREATE [OR REPLACE] EXTENSION REPOSITORY …`, unless it registers `query_farm` with `WITH PREFIX 'https://duckdb-extensions.query.farm'` and pins both Query.Farm public keys with `USING PUBLIC KEY` (or `USING PUBLIC KEYS`), with neither key missing and no extra key added. A repository named by its host, as in `CREATE EXTENSION REPOSITORY example.com`, is refused: DuckDB 2.0.1 otherwise fetches that host's definition and trusts it with no opt-in.
- `INSTALL <name> FROM '<address>'` or `LOAD <name> FROM '<address>'`, whatever the name: a URL or a directory.
- `INSTALL <name> FROM <repository>` or `LOAD <name> FROM <repository>`, for a repository other than `core`, `community` and `query_farm`, such as `core_nightly`. A host name is read whole, so `FROM core.example.com` names the repository registered for that host, and not `core`.
- `INSTALL '<path>'`, or `LOAD '<path>'` with or without `FROM <repository>`, whose name is itself a file or an address. DuckDB reads a name holding a `.`, a `/` or a `\` that way. A `LOAD` of a path loads whatever build sits at that path, which no pin covers: the pin check hashes the file in DuckDB's own extension directory, so a step could otherwise load a different build of a pinned extension and the run still pass. `LOAD 'httpfs'`, a quoted name with none of the three, is a bare `LOAD` (below).
- A statement that names the setting `custom_extension_repository` or `autoinstall_extension_repository`. After `SET custom_extension_repository = '/tmp/ext'`, a bare `INSTALL zipfs;` fetches from `/tmp/ext`, and the second setting does the same for an extension DuckDB installs on its own when a function needs one.
- A statement that names the setting `allow_extension_repositories`, unless it sets it to `'allowed'` (which registering `query_farm` needs), `'hosts_only'` or `'forbidden'`. DuckDB 2.0.1 defaults it to `'hosts'`.
- A statement that names the setting `extension_directory`, `extension_directories`, `extension_repository_directory` or `home_directory`, in any form DuckDB takes, `SET`, `SET GLOBAL` and `PRAGMA` among them. Each moves where DuckDB keeps and finds the extensions it installs or the trusted extension repository definitions it verifies them against, `home_directory` because DuckDB keeps both under it when none of the others is set, so a step that sets one installs a file where the check of each pinned extension does not read it, or redirects a custom repository away from its pinned keys. A test asks the DuckDB CLI it runs for each setting whose name holds `extension_` and `director`, or is `home_directory`, and fails naming each one arc does not refuse.
- A statement that names `allow_parser_override_extension` or `current_dialect`, in any form and whatever value it sets, and a string that names either. Each hands the SQL after it to a parser other than DuckDB's own, which an extension supplies: once `allow_parser_override_extension` is `'fallback'` or `'strict'`, an extension that registers a parser override reads each batch of SQL, and `current_dialect` selects a dialect an extension registers, with a tokenizer of its own that can read comments and strings by other rules. arc reads SQL as DuckDB's own parser does, so it refuses the switch rather than read the SQL after it by the wrong rules. DuckDB v2.0.0 ships no extension that registers either. A string is refused as well because a step can write the SQL a string holds to a file DuckDB runs later, such as `~/.duckdbrc`. DuckDB 2.0 removed `enable_peg_parser()`, the switch to 1.5's second parser, and arc no longer looks for it.

`FORCE INSTALL`, `INSTALL AND LOAD`, and `FORCE INSTALL AND LOAD` are checked as `INSTALL` is, in any letter case (including inline comments between keywords, path installs, and `FROM <repository>` clauses), and so is an `INSTALL` that follows `EXPLAIN ANALYZE`, which DuckDB runs. A step whose SQL arc cannot otherwise parse is checked too.

arc reads a SQL file as the DuckDB CLI reads a file given with `-f` with its own parser, which is how `arc run` runs a step. A statement that names a switch to another parser is refused (above). What the CLI does to the file before its parser sees it is arc's own reading, copied from DuckDB v2.0.0's source (`tools/shell/shell.cpp` and `src/parser/parser.cpp`); the tokens are DuckDB's own:

- The CLI's lines and the batches it hands the parser. A line starting with `.` or `#` while no statement is open is a dot command or a comment, and is not SQL, whatever quote or comment it holds. A statement is open until a line ends it with a `;` outside what the CLI reads as a string, a quoted name or a comment; on DuckDB 2.0 a `` ` `` opens a quoted name there as a `"` does, so after ``SELECT 1 AS `x;`` a `#` line is SQL. A line starting with the byte `0x03` drops the lines held before it. A NUL byte drops the rest of the chunk the CLI read it in.
- The parser's pre-pass, which reads a byte-order mark, a zero-width space (U+200B) and the other unicode spaces it knows as a space, except inside what it reads as a string or a comment.
- The tokens. arc asks the DuckDB that runs the step for the tokens of each batch, with `sql_tokenize`, which runs nothing and tokenises SQL its parser cannot parse. A comment is not SQL, and neither is text inside a string. A `/* */` comment nests, a `` `name` `` is a quoted name as a `"name"` is, and two `'…'` strings with a line end between them, and no `/* */` comment, are one string. An `INSTALL` takes its name as written: `INSTALL E'a\x5fb'` installs a file called `a\x5fb`, so it is refused as an install by path.

A file the DuckDB gives no tokens for, or tokens arc cannot read, is refused and does not run: arc exits 2, naming the step or hook and its file. `sql_tokenize` lives in DuckDB's autocomplete extension, which DuckDB's release build includes; a build without it, such as Homebrew's 2.0.0 at the time of writing, gives no tokens for any file, so `arc run` refuses it before any step with one message that names the DuckDB and the fix, installing the release build with DuckDB's own installer (`curl https://install.duckdb.org | DUCKDB_VERSION=2.0.1 sh`). arc's install script installs it when the `duckdb` on `PATH` lacks the extension. An empty file, or one holding only dot commands and `#` lines, has no tokens and nothing to refuse. A file's tokens are asked for once for each text it holds: a file read again unchanged (below) is not asked about again.

The refusal names the step or hook, the file and line, and what the statement installs, or the setting or parser switch it names. No variable lifts it.

## Each file, read again

A step can write a file while it runs, and a step runs in the Protocol's directory, so `COPY (SELECT 'INSTALL anofox_forecast FROM community;') TO 'models/s2.sql' (HEADER false, QUOTE '');` in one step replaces the file a later step runs. Just before each attempt of a SQL step, and just before each SQL hook, `arc run` reads the step's or hook's file again and checks it as the check before the run checks a file, by the rules above, whether it has changed since then, was not there when the run began, or is as it was. A file as it was draws nothing more and asks DuckDB nothing: it holds no statement that check refused, each extension it installs was compared with its pin then, and each warning it draws was printed then, once.

- **A step it refuses is a step that fails.** It does not run, and neither do the steps after it; the steps before it ran, and their tables stay. `arc run` exits 2, and the refusal names the step, its file and line, and what the statement installs or names, and does not say that no step ran. The `on_failure` and `on_exit` hooks read the step in `ARC_FAILED_STEP`, with `ARC_EXIT_CODE` set to `refused`. A step with `retry:` is checked before each attempt, so an attempt that writes over its own file and fails is refused before the next one.
- **A hook it refuses does not run.** A refused `on_success` or `on_exit` hook fails a run whose steps succeeded, with exit 2, where a hook that fails on its own leaves that run at exit 0 with a warning. A refused `on_failure` hook, or `on_exit` hook of a run that has failed already, prints its refusal beside the run's own error.
- **A vetted extension first found in a file read again** is checked there as the check before the run checks one: the warning for a DuckDB version its entry does not name, and its pin, each once in a run. A pinned one is installed and compared before the step or hook runs, which is refused with exit 2 when the hash differs, the refusal naming the extension, the pin and the hash found; one found equal is hashed again when the run ends. One with no pin draws the warning the check before the run prints.

This is not a boundary. A `command:` step can start a DuckDB of its own and install what it likes. arc hands DuckDB a step's file by its path, so a process an earlier step leaves running, such as one a `.shell` dot command starts in the background, can write over the file after arc has read it and before DuckDB does.

## What it does not check

- `INSTALL <name>` with no `FROM`, `INSTALL <name> FROM core`, and `LOAD <name> FROM core`. These use DuckDB's own repository.
- Bare `LOAD <name>` with no `FROM`, when the name holds no `.`, `/` or `\` (a `LOAD` of a path is refused, above). SQL does not say where a bare `LOAD` was installed from, and on DuckDB 2.0 a bare `LOAD` does not find extensions under `repositories/query_farm/`. (`LOAD <name> FROM <repository>` is checked as above.)
- The build of an extension installed from `core`, or loaded with a bare `LOAD` without an `INSTALL … FROM community` or `INSTALL/LOAD … FROM query_farm` in the Protocol's SQL. The pin check below covers the vetted extensions the SQL installs or loads from their listed repository.
- A `command:` step, and anything a step runs outside its SQL, a process it leaves running among them, which can write over a step's or hook's file after the check just before that step or hook runs has read it. **This check is not a sandbox.** arc does not sandbox a Protocol: a `command:` step can start a DuckDB of its own and install what it likes, and running a Protocol you did not write is running a shell script you did not read.
- SQL a step builds while it runs, SQL it writes to a file other than a step's or hook's own SQL file, and SQL held in a database it reads. arc reads the text of a Protocol's SQL files, not what that text computes or what a database holds, so it refuses none of these. On three shapes, read by the rules above, `arc run` prints one warning for the step or hook, naming its file and the line of each, and runs the step:
  - `query()` or `json_execute_serialized_sql()` called on anything but one string literal, or on a literal whose SQL makes such a call, in any letter case, quoted, or after a schema such as `main.`. These run a `SELECT` held in a string the step can assemble, such as `'FROM ' || 'raw_' || 'orders'`, and arc reads the string, not the `SELECT` it becomes. On DuckDB 2.0 each runs a single `SELECT` and nothing else, and a `SELECT` cannot run an `INSTALL` or set a setting, so the warning names only SQL arc does not read. A table's name followed by its column list, as in `CREATE TABLE query (a INT)`, is not a call.
  - `IMPORT DATABASE`, or `import_database` as in `PRAGMA import_database('imp')`. These run the SQL files of a directory, which a step can write with `COPY`, and those files can hold any statement, `INSTALL` among them.
  - A string or a quoted name holding `.duckdbrc`, in any letter case. The DuckDB CLI runs `~/.duckdbrc` before each step's file, and a step can write that file.

  The warning says arc does not read the SQL the step builds or writes, and not that the step installs anything. It reads shapes and is not a boundary: a path to `.duckdbrc` assembled from pieces, such as `'~/.duck' || 'dbrc'`, draws no warning. Neither does SQL held in a database. A view or a table macro holds SQL in a database, and a step that reads from it runs that SQL, in the database arc runs the step on or in one the step attaches: after `ATTACH 'lib.duckdb' AS lib;`, `FROM lib.v;` runs what the view `v` holds, which the step's file does not show.
- What a DuckDB CLI dot command in a SQL file runs, such as the file `.read` names or the program `.shell` starts. arc skips the dot command's line, as DuckDB does.
- A DuckDB version other than v2.0.0 and v2.0.1. The CLI's rules above were read from v2.0.0's source, v2.0.1 changes none of the steps they copy, and the tests that run a real DuckDB CLI check them against v2.0.1; another version's were not compared. The tokens are the DuckDB's own, whichever version it is.

## The DuckDB version

Each entry names the DuckDB version its build was probed for and its statement was run on. When a step installs an extension on the list and the engine reports a version the entry does not name, `arc run` prints one warning naming the extension, the engine's version and the entry's, and the run goes ahead.

## The build each extension is

A Protocol pins the build of each community extension it installs under the `extensions:` key of `arcform.yaml`, beside `engine_version:`: the extension's name, then the DuckDB version as DuckDB prints it, then the platform as `PRAGMA platform` prints it, then the SHA-256 of the installed file as 64 lower-case hex digits.

```yaml
engine_version: ">=2.0, <3"
extensions:
  zipfs:
    v2.0.0:
      linux_amd64: <the SHA-256 of the file DuckDB v2.0.0 installs on linux_amd64>
      osx_arm64: <the SHA-256 of the file DuckDB v2.0.0 installs on osx_arm64>
```

A manifest whose pin is not 64 lower-case hex digits is refused when it loads, and the message names the pin's place, such as `extensions.zipfs.v2.0.0.linux_amd64`.

- **Before any step or hook runs**, `arc run` validates every extension declared under a step's or hook's `extensions:` list (classifying each against the vetted list and DuckDB's core/statically linked catalog, and refusing unvetted names even if installed locally) alongside every vetted extension that a step's or hook's SQL installs `FROM community`, or installs or loads `FROM query_farm`. Statically linked extensions skip `INSTALL` (warning once when a statically linked third-party extension carries a top-level pin whose file cannot be hashed). For every remaining declared extension, `arc run` installs it outside step SQL when not already present locally (registering `query_farm` with both pinned public keys whenever needed), refusing with exit 1 without touching the network when `--offline` or `ARCFORM_OFFLINE=1` is set (`--no-download-assets` stays scoped to operator asset packs). For every vetted third-party extension that has a pin for the engine's DuckDB version and platform (whether declared under `extensions:` or installed in SQL), `arc run` ensures it is installed on the DuckDB the steps run on with no Protocol database and no `LOAD`, hashes the installed file (`install_path` in `duckdb_extensions()`, or `<extension_directory>/<version>/<platform>/repositories/query_farm/<name>.duckdb_extension` for `query_farm`), and refuses the run with exit 1 when that hash differs from the pin, when the install fails, or when no installed file is found. The refusal names the extension, the DuckDB version, the platform, the pin, the hash found and the file, and for a hash that differs names `arc upgrade <name>`; a refusal because the install failed or named no file says so and does not say the file differs. Before each SQL step or SQL hook runs, `arc run` preloads that step's or hook's declared `extensions:` via `-cmd "LOAD <name>;"` (or `-cmd "LOAD <name> FROM query_farm;"`) ahead of `-f <sql_path>`. The check runs whether or not the steps are fresh, and under `--force`.
- **Just before a step or hook runs**, an extension on the list that its file, read again, installs `FROM community` or installs or loads `FROM query_farm`, and that no check in the run has found, is checked as above: installed and compared when it has a pin, with the step or hook refused with exit 2 when the hash differs, as [Each file, read again](#each-file-read-again) says.
- **An extension with no pin** for the engine's DuckDB version and platform draws one warning naming the extension, the `extensions:` key of `arcform.yaml` and `arc upgrade <name>`, and the run goes ahead with whichever build DuckDB installs, and its run log names that build's hash, as [What a run records](#what-a-run-records) says. A pin for another DuckDB version or another platform alone is no pin for this one. When arc cannot read the engine's version it cannot choose a pin, and each extension is unpinned. A pin for an extension that the Protocol neither declares under step or hook `extensions:` nor installs in SQL is neither installed nor compared.
- **`arc run` does not write a pin**, and does not write `arcform.yaml`; `arc upgrade <name>` does, as [Writing a pin](#writing-a-pin) says. A run log holds the SHA-256 of the manifest it ran from, and so of its pins, and the hash of each extension the run's SQL installs, as [What a run records](#what-a-run-records) says.
- **When the run ends**, after the last step and the `on_exit` hook, and after a failed `on_init`, arc hashes each file it checked before the run, or just before a step or hook ran, again, and fails the run with exit 2 when one differs from its pin, naming the extension, the pin and the hash found; the run log gives an outcome other than `success`, and a run that failed already keeps its own error and prints this one beside it. A step can replace a pinned file during the run with `FORCE INSTALL <name> FROM community`, with `UPDATE EXTENSIONS`, or with a `command:` that writes to it. arc finds the change when the run ends, and the steps after the one that replaced the file may have loaded it by then.
- **An arc older than this change runs a pinned Protocol without checking it.** It reads a manifest holding `extensions:` and ignores the key.

## What a run records

A run log is the JSON file `arc run` writes under `build/.arcform/runs/`. When the last step and hook have run, and after the pinned files are hashed again, `arc run` asks the DuckDB the steps ran on once, with no Protocol database, for its version, its platform, and what `duckdb_extensions()` gives for each extension declared under step or hook `extensions:` or installed by name in the Protocol's SQL, from DuckDB's own repository, `FROM community`, or `FROM query_farm`. The question installs and loads nothing.

`arc run` also asks DuckDB, in each SQL step's and SQL hook's own process, which extensions it loaded. After the step's file has run, the same `duckdb` process lists the extensions `duckdb_extensions()` gives as loaded, with what it reports of each and a completion marker, into a file in a freshly created directory of arc's own under the system's temporary directory (named with a random nonce and retrying past any stale directory already on disk), which arc reads and removes when the step ends; nothing is written in the Protocol's directory. The DuckDB CLI runs the question only after a file that passes, so a step that fails gives no answer.

The record's `run.engine` gives:

- **`duckdb_cli`**, the version that DuckDB reports for itself (`SELECT version()`): the DuckDB the steps ran on, which `ARC_DUCKDB_BIN` or the search path chose.
- **`platform`**, the platform it reports (`PRAGMA platform`): `linux_amd64`.
- **`extensions`**, one entry for each extension declared under step or hook `extensions:`, installed by name in SQL, or loaded `FROM query_farm`, in the order the run first found it, as DuckDB reports it when the run ends; then one entry for each other extension DuckDB reported loaded in a SQL step's or hook's process, in the order the run first found it, as the process that first reported it gave it. An extension DuckDB loaded on its own, when a query called for one, is named as one a `LOAD` named is. Each entry gives its `name`, the `repository` it was installed from (`core`, `community`, `query_farm`), the `version` DuckDB reports for it (`extension_version`), and the `sha256` of the installed file (`install_path`, or `<extension_directory>/<version>/<platform>/repositories/query_farm/<name>.duckdb_extension` for `query_farm`), hashed by arc when the run ends.
- **`extensions_unreported`**, present only when one or more SQL steps or SQL hooks ran and gave no answer when asked which extensions their process loaded. Each entry records `place` (`step '<name>'` or `hook <slot> '<name>'`), `step` (`null` for a hook) and `file`, in the order the run executed them. Absent when every SQL step and hook that ran answered, so a record where a step loaded nothing can be told apart from one where a step gave no answer.
- **`skipped_installs`**, present only when arc skipped one or more `INSTALL` statements before running a SQL step or hook. When a step or hook holds a standalone `INSTALL <name>`, `INSTALL <name> FROM core`, `INSTALL AND LOAD <name>`, or `INSTALL AND LOAD <name> FROM core` for an extension the DuckDB CLI reports statically linked (`install_mode = 'STATICALLY_LINKED'` in `duckdb_extensions()`, matching extension names and aliases), arc runs a temporary copy of the file with that statement's install span blanked out to ASCII spaces (for `INSTALL AND LOAD`, only the `INSTALL ... AND ` prefix is blanked so `LOAD <name> [FROM core];` stays intact; line numbers are always preserved) and leaves the Protocol's file unchanged. Each entry records `place`, `step` (`null` for a hook), `file`, `extension`, `statement`, `line` and `byte_range`. `FORCE INSTALL`, `FORCE INSTALL AND LOAD`, installs from any repository other than `core`, versioned installs, non-statically-linked extensions and installs inside SQL built at run time are not skipped.
- **`duckdb`**, as before: the version of the DuckDB library `arc` itself is linked with, which reads the run's database to measure its tables. It is not the DuckDB the steps ran on, and the two differ when `ARC_DUCKDB_BIN` or the search path gives the steps another version.

```json
"engine": {
  "arc": "0.1.0",
  "duckdb": "v2.0.0",
  "duckdb_cli": "v2.0.0",
  "platform": "linux_amd64",
  "extensions": [
    { "name": "zipfs", "repository": "community", "version": "v2.0.0", "sha256": "<64 hex digits>" },
    { "name": "httpfs", "repository": "core", "version": "827222f", "sha256": "<64 hex digits>" }
  ]
}
```

- **It records them with or without a pin.** In a run that succeeds, a pinned extension's hash is its pin. When a step replaced a pinned file, the run fails when it ends and the record gives the hash of the file DuckDB names then. An extension with no pin records the hash of whichever build DuckDB installed, so two runs of one Protocol say whether the build changed between them.
- **Recording refuses no run.** A value DuckDB does not give is `null`: the repository and the version of a file DuckDB holds no install record for, and the hash when DuckDB names no installed file or names one arc cannot read. When DuckDB cannot be asked, `duckdb_cli` and `platform` are `null` and each extension is named with no hash. In none of these does the run's outcome, exit code or output change, and arc prints nothing for it.
- **A Protocol with no SQL step or hook asks DuckDB nothing**, and `duckdb_cli`, `platform` and `extensions` are `null`. A record written before these keys were added reads with each absent.
- **An extension built into the DuckDB CLI**, such as `json`, has no file until an `INSTALL` names it: DuckDB reports `(BUILT-IN)` as its `install_path`. One the SQL installs by name is named with no hash. One a step only loads is not named, since the DuckDB version the record gives covers it. After `INSTALL json` on a machine, DuckDB fetches a file and names it in each process there, so the record names `json` with that file's hash whenever a step loads it, while the code that runs is still the one linked into the CLI.
- **arc asks the processes it starts to run SQL.** A SQL step and a SQL hook are asked. A `command:` step's own processes are not, a `duckdb` it starts among them, since arc does not start them. The DuckDB an `op:` step opens is not asked either, though arc opens it: `finetype_validate` installs and loads `finetype` from the community repository there (or loads the file named by `extension:` or `FINETYPE_DUCKDB_EXT`), and `ducklake_publish` installs and loads `ducklake` there.
- **A step whose process gives no answer is named in `extensions_unreported`**, and its outcome is recorded as it was. A step that fails or times out gives no answer, so an extension it loaded before it failed is not named. A step that leaves external access off, with `SET enable_external_access = false`, gives no answer, since DuckDB then refuses `duckdb_extensions()` itself; so does one that leaves `SET disabled_filesystems = 'LocalFileSystem'` or `.safe_mode` set, or one where arc could not create an answer directory or its temporary directory path holds a `'`. In each, the step passes or fails as it did, its outcome and arc's exit code are what they were, the record names each extension the SQL installs by name, and `run.engine.extensions_unreported` names that step or hook so the record does not read as complete.
- **A step that runs `.open` reports only the database it ends on.** Switching databases with `.open other.duckdb` opens a fresh database inside the DuckDB CLI process, so `duckdb_extensions()` after the file runs lists only extensions loaded after the last `.open`; any extension loaded before `.open` is not named in `extensions`. The process still answers for the database it ends on, so the step is not named in `extensions_unreported`.
- **The question leaves a step's exit code, stdout and stderr as the step left them**, for a step that passes, fails or ends in `.exit`, and for one that leaves `.echo on`, `.output <file>`, `.changes on` or external access off. It turns `.bail` off before it asks, so a question DuckDB refuses does not end the process with exit 1, and turns `.timer` off; and it writes its answer with `.once` to arc's file rather than to stdout or to the file a step's `.output` names, and what `.echo on` or `.changes on` prints of the question goes there with it. Four settings a step can leave print something with it. After `.timer on` the step's stdout holds its own `Run Time` lines and none for the question. After `PRAGMA enable_profiling` stderr holds the question's profile after the step's own. After `.safe_mode` stderr holds DuckDB's refusal of `.once`, `.output/.once/.excel cannot be used in -safe mode`, and after `SET disabled_filesystems = 'LocalFileSystem'` its refusal of `duckdb_extensions()`, `Permission Error: File system LocalFileSystem has been disabled by configuration`; each exits 0.

## Writing a pin

`arc upgrade <name>` writes or replaces the pin of an extension on this list for the DuckDB version and platform of the machine it runs on, from the build its listed source (`community` or `query_farm`) serves, in the Protocol directory `--dir` names (the working directory by default).

1. It refuses a name that is not on this list before DuckDB is asked anything. A core extension such as `excel` and one built into DuckDB such as `json` are not on it, since the list holds vetted third-party extensions alone.
2. It asks the DuckDB the steps run on for its version, and applies the version check `arc run` applies. When the entry does not name that version it prints the warning `arc run` prints and goes on.
3. It asks DuckDB its platform, then runs `FORCE INSTALL <name> FROM community` and `LOAD <name>` (or, for `query_farm`, enables custom repositories, registers `query_farm` with both pinned public keys, and runs `FORCE INSTALL <name> FROM query_farm; LOAD <name> FROM query_farm`) on the DuckDB the steps run on, with no Protocol database. `FORCE`, because an `INSTALL` that finds the file present leaves it as it is, and a changed file would be pinned; `LOAD`, because DuckDB checks an extension's signature when it loads it, so the pin is for a file DuckDB loads.
4. It writes the SHA-256 of the installed file (`install_path`, or `<extension_directory>/<version>/<platform>/repositories/query_farm/<name>.duckdb_extension` for `query_farm`) under `extensions:`, `<name>`, the version and the platform, adding each key that is missing at the end of the mapping it joins, and `extensions:` itself at the end of the file, or replacing the pin there was. Every other byte of `arcform.yaml` stays as it was, the other pins and comments among them, and the file as it was is a checkpoint that `arc history list` lists. It prints the extension, the version, the platform and the hash, and the hash it replaced. When the pin holds that hash already it writes nothing.

It refuses with exit 1, and leaves `arcform.yaml` as it was, when arc cannot read DuckDB's version or platform, when DuckDB fails the install or the load, carrying DuckDB's own reason, and when DuckDB names no installed file.

- **It pins one DuckDB version and platform**, the machine's, and leaves the pins for others as they were. An author whose Protocol runs on `linux_amd64` and on `osx_arm64` runs `arc upgrade` on each.
- **It is the command `arc run` names** in its warning for an extension with no pin and in its refusal of a pin that differs from the installed file. Run after that refusal, it installs the build the registry serves over the file that differed, so the pin it writes is that build's.
- **It writes a pin for an extension the Protocol's SQL does not install**, since a step's file can be written during the run.

A `~/.duckdbrc` that sets `extension_directory`, `extension_directories`, `extension_repository_directory` or `home_directory` lies outside the Protocol. The check starts DuckDB as a step's DuckDB is started, so that file moves the directory the check reads and the directory a step installs to together.

## Preparing extensions outside a run

`arc extensions ensure [--dir <DIR>] [--ext <NAME>...] [--offline] [--json]` runs the exact same unified classifier, vetted-list check, static-link fast path, Query.Farm pinned-key repository registration, `INSTALL`, and top-level SHA-256 pin verification as `arc run` without executing steps, mutating `arcform.yaml`, or opening a Protocol database.

- **Selecting extensions:** pass one or more `--ext <NAME>` flags to ensure explicit extension names, or omit `--ext` to ensure every extension declared under step and hook `extensions:` in `<DIR>/arcform.yaml` (`--dir` defaults to `.` when both `--dir` and `--ext` are omitted). When `--dir` is passed alongside `--ext`, `arc` loads `arcform.yaml` if present so top-level `extensions:` SHA-256 pins are checked.
- **Offline verification:** `--offline` (or `ARCFORM_OFFLINE=1`) checks local presence, Query.Farm's pinned repository fingerprints, and manifest pins without attempting any network `INSTALL`.
- **Output modes:** without `--json`, `arc` prints one readable status line per ready extension and writes warnings or refusals to stderr. With `--json`, `arc` streams flushed newline-delimited JSON (NDJSON) events on stdout (`checking`, `installing` only when an install actually runs, `ready` with `status` of `already_installed`, `installed`, or `statically_linked`, `refused` with `code` of `unvetted`, `pin_mismatch`, `install_failed`, or `offline_missing`, and a closing `{"event":"done","ok":true|false}`).
- **Exit codes:** `0` when every requested extension is ready; `2` when an extension is unvetted or fails a manifest SHA-256 pin check; `1` on offline-missing, install, engine, or input failures.

## Adding an extension

An extension joins the list by passing four checks:

1. **Permissive licence.** The extension's licence at the commit its build reports, together with the licences of any libraries it bundles, must be permissive: `MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `Boost Software License 1.0` (`BSL-1.0`), `Unlicense`, `ISC`, `Zlib`, `PSF-2.0`, `0BSD`, `MIT-0`, `curl`, `CC0-1.0`, `Unicode-3.0`, or `CDLA-Permissive-2.0` (or a dual `OR` licence whose options are all on this list). Where an extension's repository holds no licence file at the probed ref, a permissive licence declared in its registry descriptor stands as the verdict.
2. **Dual-platform builds.** Its listed source (`community` or `query_farm`) serves builds for both `linux_amd64` and `osx_arm64` on every DuckDB version the entry names.
3. **Passing proof.** A statement runs the extension on data and checks the result on each platform and DuckDB version.
4. **Signed installation and hash verification.** The extension installs through DuckDB's own signed `INSTALL` from `community` or from a pinned-key repository (`query_farm`), with the installed file's SHA-256 recorded and checked on each run.

Add the entry to `src/vetted_extensions.json` and the matching row to [The list](#the-list) on this page in the same change.
