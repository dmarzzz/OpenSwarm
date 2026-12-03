"""Experiment 11 (one agent per feature inside a shared project, four ways to cooperate): one table, every run."""
import html
import json

E = html.escape
ARMS = [("N1", "Silent"), ("K1", "Messages"), ("H1", "Messages + trial merge"), ("G1", "Integrator"), ("W1", "One agent, whole project")]
TASKS = [("pallets_click-2068", "click", 12), ("pallets_jinja-1621", "jinja", 10), ("samuelcolvin_dirty_equals-43", "dirty_equals", 9),
         ("dspy-8563", "dspy 8563", 6), ("dspy-8635", "dspy 8635", 6)]


def render(project, summary, notes):
    cells = {}
    for p in sorted((project / "runs").glob("r1115-*/cell.json")):
        c = json.loads(p.read_text())
        rec = json.loads((p.parent / "run.json").read_text()) if (p.parent / "run.json").exists() else {}
        res = rec.get("results") or {}
        s = summary(p.parent.name)
        if c.get("tag") in dict(ARMS) and rec.get("state") == "completed" and res.get("accepted") is True and res.get("replay_match") is True and s.get("graded") is True:
            cells[c["tag"], c["task"]] = (s["features_passed"], p.parent.name)
    if not cells:
        return ""
    head = "".join(f"<th>{E(n)}</th>" for _, n in ARMS)
    rows, totals = [], {t: [0, True] for t, _ in ARMS}
    for task, name, n in TASKS:
        tds = []
        for tag, _ in ARMS:
            got = cells.get((tag, task))
            if got:
                totals[tag][0] += got[0]
                tds.append(f"<td><b>{got[0]}</b> of {n}<small>{E(got[1])}</small></td>")
            else:
                totals[tag][1] = False
                tds.append("<td>no valid run yet</td>")
        rows.append(f"<tr><th>{E(name)}</th>{''.join(tds)}</tr>")
    rows.append("<tr><th>All 43 features</th>" + "".join(f"<td><b>{v}</b> of 43</td>" if ok else f"<td>{v} so far</td>" for v, ok in totals.values()) + "</tr>")
    found = "<ul>" + "".join(f"<li>{E(n)}</li>" for n in notes) + "</ul>" if notes else '<p class="meta">Findings are being written.</p>'
    return ('<h2 id="x11">Experiment 11: letting agents cooperate inside one project</h2>\n'
            "<p>Experiments 9 and 10 gave each agent its own project. Here the agents share one. Each of five projects is split with one agent per feature (43 features, "
            "43 agents in total), and many features change the same lines. Each setup adds one thing to the one before: no contact and an automatic merge; messages; "
            "messages plus a tool to try the merge during the run; and one extra agent, the integrator, who builds the final product, which is what gets graded. "
            "The last column is one agent building the whole project alone. Same model, no deadline. One run per cell so far.</p>\n"
            f'<table><thead><tr><th>Project</th>{head}</tr></thead><tbody>{"".join(rows)}</tbody></table>\n'
            '<p class="meta">A score is shown only for an accepted run whose replay matched and whose hidden tests were all graded.</p>\n'
            f"<p><b>What we found</b></p>{found}")


ARMS12 = [("D1", "Team divides the work itself"), ("L1", "Integrator who also leads"), ("M1", "Lead who assigns the work"),
          ("G", "Plain integrator, 3 runs"), ("W", "One agent, whole project, 3 runs")]


def _valid(project, summary):
    out = {}
    for p in sorted((project / "runs").glob("r1115-*/cell.json")):
        c = json.loads(p.read_text())
        rec = json.loads((p.parent / "run.json").read_text()) if (p.parent / "run.json").exists() else {}
        res = rec.get("results") or {}
        s = summary(p.parent.name)
        if rec.get("state") == "completed" and res.get("accepted") is True and res.get("replay_match") is True and s.get("graded") is True:
            out[p.parent.name] = (c, s["features_passed"])
    return out


