# Changelog

All notable changes to Ronin are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com), and versions follow
[Semantic Versioning](https://semver.org).

## [Unreleased]

### Added

- **Autopilot**: works through the tasks assigned to you while you are away and leaves draft
  PRs. You set the check interval, an end date, working hours (around the clock, between two
  times, Monday to Friday), daily task and cost limits, and an only-label. It pauses after 3
  failures in a row and shows a "While Autopilot was on" report.
- **Sleep**: nothing starts and nothing is polled until Ronin wakes at a set time or is woken.
  `ronin sleep` / `ronin wake`, `GET/POST /api/sleep`, and a switch in Ronin Desktop.
- **Ronin Desktop** (Tauri 2): Today, Task, Reviewer view, History, Settings and one-screen
  Setup. Daily start times, start at sign-in, and a tray icon.
- **Planned runs**: `ronin run KEY --at 15:00`, kept across restarts.
- **Live updates**: `GET /api/events` Server-Sent Events stream.
- Task history and timelines, GitHub triggers, MCP server, and coding-agent delegation (Claude
  Code, Codex, Gemini CLI, Copilot CLI, Aider).

## [0.1.0]

- First version: eight modes, draft-only pull requests and messages, budgets, audit log,
  `ronin setup`.
