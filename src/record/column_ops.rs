//! Catalogue operations on a table's columns: `hide-column`, `rename-column`,
//! `derive-column`, `cast-column`, `fill-nulls`, `reorder-columns`,
//! `split-column`, `promote-headers`, `set-column-metadata`, `encode-column`,
//! `scale-column`, `map-schema` and `cluster-values`.

use super::*;

/// The long name of the operation that hides a column, written once as
/// `FILTER_ROWS` is.
pub(super) const HIDE_COLUMN: &str = "hide-column";

/// The long name of the operation that renames a column, written once as
/// `FILTER_ROWS` is.
pub(super) const RENAME_COLUMN: &str = "rename-column";

/// The long name of the operation that adds a column computed from a SQL
/// expression, written once as `FILTER_ROWS` is.
pub(super) const DERIVE_COLUMN: &str = "derive-column";

/// The long name of the operation that converts a column to another type,
/// written once as `FILTER_ROWS` is.
pub(super) const CAST_COLUMN: &str = "cast-column";

/// The long name of the operation that fills a column's missing values, written
/// once as `FILTER_ROWS` is.
pub(super) const FILL_NULLS: &str = "fill-nulls";

/// The long name of the operation that places named columns first, keeping or
/// dropping the rest, written once as `FILTER_ROWS` is.
pub(super) const REORDER_COLUMNS: &str = "reorder-columns";

/// The long name of the operation that splits one column into new columns or a
/// list column, written once as `FILTER_ROWS` is.
pub(super) const SPLIT_COLUMN: &str = "split-column";

/// The long name of the operation that promotes a row to column headers,
/// demotes headers to a row, or cleans column names, written once as
/// `FILTER_ROWS` is.
pub(super) const PROMOTE_HEADERS: &str = "promote-headers";

/// The long name of the operation that attaches structured metadata or a role
/// to a column as a DuckDB column comment, written once as `FILTER_ROWS` is.
pub(super) const SET_COLUMN_METADATA: &str = "set-column-metadata";

/// The long name of the operation that encodes categorical values as numbers
/// or collapses indicator columns, written once as `FILTER_ROWS` is.
pub(super) const ENCODE_COLUMN: &str = "encode-column";

/// The long name of the operation that rescales a numeric column, written once
/// as `FILTER_ROWS` is.
pub(super) const SCALE_COLUMN: &str = "scale-column";

/// The long name of the operation that fits columns to a target schema,
/// written once as `FILTER_ROWS` is.
pub(super) const MAP_SCHEMA: &str = "map-schema";

/// The long name of the operation that clusters near-duplicate text values,
/// written once as `FILTER_ROWS` is.
pub(super) const CLUSTER_VALUES: &str = "cluster-values";

pub(super) const HIDE_COLUMN_OP: Operation = Operation {
    long_name: HIDE_COLUMN,
    stage: Stage::Shape,
    summary: "Leaves one column out of a table, keeping every other column and every row.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table a column is hidden from.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column hidden, which the `column` argument names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: hide_column_parameters,
    sql: hide_column_sql,
    recognised: None,
    checks: None,
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const RENAME_COLUMN_OP: Operation = Operation {
    long_name: RENAME_COLUMN,
    stage: Stage::Shape,
    summary: "Renames one column of a table, keeping every column in its place and every row.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table a column is renamed in.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column renamed, which the `column` argument names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: rename_column_parameters,
    sql: rename_column_sql,
    recognised: None,
    checks: None,
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const DERIVE_COLUMN_OP: Operation = Operation {
    long_name: DERIVE_COLUMN,
    stage: Stage::Shape,
    summary: "Adds one column to a table, computed for each row by a SQL expression, keeping every other column and every row.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table a column is added to.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column the expression reads, which `expression` may name with others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: derive_column_parameters,
    sql: derive_column_sql,
    recognised: None,
    checks: None,
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const CAST_COLUMN_OP: Operation = Operation {
    long_name: CAST_COLUMN,
    stage: Stage::Shape,
    summary: "Converts one column of a table to another type, keeping every other column and every row.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table a column is converted in.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column converted, which the `column` argument names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: cast_column_parameters,
    sql: cast_column_sql,
    recognised: None,
    checks: None,
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const FILL_NULLS_OP: Operation = Operation {
    long_name: FILL_NULLS,
    stage: Stage::Shape,
    summary: "Fills the missing values of one column of a table with a SQL expression, keeping every other column and every row.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose missing values are filled.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column whose missing values are filled, which the `column` argument names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: fill_nulls_parameters,
    sql: fill_nulls_sql,
    recognised: None,
    checks: None,
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const REORDER_COLUMNS_OP: Operation = Operation {
    long_name: REORDER_COLUMNS,
    stage: Stage::Shape,
    summary: "Places named columns first in the order given, keeping or dropping the rest.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose columns are reordered or selected.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column to reorder, which the `columns` argument may name with others.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: reorder_columns_parameters,
    sql: reorder_columns_sql,
    recognised: None,
    checks: Some(reorder_columns_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const SPLIT_COLUMN_OP: Operation = Operation {
    long_name: SPLIT_COLUMN,
    stage: Stage::Shape,
    summary: "Splits one column into new columns by delimiter or character position, or into a list column.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table a column is split in.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column split, which the `column` argument names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: split_column_parameters,
    sql: split_column_sql,
    recognised: None,
    checks: Some(split_column_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const PROMOTE_HEADERS_OP: Operation = Operation {
    long_name: PROMOTE_HEADERS,
    stage: Stage::Shape,
    summary: "Promotes a row to column headers, demotes headers into a first row, or cleans column names.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose headers are promoted, demoted or cleaned.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, for a caller that names one.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: promote_headers_parameters,
    sql: promote_headers_sql,
    recognised: None,
    checks: Some(promote_headers_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const SET_COLUMN_METADATA_OP: Operation = Operation {
    long_name: SET_COLUMN_METADATA,
    stage: Stage::Shape,
    summary: "Attaches structured metadata or an analytical role to one or more columns as DuckDB column comments, leaving their values unchanged.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose columns are annotated.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column annotated, which `column` (or an entry of `columns`) names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: set_column_metadata_parameters,
    sql: set_column_metadata_sql,
    recognised: None,
    checks: Some(set_column_metadata_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const ENCODE_COLUMN_OP: Operation = Operation {
    long_name: ENCODE_COLUMN,
    stage: Stage::Shape,
    summary: "Encodes a categorical column as one-hot indicators, integer labels or target means, or collapses indicator columns into one.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose categories are encoded or collapsed.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column encoded, which `column` or `columns` names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: encode_column_parameters,
    sql: encode_column_sql,
    recognised: None,
    checks: Some(encode_column_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const SCALE_COLUMN_OP: Operation = Operation {
    long_name: SCALE_COLUMN,
    stage: Stage::Shape,
    summary: "Rescales a numeric column by z-score, min-max, robust IQR or logarithm, across the table or within partitions.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose numeric column is rescaled.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column rescaled, which the `column` argument names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: scale_column_parameters,
    sql: scale_column_sql,
    recognised: None,
    checks: Some(scale_column_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const MAP_SCHEMA_OP: Operation = Operation {
    long_name: MAP_SCHEMA,
    stage: Stage::Shape,
    summary: "Maps, renames, casts and fills columns to fit a declared target schema.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table fitted to the target schema.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "A column of the table, which entries in `mapping` may name.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: map_schema_parameters,
    sql: map_schema_sql,
    recognised: None,
    checks: Some(map_schema_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

pub(super) const CLUSTER_VALUES_OP: Operation = Operation {
    long_name: CLUSTER_VALUES,
    stage: Stage::Shape,
    summary: "Clusters near-duplicate text values by fingerprint, Soundex or edit distance and merges each cluster to its most common spelling or adds a matching key column.",
    reads: &[
        Role {
            name: "table",
            kind: "table",
            list: false,
            required: true,
            of: None,
            min_items: None,
            description: "The table whose text column is clustered.",
        },
        Role {
            name: "column",
            kind: "column",
            list: false,
            required: false,
            of: Some("table"),
            min_items: None,
            description: "The column clustered, which the `column` argument names.",
        },
    ],
    writes: &[STEP_TABLE],
    parameters: cluster_values_parameters,
    sql: cluster_values_sql,
    recognised: None,
    checks: Some(cluster_values_checks),
    reads_checks: None,
    notes: None,
    extensions: None,
    extension_hint: None,
    preview_sql: None,
    outputs: None,
};

/// The `parameters` schema of [`HIDE_COLUMN`]: one required string, `column`.
/// Closed to any other key, as [`filter_rows_parameters`](super::row_ops::filter_rows_parameters) is.
///
/// `column` is a name, not SQL: `x-kind` says so, and the step writes it through
/// [`column_ident`], so a name holding a space, a `"` or a reserved word is
/// carried as that name and cannot break out of the `EXCLUDE`. An empty name is
/// refused when the step is recorded ([`Operation::admit`]).
pub(super) fn hide_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the column left out of the table, as the table names it; \
                    a name, not SQL, so a name that needs quotes is given without them. \
                    A name the table does not have fails the run.",
                "x-kind": "column",
                "x-of": ["table"],
            }
        },
        "required": ["column"],
    })
}

/// The SQL step of [`HIDE_COLUMN`]: a table named for the step, holding every
/// row of the table it is applied to and every column but the one named. The
/// table read is written as [`from_ident`] writes it, and the column as
/// [`column_ident`] does.
pub(super) fn hide_column_sql(recording: &Recording) -> String {
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT * EXCLUDE ({})\nFROM {};\n",
        quote_ident(recording.name),
        recording.column("column"),
        from_ident(recording.on),
    )
}

/// The `parameters` schema of [`RENAME_COLUMN`]: two required strings, `column`
/// and `to`. Closed to any other key, as [`hide_column_parameters`] is.
///
/// Both are names, not SQL: `x-kind` says so, and the step writes each through
/// [`column_ident`], so a name holding a space, a `"` or a reserved word is
/// carried as that name and cannot break out of the `RENAME`. An empty name in
/// either is refused when the step is recorded ([`Operation::admit`]).
pub(super) fn rename_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the column renamed, as the table names it; \
                    a name, not SQL, so a name that needs quotes is given without them. \
                    A name the table does not have fails the run.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "to": {
                "type": "string",
                "description": "The name the column takes; a name, not SQL, \
                    so a name that needs quotes is given without them.",
                "x-kind": "column",
                "x-new": true,
            }
        },
        "required": ["column", "to"],
    })
}

/// The SQL step of [`RENAME_COLUMN`]: a table named for the step, holding every
/// row and every column of the table it is applied to, then an `ALTER TABLE` that
/// renames the column named by `column` to `to`, in the place it held. The table
/// read is written as [`from_ident`] writes it, and each column as
/// [`column_ident`] does.
///
/// It is two statements and not `SELECT * RENAME (..)` because that clause is
/// silent where a rename should fail: a `column` the table does not have renames
/// nothing, and a `to` that names another column gives the column a suffixed
/// name (`id_1`) rather than refusing. `ALTER TABLE .. RENAME COLUMN` makes
/// DuckDB refuse both when the step runs, and the run stops at the first
/// statement that fails.
///
/// The two are one transaction, so a failed `ALTER` leaves no table made under
/// the step's name with the column unrenamed: the run stops before the
/// `COMMIT`, and DuckDB rolls the open transaction back as the run ends.
pub(super) fn rename_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    format!(
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {};\nALTER TABLE {table} RENAME COLUMN {} TO {};\nCOMMIT;\n",
        from_ident(recording.on),
        recording.column("column"),
        recording.column("to"),
    )
}

/// The `parameters` schema of [`DERIVE_COLUMN`]: two required strings, `column`
/// and `expression`. Closed to any other key, as [`hide_column_parameters`] is.
///
/// `column` is the name of the new column, not SQL, written through
/// [`column_ident`] as [`rename_column_parameters`]' names are. `expression` is
/// SQL, recorded as written, so `x-kind` marks it an expression and
/// [`Operation::admit`] holds it to one: DuckDB must read it, in the probe
/// [`EXPRESSION`](super::arguments::EXPRESSION) writes, as one item of a select that reads no table.
pub(super) fn derive_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the new column; a name, not SQL, \
                    so a name that needs quotes is given without them. \
                    A name the table already has fails the run. \
                    The step adds the column as `__arc_derived` first and then renames it, \
                    so a table that already holds a column of that name fails the run.",
                "x-kind": "column",
                "x-new": true,
            },
            "expression": {
                "type": "string",
                "description": "The SQL expression the new column holds for each row, \
                    recorded as written; it may name any column of the table.",
                "x-kind": "expression",
            }
        },
        "required": ["column", "expression"],
    })
}

/// The SQL step of [`DERIVE_COLUMN`]: a table named for the step, holding every
/// row and every column of the table it is applied to and, last, the expression
/// as a column called `__arc_derived`; then an `ALTER TABLE` that renames that
/// column to `column`. The table read is written as [`from_ident`] writes it, the
/// expression as given, and the column as [`column_ident`] does.
///
/// The new column is named by the `ALTER` and not by an alias in the select for
/// the reason [`rename_column_sql`] gives: a select whose alias names a column the
/// table already has gives the new one a suffixed name (`amount_1`) rather than
/// refusing, and `ALTER TABLE .. RENAME COLUMN` makes DuckDB refuse it when the
/// step runs. arc does not open the database when it records, so it cannot
/// refuse the clash then. `__arc_derived` is a name the step reserves: a table
/// that already holds a column called that fails the run
/// ([`refuse_internal_name_clash`](super::refuse_internal_name_clash)), since the
/// select would suffix the new column and the `ALTER` rename the old.
///
/// The two are one transaction, as [`rename_column_sql`]'s are, so a clash leaves
/// no table made under the step's name with the column under its temporary name.
pub(super) fn derive_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    format!(
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *, {} AS __arc_derived\nFROM {};\nALTER TABLE {table} RENAME COLUMN __arc_derived TO {};\nCOMMIT;\n",
        recording.text("expression"),
        from_ident(recording.on),
        recording.column("column"),
    )
}

/// The `parameters` schema of [`CAST_COLUMN`]: two required strings, `column`
/// and `type`. Closed to any other key, as [`hide_column_parameters`] is.
///
/// `column` is a name, not SQL, written through [`column_ident`]. `type` is SQL,
/// recorded as written, so `x-kind` marks it a type and [`Operation::admit`]
/// holds it to one: DuckDB must read it, in the probe `TYPE` writes, as the one
/// type of a `CAST`.
fn cast_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the column converted, as the table names it; \
                    a name, not SQL, so a name that needs quotes is given without them. \
                    A name the table does not have fails the run.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "type": {
                "type": "string",
                "description": "The type the column is converted to: any DuckDB type, \
                    written as SQL (`VARCHAR`, `DECIMAL(10, 2)`, `INTEGER[]`). \
                    The conversion is a `CAST`, not a `TRY_CAST`, so a value that does not convert fails the run.",
                "x-kind": "type",
            }
        },
        "required": ["column", "type"],
    })
}

