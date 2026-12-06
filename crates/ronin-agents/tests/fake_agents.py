"""Stand-ins for the Codex, Gemini, Copilot and Aider CLIs, for ronin-agents tests.

The first argument picks the CLI (`codex`, `gemini`, `copilot`, `aider`). Each records what it was given in
`.agent_seen.json` in its working directory (argv, environment variable names, the prompt, the
files Ronin passed by path) and picks its behaviour from a `SCENARIO=` word in the prompt.
"""

import json
import os
import sys

persona, args = sys.argv[1], sys.argv[2:]
if "--version" in args:
    print({"codex": "codex-cli 9.9.9", "gemini": "9.9.9", "copilot": "9.9.9", "aider": "aider 9.9.9"}[persona])
    sys.exit(0)


def value(flag):
    return args[args.index(flag) + 1] if flag in args else None


def option(flag):
    """`--flag=value` options, as Copilot CLI takes them; repeated ones in order."""
    return [a[len(flag) + 1:] for a in args if a.startswith(flag + "=")]


def read(path):
    if not path:
        return None
    with open(path, encoding="utf-8") as f:
        return f.read()


if persona == "aider":
    prompt = read(value("--message-file"))
elif persona == "copilot":
    task_file = os.path.join(option("--add-dir")[0], "task.md")
    prompt = read(task_file) if task_file in value("-p") else None
else:
    prompt = sys.stdin.read()

seen = {
    "args": args,
    "cwd": os.getcwd(),
    "env": sorted(os.environ),
    "prompt": prompt,
    "keys": {k: os.environ.get(k, "") for k in ("CODEX_API_KEY", "GEMINI_API_KEY", "ANTHROPIC_API_KEY", "OPENAI_API_KEY",
                                                "COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN")},
}
if persona == "gemini":
    seen["policy"] = read(value("--admin-policy"))
    seen["defaults"] = json.loads(read(os.environ.get("GEMINI_CLI_SYSTEM_DEFAULTS_PATH")) or "null")
if persona == "codex":
    seen["schema"] = json.loads(read(value("--output-schema")) or "null")
with open(".agent_seen.json", "w", encoding="utf-8") as f:
    json.dump(seen, f)

report = {"summary": "added a greeting", "commit": {"type": "feat", "scope": "", "subject": "add hello"},
          "risks": [], "bug": "", "memory_refs": [], "disagreement": ""}

if "SCENARIO=fail" in prompt:
    if persona == "codex":
        print(json.dumps({"type": "thread.started", "thread_id": "t"}))
        print(json.dumps({"type": "turn.failed", "error": {"message": "usage limit reached"}}))
        sys.exit(1)
    if persona == "copilot":
        message = "quota exceeded for " + os.environ.get("COPILOT_GITHUB_TOKEN", "none")
        print(json.dumps({"type": "session.error", "data": {"message": message}}))
        sys.exit(1)
    if persona == "gemini":
        print(json.dumps({"response": "", "error": {"type": "TurnLimit", "message": "maximum session turns reached"}}))
        sys.exit(53)
    sys.stderr.write("litellm.AuthenticationError: bad key " + os.environ.get("ANTHROPIC_API_KEY", "none") + "\n")
    sys.exit(1)

with open("hello.txt", "w", encoding="utf-8") as f:
    f.write("hello from " + persona + "\n")

if persona == "codex":
    with open(value("--output-last-message"), "w", encoding="utf-8") as f:
        f.write(json.dumps(report))
    for event in [
        {"type": "thread.started", "thread_id": "t-1"},
        {"type": "turn.started"},
        {"type": "item.completed", "item": {"id": "1", "type": "reasoning", "text": "thinking"}},
        {"type": "item.completed", "item": {"id": "2", "type": "file_change", "changes": [{"path": "hello.txt", "kind": "add"}]}},
        {"type": "item.completed", "item": {"id": "3", "type": "command_execution", "command": "cargo test", "status": "completed", "exit_code": 0}},
        {"type": "item.completed", "item": {"id": "4", "type": "agent_message", "text": json.dumps(report)}},
        {"type": "turn.completed", "usage": {"input_tokens": 3000, "cached_input_tokens": 1000, "output_tokens": 400, "reasoning_output_tokens": 100}},
    ]:
        print(json.dumps(event))
elif persona == "gemini":
    print("Loaded cached credentials.")
    print(json.dumps({
        "response": "Added hello.txt.\n```json\n" + json.dumps(report) + "\n```",
        "stats": {"models": {"gemini-2.5-pro": {"api": {"totalRequests": 5}, "tokens": {"prompt": 6000, "candidates": 500, "cached": 2000, "thoughts": 100}}},
                  "tools": {"totalCalls": 4, "totalDecisions": {"accept": 3, "reject": 1}}},
    }))
elif persona == "copilot":
    for event in [
        {"type": "session.start", "data": {}},
        {"type": "assistant.message", "data": {"content": "Adding hello.txt."}},
        {"type": "tool.execution_complete", "data": {"toolName": "bash", "success": False,
                                                     "error": {"message": "Permission denied: curl example.com"}}},
        {"type": "assistant.usage", "data": {"model": "gpt-5", "inputTokens": 6000, "outputTokens": 500, "cacheReadTokens": 2000}},
        {"type": "assistant.message", "data": {"content": "Added hello.txt.\n```json\n" + json.dumps(report) + "\n```"}},
        {"type": "assistant.usage", "data": {"model": "gpt-5", "inputTokens": 1000, "outputTokens": 100}},
    ]:
        print(json.dumps(event))
else:
    print("Aider v9.9.9\nModel: sonnet with diff edit format\n")
    print("hello.txt\n<<<<<<< SEARCH\n=======\nhello from aider\n>>>>>>> REPLACE\n")
    print("Applied edit to hello.txt")
    print("```json\n" + json.dumps(report) + "\n```")
    print("Tokens: 2.5k sent, 300 received. Cost: $0.0120 message, $0.0120 session.")
