"""Local model-protocol fixture for the real guest coding loop; no external calls.

Only the cooperbench-fixture model and CB-PRIVATE fixture prompts are accepted.
Synthetic token usage is deliberately labeled by the model name. This is not
evidence of an LLM implementing a feature.
"""

import argparse
import http.server
import json
import re
import time


def completion(body, scenario="transport"):
    if body.get("model") != "cooperbench-fixture":
        raise ValueError("fixture model required")
    prompt = next((m.get("content") or "" for m in body["messages"] if m["role"] == "user"), "")
    markers = set(re.findall(r"CB-PRIVATE-([12])", prompt))
    if len(markers) != 1:
        raise ValueError("exactly one private fixture marker is required")
    agent = next(iter(markers))
    step = sum(m["role"] == "tool" for m in body["messages"])
    commands = [
        f"printf 'value = {agent}\\n' > fixture_value.py",
        "python3 -c \"compile(open('fixture_value.py').read(), 'fixture_value.py', 'exec')\" && cat fixture_value.py",
    ]
    if scenario == "jinja":
        commands.insert(0, "python3 -m pytest -q --tb=line")
    if scenario == "go":
        commands.insert(0, "go version && go test -count=1 ./...")
    if scenario == "dspy":
        commands.insert(0, "python3 -m pytest -q --tb=line tests/evaluate/test_evaluate.py")
    if scenario == "pillow":
        commands.insert(0, "python3 -m pytest -q --tb=line Tests/test_imageops.py")
    if scenario == "tiktoken":
        commands[0:0] = [
            "rustc --version && cargo --version && python3 -m pytest -q --tb=line tests/test_simple_public.py",
            # A visible synthetic extension attribute proves edited Rust is
            # rebuilt and imported from /work, rather than a read-only wheel.
            "python3 -c 'from pathlib import Path; p=Path(\"src/py.rs\"); "
            "s=p.read_text(); old=\"m.add_class::<CoreBPE>()?;\"; assert s.count(old)==1; "
            "p.write_text(s.replace(old, old + \" m.add(\\\"cb_fixture_rebuilt\\\", 1)?;\"))' && "
            "python3 setup.py build_ext --inplace > /work/tiktoken-rebuild.log 2>&1 && "
            "python3 -c 'import tiktoken._tiktoken as m; assert m.cb_fixture_rebuilt == 1; print(m.__file__)' && "
            "tail -n 4 /work/tiktoken-rebuild.log",
        ]
    if scenario == "llama":
        commands.insert(
            0,
            "python3 -c 'import llama_index.core as c; "
            "assert c.__file__.startswith(\"/work/repo/llama-index-core/\"), c.__file__; "
            "from llama_index.core.utils import get_tokenizer, globals_helper; "
            "assert get_tokenizer()(\"cache probe\"); assert globals_helper.stopwords; print(c.__file__)' && "
            "cd llama-index-core && python3 -m pytest -q --tb=line tests/text_splitter/test_sentence_splitter.py",
        )
    if scenario == "datasets":
        commands.insert(
            0,
            "python3 -c 'import datasets; "
            "assert datasets.__file__.startswith(\"/work/repo/src/\"), datasets.__file__; "
            "print(datasets.__file__)' && "
            "python3 -m pytest -q --tb=line tests/test_logging.py",
        )
    if scenario == "node":
        commands.insert(
            0,
            "node --version && pnpm --version && "
            "pnpm run test --runInBand src/__tests__/useForm/handleSubmit.test.tsx",
        )
    actions = [("bash", {"command": command}) for command in commands]
    if scenario == "coding-comm":
        actions = [
            ("send_message", {"text": f"CB-MESSAGE-{agent}: coding-loop delivery probe"}),
            ("bash", {"command": "sleep 1 && python3 -m pytest -q"}),
            *actions,
        ]
        peer = "2" if agent == "1" else "1"
        received = any(
            m["role"] == "user" and f"CB-MESSAGE-{peer}" in (m.get("content") or "")
            for m in body["messages"][2:]
        )
        if step >= len(actions) and not received:
            if step >= 12:
                raise ValueError("peer message did not reach a model request")
            actions.extend([("bash", {"command": "sleep 1"})] * (step + 1 - len(actions)))
    if step < len(actions):
        name, arguments = actions[step]
        message = {
            "role": "assistant",
            "content": "Local protocol fixture.",
            "tool_calls": [
                {
                    "id": f"fixture-call-{step}",
                    "type": "function",
                    "function": {"name": name, "arguments": json.dumps(arguments)},
                }
            ],
        }
        finish = "tool_calls"
    else:
        message = {"role": "assistant", "content": "Fixture file written and compiled."}
        finish = "stop"
    if scenario == "cutoff" and step == 1:
        message = {"role": "assistant", "content": ""}
        finish = "length"
    return {
        "id": f"fixture-{agent}-{step}",
        "object": "chat.completion",
        "created": int(time.time()),
        "model": "cooperbench-fixture",
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        "usage": {"prompt_tokens": 8, "completion_tokens": 8, "total_tokens": 16},
    }


class Handler(http.server.BaseHTTPRequestHandler):
    scenario = "transport"

    def log_message(self, *_):
        pass

    def do_POST(self):
        code = 200
        try:
            self.connection.settimeout(30)
            size = int(self.headers.get("Content-Length", "0"))
            if self.path != "/v1/chat/completions" or not 0 < size <= 1 << 20:
                raise ValueError("invalid fixture request")
            response = completion(json.loads(self.rfile.read(size)), self.scenario)
        except (ValueError, KeyError, TypeError):
            code, response = 400, {"error": "invalid fixture request"}
        data = json.dumps(response).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument(
        "--scenario", choices=("transport", "jinja", "go", "node", "dspy", "pillow", "tiktoken", "llama", "datasets", "coding-comm", "cutoff"),
        default="transport"
    )
    args = parser.parse_args()
    Handler.scenario = args.scenario
    server = http.server.ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    print(json.dumps({"url": f"http://127.0.0.1:{server.server_port}"}), flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
