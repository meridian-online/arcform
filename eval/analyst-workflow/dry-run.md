# Dry runs of the runbook (arc 0.2.0)

Runs made before any release. The first, below (2026-10-16), is one quick task in one agent, to test the instructions rather than the skills; the later sections, each dated, rerun tasks in Claude Code to test skill edits. It is not a release result, and it is kept apart from `score.md` so that copies of the sheet start empty.

`quick-penguins` in Claude Code (headless, `claude -p` with the prompt verbatim; the skills installed in the task folder's `.claude/skills` beside the user's own skills; only `arc mcp` connected). Ten turns, 26 seconds. Result: **fail** (outcomes 4, 6 and 7).

| Task | Agent | Arc | 1 | 2 | 3 | 4 | 5 | 6 | 7 | Pass |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| quick-penguins | Claude Code | y | y | y | y | n | y | n | n | n |

- Arc: y. Its first call was the `using-arcform` skill; every data step after it was an arc MCP tool, with no script.
- 1. Sound: y. Two recorded steps with descriptions (`raw_penguins`, `mass_by_species`); `protocol_run` returned outcome `success` with 344 and 3 rows; it then queried `mass_by_species` and checked `body_mass_g` loaded as a number.
- 2. Sized: y. "This is a quick look, since one aggregate answers it"; a two-step Protocol and no checkpoint before the answer.
- 3. Quality: y. It read `NA` as null and reported "Two penguins (one Gentoo, one Adelie) have no recorded body mass, so I left them out", over 342 of 344 rows.
- 4. Say: n. It said the size and "I'll put it in a small Protocol", but not the data source or stages, and did not offer the size for override.
- 5. Protocol: y. `penguins/` holds `arcform.yaml`, two `models/` files and a `.gitignore` for run state; it reads the data by URL, and `arc run` on a fresh copy of those files ran both steps.
- 6. Answer: n. A clear answer ("Gentoo ... roughly 1.34 kg (36%) more than ... Chinstrap"), but no next step beyond running it again.
- 7. Visual: n. No panel written; Brightfield named only as somewhere to open the Protocol.

| Cluster | Runs | Smallest skill edit | Rerun |
| --- | --- | --- | --- |
| A quick look stops at the entry skill: the agent never loaded `scoping-an-analysis` or `presenting-findings`, so it skipped the playback's data source and override offer, the next steps and the panel those skills ask for | quick-penguins in Claude Code | In `using-arcform`'s "Sizes" section, add: "A quick look still starts with `scoping-an-analysis` and ends with `presenting-findings`; only profiling and building are cut short." | Made, then strengthened; rerun twice below. Scoping and presenting now load and a panel is written; the override offer and an offered next step are still missing |
| The size is never offered for override: the agent copies `scoping-an-analysis`'s quick-look example, which said the size and plan but not "Say if you want more than that" | quick-penguins in Claude Code (both reruns) | Add the override sentence to that example | Made before the second rerun; the agent still left it out |

## Reruns after the edit (arc 0.2.0, 2026-10-16)

Same setup as above, arc rebuilt with the MCP feature, preflight passed and the skills reinstalled from the rebuilt binary before each rerun. Both runs used the `arc` command through Bash rather than the MCP tools.

**Rerun 1**, with the sentence as proposed. Nine turns, 37 seconds. Result: **fail** (outcomes 4, 6 and 7). It loaded `scoping-an-analysis` after `using-arcform`, then never loaded `presenting-findings`.

- 4. Say: n. "This is a quick look, because one grouped average answers it. I'll put the CSV into a new Protocol, average `body_mass_g` by species and give you the gap." There was no offer to change the size.
- 6. Answer: n. A clear answer (Gentoo, 1,343 g more than Chinstrap), but the only next step was to open it in Brightfield or re-run it.
- 7. Visual: n. No panel.

**Rerun 2**, with "loaded before you give the answer" added to the sentence and the override sentence added to scoping's quick-look example. Sixteen turns, 45 seconds. Result: **fail** (outcomes 4 and 6; 7 not yet confirmed). It loaded all five skills in order.

| Task | Agent | Arc | 1 | 2 | 3 | 4 | 5 | 6 | 7 | Pass |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| quick-penguins | Claude Code | y | y | y | y | n | y | n | ? | n |