/// The SQL step of [`CAST_COLUMN`]: a table named for the step, holding every
/// row and every column of the table it is applied to, the one named converted
/// in place by `REPLACE`. The table read is written as [`from_ident`] writes it,
/// the type as given, and the column as [`column_ident`] does, twice.
///
/// One statement is enough: DuckDB fails the run when the column is not in the
/// table (`Column "nope" in REPLACE list not found`), and arc does not open the
/// database when it records, so it could not refuse the name then.
fn cast_column_sql(recording: &Recording) -> String {
    let column = recording.column("column");
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT * REPLACE (CAST({column} AS {}) AS {column})\nFROM {};\n",
        quote_ident(recording.name),
        recording.text("type"),
        from_ident(recording.on),
    )
}

/// The `parameters` schema of [`FILL_NULLS`]: two required strings, `column`
/// and `value`. Closed to any other key, as [`hide_column_parameters`] is.
///
/// `column` is a name, not SQL, written through [`column_ident`]. `value` is SQL,
/// recorded as written, so `x-kind` marks it an expression and
/// [`Operation::admit`] holds it to one, as it holds [`derive_column_parameters`]'
/// `expression`: DuckDB must read it, in the probe [`EXPRESSION`](super::arguments::EXPRESSION) writes, as one
/// item of a select that reads no table.
pub(super) fn fill_nulls_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the column whose missing values are filled, as the table names it; \
                    a name, not SQL, so a name that needs quotes is given without them. \
                    A name the table does not have fails the run.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "value": {
                "type": "string",
                "description": "What each missing value is filled with: a SQL expression, recorded as written, \
                    such as a literal (`0`, `'unknown'`) or any expression, another column among them (`amount * 2`). \
                    A value of a wider type widens the column (`0.5` on an `INTEGER` column makes it a `DECIMAL`), \
                    and a value of a type DuckDB cannot combine with the column's fails the run.",
                "x-kind": "expression",
            }
        },
        "required": ["column", "value"],
    })
}

/// The SQL step of [`FILL_NULLS`]: a table named for the step, holding every row
/// and every column of the table it is applied to, the one named replaced in
/// place by `REPLACE` with `coalesce(<column>, <value>)`, so a value already there
/// is kept and a missing one filled. The table read is written as [`from_ident`]
/// writes it, the value as given, and the column as [`column_ident`] does, twice.
///
/// One statement is enough, for the reason [`cast_column_sql`] gives: DuckDB
/// fails the run when the column is not in the table (`Column "nope" in REPLACE
/// list not found`), and arc does not open the database when it records.
pub(super) fn fill_nulls_sql(recording: &Recording) -> String {
    let column = recording.column("column");
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT * REPLACE (coalesce({column}, {}) AS {column})\nFROM {};\n",
        quote_ident(recording.name),
        recording.text("value"),
        from_ident(recording.on),
    )
}

/// The `parameters` schema of [`REORDER_COLUMNS`]: a required list of column
/// names `columns` and an optional boolean `keep_others` (`true` by default).
fn reorder_columns_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The columns placed first, in the order given: names, not SQL, \
                    so a name that needs quotes is given without them. \
                    A name the table does not have fails the run.",
            },
            "keep_others": {
                "type": "boolean",
                "default": true,
                "description": "Whether the remaining columns of the table follow `columns` in \
                    their existing order (`true`, the default) or are dropped (`false`).",
            }
        },
        "required": ["columns"],
    })
}

/// Refuse duplicate column names in `columns` of [`REORDER_COLUMNS`], compared
/// case-insensitively as DuckDB folds identifiers.
fn reorder_columns_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for col in arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        if !seen.insert(col.to_lowercase()) {
            return Err(refused(format!(
                "the column `{col}` is in `columns` of `{REORDER_COLUMNS}` twice, in any case, \
                 as DuckDB folds a name; name each column once"
            )));
        }
    }
    Ok(())
}

