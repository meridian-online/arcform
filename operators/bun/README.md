# bun

Runs a JavaScript or TypeScript file the Protocol carries, pinned by its SHA-256, with exact `name@version` npm packages. Use it for a step no other operator covers. It needs [Bun](https://bun.com) 1.3.3 or later on `PATH`. Its code lives in arc itself (`src/operator/pinned_script.rs`).

## How the script runs

- The working directory is the Protocol's, so read and write data by paths relative to it. `process.argv.slice(2)` holds the step's `args`.
- Bun runs a copy of the script from a temporary directory. An import of another file beside the script is not found there: bundle such a script into one file with `bun build` and pin the bundle.
- A package the script imports and `deps` leaves out is not fetched. The packages a pinned package needs in turn are not pinned.
- Bun does not load the Protocol's `.env`, `bunfig.toml` or `tsconfig.json`. Name a credential the script needs under the step's `secrets:`.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Runs a JavaScript or TypeScript file pinned by its digest with Bun.

### What it wraps

- [Bun](https://bun.com/docs): Installs the pinned npm packages and runs the script with them.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `reads` | list of any | yes | What the script consumes, each name's kind read from how it is written. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `produces` | list of any | yes | What the script writes, each name's kind read from how it is written. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `args` | list of string | no | none | Arguments passed to the script, verbatim and in order. |
| `deps` | list of string | no | none | npm packages, each pinned `name@version`. A range, a tag or an address is refused at manifest load, since any of them can install different code later. The packages these need in turn are not pinned: list one here to fix the version the script imports. A package the script imports and this leaves out is not installed. |
| `script` | string | yes | none | The JavaScript or TypeScript file to run, relative to the protocol directory. The Protocol carries it; this operator never fetches one. Bun runs a copy of this one file, in a temporary directory, so an import of another file beside it is not found: bundle such a script into one file first. |
| `sha256` | string | yes | none | The script's SHA-256, lowercase hex. Checked against the bytes on disk before Bun is started. Editing the script is therefore a manifest edit too; the refusal prints the digest it found. |

### Example step

```yaml
- name: summarise
  op: bun@1
  with:
    script: scripts/summarise.ts
    sha256: 9f2c4e8b1a7d3f6e0c5b8a2d4f1e7c9b3a6d0f8e2c5b7a1d4f9e3c6b0a8d2f5e
    deps: ["d3-array@3.2.4"]
    reads: [build/breweries.json]
    produces: [build/summary.json]
```

<!-- arc:reference:end -->