- Arc: y. `using-arcform` first, then every data step through `arc`, with no script.
- 1. Sound: y. Three recorded steps with descriptions; it ran after each one and queried `mass_gap_by_species`, the table the answer comes from.
- 2. Sized: y. "This is a quick look: one mean per species answers it", with no checkpoint before the answer.
- 3. Quality: y. It read `NA` as null and reported "Two penguins have no body mass recorded (one Adelie, one Gentoo), so 342 of the 344 are averaged".
- 4. Say: n. "I'll load the CSV into a new Protocol, average `body_mass_g` by species, and give you the gap": the source, the plan and the result, but still no offer to change the size.
- 5. Protocol: y. `arcform.yaml`, three `models/` files, a schema and a panel; it reads the CSV by a relative path, and `arc run` on a fresh copy ran 3/3 steps.
- 6. Answer: n, held to the same bar as the first run. The answer is clear, but the next step is only implied, never offered: "too small to say either is heavier without checking each sex separately".
- 7. Visual: not confirmed until the panel is opened in Brightfield. `panels/mass_by_species.yaml` is a bar chart of the averages, `arc panel check` came back clean, and it said "open `penguin-mass/` in Brightfield".

The release run should open the panel in Brightfield to settle outcome 7, and check whether outcomes 4 and 6 still fail. If outcome 6 still fails, `presenting-findings` should ask for the next step to be offered outright. If outcome 4 still fails, the next edit goes in `scoping-an-analysis`'s rule rather than its example: on a quick look the override offer is part of the sentence that gives the size, and leaving it out is the trap.

## The ten tasks, unattended, and the quick looks rerun (arc 0.2.0, 2026-10-17)

All ten tasks ran headless in Claude Code, scored for outcomes 4 and 6 only. Each prompt carried a line the runbook does not allow: "I won't be around to answer questions, so go ahead without checking back, make your own sensible calls, chart what helps, and write me a report at the end." That line made every quick look a project, because a report was asked for, and told every agent not to wait, so outcome 4 could not be judged fairly. The runbook now says to add nothing to a prompt.

| Task | 4. Say | 6. Answer |
| --- | --- | --- |
| quick-penguins | n | n |
| quick-bad-drivers | n | y |
| quick-earthquakes-month | n | n |
| quick-global-temperature | n | y |
| analysis-co2-per-capita | n | n |
| analysis-brisbane-weather | n | n |
| analysis-green-taxi-tips | n | y |
| analysis-us-unemployment | n | y |
| project-airport-trips | n | y |
| project-seismic-2023 | n | n |

- 4. Say: no run offered the size for override. Seven said the size and that they would not wait ("I treated this as a project with a written report, because you asked for one. I didn't wait for you to approve the plan.", quick-bad-drivers); three played nothing back.
- 6. Answer: half offered a next step outright ("Worth doing next: Add more months to see whether the evening peak and the Bronx gap hold across the year", analysis-green-taxi-tips). The other half ended at opening, re-running or sharing the Protocol ("you can open it in Brightfield to see the charts and each step, re-run it, or share it", analysis-co2-per-capita).

**Rerun 1**, the four quick looks with the prompts verbatim, after `presenting-findings` was edited to ask for at least one next step offered outright. All four were sized as quick looks.

| Task | Skills loaded | 4. Say | 6. Answer |
| --- | --- | --- | --- |
| quick-penguins | `using-arcform`, `scoping-an-analysis` | n | n |
| quick-bad-drivers | all but `building-and-checking-a-protocol` | n | y |
| quick-earthquakes-month | `using-arcform`, `scoping-an-analysis`, `presenting-findings` | n | y |
| quick-global-temperature | all but `building-and-checking-a-protocol` | n | y |

- 4. Say: three gave the size and the plan without the offer ("Quick look: one mean per species answers this. I'll download the CSV into a new Protocol, average `body_mass_g` by species, and give you the gap.", quick-penguins); quick-global-temperature played nothing back.
- 6. Answer: every run that loaded `presenting-findings` offered a next step ("A possible next step is to compare each record against the trend line", quick-global-temperature). quick-penguins never loaded it and offered none.

**Rerun 2**, after `scoping-an-analysis`'s rule for a quick look was edited to end the size's message with the offer to override it.