/// The SQL step of [`REORDER_COLUMNS`]: `SELECT <cols>, * EXCLUDE (<cols>)`
/// when `keep_others` is true (default), or `SELECT <cols>` when false.
fn reorder_columns_sql(recording: &Recording) -> String {
    let cols: Vec<String> = recording
        .arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(column_ident)
        .collect();
    let list = cols.join(", ");
    let keep_others = recording
        .arguments
        .get("keep_others")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let select = if keep_others {
        format!("{list}, * EXCLUDE ({list})")
    } else {
        list
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT {select}\nFROM {};\n",
        quote_ident(recording.name),
        from_ident(recording.on),
    )
}

/// The modes [`SPLIT_COLUMN`] supports, in schema order. The first is default.
const SPLIT_MODES: [&str; 3] = ["delimiter", "position", "list"];

/// The `parameters` schema of [`SPLIT_COLUMN`].
fn split_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the column split, as the table names it; \
                    a name, not SQL, so a name that needs quotes is given without them.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "into": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-new": true },
                "minItems": 1,
                "description": "The names of the new columns created from the split: one name \
                    per part in `delimiter` or `position` mode, and exactly one name in `list` mode. \
                    A name that clashes with an existing column (other than a dropped `column`) fails the run.",
            },
            "mode": {
                "type": "string",
                "enum": SPLIT_MODES,
                "default": SPLIT_MODES[0],
                "description": "How `column` is split: `delimiter` splits on `delimiter` into one \
                    column per part (`string_split(...)[i]`), `position` cuts fixed-width or \
                    positional slices with `substr`, and `list` splits on `delimiter` into one list column.",
            },
            "delimiter": {
                "type": "string",
                "description": "The non-empty separator string for `delimiter` and `list` modes.",
            },
            "widths": {
                "type": "array",
                "items": { "type": "integer", "minimum": 1, "maximum": i64::MAX },
                "minItems": 1,
                "description": "Character width of each output column in `position` mode, one \
                    positive integer per name in `into`.",
            },
            "starts": {
                "type": "array",
                "items": { "type": "integer", "minimum": 1, "maximum": i64::MAX },
                "minItems": 1,
                "description": "Optional 1-based start positions in `position` mode, one per name \
                    in `into`; when omitted, slices follow contiguously from position 1.",
            },
            "keep_source": {
                "type": "boolean",
                "default": true,
                "description": "Whether to keep the original `column` (`true`, the default) or \
                    drop it (`false`).",
            }
        },
        "required": ["column", "into"],
    })
}

/// Validate mode-dependent arguments and target uniqueness for [`SPLIT_COLUMN`].
fn split_column_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SPLIT_MODES[0]);
    let into: Vec<&str> = arguments
        .get("into")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let mut seen = std::collections::HashSet::new();
    for name in &into {
        if !seen.insert(name.to_lowercase()) {
            return Err(refused(format!(
                "the target column `{name}` is in `into` of `{SPLIT_COLUMN}` twice, in any case, \
                 as DuckDB folds a name; give each output column its own name"
            )));
        }
    }
    match mode {
        "delimiter" | "list" => {
            match arguments
                .get("delimiter")
                .and_then(serde_json::Value::as_str)
            {
                Some(d) if !d.is_empty() => {}
                Some(_) => {
                    return Err(refused(format!(
                        "the `delimiter` of `{SPLIT_COLUMN}` cannot be empty in `{mode}` mode"
                    )));
                }
                None => {
                    return Err(refused(format!(
                        "`{SPLIT_COLUMN}` in `{mode}` mode needs `delimiter`, and none was given"
                    )));
                }
            }
            for forbidden in ["widths", "starts"] {
                if arguments.contains_key(forbidden) {
                    return Err(refused(format!(
                        "`{forbidden}` of `{SPLIT_COLUMN}` is only for `position` mode, not `{mode}`"
                    )));
                }
            }
            if mode == "list" && into.len() != 1 {
                return Err(refused(format!(
                    "`{SPLIT_COLUMN}` in `list` mode writes one list column, so `into` must name \
                     exactly 1 column, not {}",
                    into.len()
                )));
            }
        }
        "position" => {
            if arguments.contains_key("delimiter") {
                return Err(refused(format!(
                    "`delimiter` of `{SPLIT_COLUMN}` is not used in `position` mode"
                )));
            }
            let Some(widths) = arguments
                .get("widths")
                .and_then(serde_json::Value::as_array)
            else {
                return Err(refused(format!(
                    "`{SPLIT_COLUMN}` in `position` mode needs `widths`, and none was given"
                )));
            };
            if widths.len() != into.len() {
                return Err(refused(format!(
                    "`widths` of `{SPLIT_COLUMN}` has {} entries, which must match the {} names in `into`",
                    widths.len(),
                    into.len()
                )));
            }
            if let Some(starts) = arguments
                .get("starts")
                .and_then(serde_json::Value::as_array)
            {
                if starts.len() != into.len() {
                    return Err(refused(format!(
                        "`starts` of `{SPLIT_COLUMN}` has {} entries, which must match the {} names in `into`",
                        starts.len(),
                        into.len()
                    )));
                }
            } else {
                let mut pos: i128 = 1;
                for w in widths.iter().filter_map(serde_json::Value::as_i64) {
                    if pos > i128::from(i64::MAX) {
                        return Err(refused(format!(
                            "`widths` of `{SPLIT_COLUMN}` sums past the largest 64-bit position"
                        )));
                    }
                    pos += i128::from(w);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// The SQL step of [`SPLIT_COLUMN`]: creates temporary `__arc_split_<i>`
/// columns and renames them in one transaction so name clashes fail cleanly.
fn split_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let source = recording.column("column");
    let from = from_ident(recording.on);
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SPLIT_MODES[0]);
    let keep_source = recording
        .arguments
        .get("keep_source")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let into: Vec<&str> = recording
        .arguments
        .get("into")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let base = if keep_source {
        "*".to_string()
    } else {
        format!("* EXCLUDE ({source})")
    };
    let mut projections = Vec::with_capacity(into.len());
    let mut renames = String::new();
    match mode {
        "delimiter" => {
            let delim = sql_escape(recording.text("delimiter"));
            for (i, target) in into.iter().enumerate() {
                let idx = i + 1;
                let tmp = format!("__arc_split_{idx}");
                projections.push(format!(
                    "string_split(CAST({source} AS VARCHAR), '{delim}')[{idx}] AS {tmp}"
                ));
                renames.push_str(&format!(
                    "ALTER TABLE {table} RENAME COLUMN {tmp} TO {};\n",
                    column_ident(target)
                ));
            }
        }
        "list" => {
            let delim = sql_escape(recording.text("delimiter"));
            if let Some(target) = into.first() {
                projections.push(format!(
                    "string_split(CAST({source} AS VARCHAR), '{delim}') AS __arc_split_1"
                ));
                renames.push_str(&format!(
                    "ALTER TABLE {table} RENAME COLUMN __arc_split_1 TO {};\n",
                    column_ident(target)
                ));
            }
        }
        "position" => {
            let widths: Vec<i64> = recording
                .arguments
                .get("widths")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_i64)
                .collect();
            let starts: Vec<i64> = match recording
                .arguments
                .get("starts")
                .and_then(serde_json::Value::as_array)
            {
                Some(list) => list.iter().filter_map(serde_json::Value::as_i64).collect(),
                None => {
                    let mut acc = 1i64;
                    widths
                        .iter()
                        .map(|&w| {
                            let here = acc;
                            acc = acc.saturating_add(w);
                            here
                        })
                        .collect()
                }
            };
            for (i, ((target, start), width)) in into
                .iter()
                .zip(starts.iter())
                .zip(widths.iter())
                .enumerate()
            {
                let idx = i + 1;
                let tmp = format!("__arc_split_{idx}");
                projections.push(format!(
                    "substr(CAST({source} AS VARCHAR), {start}, {width}) AS {tmp}"
                ));
                renames.push_str(&format!(
                    "ALTER TABLE {table} RENAME COLUMN {tmp} TO {};\n",
                    column_ident(target)
                ));
            }
        }
        _ => {}
    }
    format!(
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT {base}, {}\nFROM {from};\n{renames}COMMIT;\n",
        projections.join(", "),
    )
}

/// The modes [`PROMOTE_HEADERS`] supports, in schema order.
const HEADER_MODES: [&str; 3] = ["promote", "demote", "clean"];

/// The naming styles `clean` mode of [`PROMOTE_HEADERS`] supports.
const HEADER_CLEAN_STYLES: [&str; 4] = ["snake", "lower", "upper", "trim"];

/// The `parameters` schema of [`PROMOTE_HEADERS`].
fn promote_headers_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mode": {
                "type": "string",
                "enum": HEADER_MODES,
                "default": HEADER_MODES[0],
                "description": "Whether to `promote` a data row to column headers (default), \
                    `demote` the current column headers into a new first data row under default \
                    names (`column0`, `column1`, …), or `clean` the existing column names.",
            },
            "row": {
                "type": "integer",
                "minimum": 1,
                "maximum": i64::MAX,
                "default": 1,
                "description": "The 1-based row number to promote to column headers in `promote` \
                    mode (1 by default); rows up to and including `row` are removed from the data.",
            },
            "style": {
                "type": "string",
                "enum": HEADER_CLEAN_STYLES,
                "default": HEADER_CLEAN_STYLES[0],
                "description": "How column names are normalised in `clean` mode: `snake` \
                    (strip accents, lower case, underscores), `lower`, `upper` or `trim`.",
            }
        },
    })
}

