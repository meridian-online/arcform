# Step kinds: which to record, and how

Every step goes into the Protocol through a record verb, and every record verb runs nothing. Take the first kind that fits.

| Order | Kind | When |
| --- | --- | --- |
| 1 | An operation arc holds | `sql_recognise` names one for your statement |
| 2 | A SQL step | Any other statement DuckDB parses |
| 3 | An operator | Fetching, entity resolution, embedding, projection, export or publishing |
| 4 | A shell command | Nothing above can do it |

The order is about what arc can see. An operation is a step arc knows by name: it knows what the step does, not only what it reads and writes, and shows it that way. A SQL step is read by arc's SQL introspection, so arc knows its inputs and outputs. An operator declares what it reads and writes and has its `with:` checked before anything runs. A shell command is opaque: arc sees neither what it reads nor what it writes unless you declare them, so it comes last.

## 1. An operation arc holds

Ask arc what it reads your statement as. When the reply names an operation (`filter-rows`, `sort-rows`), record that operation. `sql_record` does this for you: a statement `sql_recognise` names is recorded as the operation's step either way.

| Step | CLI | MCP |
| --- | --- | --- |
| What arc reads a statement as | `arc sql recognise "<statement>"` | `sql_recognise` with `sql` |
| Say what a recorded step was recorded as: its operation, tables and arguments | `arc operation read <step> --dir <dir>` | `operation_read` with `step`, `dir` |
| The SQL operations and explorer-facing operators arc holds | `arc operation list --json` | `operation_describe` (no arguments) |
| What one operation takes | `arc operation describe <long-name>` | `operation_describe` with `operation` |
| Record it | `arc operation record <long-name> --on <table> --name <step> --arg <key>=<value> --description "<why>" --dir <dir>` | `operation_record` with `operation`, `on`, `name`, `arguments`, `description`, `dir` |
| Update an existing generated operation step in place (refuses hand-edited models) | `arc operation update --step <step> --operation <long-name> --on <table> --arg <key>=<value> --description "<why>" --dir <dir>` (use `--secret` / `--clear-secrets` and `--clear-description` as needed) | `operation_update` with `step`, `operation`, `on`, `arguments`, `secrets`, `description`, `dir` |

`SELECT *` from one table with a `WHERE` and no other clause is `filter-rows` on that table.

## 2. A SQL step

Record a `SELECT`. arc writes it as a model under `models/` that makes a table named after the step, so the step's name is the table's name. One `SELECT` per step: one table, one purpose.

| Step | CLI | MCP |
| --- | --- | --- |
| Record a statement as a step | `arc sql record "<select>" --name <step> --description "<why>" --dir <dir>` | `sql_record` with `sql`, `name`, `description`, `dir` |
| Change a SQL, check or measure step's statement in place | `arc sql rewrite "<sql>" --step <step> --dir <dir>` | `sql_rewrite` with `sql`, `step`, `dir` |
| Try the `SELECT` first, read-only | `arc sql query "<select>" --limit 20 --dir <dir>` | `sql_query` with `sql`, `limit`, `dir` |

Trying a `SELECT` with `sql_query` is how you check it before recording; the answer still comes from the recorded step and a run, never from the query.

To change a SQL step's statement, rewrite its model in place with `sql_rewrite` (`arc sql rewrite`): the step keeps its name and its place. A statement arc reads as an operation stays that operation's step; anything else becomes your own SQL. A check or measure step's query is rewritten the same way, as typed, and must stay one query. To change a step's name or kind, or an operator or command step, delete it and record it again under the same name; it is recorded at the end of the list, so move it back before the steps that read its table.

Address a step by its name, `steps[name=<step>]`, rather than by its place, `steps[<i>]`, counting from 0. arc looks the name up in the file as it edits it, so a step that another writer added or moved since you read the file does not turn the edit onto its neighbour. A name works anywhere an index does, as in `steps[name=<step>].with.<key>`.

| Step | CLI | MCP |
| --- | --- | --- |
| Delete the step named `<step>` | `arc edit-protocol --dir <dir> delete 'steps[name=<step>]'` | `protocol_edit` with `edit`, `path`, `dir` |
| Move a step | `arc edit-protocol --dir <dir> reorder steps name=<step> before=<other>` (or `after=<other>`) | `protocol_edit` with `edit` set to "reorder", `path`, `from` (`name=<step>`), `to` (`before=<other>` or `after=<other>`), `dir` |

## 3. An operator

Use an operator for work that is not a query over tables already in the database. arc 0.4.0 holds these; `operator_describe` with no arguments (`arc operator describe`) lists the current set.

