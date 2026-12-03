"""Render declared trials and shared controls without inferring wins."""
import html
import json
import math
import re
from decimal import Decimal

import api_cost


A12_JOBS = ";".join(
    f"{name}:" + ",".join(map(str, range(1, count + 1)))
    for name, count in (("pallets_click-2068", 12), ("pallets_jinja-1621", 10),
                        ("samuelcolvin_dirty_equals-43", 9), ("dspy-8563", 6), ("dspy-8635", 6))
)


def _declared_43(cell, premium_team=False):
    """A tagged export with different work or allowances is not a declared comparison cell."""
    solo = cell.get("arm") == "solo"
    if premium_team and solo:
        return False
    expected = {"task": "multi", "features": list(range(1, 44)), "jobs": A12_JOBS,
                "arm": "solo" if solo else "no-comm", "agents": 1 if solo else 5,
                "model": "gpt-5.5-2026-04-23" if solo or premium_team else "gpt-5.4-mini-2026-03-17",
                "actions": 1000 if solo else 200, "output_tokens": 65536, "deadline": 300,
                "duration": 3600, "api": "responses", "effort": "medium", "cpus": 1,
                "memory_mib": 8192, "seed": 20261111}
    return all(cell.get(key) == value for key, value in expected.items())


def _object(path):
    try:
        value = json.loads(path.read_text())
    except (OSError, UnicodeError, ValueError):
        return {}
    return value if isinstance(value, dict) else {}


def _seconds(run):
    events = run / "export/tree/var/lib/openswarm" / run.name / "public/world/events.jsonl"
    closes = []
    try:
        with events.open() as stream:
            for line in stream:
                event = json.loads(line)
                if not isinstance(event, dict):
                    return None
                data = event.get("data")
                if event.get("kind") == "task.post" and isinstance(data, dict) and data.get("type") == "close":
                    closes.append(data.get("gameSeconds"))
    except (OSError, UnicodeError, ValueError):
        return None
    if len(closes) != 1:
        return None
    value = closes[0]
    return value if type(value) in (int, float) and math.isfinite(value) and value >= 0 else None


def _row(run, cell, summary, repeat):
    esc = html.escape
    record = _object(run / "run.json")
    results = record.get("results") or {}
    results = results if isinstance(results, dict) else {}
    accepted = (record.get("state") == "completed" and results.get("accepted") is True
                and results.get("replay_match") is True)
    tag = str(cell.get("tag", ""))
    declared = (_declared_43(cell, premium_team=tag.startswith("a13r"))
                if tag.startswith(("a12r", "a13r")) else True)
    features = cell.get("features")
    total = len(features) if isinstance(features, list) else 0
    try:
        grade = summary(run.name)
    except (OSError, UnicodeError, ValueError, KeyError, TypeError, AttributeError):
        grade = {}
    score = grade.get("features_passed") if isinstance(grade, dict) else None
    passed = grade.get("passed") if isinstance(grade, dict) else None
    valid = (declared and accepted and isinstance(grade, dict) and grade.get("graded") is True
             and not grade.get("grading_errors") and not grade.get("errors") and grade.get("error") is None
             and total > 0 and isinstance(passed, list) and len(passed) == total
             and all(type(value) is bool for value in passed)
             and type(score) is int and score == sum(passed))
    if valid and not cell.get("jobs"):
        # The legacy single-project summary coerces flags and may accept partial
        # receipts. Verify the integrator's exact requested features as well.
        receipt = _object(run / "grade/receipt.json")
        result = receipt.get("result")
        result = result if isinstance(result, dict) else {}
        rows = result.get("features")
        rows = rows if isinstance(rows, dict) else {}
        valid = (receipt.get("passed") is True and not receipt.get("errors")
                 and result.get("error") is None
                 and all(isinstance(rows.get(str(feature)), dict)
                         and type(rows[str(feature)].get("passed")) is bool for feature in features)
                 and sum(rows[str(feature)]["passed"] for feature in features) == score)
    outcome = ("Cell differs from declared comparison" if not declared else
               f"<b>{score}</b> / {total}" if valid else
               "Grading pending or incomplete" if accepted else "Execution unavailable or not accepted")
    seconds = _seconds(run) if accepted else None
    elapsed = f"{seconds / 60:.2f} min" if seconds is not None else "—"
    counters = [results.get(key) for key in ("input_tokens", "output_tokens")]
    tokens = "Tokens unavailable"
    if accepted and all(type(value) is int and value >= 0 for value in counters):
        total_tokens = sum(counters)
        tokens = (f"{total_tokens:,} raw tokens" if total_tokens < 10_000 else
                  f"{total_tokens / 1e6:.2f} M raw tokens")
    try:
        amount = Decimal(api_cost.estimate_run(run)["estimated_api_usd"])
        cost = "&lt;$0.0001" if 0 < amount < Decimal("0.0001") else f"${amount:.4f}"
    except (OSError, UnicodeError, api_cost.CostEvidenceError):
        cost = "Unavailable"
    if cell.get("arm") == "solo":
        who = "One agent"
    elif cell.get("integrator"):
        who = f"Team of {cell.get('agents', total + 1)} with integrator"
    else:
        who = f"Team of {cell.get('agents', len(str(cell.get('jobs', '')).split(';')))}"
    model = str(cell.get("model", "Model unavailable"))
    effort = str(cell.get("effort", "effort unspecified"))
    deadline = cell.get("deadline", 0)
    allowance = f"{deadline} s coding allowance" if deadline else "No coding deadline"
    output_tokens = cell.get("output_tokens", 16384)
    output_limit = (f"{output_tokens:,} tokens per response" if type(output_tokens) is int and output_tokens > 0
                    else "Output ceiling unavailable")
    return (f'<tr><th>{esc(repeat)}<small>{esc(str(cell["tag"]))} · {esc(run.name)}</small></th>'
            f'<td>{esc(who)}<small>{esc(model)} · {esc(effort)} effort</small>'
            f'<small>{esc(allowance)}</small><small>{esc(output_limit)}</small></td><td>{outcome}</td>'
            f'<td>{elapsed}<small>{tokens}</small></td><td>{cost}</td></tr>')


