# database_write

Writes a table of the Protocol to a table or collection in a database: a PostgreSQL, MySQL, SQL Server, BigQuery, Databricks, Snowflake or MongoDB server, or a SQLite or DuckDB file. Its code lives in arc itself (`src/operator/database_write.rs`), in `operators/database_write/snowflake_write.py` (`snowflake-connector-python==5.4.0` under `uv`) for Snowflake, and in `operators/mongodb/mongodb.py` (`pymongo==4.20.3` under `uv`) for MongoDB.

## Which database

`connection` names an entry under `connections:`, which must say `read_only: false`. A connection is read-only unless it says otherwise, and `arc run --read-only <name>` makes it read-only for one run whatever it says. The connection's credentials are checked before the run's first step, as they are for a SQL step that names it.

## What it does to the table

- **`mode: replace`** makes the table or collection hold exactly the step's rows. For SQL tables, its rows are deleted and the step's inserted in one transaction, and the table itself is never dropped so its indexes, permissions and views stay. For MongoDB collections, see **MongoDB collections** below.
- **`mode: add_new`** reads the step's rows once, then inserts the rows whose `key` is not in the table or collection yet and leaves every row already there as it was, a value someone edited by hand included. Running it again adds nothing. There is no plain append: a repeated append would add every row twice.
- **A table or collection that is not there is created** from the step's columns, and filled.
- **A failure leaves the old rows.** For SQL tables and MongoDB replica sets, the write is one transaction, so a row the database refuses, a dropped connection or the step's `timeout_sec:` running out undoes all of it; standalone MongoDB uses staging-and-swap on `replace` and tracked rollback on `add_new` (see **MongoDB collections**). The limit covers the whole step, reading its own table included. If the connection is lost at the very moment the database is asked to keep the write, the step says it cannot tell whether it was kept, and to look before running again.
- **For SQL tables, columns are matched by name.** A column the table fills by itself (one with a default, a serial or identity column) may be left out of the step, and so may one that may be empty.

## When it refuses

Each is checked before anything is written, and the step fails naming the cause:

- The connection is read-only.
- The table exists, the step does not say `existing: true`, and arc's record of this Protocol's runs on this computer does not show that this step made it. A table with the same name and columns could be a colleague's, so matching proves nothing.
- For SQL tables, the step has a column the table lacks, or lacks one the table needs: one that may not be empty and has no default.
- For MongoDB collections, a top-level column name contains `.` or starts with `$`, or `replace` targets an existing collection made elsewhere on a standalone server (which has no multi-document transactions).
- `replace`, where other tables point at the table's rows by foreign key: deleting them could delete theirs.
- `replace` on SQL Server when the login lacks database-level `VIEW DEFINITION`, or on BigQuery when arc cannot read the dataset's `INFORMATION_SCHEMA` constraint views, so arc cannot verify that no other table points at the table's rows. Use `mode: add_new`, or grant read access to those views (`VIEW DEFINITION` on SQL Server).
- A Databricks table that is neither Delta nor Iceberg, which could not undo a failed write.
- A MySQL table whose storage engine has no transactions (MyISAM), which could not undo a failed write. A table the step creates on a server that makes new tables that way is left empty and refused the same way.
- `add_new`, where a row of the step holds NULL in a key column, or two rows share a key. An empty text is a value like any other.
- `replace`, where `into` is one partition of a PostgreSQL table. Replace the whole table, or use `add_new`.
- `replace`, where another table points at the rows of one of the table's partitions.
- A PostgreSQL connection that lists several hosts, in `host:` or in `PGHOST`.
- The connection's file is one of the Protocol's `inputs:`, under any name or link.
- `into` names a view.

## A table the step made

arc remembers the table or collection a step created beside the step's run state in the Protocol's own database.

- **Schema evolution on SQL tables:** a new column of the step is added to the end with `ALTER TABLE ... ADD COLUMN`. A column removed from the step or from the table, or whose type in the step changed, is refused with the difference named (a column retyped in the table itself either accepts the value or refuses the row, rolling back the write): pick a new table name or alter the table yourself. arc never drops a SQL table to change its shape.
- **MongoDB collections:** because collections are schemaless, the record lets this step replace the collection by staging and swap without needing `existing: true`.
- **Host and address scope:** the record is kept on the computer that ran the step and counts only for the same table at the same address (a connection pointed at another host, port, database, database type or file names another table). A PostgreSQL, MySQL, SQL Server, Databricks or Snowflake connection has an address only when it names its `host` and `database` itself; one that leaves them to the environment (`PGHOST`, `PGDATABASE`), names a socket folder, or names `localhost` on MySQL (which connects via a Unix socket ignoring `port:`) is never taken to hold a table the step made and needs `existing: true`. The run that creates a table prints `existing: true` so a run on another computer or a scheduled run can write to it.