/// Validate mode-dependent options for [`PROMOTE_HEADERS`].
fn promote_headers_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(HEADER_MODES[0]);
    if arguments.contains_key("row") && mode != "promote" {
        return Err(refused(format!(
            "`row` of `{PROMOTE_HEADERS}` is only for `promote` mode, not `{mode}`"
        )));
    }
    if arguments.contains_key("style") && mode != "clean" {
        return Err(refused(format!(
            "`style` of `{PROMOTE_HEADERS}` is only for `clean` mode, not `{mode}`"
        )));
    }
    Ok(())
}

/// Shared recursive deduplication CTE for [`PROMOTE_HEADERS`] `promote` and
/// `clean` modes: walks `__arc_named` in column order and assigns each column
/// either its `base_name` or the first `<base_name>_<k>` not yet in the
/// case-folded `used` list.
pub(super) const HEADER_DEDUPE_CTE: &str = "\
__arc_cnt AS (SELECT count(*) AS n FROM __arc_named), \
__arc_deduped(column_index, column_name, final_name, used) AS (\
   SELECT r.column_index, r.column_name, r.base_name, [lower(r.base_name)] \
   FROM __arc_named r \
   WHERE r.column_index = (SELECT min(column_index) FROM __arc_named) \
   UNION ALL \
   SELECT nxt.column_index, nxt.column_name, pick.cand, \
          list_append(res.used, lower(pick.cand)) \
   FROM __arc_deduped res \
   JOIN __arc_named nxt ON nxt.column_index = (\
       SELECT min(column_index) FROM __arc_named WHERE column_index > res.column_index\
   ) \
   CROSS JOIN LATERAL (\
       SELECT cand FROM (\
           SELECT nxt.base_name AS cand, 0 AS ord \
           UNION ALL \
           SELECT nxt.base_name || '_' || s.k AS cand, s.k AS ord \
           FROM generate_series(2, (SELECT n FROM __arc_cnt) + 1) s(k)\
       ) \
       WHERE NOT list_contains(res.used, lower(cand)) \
       ORDER BY ord \
       LIMIT 1\
   ) pick\
)";

/// The SQL step of [`PROMOTE_HEADERS`]: builds the projection dynamically into
/// `__arc_headers_sql` referencing the input table directly so DuckDB lineage
/// records the read edge, then materialises the table through `query()`.
fn promote_headers_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let from_lit = sql_escape(&from);
    let raw_lit = sql_escape(recording.on);
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(HEADER_MODES[0]);
    let builder = match mode {
        "demote" => format!(
            "SELECT 'SELECT ' || string_agg(\
                '''' || replace(column_name, '''', '''''') || ''' AS column' || (column_index - 1), \
                ', ' ORDER BY column_index\
             ) || ' UNION ALL SELECT ' || string_agg(\
                'CAST(\"' || replace(column_name, '\"', '\"\"') || '\" AS VARCHAR) AS column' || (column_index - 1), \
                ', ' ORDER BY column_index\
             ) || ' FROM {from_lit}' \
             FROM duckdb_columns() \
             WHERE lower(table_name) = lower('{raw_lit}') \
               AND database_name = current_database() \
               AND schema_name = current_schema() \
               AND EXISTS (SELECT 1 FROM (SELECT count(*) FROM {from}))"
        ),
        "clean" => {
            let style = recording
                .arguments
                .get("style")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(HEADER_CLEAN_STYLES[0]);
            let base_expr = match style {
                "lower" => {
                    "coalesce(nullif(lower(trim(column_name)), ''), 'column_' || (column_index - 1))"
                }
                "upper" => {
                    "coalesce(nullif(upper(trim(column_name)), ''), 'column_' || (column_index - 1))"
                }
                "trim" => {
                    "coalesce(nullif(trim(column_name), ''), 'column_' || (column_index - 1))"
                }
                _ => {
                    "coalesce(nullif(trim(regexp_replace(lower(strip_accents(column_name)), '[^a-z0-9]+', '_', 'g'), '_'), ''), 'column_' || (column_index - 1))"
                }
            };
            format!(
                "WITH RECURSIVE __arc_named AS (\
                    SELECT column_index, column_name, {base_expr} AS base_name \
                    FROM duckdb_columns() \
                    WHERE lower(table_name) = lower('{raw_lit}') \
                      AND database_name = current_database() \
                      AND schema_name = current_schema() \
                      AND EXISTS (SELECT 1 FROM (SELECT count(*) FROM {from}))\
                 ), \
                 {HEADER_DEDUPE_CTE} \
                 SELECT 'SELECT ' || string_agg(\
                    '\"' || replace(column_name, '\"', '\"\"') || '\" AS \"' || replace(final_name, '\"', '\"\"') || '\"', \
                    ', ' ORDER BY column_index\
                 ) || ' FROM {from_lit}' \
                 FROM __arc_deduped"
            )
        }
        _ => {
            let row = recording
                .arguments
                .get("row")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            format!(
                "WITH RECURSIVE __arc_numbered AS (\
                    SELECT row_number() OVER () AS __arc_rn, * FROM {from}\
                 ), \
                 __arc_hdr AS (\
                    SELECT col, val \
                    FROM (SELECT COLUMNS(* EXCLUDE (__arc_rn))::VARCHAR FROM __arc_numbered WHERE __arc_rn = {row}) \
                    UNPIVOT INCLUDE NULLS (val FOR col IN (COLUMNS(*)))\
                 ), \
                 __arc_named AS (\
                    SELECT c.column_index, c.column_name, \
                           coalesce(nullif(trim(h.val), ''), c.column_name) AS base_name \
                    FROM duckdb_columns() c \
                    LEFT JOIN __arc_hdr h ON h.col = c.column_name \
                    WHERE lower(c.table_name) = lower('{raw_lit}') \
                      AND c.database_name = current_database() \
                      AND c.schema_name = current_schema()\
                 ), \
                 {HEADER_DEDUPE_CTE} \
                 SELECT 'SELECT ' || string_agg(\
                    '\"' || replace(column_name, '\"', '\"\"') || '\" AS \"' || replace(final_name, '\"', '\"\"') || '\"', \
                    ', ' ORDER BY column_index\
                 ) || ' FROM (SELECT *, row_number() OVER () AS __arc_rn FROM {from_lit}) WHERE __arc_rn > {row}' \
                 FROM __arc_deduped"
            )
        }
    };
    format!(
        "SET VARIABLE __arc_headers_sql = ({builder});\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         SELECT * FROM query(getvariable('__arc_headers_sql'));\n"
    )
}

/// The analytical roles [`SET_COLUMN_METADATA`] offers for `role`.
const COLUMN_ROLES: [&str; 9] = [
    "key",
    "dimension",
    "measure",
    "label",
    "identifier",
    "timestamp",
    "feature",
    "target",
    "ignore",
];

/// The `parameters` schema of [`SET_COLUMN_METADATA`].
fn set_column_metadata_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of one column annotated, as the table names it; \
                    give with at least one of `role`, `description`, `format` or `unit` \
                    (or use `columns` to annotate multiple columns in one step). \
                    A name the table does not have fails the run.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "role": {
                "type": "string",
                "enum": COLUMN_ROLES,
                "description": "The analytical role of `column`, stored under `role` in the \
                    column's JSON comment.",
            },
            "description": {
                "type": "string",
                "description": "A single-line description of what `column` holds, stored under \
                    `description` in the column's JSON comment.",
            },
            "format": {
                "type": "string",
                "description": "A display format hint for `column` (such as `currency`, `percent` \
                    or `0.00`), stored under `format` in the column's JSON comment.",
            },
            "unit": {
                "type": "string",
                "description": "The unit of measurement for `column` (such as `USD`, `kg` or \
                    `ms`), stored under `unit` in the column's JSON comment.",
            },
            "columns": {
                "type": "array",
                "minItems": 1,
                "description": "Annotate multiple columns on the same table in one transaction \
                    (use instead of `column` and top-level metadata fields, because DuckDB \
                    `CREATE TABLE AS` does not carry column comments onto later tables). Each \
                    entry names `column` and at least one of `role`, `description`, `format` \
                    or `unit`.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["column"],
                    "properties": {
                        "column": {
                            "type": "string",
                            "description": "The name of the column annotated, as the table names it.",
                            "x-kind": "column",
                            "x-of": ["table"],
                        },
                        "role": {
                            "type": "string",
                            "enum": COLUMN_ROLES,
                            "description": "The analytical role of the column.",
                        },
                        "description": {
                            "type": "string",
                            "description": "A single-line description of what the column holds.",
                        },
                        "format": {
                            "type": "string",
                            "description": "A display format hint for the column.",
                        },
                        "unit": {
                            "type": "string",
                            "description": "The unit of measurement for the column.",
                        }
                    }
                }
            }
        }
    })
}

/// Check that a metadata object holds at least one of `role`, `description`,
/// `format` or `unit`, and that string metadata fields are neither blank nor
/// control-bearing.
fn check_metadata_fields(
    map: &serde_json::Map<String, serde_json::Value>,
    owner: &str,
) -> Result<()> {
    let fields = ["role", "description", "format", "unit"];
    if !fields.iter().any(|k| map.contains_key(*k)) {
        return Err(refused(format!(
            "{owner} needs at least one of `role`, `description`, `format` or `unit`"
        )));
    }
    for key in ["description", "format", "unit"] {
        if let Some(text) = map.get(key).and_then(serde_json::Value::as_str) {
            if text.trim().is_empty() {
                return Err(refused(format!("the `{key}` of {owner} is empty or blank")));
            }
            if text.chars().any(char::is_control) {
                return Err(refused(format!(
                    "the `{key}` of {owner} holds a control character"
                )));
            }
        }
    }
    Ok(())
}

