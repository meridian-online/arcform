# archive_create

Packs files into a zip, tar or gzipped tar archive. Its code lives in arc itself (`src/operator/archive_create.rs`).

## What goes in

- Each entry of `files` is a path or a pattern. A pattern takes files only, and passes over hidden ones (`.env`, `.git/`) unless it names a hidden file or folder itself. It also passes over the `.arcmeta` record arc keeps beside a fetched file, unless it ends in `.arcmeta`.
- A named file that is missing, or a pattern that matches nothing, fails the step and leaves the last archive in place. So does a symbolic link to a file outside the Protocol's folder, unless arc made the link for a file or folder given with `arc run --input`.
- Name a folder given with `--input` in full, as `data/parts/*.csv`. A wildcard does not follow the link arc makes for it, so `data/**` fails the step when it would miss files there, and says what to add.
- A member keeps its path from the Protocol's folder. Set `relative_to: build/extracts` to pack `build/extracts/a.csv` as `a.csv`.
- The archive cannot be among the files a pattern matches, since each run would then pack the last one. Write it to another folder.

## The same files, the same bytes

Members are sorted by name and carry one fixed date and permission instead of the files' own, so packing unchanged files again gives an identical archive. A reader who needs a date should find it in the data or the file name.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Packs named or matched files into a zip, tar or gzipped tar archive.

### What it wraps

- [zip](https://github.com/zip-rs/zip2): Writes a zip archive, each file deflated.
- [tar](https://github.com/alexcrichton/tar-rs): Writes a tar archive.
- [flate2](https://github.com/rust-lang/flate2-rs): Gzips a tar archive.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `files` | list of file | yes | The files to pack, each named or matched by a pattern, relative to the protocol directory. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `dest` | file | yes | The archive written, byte for byte the same whenever the files are. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `relative_to` | string | no | none | Folder the names inside the archive start from, which every file must be under. Omit for the protocol dir, so `build/a.csv` is packed as `build/a.csv`. |

### Example step

```yaml
- name: pack_extracts
  op: archive_create@1
  with:
    files:
      - build/extracts/*.csv
      - README.md
    dest: build/extracts.zip
```

<!-- arc:reference:end -->