| Purpose | Operators |
| --- | --- |
| Fetching | `http_fetch` (one file at an address, or the reply to a request with a body, with `method: POST`; use `headers_env:` for secret headers), `opendal_fetch` (one file from S3, R2, Google Cloud Storage, Azure, FTP, SFTP or HDFS), `opendal_list` (a row for each file such a store holds), `html_link_discover` (the links on an index page; use `headers_env:` for secret headers), `archive_extract` (members of a zip, tar or gzip archive; `remove_stale: true` deletes what the current archive does not hold from `dest`, for a member renamed on each publish), `dlt` (one resource of a paginated REST API, configured by dlt's `rest_api` source in `with: source:` and optional env-backed `with: auth:`) |
| Entity resolution | `splink` (scores record pairs with a Splink model the Protocol supplies, for any dataset) |
| Prediction | `ydf` (trains a gradient boosted trees, random forest or CART model on a Parquet file with optional hyperparameter tuning, backward feature selection and out-of-fold predictions, and writes its predictions, logs and model), `ydf_analyze` (explains a saved YDF decision forest through variable importance, partial dependence, per-row SHAP values, or a readable tree structure), `ydf_apply` (scores a Parquet file with a model `ydf` saved, without its training data), `sklearn_linear` (trains a softmax regression or a linear SVM on a table with scikit-learn, and writes the model table `apply-model` scores with), `model_store` (saves a model table `train-linear-model` or `sklearn_linear` made to a folder, or loads one back, refusing another library or version), `statsforecast` (the next periods of each time series in a Parquet file, with prediction intervals, from ARIMA, ETS, Theta or a baseline, named or chosen for each series), `surprise` (the top items for each user from a Parquet file of user, item and rating rows, and predicted ratings when asked), `hmmlearn` (the hidden state of each row of one or more sequences in a Parquet file, from a hidden Markov model of numbers, counts or symbols, and the model and each sequence's log-likelihood when asked), `sklearn_mlp` (trains a small neural network on a Parquet file with scikit-learn, saves it to a directory, and writes predictions when asked) |
| Description | `rules` (finds the conditions that pick out a labelled group in a Parquet file, one row per rule as SQL with its support and precision) |
| Optimisation | `highs` (the best values for a set of variables under constraints, as a linear, mixed-integer or quadratic problem stated in Parquet files; an infeasible or unbounded problem does not fail the step, so check `status` in its `summary`) |
| Images | `image_embed` (a vector for each image file a table column names; its model is a one-off 352 MB download pinned under `packs:`, and recording the step without the pin prints the lines to add) |
| Text | `analyse_text` (adds VADER sentiment scores and detected language columns to each row of a text column, in process with no download), `find_topics` (discovers topics across a Parquet file's text column with scikit-learn's latent Dirichlet allocation under `uv`, writing the topics and each document's topic weights) |
| Projection | `umap_project` (a two-dimensional map of vector or number columns; for text, record `embed-text` and a `parquet_export` before it), `reduce_columns` (reduces many numeric columns to a few with PCA, truncated SVD or t-SNE; `fit:` keeps a PCA or SVD fit so rows added later land in the same space) |
| Export and description | `parquet_export`, `opendal_put` (sends a file as it is to any store `opendal_fetch` reads, save HTTP), `datapackage_describe`, `describe_write` (a table's data dictionary and JSON Schema, and the Protocol's lineage), `finetype_validate`, `frictionless_validate`, `lake_descriptor` (a table's finished descriptor, or every table's, from a lake, for `parquet_export`'s `carry_created_from`; a table the lake lacks is a first publish), `stata_write` (a table to a Stata `.dta` file), `archive_create` (named or matched files into a zip, tar or tar.gz) |
| Publishing | `ducklake_write` (tables into a DuckLake on object storage, upserted on their keys as one snapshot; without the write credential it publishes into a local lake and the run stays green, and `arc run --publish` makes the live publish required), `ducklake_publish` (one Parquet file into a DuckLake catalog whose data path is local), `database_write` (creates, replaces or adds new rows to a table or collection in a PostgreSQL, MySQL, SQL Server, BigQuery, Databricks, MongoDB, SQLite or DuckDB connection whose `read_only` is `false`), `google_sheets_write` (replaces what a sheet of a Google Sheets spreadsheet holds with a table; its credential comes through `credentials_env:`) |
| Databases | `mongodb_read` (reads a MongoDB collection, selected fields or read-only aggregation pipeline into a DuckDB table; SQL databases are read through the `read-table` and `query-in-database` operations) |
| A pinned script | `uv` (Python), `bun` (JavaScript or TypeScript), `uvr` (R): a script in the Protocol pinned by its digest, with its packages pinned by version |
| Reading files | `statistics_read` (a SAS, SPSS or Stata file; `variables:` adds a table of labels and formats, `values: labels` loads labels in place of codes), `pdf_read` (a PDF's text, a row for each page, with its metadata; `words:` and `lines:` add positioned words and printed lines in top-down page points, with `line_tolerance:` controlling line grouping), `evtx_read` (a Windows event log). YAML, log, OpenDocument, Google Sheets, XML and HTML-table files are read by operations instead: `arc operation search read` |
| Column transforms | `convert_charset` (transcodes a table column between named character sets), `encrypt_column` (deterministically encrypts or decrypts a table column with AES-256-SIV using a key supplied through `key_env:`), `standardise_contact` (splits people's names into parts and writes phone numbers in one form), `parse_international_address` (splits addresses from any country; its first run downloads a 763 MB model, so say so first, and use the `parse-address` operation for United States addresses) |
| Matching to a reference | `reconcile` (looks up each value of a column in a reconciliation service such as Wikidata's and marks it `matched`, `review` or `none`; the column's values are sent to that service, so ask first when they are private) |
| Nested Protocols | `run_protocol` (runs another Protocol in an isolated workspace, passing parameters, input files and named secrets, and bringing back its declared outputs and check outcomes) |

Read the operator's `with:` before recording it, and pass it as JSON. `operator_record` checks it against the operator's schema and refuses a block that does not fit, naming the field, with the Protocol untouched.

| Step | CLI | MCP |
| --- | --- | --- |
| The operator's `with:` schema | `arc operator describe <operator>` | `operator_describe` with `operator` |
| Validate a candidate `with:` block before recording | `arc operator check <operator> --with '<json>' --json` | `operator_check` with `operator`, `with` |
| Record it (accepts `name` or `name@<semver>`) | `arc operator record <operator> --name <step> --with '<json>' --description "<why>" --dir <dir>` | `operator_record` with `operator`, `name`, `with`, `description`, `dir` |
| Update an existing operator step's `with:` (and optional `description:`) in place | `arc operator update --step <step> --with '<json>' --description "<why>" --dir <dir>` (omit `--description` to keep existing; pass `--clear-description` to clear) | `operator_update` with `step`, `with`, `description`, `dir` (omit `description` to keep, pass null to clear) |
| Change one value of its `with:` | `arc edit-protocol --dir <dir> replace 'steps[name=<step>].with.<key>' <value>` | `protocol_edit` with `edit`, `path`, `value`, `dir` |

An operator's output file is declared by the operator, so do not add a `produces:` for it: a step that reads the file depends on its path. A fetch that should not re-download on every run takes a precondition, as brewtrend's do:

```yaml
- name: fetch_cask_30d
  description: Download cask install counts for the last 30 days
  op: http_fetch@1
  with:
    url: https://formulae.brew.sh/api/analytics/cask-install/homebrew-cask/30d.json
    out: data/cask/30d.json
  preconditions:
    - modified_after: { path: data/cask/30d.json, period: 24h }
```

Record a fetch (this records the step and runs nothing, so nothing is downloaded):

```sh arc-example
arc operator record http_fetch --name fetch_rates --with '{"url": "https://example.com/rates.csv", "out": "data/rates.csv"}' --description "Download the day's exchange rates"
```

```text expect
recorded step fetch_rates as http_fetch
```

Over MCP:

```json tool=operator_record
{"operator": "http_fetch", "name": "fetch_rates", "with": {"url": "https://example.com/rates.csv", "out": "data/rates.csv"}, "description": "Download the day's exchange rates", "dir": "/Users/me/work/rates"}
```

## 4. A shell command, last

Only when no operation, SQL step or operator can do the work: a tool arc has no operator for, such as making a Word document from Markdown, or printing a file to the terminal (almanac's `show`). No record verb writes a command step; append it to the spec as YAML, with its own `- ` line indented to match the other steps.

| Step | CLI | MCP |
| --- | --- | --- |
| Append a command step | `arc edit-protocol --dir <dir> append steps '<item>'` | `protocol_edit` with `edit`, `path`, `item`, `dir` |

Give it a `description:`, and declare what it reads (`depends_on:`) and writes (`produces:`), because arc cannot see either. Keep the command to one short line. It runs on arc's own shell, a bash-compatible shell built into arc, not the machine's `sh`, so it behaves the same wherever the Protocol runs. Before step 1, `arc run` refuses any line that does not parse or that calls a program outside the core set (allowed shell builtins, `arc run`, and the 11 file/path utilities `basename`, `cat`, `cp`, `dirname`, `head`, `ln`, `mkdir`, `mv`, `rm`, `tail`, `touch`) unless the step declares that binary in a `tool:` precondition; lifecycle hooks may call only the core set. Without a precondition a command step runs on every run; adding a `tool:` precondition lets the step skip when its command, outputs and tool identity are unchanged, so pair it with `- command: "false"` when the step must run on every run. Try the line first with `arc shell -c '<line>'`, which runs it on the same shell without manifest restrictions.

```json tool=protocol_edit
{"edit": "append", "path": "steps", "item": "  - name: readme_as_word\n    description: Make a Word copy of the README for the user to send\n    command: pandoc -o build/readme.docx README.md\n    depends_on: [README.md]\n    produces: [build/readme.docx]\n    preconditions:\n      - tool: { name: pandoc, contents: true }\n", "dir": "/Users/me/work/monthly_sales"}
```
