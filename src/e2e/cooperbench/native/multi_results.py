"""All recorded experiment-six attempts, without collapsing repeats into one cell."""
import html
import json


def render(project, summary):
    rows = []
    records = [(path, json.loads(path.read_text()))
               for path in (project / "runs").glob("*/cell.json")]
    records.sort(key=lambda row: (str(row[1].get("tag", "")), row[1].get("arm") == "solo", row[0].parent.name))
    for path, cell in records:
        if not str(cell.get("tag", "")).startswith("a6r"):
            continue
        run = path.parent
        record = json.loads((run / "run.json").read_text()) if (run / "run.json").exists() else {}
        results = record.get("results") or {}
        accepted = (record.get("state") == "completed" and results.get("accepted") is True
                    and results.get("replay_match") is True)
        score = summary(run.name)
        valid = accepted and score.get("graded") is True
        label = "Team of 3" if cell["arm"] == "no-comm" else "One agent"
        outcome = (f'{score["features_passed"]} / 24' if valid else
                   "Grading pending or incomplete" if accepted else "Execution not accepted")
        seconds = None
        events = run / "export/tree/var/lib/openswarm" / run.name / "public/world/events.jsonl"
        if events.exists():
            for line in events.read_text().splitlines():
                event = json.loads(line)
                if event.get("kind") == "task.post" and (event.get("data") or {}).get("type") == "close":
                    seconds = (event.get("data") or {}).get("gameSeconds")
        elapsed = f"{seconds / 60:.2f} min" if accepted and isinstance(seconds, (int, float)) else "—"
        tokens = sum(results.get(k, 0) for k in ("input_tokens", "output_tokens"))
        spend = f"{tokens / 1e6:.2f} M" if accepted else "—"
        esc = html.escape
        repeat = str(cell["tag"]).removeprefix("a6r")
        rows.append(f'<tr><th>Repeat {esc(repeat)}<small>{esc(run.name)}</small></th>'
                    f'<td>{label}</td><td>{outcome}</td><td>{elapsed}<small>{spend} tokens</small></td></tr>')
    if not rows:
        return ""
    return '''<h2 id="experiment-6">Experiment 6: larger independent jobs</h2>
<p>Click 2068, Jinja 1621 and dirty_equals 43, features 1–8 in each.
The team assigns one whole project to each
agent, without messages. One agent receives all three projects. Each pair changes
only who receives the work.</p>
<p class="meta">Same model and feature descriptions. Team members each have a
400-action allowance; the single agent has 1200. Both have a one-hour world limit.
The team has three times the aggregate memory and concurrent compute. Equal action
allowances do not guarantee equal token spending.</p>
<table><thead><tr><th>Repeat / run</th><th>Setup</th><th>Hidden tests</th><th>Time / tokens</th></tr></thead>
<tbody>''' + "".join(rows) + '''</tbody></table>
<p class="meta">Every exported run is shown. Failed infrastructure attempts remain in the controller records
and are not zero scores. A score requires an accepted
execution, matching replay and complete valid grading receipts. Time is game
completion time, excluding setup. Three initial paired repeats were declared; subsequent replications are listed as they finish. Any speed
advantage is limited to independent work and requires at least equal scores in
each pair; no general coordination advantage follows.</p>'''
