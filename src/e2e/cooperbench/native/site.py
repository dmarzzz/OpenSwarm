#!/usr/bin/env python3
"""Render the team experiments as one phone-friendly page from the run records.

Usage: site.py [--state TEXT]   -> ~/osw-projects/cb/site/public/index.html
Reads ~/osw-projects/cb/runs/*/cell.json, the graded summaries and each run's world events.
The words about each experiment (what changed, what was found) live in EXPERIMENTS below."""
from __future__ import annotations

import argparse
import html
import json
import re
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import cb  # noqa: E402
import cheap_results  # noqa: E402
import multi_results  # noqa: E402
import scale_results  # noqa: E402
import coop_results  # noqa: E402

OUT = cb.P / "site/public/index.html"
TASKS = [("pallets_click-2068", "click"), ("pallets_jinja-1621", "jinja"), ("samuelcolvin_dirty_equals-43", "dirty_equals")]
SIZES = [4, 8]
E = html.escape

# One entry per experiment, oldest first. `key` is the cell's prompt name ("" for the original instructions).
# `found` is written by hand after reading the runs; empty while the experiment is running.
EXPERIMENTS = [
    {"key": "", "name": "Original instructions", "short": "Team, original instructions",
     "changed": "The starting point. Each agent is told to announce the file and line numbers it will change, and to send a final status message.",
     "found": ["Agents announced their plans and then worked alone. Nobody replied to anybody.",
               "With 8 agents, 11 of the 24 pieces of work clashed and were thrown out."]},
    {"key": "talk0", "name": "Experiment 1: tell them it matters", "short": "Team, told to coordinate",
     "changed": "One thing: the instructions. Agents are told their work only counts if everyone's work combines, and to talk and agree first. They are not told how.",
     "found": []},
    {"key": "share0", "name": "Experiment 2: let them try the combination", "short": "Team, can test the combination",
     "changed": "One thing on top of experiment 1: a new tool. Any agent can run the combining step on everyone's current work, see whose work clashed, and run tests on the combined code. Before this, agents could not see each other's code at all.",
     "found": []},
    {"key": "int0", "name": "Experiment 3: an agent does the combining", "short": "Team plus an integrator",
     "changed": "One thing on top of experiment 2: who combines the work. An extra agent with no feature of its own collects everyone's work and assembles the final product by hand, fixing clashes as it goes. Until now a simple script did the combining and threw out anything that clashed.",
     "found": []},
]
FOUND_FILE = HERE / "findings.json"  # {"talk0": ["...", "..."], ...} overrides `found` without editing code


def rows():
    out = {}
    for c in sorted((cb.P / "runs").glob("*/cell.json")):
        cell = json.loads(c.read_text())
        key = (cell["task"], tuple(cell["features"]), cell["arm"], cell.get("prompt", ""), int(cell.get("deadline", 0)))
        out[key] = (c.parent.name, cell, cb.summary(c.parent.name))
    return out


def transcript(run: str):
    """Messages, combination checks and hand-ins in order: (seconds, agent, kind, text)."""
    events = cb.P / "runs" / run / "export/tree/var/lib/openswarm" / run / "public/world/events.jsonl"
    seen, out = set(), []
    if not events.exists():
        return out
    for line in events.read_text().splitlines():
        e = json.loads(line)
        d = e.get("data") or {}
        if e["kind"] == "task.post" and d.get("type") == "msg":
            if (e["actor"], d["text"]) not in seen:
                seen.add((e["actor"], d["text"]))
                out.append((e["t"] / 1000, e["actor"], "msg", d["text"]))
        elif e["kind"] == "task.shared" and d.get("index") == 0:
            out.append((e["t"] / 1000, e["actor"], "check", ""))
        elif e["kind"] == "task.patch.submit":
            out.append((e["t"] / 1000, e["actor"], "submit", ""))
    return out