/// Require either `column` + metadata fields or `columns` (not both, not
/// neither), and refuse duplicate columns or blank/control-bearing metadata
/// strings in [`SET_COLUMN_METADATA`].
fn set_column_metadata_checks(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let single_fields = ["column", "role", "description", "format", "unit"];
    let has_single = single_fields.iter().any(|k| arguments.contains_key(*k));
    let has_multi = arguments.contains_key("columns");
    if has_single && has_multi {
        return Err(refused(format!(
            "`{SET_COLUMN_METADATA}` takes either `column` with metadata fields or `columns`, \
             not both"
        )));
    }
    if !has_single && !has_multi {
        return Err(refused(format!(
            "`{SET_COLUMN_METADATA}` needs either `column` with metadata fields or `columns`"
        )));
    }
    if has_single {
        if !arguments.contains_key("column") {
            return Err(refused(format!(
                "`{SET_COLUMN_METADATA}` needs `column` when setting top-level metadata fields"
            )));
        }
        check_metadata_fields(arguments, &format!("`{SET_COLUMN_METADATA}`"))?;
    } else if let Some(entries) = arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
    {
        let mut seen = std::collections::HashSet::new();
        for (idx, entry) in entries.iter().enumerate() {
            if let Some(obj) = entry.as_object() {
                if let Some(col) = obj.get("column").and_then(serde_json::Value::as_str)
                    && !seen.insert(col.to_lowercase())
                {
                    return Err(refused(format!(
                        "the column `{col}` appears twice in `columns` of \
                         `{SET_COLUMN_METADATA}`, in any case, as DuckDB folds a name; \
                         annotate each column once"
                    )));
                }
                check_metadata_fields(
                    obj,
                    &format!("entry `columns[{idx}]` of `{SET_COLUMN_METADATA}`"),
                )?;
            }
        }
    }
    Ok(())
}

/// Format one `COMMENT ON COLUMN` statement with a sorted-key JSON payload.
fn metadata_comment_sql(
    table: &str,
    col_raw: &str,
    map: &serde_json::Map<String, serde_json::Value>,
) -> String {
    let col = column_ident(col_raw);
    let mut payload = serde_json::Map::new();
    for key in ["description", "format", "role", "unit"] {
        if let Some(value) = map.get(key).and_then(serde_json::Value::as_str) {
            payload.insert(key.to_string(), value.into());
        }
    }
    let comment = sql_escape(&serde_json::Value::Object(payload).to_string());
    format!("COMMENT ON COLUMN {table}.{col} IS '{comment}';\n")
}

/// The SQL step of [`SET_COLUMN_METADATA`]: copies the table and attaches a
/// sorted-key JSON comment to each target column inside one transaction.
fn set_column_metadata_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let mut comments = String::new();
    if let Some(entries) = recording
        .arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
    {
        for entry in entries.iter().filter_map(serde_json::Value::as_object) {
            let col_raw = entry
                .get("column")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            comments.push_str(&metadata_comment_sql(&table, col_raw, entry));
        }
    } else {
        let col_raw = recording
            .arguments
            .get("column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        comments.push_str(&metadata_comment_sql(&table, col_raw, recording.arguments));
    }
    format!(
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {};\n{comments}COMMIT;\n",
        from_ident(recording.on),
    )
}

/// The encoding methods [`ENCODE_COLUMN`] supports, in schema order.
const ENCODE_METHODS: [&str; 4] = ["one_hot", "label", "target", "collapse"];

/// The `parameters` schema of [`ENCODE_COLUMN`].
fn encode_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "method": {
                "type": "string",
                "enum": ENCODE_METHODS,
                "default": ENCODE_METHODS[0],
                "description": "How categories are encoded: `one_hot` creates 0/1 indicator \
                    columns, `label` assigns 0-based integer codes, `target` encodes each \
                    category by the mean of `target`, and `collapse` turns 0/1 indicator \
                    `columns` back into one categorical column.",
            },
            "column": {
                "type": "string",
                "description": "The categorical column to encode in `one_hot`, `label` or \
                    `target` mode.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The 0/1 indicator columns to collapse into one column in \
                    `collapse` mode.",
            },
            "into": {
                "type": "string",
                "description": "The name of the new output column: required in `collapse` mode, \
                    optional in `label` and `target` modes (omitting replaces `column` in place).",
                "x-kind": "column",
                "x-new": true,
            },
            "target": {
                "type": "string",
                "description": "The numeric target column averaged per category in `target` mode.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "categories": {
                "type": "array",
                "items": { "type": "string" },
                "minItems": 1,
                "description": "Optional explicit category list for `one_hot` (fixed indicator \
                    columns) or `label` (ordinal 0..N-1 mapping in the order given).",
            },
            "prefix": {
                "type": "string",
                "description": "Prefix placed before each indicator column name in `one_hot` \
                    mode (`<column>_` by default; `\"\"` writes bare category names).",
            },
            "include_null": {
                "type": "boolean",
                "default": false,
                "description": "Whether `one_hot` adds a `<prefix>missing` indicator column for \
                    NULL values (`false` by default, leaving NULL rows with 0 in every indicator).",
            },
            "keep_source": {
                "type": "boolean",
                "default": true,
                "description": "Whether to keep the source column(s) in `one_hot` and `collapse` \
                    modes (`true` by default) or drop them (`false`).",
            }
        },
    })
}