def render12(project, summary, notes):
    """Experiment 12: three more team setups, and the repeats of the integrator and the single agent."""
    runs = _valid(project, summary)
    cells = {}
    for run, (c, score) in runs.items():
        tag = str(c.get("tag") or "")
        if c.get("task") != "multi" and tag in ("D1", "L1", "M1", "G1", "G2", "G3", "W1", "W2", "W3"):
            cells.setdefault((tag[0] if tag[0] in "GW" else tag, c["task"]), []).append((tag, score, run))
    if not any(k[0] in ("D1", "L1", "M1") for k in cells):
        return ""
    rows, totals = [], {t: [] for t, _ in ARMS12}
    for task, name, n in TASKS:
        tds = []
        for tag, _ in ARMS12:
            got = sorted(cells.get((tag, task), []))
            totals[tag].append([s for _, s, _ in got])
            tds.append(f'<td><b>{", ".join(str(s) for _, s, _ in got)}</b> of {n}<small>{E(", ".join(r for _, _, r in got))}</small></td>' if got else "<td>no valid run</td>")
        rows.append(f"<tr><th>{E(name)}</th>{''.join(tds)}</tr>")
    def total(lists):
        if not all(lists):
            return "<td>incomplete</td>"
        k = min(len(x) for x in lists)
        return "<td><b>" + ", ".join(str(sum(x[i] for x in lists)) for i in range(k)) + "</b> of 43</td>"
    rows.append("<tr><th>All 43 features, run by run</th>" + "".join(total(totals[t]) for t, _ in ARMS12) + "</tr>")
    head = "".join(f"<th>{E(n)}</th>" for _, n in ARMS12)
    found = "<ul>" + "".join(f"<li>{E(n)}</li>" for n in notes) + "</ul>" if notes else '<p class="meta">Findings are being written.</p>'
    return ('<h2 id="x12">Experiment 12: other ways to organise the team</h2>\n'
            "<p>Same 43 features and the same split as experiment 11. Three new setups, each changing only the instructions: the team may re-divide the work "
            "itself (the assigned feature is a starting point); the integrator also leads, deciding the shared design before anyone edits it; and the lead also "
            "decides who builds what. The plain integrator and the single agent are repeated so that each has three runs. Messages go to every teammate at once, "
            "as in every earlier experiment; the agents have no one-to-one channel.</p>\n"
            f'<table><thead><tr><th>Project</th>{head}</tr></thead><tbody>{"".join(rows)}</tbody></table>\n'
            f"<p><b>What we found</b></p>{found}")


def render13(project, summary, notes):
    """Experiment 13: one agent, three attempts at the same project, a two-sentence note passed between attempts."""
    runs = _valid(project, summary)
    chains = {}
    for run, (c, score) in runs.items():
        m = __import__("re").fullmatch(r"I(\d)([ab])([cjdxy])", str(c.get("tag") or ""))
        if m:
            chains.setdefault((m[3], m[2]), {})[int(m[1])] = (score, run, c.get("note") or "", len(c["features"]))
    if not chains:
        return ""
    names = {"c": "click", "j": "jinja", "d": "dirty_equals", "x": "dspy 8563", "y": "dspy 8635"}
    rows = []
    for (p, ch), rounds in sorted(chains.items(), key=lambda kv: ("cjdxy".index(kv[0][0]), kv[0][1])):
        n = next(iter(rounds.values()))[3]
        tds = "".join((f"<td><b>{rounds[k][0]}</b> of {n}<small>{E(rounds[k][1])}</small></td>" if k in rounds else "<td>no valid run</td>") for k in (1, 2, 3))
        last = rounds.get(3) or rounds.get(2)
        rows.append(f"<tr><th>{E(names[p])}, chain {ch}</th>{tds}<td><small>{E(last[2]) if last and last[2] else ''}</small></td></tr>")
    found = "<ul>" + "".join(f"<li>{E(n)}</li>" for n in notes) + "</ul>" if notes else '<p class="meta">Findings are being written.</p>'
    return ('<h2 id="x13">Experiment 13: a two-sentence note to yourself</h2>\n'
            "<p>One agent builds a whole project three times in a row. Each attempt starts from a fresh copy of the code with no memory. At the end of an attempt "
            "the agent writes a note of at most two sentences, and the next attempt receives it word for word. Two independent chains per project. The first "
            "attempt has no note.</p>\n"
            '<table><thead><tr><th>Project</th><th>Attempt 1 (no note)</th><th>Attempt 2</th><th>Attempt 3</th><th>The note attempt 3 received</th></tr></thead>'
            f'<tbody>{"".join(rows)}</tbody></table>\n'
            f"<p><b>What we found</b></p>{found}")