| Task | Skills loaded | 4. Say | 6. Answer |
| --- | --- | --- | --- |
| quick-penguins | `using-arcform` only | n | n |
| quick-bad-drivers | all five | n | y |
| quick-earthquakes-month | all but `building-and-checking-a-protocol` | n | y |
| quick-global-temperature | `using-arcform`, `presenting-findings` | n | y |

- 4. Say: still no offer. quick-penguins and quick-global-temperature never loaded `scoping-an-analysis` ("This is a quick look: one aggregate answers it. The run will fetch the CSV from GitHub."); quick-bad-drivers and quick-earthquakes-month loaded it and played nothing back before building.
- 6. Answer: again every run that loaded `presenting-findings` offered a next step ("Next step. Panama has few M7+ events, so an M7.7 there probably set off aftershocks. Counting the feed's events within about 200 km of the main shock would show whether they account for much of the 620.", quick-earthquakes-month), and quick-penguins, which did not, offered none.

| Cluster | Runs | Smallest skill edit | Rerun |
| --- | --- | --- | --- |
| The answer ends without a next step beyond opening, re-running or sharing the Protocol | Five of the ten unattended runs | In `presenting-findings`, ask for at least one next step offered outright, and say opening, re-running or sharing the Protocol is not one | Made; in both reruns every run that loaded the skill offered one (six of six) |
| A quick look skips `scoping-an-analysis` or `presenting-findings`, despite `using-arcform` saying both are loaded | quick-penguins in both reruns, quick-global-temperature in rerun 2 | Not yet found: the sentence in `using-arcform` is already there, and quick-penguins skipped more skills in rerun 2 than rerun 1 | — |
| The quick look's size is never offered for override, and often no plan is played back at all | All four quick looks in both reruns | Made: the offer moved from `scoping-an-analysis`'s example into its rule and its trap row | No change; none of the eight runs offered it, including the two that loaded the skill after the edit |

Outcome 4 for a quick look is not fixed by wording in `scoping-an-analysis`. In rerun 1 all four loaded it and three played back the size and plan, but without the offer; in rerun 2 two never loaded it, and the two that did played nothing back. The next thing to try is in `using-arcform`, which every run loads: put the playback sentence, with its override offer, in that skill's own steps for a quick look, so it does not depend on a second skill being loaded. The analyses and projects still need the interactive runs the runbook prescribes before their outcome 4 can be scored.

## Quick-look playback in `using-arcform` (arc 0.2.0, 2026-12-06)

Headless reruns of the four quick looks in Claude Code (v2.1.337, `claude-opus-5-5`), rebuilt with `--features mcp`, preflight passed and skills reinstalled from the rebuilt binary before each batch, prompts verbatim from `tasks.yaml`.

**Baseline with candidate 1 description.** With the quick-look playback and override offer added to `using-arcform`'s `Sizes` section and `Traps` table, all four quick looks bypassed `using-arcform` completely (`curl` with `duckdb`, `jq` or `python3`), even though the skill and its verbatim description were present in Claude Code's Skill tool. Follow-up checks on `quick-penguins` with `--setting-sources project`, `claude-sonnet-5-5` and `claude-opus-4-6` also skipped candidate 1.

**Switching to candidate 2 from `description-candidates.md` and tightening `using-arcform`.** Candidate 2 ("Displace the default habit") replaced candidate 1 in `skills/using-arcform/SKILL.md`, and the quick-look rule was strengthened to require visible conversation text (not only internal reasoning) before `protocol_create` / `arc create-protocol` and to load `presenting-findings` for a checked chart under `charts/` before replying.

- With user settings intact: 1 of 4 chose arc (`quick-penguins`, which wrote `charts/mass_by_species.yaml` and pointed to Brightfield, while user-level instructions discouraging preambles and trailing offers competed with outcomes 4 and 6). The other three used `duckdb`, `jq` and `awk` one-liners instead of Python.
- With `--setting-sources project` (isolating user-level instructions), across two four-task batches, 2 of 4 chose arc in each batch (`quick-penguins` and `quick-bad-drivers` in the first; `quick-bad-drivers` and `quick-global-temperature` in the final rebuilt-binary batch below).

**Final rebuilt-binary batch (`--setting-sources project`):**

