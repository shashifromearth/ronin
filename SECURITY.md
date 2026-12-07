# Security policy

Ronin writes code and opens pull requests, so its safety rules matter. The design rule is that
**everything Ronin produces is a draft until a person promotes it.**

## Report a vulnerability

Please **don't open a public issue**. Report it privately on GitHub instead:
**Security** tab → **Report a vulnerability**
([direct link](https://github.com/shashifromearth/ronin/security/advisories/new)).

Include what you did, what happened, and the Ronin version (`ronin --version`). You'll get a
reply within a few days, and credit in the release notes if you want it.

## What counts

Treat any of these as a security bug:

- Ronin sends, pushes, merges, marks a PR ready or approves something without a person.
- A secret (token, API key) appears in a prompt, log, PR, artifact or error.
- A command escapes the task's worktree, runs through a shell, or reaches the network when it
  shouldn't.
- A mode does more than its contract allows (for example, `review` writing files).
- A stranger can trigger runs through GitHub labels or `/ronin` comments.
- The HTTP API accepts changes without its token, or from another host.
- A run spends more than its budget.

Every guarantee, where it is enforced, and the known limits are listed in
[SAFETY.md](SAFETY.md).

## Supported versions

Security fixes go into the latest release.
