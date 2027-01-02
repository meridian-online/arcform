# uvr

Runs an R script the Protocol carries, pinned by its SHA-256, with an exact version of R and exact `package==version` CRAN packages. Use it for a step no other operator covers. It needs [uvr](https://github.com/nbafrank/uvr) 0.4.8 or later on `PATH`. R runs as a separate program and is not part of arc, whose code for this operator is in `src/operator/pinned_script.rs`.

## How the script runs

- The working directory is the Protocol's, so read and write data by paths relative to it. `commandArgs(trailingOnly = TRUE)` holds the step's `args`.
- The first run downloads R and installs the packages, which uvr keeps for later runs. An older version of a package may have to be compiled, which needs the machine's build tools.
- The script sees only the packages in `deps` and those they need, not the ones installed on the machine. The packages a pinned package needs in turn are not pinned: list one in `deps` to pin it.
- R runs a copy of the script from a temporary directory, so `source()` another file by its path from the Protocol's folder. The digest does not cover that file, so name it under `reads`.
- R does not load the Protocol's or the user's `.Rprofile` or `.Renviron`. Name a credential the script needs under the step's `secrets:`.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Runs an R script pinned by its digest with uvr.

### What it wraps

- [uvr](https://github.com/nbafrank/uvr): Installs the pinned R and CRAN packages, and runs the script with them as a separate program.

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
| `args` | list of string | no | none | Arguments passed to the script, verbatim and in order; `commandArgs(trailingOnly = TRUE)` reads them. |
| `deps` | list of string | no | none | CRAN packages, each pinned `package==version`. A range, a Bioconductor package or a git address is refused at manifest load. The packages these need in turn are not pinned: list one here to pin it. A package the script loads and this leaves out is not found, even when the machine has it. An older version may have to be compiled, which needs the machine's build tools. |
| `r` | string | yes | none | The exact R version to run, such as `4.5.1`. uvr downloads it the first time, unless UVR_R_DOWNLOADS is `never`. |
| `script` | string | yes | none | The R script to run, relative to the protocol directory. The Protocol carries it; this operator never fetches one. It is UTF-8 text with no `# /// script` header of its own, since `r` and `deps` take that header's place. R runs a copy of this one file, in a temporary directory, with the protocol directory as its working directory. |
| `sha256` | string | yes | none | The script's SHA-256, lowercase hex. Checked against the bytes on disk before uvr is started. Editing the script is therefore a manifest edit too; the refusal prints the digest it found. |

### Example step

```yaml
- name: summarise
  op: uvr@1
  with:
    script: scripts/summarise.R
    sha256: 9f2c4e8b1a7d3f6e0c5b8a2d4f1e7c9b3a6d0f8e2c5b7a1d4f9e3c6b0a8d2f5e
    r: "4.5.1"
    deps: ["jsonlite==2.0.0"]
    reads: [build/breweries.json]
    produces: [build/summary.json]
```

<!-- arc:reference:end -->