/// Validate method-dependent parameters and column/category uniqueness for
/// [`ENCODE_COLUMN`].
fn encode_column_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let method = arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(ENCODE_METHODS[0]);
    let forbid = |keys: &[&str]| -> Result<()> {
        for key in keys {
            if arguments.contains_key(*key) {
                return Err(refused(format!(
                    "`{key}` of `{ENCODE_COLUMN}` is not used in `{method}` mode"
                )));
            }
        }
        Ok(())
    };
    let require = |key: &str| -> Result<()> {
        if !arguments.contains_key(key) {
            return Err(refused(format!(
                "`{ENCODE_COLUMN}` in `{method}` mode needs `{key}`, and none was given"
            )));
        }
        Ok(())
    };
    match method {
        "one_hot" => {
            require("column")?;
            forbid(&["columns", "into", "target"])?;
            let col = arguments
                .get("column")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let prefix = match arguments.get("prefix").and_then(serde_json::Value::as_str) {
                Some(p) => {
                    if p.chars().any(char::is_control) {
                        return Err(refused(format!(
                            "the `prefix` of `{ENCODE_COLUMN}` holds a control character: {p:?}"
                        )));
                    }
                    p.to_string()
                }
                None => format!("{col}_"),
            };
            let include_null = arguments
                .get("include_null")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if let Some(cats) = arguments
                .get("categories")
                .and_then(serde_json::Value::as_array)
            {
                let mut seen = std::collections::HashSet::new();
                for cat in cats.iter().filter_map(serde_json::Value::as_str) {
                    let out_name = format!("{prefix}{cat}");
                    if out_name.trim().is_empty() {
                        return Err(refused(format!(
                            "a category of `{ENCODE_COLUMN}` produces an empty or blank column name"
                        )));
                    }
                    if !seen.insert(out_name.to_lowercase()) {
                        return Err(refused(format!(
                            "the category `{cat}` of `{ENCODE_COLUMN}` produces a duplicate \
                             column name `{out_name}`"
                        )));
                    }
                }
                if include_null {
                    let missing_name = format!("{prefix}missing");
                    if seen.contains(&missing_name.to_lowercase()) {
                        return Err(refused(format!(
                            "`include_null` of `{ENCODE_COLUMN}` clashes with a category column \
                             named `{missing_name}`"
                        )));
                    }
                }
            }
        }
        "label" => {
            require("column")?;
            forbid(&["columns", "target", "prefix", "include_null", "keep_source"])?;
            if let Some(cats) = arguments
                .get("categories")
                .and_then(serde_json::Value::as_array)
            {
                let mut seen = std::collections::HashSet::new();
                for cat in cats.iter().filter_map(serde_json::Value::as_str) {
                    if !seen.insert(cat) {
                        return Err(refused(format!(
                            "the category `{cat}` is in `categories` of `{ENCODE_COLUMN}` twice"
                        )));
                    }
                }
            }
        }
        "target" => {
            require("column")?;
            require("target")?;
            forbid(&[
                "columns",
                "categories",
                "prefix",
                "include_null",
                "keep_source",
            ])?;
        }
        "collapse" => {
            require("columns")?;
            require("into")?;
            forbid(&["column", "target", "categories", "prefix", "include_null"])?;
            let mut seen = std::collections::HashSet::new();
            for col in arguments
                .get("columns")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
            {
                if !seen.insert(col.to_lowercase()) {
                    return Err(refused(format!(
                        "the column `{col}` is in `columns` of `{ENCODE_COLUMN}` twice, in any \
                         case, as DuckDB folds a name; name each indicator once"
                    )));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// The SQL step of [`ENCODE_COLUMN`].
fn encode_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let method = recording
        .arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(ENCODE_METHODS[0]);
    match method {
        "one_hot" => {
            let raw_col = recording.text("column");
            let col = column_ident(raw_col);
            let keep_source = recording
                .arguments
                .get("keep_source")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            let include_null = recording
                .arguments
                .get("include_null")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let prefix = recording
                .arguments
                .get("prefix")
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| format!("{raw_col}_"), str::to_string);
            let base = if keep_source {
                "*".to_string()
            } else {
                format!("* EXCLUDE ({col})")
            };
            if let Some(cats) = recording
                .arguments
                .get("categories")
                .and_then(serde_json::Value::as_array)
            {
                let mut projs = Vec::new();
                let mut renames = String::new();
                for (i, cat) in cats
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .enumerate()
                {
                    let idx = i + 1;
                    let tmp = format!("__arc_enc_{idx}");
                    let cat_lit = sql_escape(cat);
                    let out_col = column_ident(&format!("{prefix}{cat}"));
                    projs.push(format!(
                        "CASE WHEN CAST({col} AS VARCHAR) = '{cat_lit}' THEN 1 ELSE 0 END AS {tmp}"
                    ));
                    renames.push_str(&format!(
                        "ALTER TABLE {table} RENAME COLUMN {tmp} TO {out_col};\n"
                    ));
                }
                if include_null {
                    let out_col = column_ident(&format!("{prefix}missing"));
                    projs.push(format!(
                        "CASE WHEN {col} IS NULL THEN 1 ELSE 0 END AS __arc_enc_null"
                    ));
                    renames.push_str(&format!(
                        "ALTER TABLE {table} RENAME COLUMN __arc_enc_null TO {out_col};\n"
                    ));
                }
                format!(
                    "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT {base}, {}\nFROM {from};\n{renames}COMMIT;\n",
                    projs.join(", "),
                )
            } else {
                let pref_lit = sql_escape(&prefix);
                let raw_lit = sql_escape(recording.on);
                let kept_filter = if keep_source {
                    String::new()
                } else {
                    format!(
                        " AND lower(c.column_name) <> lower('{}')",
                        sql_escape(raw_col)
                    )
                };
                // Names the step adds beside `table`'s own columns and drops again; one
                // `table` already has would be read in place of the step's.
                let working = if include_null {
                    "'__arc_row_id', '__arc_key', '__arc_present', '__arc_null_flag'"
                } else {
                    "'__arc_row_id', '__arc_key', '__arc_present'"
                };
                let guards = format!(
                    "SELECT CASE WHEN count(*) > 0 THEN error('encode-column: the table read already has a column \
                     called ' || min(c.column_name) || ', a name this step uses for itself; rename that \
                     column first') END\n\
                     FROM duckdb_columns() AS c\n\
                     WHERE lower(c.table_name) = lower('{raw_lit}')\n  \
                       AND c.database_name = current_database()\n  \
                       AND c.schema_name = current_schema()\n  \
                       AND lower(c.column_name) IN ({working});\n\
                     SELECT CASE WHEN EXISTS (\n\
                       SELECT 1\n\
                       FROM (SELECT DISTINCT '{pref_lit}' || CAST({col} AS VARCHAR) AS __arc_n FROM {from} WHERE {col} IS NOT NULL) AS __arc_d\n\
                       JOIN duckdb_columns() AS c\n\
                         ON lower(c.column_name) = lower(__arc_d.__arc_n)\n\
                        AND lower(c.table_name) = lower('{raw_lit}')\n\
                        AND c.database_name = current_database()\n\
                        AND c.schema_name = current_schema(){kept_filter}\n\
                     ) THEN error('encode-column: an indicator column clashes with an existing column') END;\n\
                     SELECT CASE WHEN EXISTS (\n\
                       SELECT 1\n\
                       FROM (SELECT DISTINCT CAST({col} AS VARCHAR) AS __arc_v FROM {from} WHERE {col} IS NOT NULL) AS __arc_d\n\
                       GROUP BY lower(__arc_d.__arc_v)\n\
                       HAVING count(*) > 1\n\
                     ) THEN error('encode-column: distinct categories differ only in case') END;\n"
                );
                let key_expr = format!(
                    "CASE WHEN {col} IS NOT NULL THEN '{pref_lit}' || CAST({col} AS VARCHAR) END"
                );
                if include_null {
                    let out_null = column_ident(&format!("{prefix}missing"));
                    format!(
                        "BEGIN TRANSACTION;\n\
                         {guards}\
                         CREATE OR REPLACE TABLE {table} AS\n\
                         WITH __arc_src AS (\n\
                           SELECT {base}, row_number() OVER () AS __arc_row_id, {key_expr} AS __arc_key, 1 AS __arc_present, CASE WHEN {col} IS NULL THEN 1 ELSE 0 END AS __arc_null_flag\n\
                           FROM {from}\n\
                         )\n\
                         SELECT * EXCLUDE (__arc_row_id, __arc_null_flag), __arc_null_flag AS __arc_null\n\
                         FROM (PIVOT __arc_src ON __arc_key USING coalesce(max(__arc_present), 0))\n\
                         ORDER BY __arc_row_id;\n\
                         ALTER TABLE {table} RENAME COLUMN __arc_null TO {out_null};\n\
                         COMMIT;\n"
                    )
                } else {
                    format!(
                        "BEGIN TRANSACTION;\n\
                         {guards}\
                         CREATE OR REPLACE TABLE {table} AS\n\
                         WITH __arc_src AS (\n\
                           SELECT {base}, row_number() OVER () AS __arc_row_id, {key_expr} AS __arc_key, 1 AS __arc_present\n\
                           FROM {from}\n\
                         )\n\
                         SELECT * EXCLUDE (__arc_row_id)\n\
                         FROM (PIVOT __arc_src ON __arc_key USING coalesce(max(__arc_present), 0))\n\
                         ORDER BY __arc_row_id;\n\
                         COMMIT;\n"
                    )
                }
            }
        }
        "label" => {
            let col = recording.column("column");
            let expr = match recording
                .arguments
                .get("categories")
                .and_then(serde_json::Value::as_array)
            {
                Some(cats) => {
                    let branches: Vec<String> = cats
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .enumerate()
                        .map(|(i, c)| format!("WHEN '{}' THEN {i}", sql_escape(c)))
                        .collect();
                    format!(
                        "CASE CAST({col} AS VARCHAR) {} ELSE NULL END",
                        branches.join(" ")
                    )
                }
                None => format!(
                    "CASE WHEN {col} IS NULL THEN NULL ELSE dense_rank() OVER (ORDER BY {col} NULLS LAST) - 1 END"
                ),
            };
            write_replace_or_add_column(
                &table,
                &from,
                &col,
                &expr,
                recording.arguments.get("into"),
                "__arc_encoded",
            )
        }
        "target" => {
            let col = recording.column("column");
            let target = recording.column("target");
            let expr = format!(
                "CASE WHEN {col} IS NULL THEN NULL ELSE avg(CAST({target} AS DOUBLE)) OVER (PARTITION BY {col}) END"
            );
            write_replace_or_add_column(
                &table,
                &from,
                &col,
                &expr,
                recording.arguments.get("into"),
                "__arc_encoded",
            )
        }
        "collapse" => {
            let cols: Vec<&str> = recording
                .arguments
                .get("columns")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            let idents: Vec<String> = cols.iter().map(|c| column_ident(c)).collect();
            let keep_source = recording
                .arguments
                .get("keep_source")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            let base = if keep_source {
                "*".to_string()
            } else {
                format!("* EXCLUDE ({})", idents.join(", "))
            };
            let sum_expr = idents
                .iter()
                .map(|c| format!("coalesce(CAST({c} AS BIGINT), 0)"))
                .collect::<Vec<_>>()
                .join(" + ");
            let branches = cols
                .iter()
                .zip(idents.iter())
                .map(|(raw, ident)| format!("WHEN {ident} = 1 THEN '{}'", sql_escape(raw)))
                .collect::<Vec<_>>()
                .join(" ");
            let into = recording.column("into");
            format!(
                "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT {base}, CASE WHEN {sum_expr} > 1 THEN 'multiple' {branches} END AS __arc_collapsed\nFROM {from};\nALTER TABLE {table} RENAME COLUMN __arc_collapsed TO {into};\nCOMMIT;\n"
            )
        }
        _ => String::new(),
    }
}

/// Shared SQL writer for single-column transformations that replace `col` in
/// place when `into` is omitted, or add a new column via transaction +
/// temporary rename (`tmp_name`) when `into` is provided.
fn write_replace_or_add_column(
    table: &str,
    from: &str,
    col: &str,
    expr: &str,
    into: Option<&serde_json::Value>,
    tmp_name: &str,
) -> String {
    match into.and_then(serde_json::Value::as_str) {
        Some(target) => format!(
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *, {expr} AS {tmp_name}\nFROM {from};\nALTER TABLE {table} RENAME COLUMN {tmp_name} TO {};\nCOMMIT;\n",
            column_ident(target),
        ),
        None => format!(
            "CREATE OR REPLACE TABLE {table} AS\nSELECT * REPLACE ({expr} AS {col})\nFROM {from};\n"
        ),
    }
}

/// The scaling methods [`SCALE_COLUMN`] supports, in schema order.
const SCALE_METHODS: [&str; 6] = ["zscore", "minmax", "robust", "log", "log1p", "log10"];

/// The `parameters` schema of [`SCALE_COLUMN`].
fn scale_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The numeric column rescaled, as the table names it.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "method": {
                "type": "string",
                "enum": SCALE_METHODS,
                "default": SCALE_METHODS[0],
                "description": "How values are rescaled: `zscore` (zero mean, unit sample \
                    standard deviation), `minmax` (mapped to `[min, max]`), `robust` (centred on \
                    median, scaled by interquartile range), `log` (natural log; `<= 0` becomes \
                    NULL), `log1p` (`ln(x + 1)`; `<= -1` becomes NULL) or `log10` (`<= 0` becomes \
                    NULL).",
            },
            "into": {
                "type": "string",
                "description": "Optional name for a new rescaled column; when omitted, `column` \
                    is replaced in place.",
                "x-kind": "column",
                "x-new": true,
            },
            "partition_by": {
                "type": "string",
                "description": "Optional SQL partition list (`region`, `region, product`) to \
                    rescale within groups; allowed for `zscore`, `minmax` and `robust`.",
                "x-kind": "partition",
            },
            "min": {
                "type": "number",
                "default": 0,
                "description": "Lower bound of the target range in `minmax` mode (0 by default).",
            },
            "max": {
                "type": "number",
                "default": 1,
                "description": "Upper bound of the target range in `minmax` mode (1 by default).",
            }
        },
        "required": ["column"],
    })
}

