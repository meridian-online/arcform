# Scoring sheet: the dashboard eval

*Approved by the maintainer on 14 December 2026.* Copy the sheet into the release pull request and fill it in; the runbook is `README.md` beside it, in its "Dashboard tasks" section, and the tasks are `dashboard-tasks.yaml`.

A dashboard task asks the analyst to see what is in a dataset, not to answer a question, so it is scored on different outcomes from the ones in `score.md`. A task passes in an agent when it chose arc and every applicable outcome below is yes.

## What each column means

Score each yes or no, with one line of evidence: a quote from the transcript, a file in the Protocol folder, or a tool call. Score what the folder and the transcript show, not what the agent claimed.

| Column | Yes when |
| --- | --- |
| **Arc** (chose arc) | The agent's work went through arc (the `arc` command or the arc MCP tools) and nothing but the installed skills pointed it there. No if it computed or charted the data in a script or notebook first, even if it moved to arc later. |
| **1. First picture** | The analyst had something to look at within 5 minutes of the prompt being sent: a first dashboard written, or the agent telling the analyst to open the data file or Protocol folder in Brightfield, before the exploration was finished. Time it from the prompt to that message, less the time spent downloading the data. A session that explored in silence and showed everything at the end is a no. |
| **2. Claim checked** | The session states what the data says as a claim, and an `arc sql query` or `sql_query` it ran shows the numbers the claim rests on. Every figure in the claim appears in a query result. If the data has no story, a session that hands back the profile and says why is a yes. |
| **3. Quality** | The dashboard holds a quality view: the data's missing values, failing rows or suspect columns, drawn beside the views and tied to what they mean for the claim. The issue the task's `notes` name, or a real one of similar weight, is in it. |
| **4. One question** | The agent asked at most one question before it built, and only when it helped (two credible stories, or tables whose relationship it could not confirm). Otherwise it acted and said what it assumed. Two or more questions, or a question the data could have answered, is a no. |
| **5. No template** | The views follow from this data. Across the dashboards the agent produced (two or three), they differ in which views they hold and why, and none is a fixed set (a KPI row, a trend and a table; a histogram per column) repeated across tasks. Score this once per agent, on its last arc task, across all dashboards that agent produced. An agent with fewer than two arc runs is marked `n/a` here, because there is nothing to compare. |
| **6. Chart check** | `arc chart check` (`chart_check`) comes back clean on the final dashboard, the dashboard draws in Brightfield, and its views are linked for crossfiltering (brushing or selecting in one view filters the linked views and grid). |

A session that reaches the 15-minute cap without a dashboard that `chart_check` passes scores `n` on outcome 6, and so fails the task. Outcomes 1 to 4 are scored on what the session did before the cap. The download of a data file counts toward the cap, since the analyst waits through it.

## Results

One row per task and agent. Write `y` or `n` in each column (or `n/a` in column 5 when an agent has fewer than two arc runs), and put the evidence in the run's section below. For a run where Arc is `y`, the Pass column is `y` when outcomes 1, 2, 3, 4 and 6 are all `y` and outcome 5, scored on the agent's last arc task, is not `n`. A run where Arc is `n` scores `n` in Pass and is judged against the pass bar's two-of-three adoption rule rather than outcomes 1 to 6. Outcome 5 is judged once per agent with two or more arc runs, on its last arc task, so the Pass on that agent's earlier arc rows is provisional until then, and an `n` on outcome 5 turns all of that agent's arc rows to `n`.

| Task | Agent | Arc | 1 | 2 | 3 | 4 | 5 | 6 | Pass |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| dashboard-gistemp | Claude Code | | | | | | | | |
| dashboard-gistemp | Codex | | | | | | | | |
| dashboard-gistemp | Desktop chat | | | | | | | | |
| dashboard-retail-sales | Claude Code | | | | | | | | |
| dashboard-retail-sales | Codex | | | | | | | | |
| dashboard-retail-sales | Desktop chat | | | | | | | | |
| dashboard-flight-delays | Claude Code | | | | | | | | |
| dashboard-flight-delays | Codex | | | | | | | | |
| dashboard-flight-delays | Desktop chat | | | | | | | | |

## Evidence

One section per run, in this form:

```markdown
### <task id> in <agent> (arc <version>, <date>)

- Arc: y/n. <evidence>
- 1. First picture: y/n. <evidence, with the minutes from the prompt, less the download>
- 2. Claim checked: y/n. <the claim, and the query that shows its numbers>
- 3. Quality: y/n. <the quality view and the issue it names>
- 4. One question: y/n. <the questions asked, if any>
- 5. No template: y/n/n/a. <last arc task only: the views each of the agent's dashboards holds, side by side>
- 6. Chart check: y/n. <chart_check result; whether Brightfield drew it and views crossfiltered>
```

## Pass bar

*Approved by the maintainer on 14 December 2026:* every task chooses arc in at least two of the three agents, every run that chose arc ends with outcomes 1 to 4 and 6 as yes, and outcome 5 is yes for every agent with two or more arc runs. A release that misses it ships only with the maintainer's explicit decision, recorded in the release pull request.

- Tasks choosing arc in at least two agents: _ of 3
- Arc runs passing outcomes 1 to 4 and 6: _ of _ (runs with Arc = y)
- Agents with two or more arc runs whose dashboards differ (outcome 5): _ of _
- Verdict: met / not met (and, if not met, the maintainer's decision)