def effort(run: str):
    """(minutes of game time until the last agent finished, million tokens read and written), or None."""
    events = cb.P / "runs" / run / "export/tree/var/lib/openswarm" / run / "public/world/events.jsonl"
    secs = None
    if events.exists():
        for line in events.read_text().splitlines():
            if '"close"' in line:
                d = json.loads(line).get("data") or {}
                secs = d.get("gameSeconds", secs)
    tokens = None
    for log in (cb.P / "logs").glob("*.log"):
        m = re.search(r'\{"run_id": "%s".*?"input_tokens": (\d+), "output_tokens": (\d+)' % re.escape(run), log.read_text())
        if m:
            tokens = (int(m[1]) + int(m[2])) / 1e6
    return (secs / 60 if secs else None, tokens)


def effort_row(label, runs):
    got = [effort(r) for r in runs]
    if not got or any(m is None or t is None for m, t in got):
        return ""
    return (f"<tr><th>{E(label)}</th><td><b>{sum(m for m, _ in got) / len(got):.1f}</b> min</td>"
            f"<td><b>{sum(t for _, t in got) / len(got):.1f}</b> M</td></tr>")


def score(got):
    if not got:
        return None
    s = got[2]
    return s if s.get("graded") or s.get("passed") else None


def cell_html(got, n, solo=False):
    s = score(got)
    if got and not s:
        return '<td class="wait">grading</td>'
    if not s:
        return '<td class="wait">waiting</td>'
    dropped = len(s.get("dropped") or [])
    note = "" if solo else (f"<small>{dropped} thrown out</small>" if dropped else "<small>all combined</small>")
    if got[1].get("integrator"):
        note = "<small>assembled by the integrator</small>"
    return f'<td><b>{s["features_passed"]}</b> of {n}{note}</td>'


def talk_html(run):
    t = transcript(run)
    msgs = sum(1 for x in t if x[2] == "msg")
    checks = sum(1 for x in t if x[2] == "check")
    last = max((x[0] for x in t), default=0)
    body = []
    for sec, agent, kind, text in t:
        who = E(agent.replace("agent-", "Agent "))
        if kind == "submit":
            body.append(f'<p class="sub"><span>{sec:.0f}s</span> {who} hands in its work</p>')
        elif kind == "check":
            body.append(f'<p class="chk"><span>{sec:.0f}s</span> {who} tries the combination</p>')
        else:
            body.append(f'<p><span>{sec:.0f}s</span> <b>{who}</b> {E(text)}</p>')
    extra = f", {checks} combination checks" if checks else ""
    return (f'<p class="meta">{msgs} messages{extra}, finished in {last / 60:.1f} minutes. Run {E(run)}.</p>'
            f'<div class="talk">{"".join(body)}</div>')


X4_SETS = [("pallets_jinja-1621", "jinja", (1, 2, 3, 4), (1, 5, 6, 9)), ("dspy-8563", "dspy A", (1, 2, 3), (4, 5, 6)),
           ("dspy-8635", "dspy B", (1, 2, 5), (1, 3, 4)), ("llama_index-17244", "llama_index", (1, 4, 7), (1, 2, 3))]
X4_EIGHT = [("pallets_click-2068", "click", 140), ("pallets_jinja-1621", "jinja", 135), ("samuelcolvin_dirty_equals-43", "dirty_equals", 120)]


