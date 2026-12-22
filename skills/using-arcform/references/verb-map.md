# Verb map: the CLI and MCP forms of every verb

Every verb the skills use, as an `arc` command and as the matching `arc mcp` tool. The two forms do the same thing: pick the column for the way you reach arc. An agent with a shell can use either; an agent with only `arc mcp` (a desktop chat app, say) uses the MCP column and never needs to write a file itself.

In the CLI column, `--dir` defaults to the current directory; for `arc edit-protocol` it goes before the edit (`arc edit-protocol --dir <dir> replace <path> <value>`). In the MCP column, pass `dir` as the Protocol folder's absolute path: the server's working directory is not yours.

## Discover

| What it does | CLI | MCP |
| --- | --- | --- |
| Read a Protocol's `arcform.yaml` (and optionally its SQL models) without running it or opening a database | `arc protocol spec --dir <dir>` (add `--models` for SQL files, `--json` for JSON) | `protocol_spec` with `dir`, `models` |
| Read a Protocol without running it: steps, statements, reads, creates, changes, declared dependencies and assets | `arc protocol read --dir <dir>` | `protocol_read` with `dir` |
| Describe a table already in a Protocol's database: row count, column types, null counts, five sample rows | `arc table describe <table> --dir <dir>` | `table_describe` with `table`, `dir` |
| Run read-only SELECTs and return the rows | `arc sql query "<select>" --limit 100 --dir <dir>` | `sql_query` with `sql`, `limit`, `dir` |
| Say what arc reads a SQL statement as: an operation it holds, or none | `arc sql recognise "<statement>"` | `sql_recognise` with `sql` |
| Say what a recorded step was recorded as: its operation, tables and arguments | `arc operation read <step> --dir <dir>` | `operation_read` with `step`, `dir` |
| List the SQL operations and explorer-facing operators arc holds | `arc operation list --json` | `operation_describe` (no arguments) |
| Find a SQL operation or explorer-facing operator by a word for it: its title, another tool's name for it, or its sentence (each JSON hit's `kind` tells you whether to record via `operation_record` or `operator_record`) | `arc operation search --json "<words>"` | `operation_search` with `text` |
| Say what one operation or operator takes | `arc operation describe <long-name>` | `operation_describe` with `operation` |
| List the operators | `arc operator describe` | `operator_describe` with no arguments |
| Give one operator's `with:` JSON Schema | `arc operator describe <operator>` | `operator_describe` with `operator` |
| Validate an operator's `with:` block without writing or running | `arc operator check <operator> --with '<json>' --json` | `operator_check` with `operator`, `with` |
| Describe one operator step: its values as set, in force and bounded by its input | `arc step describe <step> --dir <dir>` | `step_describe` with `step`, `dir` |

## Profile and type

| What it does | CLI | MCP |
| --- | --- | --- |
| Type each column of a table in the Protocol with FineType | `arc table profile <table> --sample-size 100 --dir <dir>` | `table_profile` with `table`, `sample_size`, `dir` |
| A JSON Schema the table's rows pass, from the same sample as the profile | `arc table profile <table> --format json-schema --sample-size 100 --dir <dir>` | `table_profile` with `table`, `format`, `sample_size`, `dir` |
| Save that schema in the Protocol | `arc protocol write-file schemas/<table>.json --dir <dir> < schema.json` | `protocol_write_file` with `path`, `content`, `dir` |
| Validate a table against the saved schema | `arc table validate <table> --schema schemas/<table>.json --dir <dir>` | `table_validate` with `table`, `schema`, `dir` |
| Profile a CSV file before it is loaded | `finetype profile -f <file.csv> -o json` | `profile` with `file`, `format`; `file` absolute |
| A JSON Schema for a CSV file, from the same sample as the profile | `finetype profile -f <file.csv> -o json-schema --sample-size 100` | `profile` with `file`, `format`, `sample_size`; `file` absolute |
| Validate a CSV or Parquet file against a schema | `finetype validate <file> <schema.json> -o json` | `validate` with `file`, `schema`, `format`; `file` and `schema` absolute (`<dir>/schemas/<table>.json`) |
| Type a handful of loose values | `finetype infer -f <values.txt> -o json` | `infer` with `values` |
| Browse FineType's types, or export one type's schema | `finetype taxonomy <type-key> -o json` | `taxonomy` with `type_key`, `format` |

The `finetype` rows run a separate binary; arc's MCP server federates them as tools. Those tools take no `dir` and run from the server's working directory, so give them absolute paths. Prefer the `arc table` verbs once the data is in a Protocol: they read any table, not only a CSV file.

## Record

Recording writes the step into `arcform.yaml` (and a model under `models/`) and runs nothing.