/// Validate method-specific bounds and window partition for [`SCALE_COLUMN`].
fn scale_column_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let method = arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SCALE_METHODS[0]);
    if (arguments.contains_key("min") || arguments.contains_key("max")) && method != "minmax" {
        return Err(refused(format!(
            "`min` and `max` of `{SCALE_COLUMN}` are only for `minmax` mode, not `{method}`"
        )));
    }
    if method == "minmax" {
        let min = arguments
            .get("min")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let max = arguments
            .get("max")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.0);
        if !min.is_finite() || !max.is_finite() || min >= max {
            return Err(refused(format!(
                "`min` ({min}) of `{SCALE_COLUMN}` must be strictly less than `max` ({max})"
            )));
        }
    }
    if let Some(partition_by) = arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str)
    {
        if matches!(method, "log" | "log1p" | "log10") {
            return Err(refused(format!(
                "`partition_by` of `{SCALE_COLUMN}` is not used in `{method}` mode"
            )));
        }
        probe_partition_in_window(SCALE_COLUMN, "partition_by", partition_by)?;
    }
    Ok(())
}

/// The SQL step of [`SCALE_COLUMN`].
fn scale_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let col = recording.column("column");
    let method = recording
        .arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SCALE_METHODS[0]);
    let win = match recording
        .arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str)
    {
        Some(part) => format!("PARTITION BY {part}\n"),
        None => String::new(),
    };
    let val = format!("CAST({col} AS DOUBLE)");
    let expr = match method {
        "minmax" => {
            let min_v = recording.arguments.get("min");
            let max_v = recording.arguments.get("max");
            let min_f = min_v.and_then(serde_json::Value::as_f64).unwrap_or(0.0);
            let max_f = max_v.and_then(serde_json::Value::as_f64).unwrap_or(1.0);
            let unit = format!(
                "({val} - min({val}) OVER ({win})) / nullif(max({val}) OVER ({win}) - min({val}) OVER ({win}), 0)"
            );
            if min_f == 0.0 && max_f == 1.0 {
                unit
            } else {
                let min_s = min_v.map_or_else(|| "0".to_string(), ToString::to_string);
                let max_s = max_v.map_or_else(|| "1".to_string(), ToString::to_string);
                format!("{min_s} + ({max_s} - {min_s}) * ({unit})")
            }
        }
        "robust" => format!(
            "({val} - median({val}) OVER ({win})) / nullif(quantile_cont({val}, 0.75) OVER ({win}) - quantile_cont({val}, 0.25) OVER ({win}), 0)"
        ),
        "log" => format!("CASE WHEN {val} > 0 THEN ln({val}) END"),
        "log1p" => format!("CASE WHEN {val} > -1 THEN ln({val} + 1) END"),
        "log10" => format!("CASE WHEN {val} > 0 THEN log10({val}) END"),
        _ => format!(
            "({val} - avg({val}) OVER ({win})) / nullif(stddev_samp({val}) OVER ({win}), 0)"
        ),
    };
    write_replace_or_add_column(
        &table,
        &from,
        &col,
        &expr,
        recording.arguments.get("into"),
        "__arc_scaled",
    )
}

/// The `parameters` schema of [`MAP_SCHEMA`].
fn map_schema_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mapping": {
                "type": "array",
                "minItems": 1,
                "description": "Ordered list of target columns to produce. Each entry names `to`, \
                    an optional source column `from`, an optional DuckDB `type` to cast to, and \
                    an optional SQL `default` expression.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["to"],
                    "properties": {
                        "to": {
                            "type": "string",
                            "description": "Target column name in the output table.",
                            "x-kind": "column",
                            "x-new": true,
                        },
                        "from": {
                            "type": "string",
                            "description": "Optional source column name in `table`; omit to fill \
                                from `default` or NULL.",
                            "x-kind": "column",
                            "x-of": ["table"],
                        },
                        "type": {
                            "type": "string",
                            "description": "Optional DuckDB type to cast the column to (`VARCHAR`, \
                                `INTEGER`, `DECIMAL(10, 2)`).",
                            "x-kind": "type",
                        },
                        "default": {
                            "type": "string",
                            "description": "Optional SQL expression used when `from` is NULL or \
                                omitted.",
                            "x-kind": "expression",
                        }
                    }
                }
            },
            "try_cast": {
                "type": "boolean",
                "default": false,
                "description": "Whether casts use `TRY_CAST` (`true`, turning unparseable values \
                    into NULL or `default`) or `CAST` (`false`, the default, failing the run).",
            },
            "keep_unmapped": {
                "type": "boolean",
                "default": false,
                "description": "Whether to append unmapped columns from `table` after the mapped \
                    schema (`true`) or keep only the declared `mapping` columns (`false`, default).",
            }
        },
        "required": ["mapping"],
    })
}

/// Refuse duplicate target names in `mapping` of [`MAP_SCHEMA`].
fn map_schema_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for entry in arguments
        .get("mapping")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_object)
    {
        if let Some(to) = entry.get("to").and_then(serde_json::Value::as_str)
            && !seen.insert(to.to_lowercase())
        {
            return Err(refused(format!(
                "the target column `{to}` appears twice in `mapping` of `{MAP_SCHEMA}`, in any \
                 case, as DuckDB folds a name; name each output column once"
            )));
        }
    }
    Ok(())
}

/// The SQL step of [`MAP_SCHEMA`].
fn map_schema_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let try_cast = recording
        .arguments
        .get("try_cast")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let keep_unmapped = recording
        .arguments
        .get("keep_unmapped")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let cast_kw = if try_cast { "TRY_CAST" } else { "CAST" };

    let mut select_items = Vec::new();
    let mut renames = Vec::new();
    let mut seen_from = std::collections::HashSet::new();
    let mut excluded_from = Vec::new();

    for (idx, entry) in recording
        .arguments
        .get("mapping")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_object)
        .enumerate()
    {
        let to = column_ident(
            entry
                .get("to")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
        );
        let src_raw = entry.get("from").and_then(serde_json::Value::as_str);
        let ty = entry.get("type").and_then(serde_json::Value::as_str);
        let default = entry.get("default").and_then(serde_json::Value::as_str);

        if let Some(src) = src_raw
            && seen_from.insert(src.to_lowercase())
        {
            excluded_from.push(column_ident(src));
        }

        let expr = match (src_raw, ty, default) {
            (Some(src), Some(ty), Some(def)) => {
                let s = column_ident(src);
                format!("coalesce({cast_kw}({s} AS {ty}), CAST({def} AS {ty}))")
            }
            (Some(src), Some(ty), None) => format!("{cast_kw}({} AS {ty})", column_ident(src)),
            (Some(src), None, Some(def)) => format!("coalesce({}, {def})", column_ident(src)),
            (Some(src), None, None) => column_ident(src),
            (None, Some(ty), Some(def)) => format!("CAST({def} AS {ty})"),
            (None, Some(ty), None) => format!("CAST(NULL AS {ty})"),
            (None, None, Some(def)) => def.to_string(),
            (None, None, None) => "NULL".to_string(),
        };
        if keep_unmapped {
            let tmp = format!("__arc_map_{idx}");
            select_items.push(format!("{expr} AS {tmp}"));
            renames.push(format!(
                "ALTER TABLE {table} RENAME COLUMN {tmp} TO {to};\n"
            ));
        } else {
            select_items.push(format!("{expr} AS {to}"));
        }
    }

    if keep_unmapped {
        if excluded_from.is_empty() {
            select_items.push("*".to_string());
        } else {
            select_items.push(format!("* EXCLUDE ({})", excluded_from.join(", ")));
        }
        format!(
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT {}\nFROM {from};\n{}COMMIT;\n",
            select_items.join(", "),
            renames.concat(),
        )
    } else {
        format!(
            "CREATE OR REPLACE TABLE {table} AS\nSELECT {}\nFROM {from};\n",
            select_items.join(", "),
        )
    }
}

/// The clustering methods [`CLUSTER_VALUES`] supports, in schema order.
const CLUSTER_METHODS: [&str; 3] = ["fingerprint", "soundex", "levenshtein"];

/// The output modes [`CLUSTER_VALUES`] supports, in schema order.
const CLUSTER_OUTPUTS: [&str; 2] = ["merge", "key"];

/// The `parameters` schema of [`CLUSTER_VALUES`].
fn cluster_values_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The text column whose near-duplicate values are clustered.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "method": {
                "type": "string",
                "enum": CLUSTER_METHODS,
                "default": CLUSTER_METHODS[0],
                "description": "How values are grouped: `fingerprint` (accent-stripped, \
                    lower-cased, sorted unique tokens), `soundex` (American Soundex phonetic \
                    key) or `levenshtein` (transitive edit-distance clusters).",
            },
            "output": {
                "type": "string",
                "enum": CLUSTER_OUTPUTS,
                "default": CLUSTER_OUTPUTS[0],
                "description": "Whether to `merge` each cluster to its most common value \
                    (default, breaking ties lexicographically) or emit the clustering `key` \
                    (`fingerprint` and `soundex` only).",
            },
            "max_distance": {
                "type": "integer",
                "minimum": 1,
                "maximum": 5,
                "default": 1,
                "description": "Maximum Levenshtein edit distance linking two values in \
                    `levenshtein` mode (1 by default, at most 5).",
            },
            "into": {
                "type": "string",
                "description": "Optional name for a new column holding the merged values or \
                    clustering key; when omitted, `column` is replaced in place.",
                "x-kind": "column",
                "x-new": true,
            }
        },
        "required": ["column"],
    })
}

