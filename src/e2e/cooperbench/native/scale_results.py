"""Experiments 5 and 7 (independent jobs in different projects): every recorded run, one row each."""
import html
import json
import re

E = html.escape


def render(project, summary, tags, heading, anchor, intro, notes, team_label):
    """TAGS is a regex on the cell's tag. A score is shown only for an accepted, replay-matching, fully graded run."""
    records = [(p, json.loads(p.read_text())) for p in (project / "runs").glob("*/cell.json")]
    records = [(p, c) for p, c in records if c.get("jobs") and re.fullmatch(tags, str(c.get("tag", "")))]
    records.sort(key=lambda r: (int(r[1].get("deadline", 0)) > 0, r[1]["arm"] == "solo", str(r[1]["tag"]), r[0].parent.name))
    rows = []
    for path, cell in records:
        run = path.parent
        record = json.loads((run / "run.json").read_text()) if (run / "run.json").exists() else {}
        results = record.get("results") or {}
        accepted = record.get("state") == "completed" and results.get("accepted") is True and results.get("replay_match") is True
        score = summary(run.name)
        total = len(cell["features"])
        handed = [q for q in (run / "submissions").glob("agent-*.patch") if q.stat().st_size] if (run / "submissions").is_dir() else None
        if accepted and handed == []:
            outcome = "nothing handed in (run fault, not a score)"
        elif accepted and score.get("graded") is True:
            outcome = f'<b>{score["features_passed"]}</b> of {total}'
        else:
            outcome = "being graded" if accepted else "run not accepted"
        seconds = None
        events = run / "export/tree/var/lib/openswarm" / run.name / "public/world/events.jsonl"
        if events.exists():
            for line in events.read_text().splitlines():
                if '"close"' in line:
                    seconds = (json.loads(line).get("data") or {}).get("gameSeconds", seconds)
        elapsed = f"{seconds / 60:.1f} min" if accepted and isinstance(seconds, (int, float)) else "—"
        tokens = sum(results.get(k, 0) for k in ("input_tokens", "output_tokens"))
        who = team_label if cell["arm"] != "solo" else "One agent"
        limit = f'{int(cell["deadline"]) // 60} min deadline' if int(cell.get("deadline", 0)) else "no deadline"
        rows.append(f"<tr><th>{E(who)}<small>{E(limit)} · {E(run.name)}</small></th><td>{outcome}</td>"
                    f"<td>{elapsed}<small>{tokens / 1e6:.1f} M tokens</small></td></tr>")
    if not rows:
        return ""
    found = "<ul>" + "".join(f"<li>{E(n)}</li>" for n in notes) + "</ul>" if notes else '<p class="meta">Findings are being written.</p>'
    return (f'<h2 id="{anchor}">{E(heading)}</h2>\n{intro}\n'
            '<table><thead><tr><th>Setup / run</th><th>Features working</th><th>Time to finish</th></tr></thead>'
            f'<tbody>{"".join(rows)}</tbody></table>\n'
            '<p class="meta">Every run is listed. A score is shown only when the run was accepted, its replay matched and every '
            "project's hidden tests were graded. Time is from the start of work until the last agent finished, not counting setup.</p>\n"
            f"<p><b>What we found</b></p>{found}")