def x4_html(R, notes):
    """Experiment 4: clash-free against overlapping feature sets, with and without a deadline; team against one agent."""
    def pick(task, feats, arm, timed):
        hits = [v for k, v in R.items() if k[0] == task and k[1] == tuple(feats) and k[2] == arm
                and k[3] == ("talk0" if arm == "comm" else "") and bool(k[4]) == timed]
        return hits[0] if hits else None

    def pair(task, feats, timed):
        out = []
        for arm in ("comm", "solo"):
            got = pick(task, feats, arm, timed)
            s = score(got)
            out.append((s["features_passed"] if s else None, bool(got), got[1].get("deadline") if got else None))
        return out

    def td(v, n):
        if v[0] is None:
            return '<td class="wait">%s</td>' % ("grading" if v[1] else "waiting")
        return f"<td><b>{v[0]}</b> of {n}</td>"

    started = any(pick(t, f, a, d) for t, _, c, o in X4_SETS for f in (c, o) for a in ("comm", "solo") for d in (False, True) if (t, f) != ("pallets_jinja-1621", (1, 2, 3, 4)) or d)
    grid, tables = {}, []
    for timed, title in ((False, "No deadline"), (True, "With a deadline of half the single agent's time")):
        body = []
        for kind, idx in (("separate", 2), ("overlapping", 3)):
            tot = [[0, 0], [0, 0]]
            for row in X4_SETS:
                task, short, feats = row[0], row[1], row[idx]
                team, one = pair(task, feats, timed)
                for i, v in enumerate((team, one)):
                    if v[0] is not None:
                        tot[i][0] += v[0]
                        tot[i][1] += len(feats)
                dl = f", {team[2] or one[2]}s" if timed and (team[2] or one[2]) else ""
                body.append(f"<tr><th>{short}<small>{len(feats)} {kind} features{dl}</small></th>{td(team, len(feats))}{td(one, len(feats))}</tr>")
            grid[(timed, kind)] = tot
        tables.append(f"<p><b>{title}</b></p><table><thead><tr><th>Project</th><th>Team</th><th>One agent</th></tr></thead><tbody>{''.join(body)}</tbody></table>")

    def cell(t):
        return f"<td>team <b>{t[0][0]}</b> of {t[0][1]}<small>one agent {t[1][0]} of {t[1][1]}</small></td>" if t[0][1] or t[1][1] else '<td class="wait">waiting</td>'
    summary = ("<table><thead><tr><th>Features</th><th>No deadline</th><th>Deadline</th></tr></thead><tbody>"
               + "".join(f"<tr><th>{k.capitalize()}</th>{cell(grid[(False, k)])}{cell(grid[(True, k)])}</tr>" for k in ("separate", "overlapping"))
               + "</tbody></table>")
    eight = []
    for task, short, d in X4_EIGHT:
        f = tuple(range(1, 9))
        team, one = pair(task, f, True)
        base_t, base_o = pair(task, f, False)
        eight.append(f"<tr><th>{short}<small>8 overlapping features, {d}s</small></th>{td(team, 8)}{td(one, 8)}</tr>")
    out = '<h2>Experiment 4: change the work, not the team</h2>'
    out += ("<p><b>What changed.</b> Two things about the work, tried separately and together. First, features chosen so that no two "
            "touch the same lines (separate), against features that do (overlapping). Second, a deadline: each agent gets half the time "
            "one agent needed to do the whole list alone, and whatever it has at that moment is handed in. The team uses the "
            "experiment 1 instructions. Four projects, 3 or 4 features each.</p>")
    if notes:
        out += "<p><b>What we found.</b></p><ul>" + "".join(f"<li>{E(n)}</li>" for n in notes) + "</ul>"
    elif started:
        out += '<p class="wait">Running. Findings will be written here when the tests finish.</p>'
    else:
        out += '<p class="wait">Not started yet.</p>'
    out += '<p class="meta">Features working, added up over the four projects.</p>' + summary
    out += "".join(tables)
    out += ('<p><b>The 8-feature tests with a deadline</b></p><p class="meta">The same overlapping 8 features as experiments 1 to 3, '
            'with half the single agent\'s time.</p><table><thead><tr><th>Project</th><th>Team</th><th>One agent</th></tr></thead><tbody>'
            + "".join(eight) + "</tbody></table>")
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--state", default="", help="one line shown at the top")
    args = ap.parse_args()
    R = rows()
    found = json.loads(FOUND_FILE.read_text()) if FOUND_FILE.exists() else {}
    state_file = cb.P / "site/state.txt"
    state = args.state or (state_file.read_text().strip() if state_file.exists() else "")
    summary, sections = [], []
    solo_tot = {n: [0, 0] for n in SIZES}
    for task, _ in TASKS:
        for n in SIZES:
            s = score(R.get((task, tuple(range(1, n + 1)), "solo", "", 0)))
            if s:
                solo_tot[n][0] += s["features_passed"]
                solo_tot[n][1] += n
    summary.append("<tr><th>One agent alone</th>" + "".join(f"<td><b>{a}</b> of {b}</td>" for a, b in (solo_tot[n] for n in SIZES)) + "</tr>")
    big = SIZES[-1]
    costs = [effort_row("One agent alone", [R[k][0] for k in R if k[2] == "solo" and not k[4] and k[1] == tuple(range(1, big + 1)) and k[0] in dict(TASKS)])]
    for x in EXPERIMENTS:
        runs = [R[k][0] for k in R if k[2] == "comm" and k[3] == x["key"] and not k[4] and k[1] == tuple(range(1, big + 1)) and k[0] in dict(TASKS)]
        if len(runs) == len(TASKS) and all(score(R[k]) for k in R if R[k][0] in runs):
            costs.append(effort_row(x["short"], runs))
    for x in EXPERIMENTS:
        key, tot, table, talks, started = x["key"], {n: [0, 0, 0] for n in SIZES}, [], [], False
        for task, short in TASKS:
            for n in SIZES:
                got = R.get((task, tuple(range(1, n + 1)), "comm", key, 0))
                started = started or bool(got)
                if score(got):
                    tot[n][0] += score(got)["features_passed"]
                    tot[n][1] += n
                    tot[n][2] += 1
                table.append(f'<tr><th>{short}<small>{n} agents</small></th>{cell_html(got, n)}</tr>')
                if got and (cb.P / "runs" / got[0] / "export").exists():
                    talks.append(f'<details><summary>{short}, {n} agents</summary>{talk_html(got[0])}</details>')

        def total(n):
            a, b, k = tot[n]
            return f"<td><b>{a}</b> of {b}</td>" if k == len(TASKS) else (f'<td class="wait">{a} of {b} so far</td>' if k else '<td class="wait">waiting</td>')
        summary.append(f'<tr><th>{E(x["short"])}</th>{total(SIZES[0])}{total(SIZES[1])}</tr>')
        notes = found.get(key) or x["found"]
        body = f'<h2>{E(x["name"])}</h2><p><b>What changed.</b> {E(x["changed"])}</p>'
        if notes:
            body += "<p><b>What we found.</b></p><ul>" + "".join(f"<li>{E(n)}</li>" for n in notes) + "</ul>"
        elif started:
            body += '<p class="wait">Running. Findings will be written here when the tests finish.</p>'
        else:
            body += '<p class="wait">Not started yet.</p>'
        prompt = HERE / "prompts" / f"{key}.txt"
        if key and prompt.exists():
            body += f'<details><summary>The exact words added to the agents\' instructions</summary><blockquote>{E(prompt.read_text().strip())}</blockquote></details>'
        body += ('<table><thead><tr><th>Project</th><th>Features working</th></tr></thead><tbody>' + "".join(table) + "</tbody></table>")
        if talks:
            body += '<p class="meta" style="margin-top:14px">What the agents said to each other. Tap to open.</p>' + "".join(talks)
        sections.append(body)
    bottom = ""
    if found.get("_summary"):
        bottom = '<h2 style="border-top:0;margin-top:24px;padding-top:0">The short version</h2><ul>' + "".join(f"<li>{E(n)}</li>" for n in found["_summary"]) + "</ul>"
    x4 = x4_html(R, found.get("x4") or [])
    x5 = scale_results.render(
        cb.P, cb.summary, r"r[0-9]+", "Experiment 5: separate jobs in separate projects", "experiment-5",
        "<p>Eight jobs, each in a different software project, two features per job (16 features). Nothing overlaps. "
        "The team is eight agents, one per project, with no messages. The single agent gets all eight projects. "
        "Run three times each, with no deadline and with a 5 minute deadline.</p>",
        found.get("x5") or [], "Team of 8")
    x6n = ('<p><b>A closer look at why features failed</b></p><ul>' + "".join(f"<li>{E(n)}</li>" for n in found["x6_note"]) + "</ul>") if found.get("x6_note") else ""
    x9 = scale_results.render(
        cb.P, cb.summary, r"L[0-9]+", "Experiment 9: how much can one agent hold?", "experiment-9",
        "<p>Eight projects with every feature, 58 features in all, no deadline. The team is eight agents, one per project, "
        "with no messages. The single agent gets all eight projects. Both had far more action allowance than they used.</p>",
        found.get("x9") or [], "Team of 8")
    x10 = scale_results.render(
        cb.P, cb.summary, r"T[0-9]+", "Experiment 10: does telling the agent to be thorough fix it?", "experiment-10",
        "<p>One thing changed from experiment 9: every agent is told that each feature is tested separately, that there is no "
        "time limit, and to check each feature before handing in.</p>",
        found.get("x10") or [], "Team of 8")
    x11 = coop_results.render(cb.P, cb.summary, found.get("x11") or [])
    x12 = coop_results.render12(cb.P, cb.summary, found.get("x12") or [])
    x13 = coop_results.render13(cb.P, cb.summary, found.get("x13") or [])
    x7 = scale_results.render(
        cb.P, cb.summary, r"s[0-9]+", "Experiment 7: the same, with five times the work", "experiment-7",
        "<p>All 13 projects with every feature, 82 features. The team is 13 agents, one per project, with no messages. "
        "The single agent gets all 13 projects. Compared with experiment 5, workload, team size, action allowances, "
        "world duration and the deadline treatment changed. Within this experiment, the deadline cells use a "
        "600-second coding allowance; game time also includes preparation and submission.</p>",
        found.get("x7") or [], "Team of 13")
    stamp = time.strftime("%b %-d, %-I:%M %p %Z")
    page = f"""<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex, nofollow">
<title>Team experiments</title>
<style>
:root {{ --bg:#f7f6f2; --ink:#1b1b19; --mute:#6b6a64; --line:#dcdad2; --card:#fff; --acc:#0b6e4f; --wait:#9a6a00; }}
@media (prefers-color-scheme: dark) {{ :root {{ --bg:#141412; --ink:#ecebe6; --mute:#9c9a92; --line:#33322e; --card:#1d1d1a; --acc:#5fd0a5; --wait:#e0b050; }} }}
* {{ box-sizing:border-box }}
body {{ margin:0; background:var(--bg); color:var(--ink); font:17px/1.5 -apple-system, system-ui, "Segoe UI", sans-serif; }}
main {{ max-width:680px; margin:0 auto; padding:24px 16px 64px; }}
h1 {{ font-size:26px; line-height:1.2; margin:0 0 6px; }}
h2 {{ font-size:20px; margin:44px 0 10px; padding-top:20px; border-top:1px solid var(--line); }}
p {{ margin:0 0 12px; }}
.state {{ background:var(--card); border:1px solid var(--line); border-left:4px solid var(--acc); border-radius:8px; padding:12px 14px; margin:16px 0; }}
.state small, .meta {{ color:var(--mute); font-size:14px; display:block; }}
table {{ width:100%; border-collapse:collapse; background:var(--card); border:1px solid var(--line); border-radius:8px; overflow:hidden; font-variant-numeric:tabular-nums; margin:0 0 8px; }}
th, td {{ padding:10px 10px; border-bottom:1px solid var(--line); text-align:left; vertical-align:top; font-size:15px; }}
thead th {{ font-size:12px; text-transform:uppercase; letter-spacing:.04em; color:var(--mute); font-weight:600; }}
tr:last-child td, tr:last-child th {{ border-bottom:0; }}
tbody th {{ font-weight:600; }}
td b {{ font-size:19px; }}
small {{ display:block; color:var(--mute); font-size:12px; font-weight:400; }}
.wait {{ color:var(--wait); }}
blockquote {{ margin:0 14px 12px; padding:10px 0; white-space:pre-wrap; font-size:14px; }}
details {{ background:var(--card); border:1px solid var(--line); border-radius:8px; margin:0 0 8px; }}
summary {{ padding:12px 14px; cursor:pointer; font-weight:600; font-size:15px; }}
details > .meta {{ padding:0 14px; }}
.talk {{ padding:0 14px 8px; }}
.talk p {{ font-size:14px; border-top:1px solid var(--line); padding-top:8px; margin-bottom:8px; overflow-wrap:anywhere; }}
.talk span {{ color:var(--mute); font-size:12px; margin-right:4px; }}
.talk .sub {{ color:var(--acc); }}
.talk .chk {{ color:var(--wait); }}
ul {{ padding-left:20px; margin:0 0 12px; }}
li {{ margin-bottom:6px; }}
</style></head><body><main>
<h1>Can a team of agents beat one agent?</h1>
<p class="meta">Updated {stamp}</p>
<div class="state"><b>{E(state or "Experiments in progress.")}</b><small>This page is updated as results are verified. Reload to see new results.</small></div>

<p>Teams of AI agents build software, then hidden tests check the result. Early experiments divide one project's features among workers; later experiments assign whole projects. Each section records the setup and what changed.</p>

{bottom}
<h2 style="border-top:0;margin-top:24px;padding-top:0">Scoreboard</h2>
<p class="meta">Features that pass their tests after everyone's work is combined, added up over three projects.</p>
<table>
<thead><tr><th>Setup</th><th>4 features</th><th>8 features</th></tr></thead>
<tbody>{"".join(summary)}</tbody>
</table>
<p class="meta">A team has one agent per feature. One run per project, so small differences mean little.</p>

<h2>Time and cost</h2>
<p class="meta">For the 8-feature tests, averaged over the three projects: minutes until the last agent finished, and millions of tokens the model read and wrote.</p>
<table>
<thead><tr><th>Setup</th><th>Time</th><th>Tokens</th></tr></thead>
<tbody>{"".join(costs)}</tbody>
</table>
<p>A team is supposed to win on speed, because its members work at the same time. Here it barely does. One agent builds all 8 features in about four and a half minutes, because each feature is only a minute or so of work. The original team finished a minute sooner, with fewer than half the features working. Once teams actually coordinate, they take longer than the single agent and use nearly twice the tokens. These tasks are too small for a team to have much to gain.</p>

{"".join(sections)}

{x4}

{x5}

{multi_results.render(cb.P, cb.summary)}
{x6n}

{x7}

{x9}

{x10}

{x11}

{x12}

{x13}

{cheap_results.render(cb.P, cb.summary)}

<h2>How the original tests are run</h2>
<ul>
<li>Three coding projects from the CooperBench benchmark: click 2068, jinja 1621, dirty_equals 43.</li>
<li>4 or 8 agents, one feature each, each in its own private copy of the project. They can message each other.</li>
<li>Model: gpt-5.5, medium effort. Each agent runs in its own Firecracker virtual machine on a rented DigitalOcean server.</li>
<li>When all agents finish, their work is combined in agent order. Work that clashes with what is already in is thrown out. The benchmark's hidden tests then run on the result.</li>
<li>"One agent alone" is a single agent given all the features.</li>
</ul>
</main></body></html>
"""
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(page)
    print(OUT)


if __name__ == "__main__":
    main()