| What it does | CLI | MCP |
| --- | --- | --- |
| Make a new Protocol | `arc create-protocol <dir> --name <name>` | `protocol_create` with `dir`, `name` |
| Record a SQL statement as a step | `arc sql record "<statement>" --name <step> --description "<why>" --dir <dir>` | `sql_record` with `sql`, `name`, `description`, `dir` |
| Change the SQL of a step already recorded (a SQL, check or measure step), in place | `arc sql rewrite "<sql>" --step <step> --dir <dir>` | `sql_rewrite` with `sql`, `step`, `dir` |
| Record an operation arc holds (such as `filter-rows`) as a step | `arc operation record <long-name> --on <table> --name <step> --arg <key>=<value> --description "<why>" --dir <dir>` | `operation_record` with `operation`, `on`, `name`, `arguments`, `description`, `dir` |
| Update an existing generated operation step in place, preserving surrounding comments (refuses hand-edited models) | `arc operation update --step <step> --operation <long-name> --on <table> --arg <key>=<value> --description "<why>" --dir <dir>` (use `--secret` / `--clear-secrets` and `--clear-description` as needed) | `operation_update` with `step`, `operation`, `on`, `arguments`, `secrets`, `description`, `dir` |
| Record an operator step (accepts `name` or `name@<semver>`), its `with:` checked against schema and typed config | `arc operator record <operator> --name <step> --with '<json>' --description "<why>" --dir <dir>` | `operator_record` with `operator`, `name`, `with`, `description`, `dir` |
| Update an existing operator step's `with:` (and optional `description:`) in place, preserving surrounding comments | `arc operator update --step <step> --with '<json>' --description "<why>" --dir <dir>` (omit `--description` to keep existing; pass `--clear-description` to clear) | `operator_update` with `step`, `with`, `description`, `dir` (omit `description` to keep, pass null to clear) |
| Replace one value in the spec | `arc edit-protocol --dir <dir> replace <path> <value>` | `protocol_edit` with `edit`, `path`, `value`, `dir` |
| Rewrite one occurrence inside a value | `arc edit-protocol --dir <dir> rewrite <path> <from> <to>` | `protocol_edit` with `edit`, `path`, `from`, `to`, `dir` |
| Add a key to a mapping | `arc edit-protocol --dir <dir> add <path> <key> <value>` | `protocol_edit` with `edit`, `path`, `key`, `value`, `dir` |
| Append an item to a sequence | `arc edit-protocol --dir <dir> append <path> <item>` | `protocol_edit` with `edit`, `path`, `item`, `dir` |
| Delete an element | `arc edit-protocol --dir <dir> delete <path>` | `protocol_edit` with `edit`, `path`, `dir` |
| Move an item within a sequence | `arc edit-protocol --dir <dir> reorder <path> name=<item> before=<other>` (or `after=<other>`; two indices also work) | `protocol_edit` with `edit`, `path`, `from`, `to`, `dir` |
| Write the requirements README | `arc protocol write-file README.md --dir <dir> < README.md` | `protocol_write_file` with `path`, `content`, `dir` |
| Write a check query | `arc protocol write-file checks/<name>.sql --dir <dir> < check.sql` | `protocol_write_file` with `path`, `content`, `dir` |

## Run and check

| What it does | CLI | MCP |
| --- | --- | --- |
| Run the Protocol and get its run log | `arc run --param <key>=<value> --dir <dir>` | `protocol_run` with `dir`, `params` |
| Re-run every step, fresh or not (offer it; do not default to it) | `arc run --force --dir <dir>` | `protocol_run` with `dir`, `force` |
| Check whether declared secret environment variables are set (never prints values) | `arc secrets check --dir <dir>` (optional `--runnable`, `--target <name>`, `--publish`, `--json`) | None: secrets are checked and injected on the command line or in Brightfield |
| List the recorded versions of the spec, or of one file | `arc history list --json --file <file> --dir <dir>` | `history_list` with `file`, `dir` |
| Print the bytes one version recorded | `arc history show <id> --file <file> --dir <dir>` | `history_show` with `id`, `file`, `dir` |
| Roll the spec, or one file, back to a version | `arc history restore <id> --file <file> --dir <dir>` | `history_restore` with `id`, `file`, `dir` |

## Present

| What it does | CLI | MCP |
| --- | --- | --- |
| Write a chart Brightfield opens | `arc protocol write-file charts/<name>.yaml --dir <dir> < chart.yaml` | `protocol_write_file` with `path`, `content`, `dir` |
| Write a dashboard that arranges charts | `arc protocol write-file dashboards/<name>.yaml --dir <dir> < dashboard.yaml` | `protocol_write_file` with `path`, `content`, `dir` |
| Report each chart or dashboard that names a table, column or chart the Protocol does not make | `arc chart check --dir <dir>` | `chart_check` with `dir` |
| Look at a chart or dashboard: Brightfield draws it in light and dark | `arc chart render charts/<name>.yaml --dir <dir>` (or `dashboards/<name>.yaml`; optional `--theme light` or `--theme dark`), then open the paths it prints | `chart_render` with `path`, `theme`, `dir` |
| Move the files of an older Protocol's `panels/` folder to `dashboards/` | `arc chart move-panels --dir <dir>` | `chart_move_panels` with `dir` |
| Validate and write the bound report (`report.md`, or `report:` in `arcform.yaml`) | `arc report write --dir <dir> < report.md` (or `--file <path>`, `--prose "<text>"`, `--target <name>`) | `report_write` with `prose`, `dir`, `target` |
| Validate the saved bound report against the latest run, database and charts | `arc report check --dir <dir>` (optional `--target <name>`) | `report_check` with `dir`, `target` |
