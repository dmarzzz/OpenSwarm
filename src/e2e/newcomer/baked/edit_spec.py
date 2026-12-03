import re, sys
agents, knobs = int(sys.argv[1]), sys.argv[2:]
text = open("openswarm.toml").read()
def section_span(text, section):
    m = re.search(rf"^\[{re.escape(section)}\]\n", text, re.M)
    if not m:
        return None
    end = re.search(r"^\[", text[m.end():], re.M)
    return m.end(), (m.end() + end.start()) if end else len(text)
def set_key(text, section, key, value):
    span = section_span(text, section)
    if span is None:
        return text.rstrip("\n") + f"\n\n[{section}]\n{key} = {value}\n"
    a, b = span
    body, pat = text[a:b], re.compile(rf"^{re.escape(key)}\s*=.*$", re.M)
    body = pat.sub(f"{key} = {value}", body, count=1) if pat.search(body) else f"{key} = {value}\n" + body
    return text[:a] + body + text[b:]
def set_inline(text, section, table, key, value):
    span = section_span(text, section)
    if span is not None:
        a, b = span
        body = text[a:b]
        m = re.search(rf"^{re.escape(table)}\s*=\s*\{{(.*)\}}[ \t]*$", body, re.M)
        if m:
            inner = m.group(1)
            pat = re.compile(rf"(^|,)\s*{re.escape(key)}\s*=\s*[^,]*")
            inner = pat.sub(rf"\g<1> {key} = {value}", inner, count=1) if pat.search(inner) else (inner.strip() + f", {key} = {value}" if inner.strip() else f"{key} = {value}")
            body = body[:m.start()] + f"{table} = {{{inner.strip()}}}" + body[m.end():]
            return text[:a] + body + text[b:]
    return set_key(text, f"{section}.{table}", key, value)
text = set_key(text, "agents", "count", agents)
for knob in knobs:
    path, value = knob.split("=", 1)
    parts = path.split(".")
    text = set_inline(text, parts[0], parts[1], parts[2], value) if len(parts) == 3 else set_key(text, parts[0], parts[1], value)
open("openswarm.toml", "w").write(text)
print(f"agents.count = {agents}; " + "; ".join(knobs))