## What to know

- **A key is compared as the table holds it.** A key value the table would store as another, such as 1.2 in a whole-number column or trailing spaces in a MySQL `CHAR` column, is compared as the value stored. Two rows of the step whose keys would be stored as one value are refused as one key twice. On SQL Server, when the key includes a text, fixed-width `binary`, or date/time column, duplicate checks and matching against existing rows run on the server under each column's type and collation (or the database's default collation for a new table), so `North` and `north` (or trailing spaces, zero-padded `binary(n)`, or `datetime` rounding) match as the destination stores them. In Databricks every key is compared in the warehouse, under the column's collation. Other SQL databases compare keys using exact matching rather than the destination database's collation.
- **Triggers and SQLite conflict rules.** If a trigger drops or deletes rows, or a SQLite `ON CONFLICT REPLACE` rule would delete an existing row, the row-count check rolls the transaction back before committing.
- **Someone changing the table at the same moment.** The table is checked just before the write. A foreign key another session adds between that check and the write is not seen, and MySQL foreign keys on tables the writing account has no privilege to see are invisible to the pre-check.
- **A write the database did not confirm** (the connection lost as the write was being kept) is never tried again by a `retry:`: look at the table first.
- **A view that reads the same connection** the step writes to cannot be the step's table. Make a table of it with a SQL step first.
- **Inside another Protocol.** A Protocol that runs this one as a step, with a `retry:` on that step, runs it again after any failure in it, a write the database did not confirm included.
- **Two runs at once.** Two runs on different computers that add rows to one table at the same moment can add a row twice, unless the table has a unique index on the key.
- **Times with a zone** are written as the same moment whichever computer runs the step. MySQL holds a time on a clock, and is given the UTC one.
- **A large table.** The rows already in the table are deleted, and the keys of an `add_new` compared, through DuckDB, which reads the table's keys to do it (on SQL Server with a text or date/time key, the step's keys are sent to the server to compare under the column's type and collation). BigQuery, Databricks and Snowflake do this in the warehouse, from a staging or temporary table.
- **Run log report.** The report in the run log holds the connection, the table, whether it was created, how many rows were deleted, inserted and already there, the columns added and how long it took. It holds no values.

### Engine-specific behaviour

