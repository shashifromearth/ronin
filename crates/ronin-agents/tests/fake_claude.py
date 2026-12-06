"""A stand-in for the Claude Code CLI, for ronin-agents tests.

It records what it was given in `.agent_seen.json` (argv, environment variable names, stdin)
and picks its behaviour from a `SCENARIO=` word in the task text.
"""

import json
import os
import sys

args = sys.argv[1:]
if "--version" in args:
    print("9.9.9 (Claude Code)")
    sys.exit(0)

prompt = sys.stdin.read()
with open(".agent_seen.json", "w", encoding="utf-8") as f:
    json.dump({"args": args, "env": sorted(os.environ), "prompt": prompt,
               "api_key": os.environ.get("ANTHROPIC_API_KEY", "")}, f)

if "SCENARIO=garbage" in prompt:
    print("this is not json")
    sys.stderr.write("fatal: bad thing with key " + os.environ.get("ANTHROPIC_API_KEY", "none") + "\n")
    sys.exit(2)

if "SCENARIO=max_turns" in prompt:
    print(json.dumps({"type": "result", "subtype": "error_max_turns", "is_error": True,
                      "errors": ["reached the turn limit"], "num_turns": 3, "total_cost_usd": 0.3}))
    sys.exit(1)

with open("hello.txt", "w", encoding="utf-8") as f:
    f.write("hello from the agent\n")

print(json.dumps({"type": "system", "subtype": "init"}))
print(json.dumps({
    "type": "result", "subtype": "success", "is_error": False, "result": "Added hello.txt.",
    "num_turns": 4, "total_cost_usd": 0.12, "session_id": "s-1",
    "structured_output": {"summary": "added a greeting", "commit": {"type": "feat", "scope": "", "subject": "add hello"}},
    "modelUsage": {"claude-opus-5-5": {"inputTokens": 1200, "outputTokens": 300, "cacheReadInputTokens": 50000}},
    "permission_denials": [{"tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "git push"}}],
}))
