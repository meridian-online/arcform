# Plan: arc lake check and arc lake row-counts

Spec: `docs/superpowers/specs/2026-12-10-lake-check-design.md`. Built inline, one commit per task, roborev reviewing each commit.

## Tasks

1. **Row counts** (`src/lake/row_counts.rs`). Parse a README's `rows` tables (escape-aware cell split, header and delimiter rows, a link to a `.parquet` per row), render a count at a stated figure's precision, report each disagreement with its 0-based line, and rewrite figures in place. Unit tests: the rounding rule, an escaped pipe, a malformed row, a README with no `rows` table, a rewrite that keeps every other byte. Depends on nothing.
2. **The per-table checks** (`src/lake/check.rs`). Download each readable copy to a temporary file with the hash and length measured on the way; verify, footer, data (via `descriptor_check::hold`, made `pub(crate)`) and engine; row counts from task 1 against the downloaded copies. Findings carry the table, the repository inputs and the line or mention that dates them. Tests on `FixtureLake`: a sound lake passes; a rewritten copy, a footer that differs, a value breaking a declared constraint, a footer from another DuckDB, and a missing run log each produce their finding. Depends on 1.
3. **Sorting and outputs**. Find Protocols under `--protocols`, date findings from git (`git log -1 -L`, `-G`, whole-file), refuse a shallow checkout, sort into the three kinds, write the JSON, alert, report and summary, and set the exit code. Tests in a scratch git repository: an input changed after the publish is awaiting publish, one unchanged is main disagrees, a lake-only finding is drift whatever git says, a crash is drift. Depends on 2.
4. **CLI** (`arc lake check`, `arc lake row-counts`) with help text, and an end-to-end test over the binary against a `FixtureLake`: exit 0 on a sound lake, 1 on a rewritten copy with the JSON naming it, `row-counts --write` rewriting a stale figure. Depends on 3.
5. **Docs and fold**: `docs/LAKE_CHECK.md` (what each check reads and how findings sort), a line for it in `CLAUDE.md`, CHANGELOG `[Unreleased]`, then delete this plan and the spec. Depends on 4.

## Verification

- `cargo test --lib lake::` after tasks 1 to 3 (about a minute warm).
- `cargo test --test <the new cli test>` after task 4.
- `python3 -I scripts/check_wiring.py` before each commit (seconds).
- Full gate before the pull request: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` (tens of minutes cold).
