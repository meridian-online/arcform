# A run's output is its log, and a Protocol's file of versions is its version history

Status: proposed, waiting on the naming calls below.

## Goal

"Log" comes to mean what it means to most people in software: the output of a run.

- What arc calls the **run record** (the Protocol and run contract written under `build/.arcform/runs/` on each run) becomes the run's **log**.
- `arcform-log.txt`, one line per version of a Protocol, becomes the Protocol's **version history**, under a file name that says so. Where it lives, what it holds and how it travels stay as they are.
- Published names follow, with the old names kept working for a stated window.

## Non-goals

- No change to what a run's log or the version history holds, or where either lives.
- No change to the line format of the version history.
- The hosted dataset publish that writes `<sha>.run.json` beside each snapshot lives outside this repository; its rename is filed there.
- Brightfield and Meridian's site move in their own repositories, after arc ships the new names.

## What moves in arc

| Today | Proposed | Old name kept |
|---|---|---|
| `arcform-log.txt` in each Protocol folder | `arcform-history.txt` | read when the new file is absent; renamed to the new name on the next recorded version |
| `.gitattributes` rule `/arcform-log.txt merge=union` | `/arcform-history.txt merge=union` added | the old rule is left in place |
| `arc::spec::LOG_FILENAME`, `read_log`, `LogLine` | `HISTORY_FILENAME`, `read_history`, `HistoryLine` | deprecated aliases for the window |
| lake manifest entry `run.record` | `run.log`, same URL | `run.record` written beside it for the window |
| DuckLake commit metadata `run_record` | `run_log` | `run_record` written beside it for the window |
| "run record" in docs, `--help`, MCP text, errors, skills | "run log" | none; changelog entries stay as written |

## Calls that need Hugh

These change what gets built and are hard to take back once a release ships, so they wait for him.

1. **The version history's file name.** Proposed `arcform-history.txt`: it matches `arc history` and the `~/.arcform/history` store, and keeps the `.txt` ending so ignore lists that name `*.log` do not pass over it. Alternative: `arcform-versions.txt`.
2. **How existing folders move.** Proposed: arc renames the old file to the new name the next time it records a version, and adds the new `.gitattributes` rule beside the old one, so git sees a rename in the next commit. Alternative: arc only reads the old name and never renames, leaving the move to the explorer.
3. **The window.** Proposed: the old names are written and read for six months after the release that ships the new ones, then removed in the first release after that date, with the date stated in the changelog. Alternative: a release count, such as "removed in 0.4.0".
4. **The hosted runner's file names, which collide.** The runner already uploads `run.log` (arc's console output) beside `run.json` (the run record, and the completion marker). Once the record is called the log, `run.log` names the wrong thing. Proposed: leave both file names as they are for now and call `run.log` the run's **console output** in prose, so "log" in prose means the record; rename the files only when the logs product settles how step output is stored. Alternative: rename now, to `log.json` and `console.txt`, uploading both old and new for the window; that also moves the control plane and the site, which read these keys.

## Readers outside arc

Each moves after the arc release, in its own repository: Brightfield's Versions panel (`read_log`, the file name and the `.gitattributes` rule it mirrors), Meridian's site (its Protocol pages read run records and the manifest's `run.record`), and the operations repository's dataset publish (`<sha>.run.json`, the manifest key).

## Check

A search of arcform for "run record" and `arcform-log.txt` finds none outside the changelog and the compatibility names, and the tests show: a folder holding only `arcform-log.txt` still lists its versions and moves to the new name on the next version; a manifest written by the new arc carries both `run.log` and `run.record`.
