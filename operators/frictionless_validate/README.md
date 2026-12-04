# frictionless_validate

Validates a Frictionless Data Package descriptor (`datapackage.json`) through the [Frictionless](https://framework.frictionlessdata.io/) reference implementation, rather than arc's own reading of it. A descriptor can satisfy every other check in a Protocol and still be refused by a consumer's toolchain - for example, Data Package v2's Table Schema field schema is a per-type `oneOf`, so placing a `pattern` constraint on a `date` or `integer` field causes a whole-package refusal.

## Why this is a Python operator

arcform puts a capability in a DuckDB extension first, then in Rust, and reaches a managed Python environment (`uv`) only when the tiers above cannot carry the work. The Frictionless reference implementation (`frictionless`) is a Python library. Reimplementing its descriptor check in Rust or DuckDB would validate against arc's reading of the standard rather than the standard's own implementation, defeating the reason the check exists. Its script is `frictionless_validate.py` beside this README, frozen into the `arc` binary and run with `uv` pinning `frictionless==5.19.0`.

## Field attribution and expected rejections

`frictionless` often reports field-level refusals (such as `constraint "pattern" is not supported by type "date"`) without naming the field that caused them. When the whole descriptor is refused, `frictionless_validate@1` re-offers each uniquely named field in a minimal skeleton package and attributes the notes it draws to `resources[name=<resource>].schema.fields[name=<field>]` (JSON-quoting any name that contains `.`, `[`, `]`, `"`, `\` or whitespace as `[name="..."]`). Any refusal note not accounted for by a single field stays on the package itself (`(package)`), so nothing is dropped.

An optional `rejections` JSON file lists known refusals that are waiting on an upstream fix or republish:

```json
{
  "frictionless_version": "5.19.0",
  "rejections": [
    {
      "package": "breweries",
      "pointer": "resources[name=breweries].schema.fields[name=opened]",
      "notes": ["constraint \"pattern\" is not supported by type \"date\""],
      "blocked_on": "Re-emit descriptor against updated schema generator.",
      "reason": "Date field carried a string pattern constraint."
    }
  ]
}
```

- **Pinned to the Frictionless version.** `frictionless_version` must match the installed `frictionless` version exactly; a list measured against another version is refused (exit 2) naming both versions, even if `rejections` is empty or names only other packages.
- **Entries are held live in both directions.** Accounted refusals are still printed on stderr when the step passes. The step fails (exit 1) if an unaccounted refusal appears, if the notes change, if a refusal moves to another field, if an entry's pointer no longer resolves, or if the package is now accepted and the stale entry was not removed.
- **Shared across packages.** A single rejections file can be shared by a catalogue of Protocols; each step validates the whole file's structure and version pin, then matches only entries whose `package` equals the descriptor's top-level `name`.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Checks a Data Package descriptor with the Frictionless reference implementation, failing the step on any unaccounted refusal or mismatched rejections list.

### What it wraps

- [Frictionless](https://framework.frictionlessdata.io/): Loads the descriptor through the Frictionless reference implementation in Python, pinning expected rejections to the installed Frictionless version.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `descriptor` | file | yes | The Data Package descriptor JSON file to validate, relative to the protocol directory. |
| `rejections` | file | no | Optional JSON file listing expected Frictionless rejections pinned to `frictionless_version`. |

### Example step

```yaml
- name: validate_descriptor
  op: frictionless_validate@1
  with:
    descriptor: datapackage.json
```

<!-- arc:reference:end -->