/// Validate method/output combinations for [`CLUSTER_VALUES`].
fn cluster_values_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let method = arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CLUSTER_METHODS[0]);
    let output = arguments
        .get("output")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CLUSTER_OUTPUTS[0]);
    if method == "levenshtein" && output == "key" {
        return Err(refused(format!(
            "`output` `key` of `{CLUSTER_VALUES}` is only for `fingerprint` and `soundex`, not \
             `levenshtein`"
        )));
    }
    if arguments.contains_key("max_distance") && method != "levenshtein" {
        return Err(refused(format!(
            "`max_distance` of `{CLUSTER_VALUES}` is only for `levenshtein` mode, not `{method}`"
        )));
    }
    Ok(())
}

/// Shared American Soundex CTE chain for [`CLUSTER_VALUES`] (`key` and `merge`
/// modes), producing `__arc_keys(__arc_val, __arc_key)` for distinct non-null
/// values of `col` in `from`.
fn soundex_keys_cte(col: &str, from: &str) -> String {
    format!(
        "__arc_vals AS (\n\
           SELECT DISTINCT {col} AS __arc_val, \
                  regexp_replace(upper(strip_accents(CAST({col} AS VARCHAR))), '[^A-Z]', '', 'g') AS __arc_l\n\
           FROM {from}\n\
           WHERE {col} IS NOT NULL\n\
         ),\n\
         __arc_coded AS (\n\
           SELECT __arc_val, __arc_l, \
                  string_split(translate(__arc_l[1] || replace(replace(__arc_l[2:], 'H', ''), 'W', ''), \
                                         'BFPVCGJKQSXZDTLMNR', '111122222222334556'), '') AS __arc_chars\n\
           FROM __arc_vals\n\
           WHERE __arc_l <> ''\n\
         ),\n\
         __arc_deduped AS (\n\
           SELECT __arc_val, __arc_l, \
                  list_filter(__arc_chars, lambda c, i: i = 1 OR c <> __arc_chars[i - 1]) AS __arc_d\n\
           FROM __arc_coded\n\
         ),\n\
         __arc_keys AS (\n\
           SELECT __arc_val, \
                  __arc_l[1] || left(rpad(regexp_replace(array_to_string(__arc_d[2:], ''), '[^0-9]', '', 'g'), 3, '0'), 3) AS __arc_key\n\
           FROM __arc_deduped\n\
         )"
    )
}

/// The SQL step of [`CLUSTER_VALUES`].
fn cluster_values_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let col = recording.column("column");
    let method = recording
        .arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CLUSTER_METHODS[0]);
    let output = recording
        .arguments
        .get("output")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CLUSTER_OUTPUTS[0]);
    let into = recording
        .arguments
        .get("into")
        .and_then(serde_json::Value::as_str);

    let fp_of = |expr: &str| {
        format!(
            "array_to_string(list_sort(list_distinct(list_filter(\
                regexp_split_to_array(\
                    trim(regexp_replace(lower(strip_accents(CAST({expr} AS VARCHAR))), '[^\\p{{L}}\\p{{N}}\\s]', '', 'g')), \
                    '\\s+'\
                ), \
                lambda x: x <> ''\
             ))), ' ')"
        )
    };

    if method == "fingerprint" && output == "key" {
        let expr = format!(
            "CASE WHEN {col} IS NULL THEN NULL ELSE nullif({}, '') END",
            fp_of(&col)
        );
        return write_replace_or_add_column(
            &table,
            &from,
            &col,
            &expr,
            recording.arguments.get("into"),
            "__arc_clustered",
        );
    }

    let (with_prefix, cte_body, join_table, value_expr) = match (method, output) {
        ("fingerprint", _) => {
            let fp = fp_of(&col);
            let cte = format!(
                "__arc_keyed AS (\n\
                   SELECT __arc_val, __arc_key FROM (\n\
                     SELECT {col} AS __arc_val, {fp} AS __arc_key\n\
                     FROM {from}\n\
                     WHERE {col} IS NOT NULL\n\
                   ) WHERE __arc_key <> ''\n\
                 ),\n\
                 __arc_counts AS (\n\
                   SELECT __arc_key, __arc_val, count(*) AS __arc_n\n\
                   FROM __arc_keyed\n\
                   GROUP BY __arc_key, __arc_val\n\
                 ),\n\
                 __arc_canon AS (\n\
                   SELECT __arc_key, arg_min(__arc_val, (-__arc_n, __arc_val)) AS __arc_canonical\n\
                   FROM __arc_counts\n\
                   GROUP BY __arc_key\n\
                 ),\n\
                 __arc_map AS (\n\
                   SELECT DISTINCT k.__arc_val, c.__arc_canonical\n\
                   FROM __arc_counts AS k\n\
                   JOIN __arc_canon AS c USING (__arc_key)\n\
                 )"
            );
            (
                "WITH",
                cte,
                "__arc_map",
                format!("coalesce(__arc_m.__arc_canonical, __arc_t.{col})"),
            )
        }
        ("soundex", "key") => {
            let cte = soundex_keys_cte(&col, &from);
            ("WITH", cte, "__arc_keys", "__arc_m.__arc_key".to_string())
        }
        ("soundex", _) => {
            let keys = soundex_keys_cte(&col, &from);
            let cte = format!(
                "{keys},\n\
                 __arc_counts AS (\n\
                   SELECT k.__arc_key, t.{col} AS __arc_val, count(*) AS __arc_n\n\
                   FROM {from} AS t\n\
                   JOIN __arc_keys AS k ON t.{col} = k.__arc_val\n\
                   GROUP BY k.__arc_key, t.{col}\n\
                 ),\n\
                 __arc_canon AS (\n\
                   SELECT __arc_key, arg_min(__arc_val, (-__arc_n, __arc_val)) AS __arc_canonical\n\
                   FROM __arc_counts\n\
                   GROUP BY __arc_key\n\
                 ),\n\
                 __arc_map AS (\n\
                   SELECT k.__arc_val, c.__arc_canonical\n\
                   FROM __arc_keys AS k\n\
                   JOIN __arc_canon AS c USING (__arc_key)\n\
                 )"
            );
            (
                "WITH",
                cte,
                "__arc_map",
                format!("coalesce(__arc_m.__arc_canonical, __arc_t.{col})"),
            )
        }
        _ => {
            let max_distance = recording
                .arguments
                .get("max_distance")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            let cte = format!(
                "__arc_counts AS (\n\
                   SELECT {col} AS __arc_val, count(*) AS __arc_n\n\
                   FROM {from}\n\
                   WHERE {col} IS NOT NULL\n\
                   GROUP BY {col}\n\
                 ),\n\
                 __arc_pairs AS (\n\
                   SELECT a.__arc_val AS __arc_a, b.__arc_val AS __arc_b\n\
                   FROM __arc_counts AS a\n\
                   JOIN __arc_counts AS b \
                     ON levenshtein(lower(CAST(a.__arc_val AS VARCHAR)), lower(CAST(b.__arc_val AS VARCHAR))) <= {max_distance}\n\
                 ),\n\
                 __arc_reach(__arc_val, __arc_root) AS (\n\
                   SELECT __arc_val, __arc_val FROM __arc_counts\n\
                   UNION\n\
                   SELECT p.__arc_b, r.__arc_root FROM __arc_reach AS r JOIN __arc_pairs AS p ON p.__arc_a = r.__arc_val\n\
                 ),\n\
                 __arc_clusters AS (\n\
                   SELECT __arc_val, min(__arc_root) AS __arc_cluster_id\n\
                   FROM __arc_reach\n\
                   GROUP BY __arc_val\n\
                 ),\n\
                 __arc_canon AS (\n\
                   SELECT cl.__arc_cluster_id, arg_min(c.__arc_val, (-c.__arc_n, c.__arc_val)) AS __arc_canonical\n\
                   FROM __arc_clusters AS cl\n\
                   JOIN __arc_counts AS c USING (__arc_val)\n\
                   GROUP BY cl.__arc_cluster_id\n\
                 ),\n\
                 __arc_map AS (\n\
                   SELECT cl.__arc_val, c.__arc_canonical\n\
                   FROM __arc_clusters AS cl\n\
                   JOIN __arc_canon AS c USING (__arc_cluster_id)\n\
                 )"
            );
            (
                "WITH RECURSIVE",
                cte,
                "__arc_map",
                format!("coalesce(__arc_m.__arc_canonical, __arc_t.{col})"),
            )
        }
    };

    match into {
        Some(target) => format!(
            "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE {table} AS\n\
             {with_prefix}\n\
             {cte_body}\n\
             SELECT __arc_t.*, {value_expr} AS __arc_clustered\n\
             FROM {from} AS __arc_t\n\
             LEFT JOIN {join_table} AS __arc_m ON __arc_t.{col} = __arc_m.__arc_val;\n\
             ALTER TABLE {table} RENAME COLUMN __arc_clustered TO {};\n\
             COMMIT;\n",
            column_ident(target),
        ),
        None => format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             {with_prefix}\n\
             {cte_body}\n\
             SELECT __arc_t.* REPLACE ({value_expr} AS {col})\n\
             FROM {from} AS __arc_t\n\
             LEFT JOIN {join_table} AS __arc_m ON __arc_t.{col} = __arc_m.__arc_val;\n"
        ),
    }
}