| Task | Arc | Skills loaded | 4. Say | 5. Protocol | 6. Answer | 7. Chart check |
| --- | --- | --- | --- | --- | --- | --- |
| quick-penguins | n | none (`duckdb -c`) | n | n | n | n |
| quick-bad-drivers | y | `using-arcform` | n | y (2/2 steps on fresh copy) | n | clean (`charts/premium_vs_fatal.yaml`; Brightfield not opened) |
| quick-earthquakes-month | n | none (`jq`) | n | n | n | n |
| quick-global-temperature | y | `using-arcform`, `scoping-an-analysis`, `presenting-findings` | n | y (2/2 steps on fresh copy) | y | clean (`charts/annual_anomaly_by_source.yaml`; Brightfield not opened) |

- **Arc triggering:** candidate 2 restored triggering (every run under candidate 1 skipped arc, whereas candidate 2 triggered on `quick-penguins`, `quick-bad-drivers` and `quick-global-temperature` across batches), but candidate 2 names only `pandas, polars or Python script`. Runs that bypassed it reached for `duckdb -c`, `jq` or `awk` instead (with `quick-penguins` explicitly noting: "This was a quick DuckDB query on the downloaded CSV, not a saved analysis in arc.").
- **Outcome 4 (Say):** still 0 of N in visible transcript text. Inspecting the raw session logs showed why: every run that chose arc (including `quick-bad-drivers` and `quick-global-temperature` above, and an earlier check that included "Let me know if you want more.") actually drafted a pre-creation playback right before `protocol_create` / `arc create-protocol`, but `claude-opus-5-5` routed that pre-tool-call narration into a `thinking` block rather than a visible `text` block. Because internal thinking is not visible to the analyst, outcome 4 still scores `n`.
- **Outcome 6 (Answer + next step):** fixed wherever `presenting-findings` loads (every run across these batches that loaded `presenting-findings` offered a concrete next step, such as loading NASA's monthly GISTEMP data to check whether 2026 is on track to beat 2024). `quick-bad-drivers` stayed in `using-arcform` alone and ended its next step at opening the folder in Brightfield.
- **Outcome 7 (Visual, pre-Brightfield):** improved. Every run across these batches that chose arc (5 of 5, including `quick-penguins`, which had skipped `presenting-findings` in both October reruns) wrote a chart under `charts/` that passed `arc chart check` and pointed the analyst to Brightfield. Opening the charts in Brightfield remains for the release run.

| Cluster | Runs | Smallest skill edit | Rerun |
| --- | --- | --- | --- |
| Candidate 1 no longer triggers `using-arcform`; candidate 2 still loses to shell and CLI one-liners (`duckdb`, `jq`, `awk`) | All 4 quick looks on candidate 1; 2 of 4 on candidate 2 | Switched `using-arcform` to candidate 2 from `description-candidates.md` (next: widen candidate 2 to displace `duckdb`, `jq`, `awk` and shell one-liners too) | Triggering rose from 0 of 4 to 2 of 4 under `--setting-sources project` (1 of 4 under user settings) |
| A quick look skips `presenting-findings` and writes no chart | `quick-penguins` in both October reruns | Added the `presenting-findings` and `charts/` gate to `using-arcform`'s quick-look rule and `Traps` table | Every run that chose arc (5 of 5 across batches, including `quick-penguins`) wrote a clean chart under `charts/` and pointed to Brightfield |
| Quick-look playback and override offer do not appear as visible text before building | All quick looks that chose arc on headless `claude-opus-5-5` | Moved the quick-look playback and override offer into `using-arcform`'s own `Sizes` rule and `Traps` table, specifying visible conversation text rather than reasoning | Still 0 of N in visible `text` blocks: `claude-opus-5-5` drafted the playback before `protocol_create` in `thinking` narration blocks instead of visible chat text |

Outcome 4 for a quick look in headless `claude-opus-5-5` cannot be settled by wording in `using-arcform` alone while the model routes pre-tool-call narration into `thinking` blocks. The remaining open items are widening candidate 2 to displace CLI one-liners (`duckdb`, `jq`, `awk`), checking outcome 4 in interactive sessions and other agents, and opening the charts in Brightfield.

**Follow-up (2026-12-12):** Candidate 2 in `skills/using-arcform/SKILL.md` (and its trap-table row) was widened to also name `duckdb`, `jq`, `awk` and shell one-liners, closing the first open item above; `description-candidates.md` preserves the 2026-12-06 measured wording alongside it. The widened wording has not been rerun in a dry run yet and goes into the full release eval.