def _table(records, summary, reused_controls=False):
    rows = []
    def order(row):
        run, cell, number = row
        solo_first = cell["tag"] == "a12r2" and not reused_controls
        return number, (cell.get("arm") == "solo") != solo_first, run.name

    for run, cell, number in sorted(records, key=order):
        label = (f"Pair {number}" if cell["tag"].startswith(("a12r", "a13r")) else
                 f"Pilot {number}" if cell["tag"].startswith(("a9p", "a11p", "a11o"))
                 else f"Repeat {number}")
        if reused_controls and cell["tag"].startswith("a12r"):
            label += " · reused solo control"
        rows.append(_row(run, cell, summary, label))
    return ('<table><thead><tr><th>Repeat / run</th><th>Model / setup</th>'
            '<th>Hidden tests</th><th>Game time / tokens</th><th>API estimate</th></tr></thead>'
            '<tbody>' + "".join(rows) + '</tbody></table>')


def render(project, summary):
    """Return sections 9–13 for declared tag families, retaining every exported run."""
    groups = {key: [] for key in ("a9p", "a9m", "a9h", "a10m", "a10o", "a11p", "a11o", "a12r", "a13r")}
    for path in (project / "runs").glob("*/cell.json"):
        cell = _object(path)
        match = re.fullmatch(r"(a9[pmh]|a10[mo]|a11[po]|a1[23]r)([1-9][0-9]*)", str(cell.get("tag", "")))
        if match and (match[1] not in {"a12r", "a13r"} or int(match[2]) <= 3):
            groups[match[1]].append((path.parent, cell, int(match[2])))
    sections = []
    if any(groups[key] for key in ("a9p", "a9m", "a9h")):
        section = ['<h2 id="experiment-9">Experiment 9: cheaper workers</h2>',
                   '<p>Click 2068, Jinja 1621 and dirty_equals 43, features 1–8 in each. '
                   'Medium-effort teams assign one project to each of three workers; the medium-effort solo '
                   'receives all three projects. The team allowance is 400 actions per worker; the solo '
                   'allowance is 1200. These are exploratory trials, not a confirmed advantage.</p>']
        for key, heading, note in (
            ("a9p", "Initial pilot", "The initial pilot is separate from the repeated screen and has no paired control here."),
            ("a9m", "Medium-effort team and solo screen", "Matching repeat labels identify the declared cells; no result is selected or combined automatically."),
            ("a9h", "High-effort solo control", "This control changes the solo's reasoning effort. No high-effort team is declared in this block."),
        ):
            if groups[key]:
                section.extend([f"<h3>{heading}</h3><p class=\"meta\">{note}</p>", _table(groups[key], summary)])
        sections.append("\n".join(section))
    if groups["a10m"] or groups["a10o"]:
        section = ['<h2 id="experiment-10">Experiment 10: cheaper teams on larger work</h2>'
                        '<p>Thirteen independent projects, 82 features, and one worker per project. Each worker '
                        'has 100 actions and a 600-second coding allowance. The two-hour world limit is separate '
                        'from that allowance; game time also includes in-game preparation and submission.</p>'
                        '<p class="meta">The premium-model team and solo rows with the same 600-second coding '
                        'allowance are in <a href="#experiment-7">experiment 7</a>. They are reference controls, not an automatically '
                        'paired success claim. Accepted experiment-7 solos hit workspace exhaustion during coding, '
                        'so comparisons with them are resource-confounded. The team has 13 times the aggregate '
                        'agent CPU and memory of a solo.</p>']
        for key, heading in (("a10m", "Original output ceiling"), ("a10o", "Raised output ceiling")):
            if groups[key]:
                section.extend([f"<h3>{heading}</h3>", _table(groups[key], summary)])
        sections.append("\n".join(section))
    if groups["a11p"] or groups["a11o"]:
        section = ['<h2 id="experiment-11">Experiment 11: cheaper integrator pilot</h2>'
                        '<p>Jinja 1621, features 1–8: eight builders and one integrator. The integrator\'s '
                        'combined product is graded. Each participant has a 150-action allowance.</p>'
                        '<p class="meta">This is an unmatched exploratory pilot. There is no matched standalone '
                        'mini-model Jinja solo in this block, so this section does not establish a team advantage.</p>']
        for key, heading in (("a11p", "Original pilot output ceiling"), ("a11o", "Raised pilot output ceiling")):
            if groups[key]:
                section.extend([f"<h3>{heading}</h3>", _table(groups[key], summary)])
        sections.append("\n".join(section))
    if groups["a12r"]:
        sections.append('<h2 id="experiment-12">Experiment 12: five projects with a coding allowance</h2>'
                        '<p>All 43 features from Click 2068 (12), Jinja 1621 (10), dirty_equals 43 (9), '
                        'DSPy 8563 (6) and DSPy 8635 (6). The full feature sets were declared before execution. '
                        'Go and LlamaIndex were excluded because of observed workspace and import-environment '
                        'problems, not hidden-test scores.</p>'
                        '<p>Each pair compares five GPT-5.4-mini workers, one whole project each without '
                        'messages, with one GPT-5.5 worker doing all five projects. Both use medium reasoning, '
                        'a 65,536-token per-response ceiling and a 300-second coding allowance per participant. '
                        'The tool allowance is 200 per team worker and 1,000 for the solo, totaling 1,000 in '
                        'either arm. Every guest has 1 vCPU and 8 GiB RAM; the team has five times the aggregate '
                        'agent CPU and memory, with five separate coding allowances. This compares model '
                        'choice plus work allocation, not organization alone or equal total compute.</p>'
                        '<p class="meta">Pairs run sequentially on the same warm host: team then solo in '
                        'pairs 1 and 3, solo then team in pair 2. All exported attempts remain separate. The '
                        'predeclared substantial-result threshold is a higher team score in all three pairs '
                        'and a mean gain of at least 8 of 43 features (18.6 percentage points). Assessing that '
                        'threshold requires all six valid scores and resource audits; partial results do not '
                        'establish it.</p>' + _table(groups["a12r"], summary)
                        + '<p class="meta">The coding clock starts after repository preparation. In-flight '
                        'calls and submission can extend game time beyond five minutes; the 3,600-second world '
                        'limit is a separate ceiling. The output ceiling includes reasoning and is not an '
                        'invoice budget. Resource, transport and output-cap failures remain failed attempts, '
                        'not zero-feature scores. Costs below cover only each shown run; failed retries and '
                        'hosting must also be counted before a campaign spending claim.</p>')
    if groups["a13r"]:
        controls = [row for row in groups["a12r"] if row[1].get("arm") == "solo"]
        missing = []
        for number in (1, 2, 3):
            for records, label in ((groups["a13r"], f"a13r{number} premium team"),
                                   (controls, f"a12r{number} reused solo control")):
                if not any(row[2] == number for row in records):
                    missing.append(label)
        pending = ('<p class="meta">Awaiting exports: ' + "; ".join(missing) + ".</p>" if missing else "")
        sections.append('<h2 id="experiment-13">Experiment 13: premium teams and shared solo controls</h2>'
                        '<p>Three GPT-5.5 teams, each with five independent whole-project workers, use all '
                        '43 features from Click 2068 (12), Jinja 1621 (10), dirty_equals 43 (9), DSPy 8563 '
                        '(6) and DSPy 8635 (6). Their controls are the premium solo observations '
                        '<b>a12r1–a12r3</b> from experiment 12. These are reused observations, not new '
                        'independent controls; the mini-team rows are not included in this comparison.</p>'
                        '<p>Both arms use the same pinned GPT-5.5 model, medium reasoning, Responses, a '
                        '65,536-token output ceiling and a 300-second coding allowance per participant. '
                        'Each team worker has 200 tool actions and the solo has 1,000, giving 1,000 total '
                        'in either arm. Guests have 1 vCPU and 8 GiB RAM each. The team has five times the '
                        'aggregate agent CPU and memory and five coding allowances. This tests allocation '
                        'within one model with more parallel resources; API spending may be higher.</p>'
                        '<p class="meta">Teams use new g32 hosts from a prebuilt image; the reused controls '
                        'ran on warm hosts. Host history and startup differ, so this is not an isolated '
                        'end-to-end speed comparison. The kit source, configuration and agent limits remain '
                        'the same, but the new and warm hosts use different artifact builds. '
                        'The predeclared target is a higher team score in all three pairs and a mean gain '
                        'of at least 8 of 43 features (18.6 percentage points). All six complete scores and '
                        'resource audits are required; partial grading and selected feature subsets do not '
                        'establish that target.</p>' + pending
                        + _table(groups["a13r"] + controls, summary, reused_controls=True)
                        + '<p class="meta">Every exported attempt remains separate. Reused solo run IDs '
                        'and API estimates also appear in experiment 12; count those runs and costs only '
                        'once in combined totals. Failed or stopped attempts are not zero-feature scores, '
                        'and unavailable cost evidence is not free. Failed retries and hosting remain part '
                        'of campaign spending. The output ceiling includes reasoning, not a dollar budget. '
                        'The coding allowance starts after repository preparation; in-flight calls and '
                        'submission may extend game time beyond five minutes.</p>')
    if not sections:
        return ""
    if any(groups[key] for key in ("a10m", "a10o", "a11p", "a11o")):
        sections.append('<p class="meta">Original trials use a 16,384-token output ceiling; the separately tagged '
                        'raised-ceiling trials were declared with 65,536. Each row shows its recorded setting, '
                        'using the original 16,384 default when older metadata omits it. Repeat numbers restart '
                        'within each group; the groups are not combined. This is a per-response output ceiling, '
                        'including reasoning tokens, not an invoice or campaign spending budget.</p>')
    links = ", ".join(f'<a href="{html.escape(url, quote=True)}">{html.escape(url.rsplit("/", 1)[-1])} pricing</a>'
                      for url in api_cost.SOURCES)
    sections.append('<p class="meta">Every exported run with the declared tags is shown, including repeated attempts. '
                    'A score requires completed, accepted execution, matching replay and valid complete grading. '
                    'Time comes from the recorded game-close event and excludes host provisioning and boot; it is not '
                    'a strict coding-deadline measurement. Token counts are raw input plus output.</p>'
                    '<p class="meta">API estimates price recorded uncached input, cached input and output for that '
                    'run only. They exclude hosting, invoice adjustments, and failed or retried attempts not shown. '
                    'Incomplete cost evidence is unavailable, never assumed free. No complete campaign cost or '
                    'equal-dollar budget is established here. Standard pricing checked '
                    + html.escape(api_cost.PRICING_DATE) + ': ' + links + '.</p>')
    return "\n".join(sections)
