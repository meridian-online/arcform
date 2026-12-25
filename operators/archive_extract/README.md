# archive_extract

Extracts named or matching members of a zip, tar or gzip archive into a directory, so a later step reads the files inside. Its code lives in arc itself (`src/operator/archive_extract.rs` and `src/operator/archive_stream.rs`).

The archive's content says how it is packed, not its name. A single gzipped file has one member, named after the archive without `.gz`. A tar's links and devices are passed over.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Extracts members of a zip, tar or gzip archive into a directory.

### What it wraps

- [zip](https://github.com/zip-rs/zip2): Reads a zip archive and inflates the members the step names or matches.
- [tar](https://github.com/alexcrichton/tar-rs): Reads a tar archive's files; its links and devices are passed over.
- [flate2](https://github.com/rust-lang/flate2-rs): Inflates a gzipped tar or a single gzipped file.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `archive` | file | yes | The archive to extract, relative to the protocol directory. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `dest` | directory | yes | The directory the members are extracted into, recorded as each file under it when `members` names them. |
| `dates` | file | no | Optional JSON file recording each extracted member's date in the archive (`YYYY-MM-DD`: local with no time zone in a zip, UTC in a tar or gzip) as `{"member", "date"}` rows for a `sql:` step to read. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `members` | list of string | no | none | Explicit member names to extract (exact match). Supply this or `pattern`. A gzipped file's one member is the archive's name without `.gz`. |
| `pattern` | string | no | none | Regex tested (unanchored) against each member name; matches are extracted. Supply this or `members`. |
| `remove_stale` | boolean | no | `false` | After extracting, delete every file under `dest`, subdirectories included, that the archive does not hold, so a member renamed on each publish does not pile up. Anything else kept in `dest` is deleted too, apart from the `dates` file and symbolic links. The step refuses, deleting nothing, when no member is selected, or when `dest` is the protocol directory, is outside it, or holds the archive, the database or arc's run records. |

### Example step

```yaml
- name: unzip
  op: archive_extract@1
  with:
    archive: raw/breweries.zip
    pattern: '\.csv$'
    dest: raw/breweries/
```

<!-- arc:reference:end -->