- **MySQL DDL and types:** MySQL creates and changes tables outside a transaction. A column added to a MySQL table stays if the rows then fail to write, and arc records the added column so a later run dropping it is refused. A table the failed run created stays too, empty (its row fill runs in a separate transaction after `CREATE TABLE` and rolls back whole), and arc remembers it as this step's, so the next run fills it. `TINYINT(1)` columns are written and compared as the numbers they hold, not as true and false; a `BIT(1)` column takes true and false, or 1 and 0.
- **BigQuery staging:** rows are loaded into `_arcform_stage_<nonce>` in the destination's dataset (with a one-day expiry set before rows are loaded), then applied in one `bigquery_execute` script (`CREATE TABLE ... AS`, `BEGIN TRANSACTION; DELETE ...; INSERT ...; COMMIT TRANSACTION;`, or an insert-only `MERGE`), after which the staging table is dropped. Incoming foreign-key checks before `mode: replace` inspect constraints declared in the destination table's own dataset (cross-dataset incoming foreign keys are not checked).
- **Databricks staging:** rows are loaded into `_arcform_stage_<nonce>` in the destination's schema, then applied in one statement (`CREATE TABLE ... AS`, `INSERT OVERWRITE`, or an insert-only `MERGE`), after which the staging table is dropped. The principal needs permission to create a table in that schema, even to write to one already there. Databricks cannot set a table to expire, so one a killed run leaves behind stays until someone drops it; a step that could not drop it, or was stopped before Databricks said whether it was made, names it. Keys are compared in the warehouse under the column's collation. A stopped warehouse is given up to ten minutes to start, or the step's `timeout_sec:` where set. Table names are kept in lower case, and a `TIME` column cannot be written.
- **Snowflake staging:** DuckDB's Snowflake extension only reads, so arc exports the step's table to a local Parquet file inside a private temporary directory and runs the pinned `snowflake_write.py` script (`snowflake-connector-python==5.4.0`) under `uv`, passing resolved credentials (including any OAuth access token exchanged from `credentials.refresh_token`) in a mode-0600 file and setting `client_store_temporary_credential` to false so the connector keeps nothing in the Keychain. The script inspects the destination with `SHOW` commands, loads the Parquet file into a session-scoped temporary table through a temporary stage (`PUT` and `COPY INTO`), adds any new columns to a step-made table before opening the transaction (since Snowflake DDL commits implicitly), and then creates the table (`CREATE TABLE ... AS`), replaces its rows (`BEGIN; DELETE; INSERT; COMMIT;`), or adds new rows (`BEGIN; MERGE ... WHEN NOT MATCHED THEN INSERT; COMMIT;`), rolling back whole on any failure. A `--read-only` connection refuses before starting Python.
- **MongoDB collections:** DuckDB `DATE`, `TIMESTAMP`, and `TIMESTAMPTZ` columns are stored as BSON UTC dates, `DECIMAL` as `Decimal128`, `BLOB` as `Binary`, and `UUID` as standard BSON UUID (including inside structs and lists), while plain `VARCHAR` values stay BSON strings (so if an existing collection uses `ObjectId` `_id`s, key `add_new` on a domain field rather than a string `_id`). Replacing a collection this step made loads a staging collection carrying the target's indexes and validators and renames it atomically. Replacing an existing collection made elsewhere (`existing: true`) runs delete and insert inside one multi-document transaction, which requires a replica set and is refused on a standalone server. `add_new` upserts with `$setOnInsert`, leaving existing documents untouched; on a replica set it runs in a transaction, and on a standalone server it deletes every document this run inserted if a later row fails (or stops without retrying if the server cannot be reached to remove them).

The step publishes: `arc run --no-publish` and `arc test` skip it, and a failing error check stops it. It runs on every run, since what the table holds may have changed since the last one.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Writes a table to a table in a database: replaces its rows, or adds the rows it does not hold yet.

### What it wraps

- [DuckDB](https://duckdb.org): Reads the table and, through its postgres, mysql, mssql, sqlite, bigquery and databricks extensions, writes it to SQL databases in one transaction.
- [PyMongo](https://pymongo.readthedocs.io/): Writes collections to MongoDB under uv: staging and swap for collections this step made, replica-set transactions for others, and `$setOnInsert` upserts for `add_new`.
- [Snowflake Connector for Python](https://docs.snowflake.com/en/developer-guide/python-connector/python-connector): Writes Parquet exports to Snowflake under uv via a session-scoped temporary table and one transaction, because DuckDB's Snowflake extension attaches read-only.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `table` | table | yes | The table or view in the pipeline's database whose rows are written. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `into` | remote | yes | The table or collection in the connection's database that is created, replaced or added to. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `connection` | string | yes | none | The connection to write to, declared under `connections:` with `read_only: false`: a `postgres`, `mysql`, `mssql`, `sqlite`, `duckdb`, `bigquery`, `databricks`, `snowflake` or `mongodb` one. |
| `existing` | boolean | no | `false` | Set `true` to write to a table or collection that was there before this step: one someone else made, or one this step made on another computer. Left `false`, the step writes only to one it created itself, as arc's record of its runs on this computer shows. |
| `key` | list of string | no | none | With `mode: add_new` only, and required there: the columns that say whether a row is already in the table. No row of the step may hold NULL in one, and no two rows may share a key. |
| `mode` | one of `replace`, `add_new` | yes | none | `replace` makes the destination hold exactly the step's rows: SQL rows are deleted and inserted in one transaction without dropping the table; a MongoDB collection this step made is loaded to a staging collection with the same indexes and swapped, and one made elsewhere is replaced in a replica-set transaction. `add_new` inserts the rows whose `key` is not there yet and leaves every row already there as it is. |

### Example step

```yaml
- name: send_region_summary
  op: database_write@1
  with:
    table: region_summary
    connection: app_db
    into: public.region_summary
    mode: replace
```

<!-- arc:reference:end -->
