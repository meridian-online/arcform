# run_protocol

Invokes another Protocol inside an isolated subflow workspace under `build/.arcform/subflows/` and brings back its declared outputs and check results into the parent step. Its code lives in arc itself (`src/operator/run_protocol.rs`).

## Isolation and credentials

- **Workspace and inputs:** the child runs in its own copied workspace with a separate DuckDB file (`db/<child>.duckdb`), receiving `--input=<slot>=<path>` and `--param=<key>=<value>` strictly along declared manifest boundaries.
- **Secrets and publishing:** parent dotenv entries and environment variables are not inherited automatically. The child process receives only runtime allowlist variables; entries named in `secrets:` are delivered over `--secrets-stdin` (never as child environment variables) only to child steps, connections, or preludes that declare or request them, and are scrubbed from the child's run records. `--no-publish` is enforced unless `allow_publish: true` is set.
- **Freshness and skipping:** when `outputs:` are mapped and `allow_publish` is false, pure local child Protocols (SQL and local-operator transforms whose steps and nested local subflows do not depend on external state) are fingerprinted across all authored files and transitive local subflows so unchanged steps skip automatically. Leaving `outputs:` empty, setting `allow_publish: true`, or calling a child (or transitive local subflow) containing `command:` steps or hooks, `preconditions:`, ingress or remote reads (in steps or `sql:` hooks), remote connections, or non-publishing `always_runs` operators runs the step on every parent run so the child's own freshness rules execute.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Runs another Protocol in an isolated workspace and takes back its declared outputs and check outcomes.

### What it wraps

Nothing beyond arc: arc does this work in its own code.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `inputs` | any | no | Parent workspace paths passed into the child Protocol's declared `inputs:` slots, each name's kind read from whether it ends with `/`. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `outputs` | any | no | Child declared `outputs:` paths handed back into the parent workspace, each destination's kind read from whether it ends with `/`. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `allow_publish` | boolean | no | `false` | Allow publish steps inside the child Protocol unless the parent runs with `--no-publish` (forwarding `--publish` when the parent runs with it). When false, the child runs with `--no-publish`. Setting true makes the step run every time. |
| `params` | mapping | no | none | Parameters passed to the child Protocol via `--param=key=value`. Each key must be declared in the child's `params:` block. |
| `protocol` | string | yes | none | Child Protocol reference: a relative path (`./sub/` or `../other/`) or a registry identifier (`namespace/name` or `namespace/name@revision`). |
| `secrets` | list of string | no | none | Secret names resolved from the parent's environment, forwarded secrets, or `dotenv:` files and delivered to the child over `--secrets-stdin` (never as child process environment variables). Values are available only to child steps, connections, or preludes that declare or request those secrets, and are scrubbed from the child's run records. Names starting with `ARC_` or reserved runtime variables are refused, and missing or empty values fail before spawning. |

### Example step

```yaml
- name: subflow
  op: run_protocol@1
  with:
    protocol: ./subflow
    params:
      year: "2026"
    inputs:
      raw_data: data/raw.csv
    outputs:
      build/clean.parquet: build/clean.parquet
```

<!-- arc:reference:end -->
