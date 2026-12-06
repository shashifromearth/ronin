# Installing Ronin

Ronin is one binary: `ronin`. One command installs it and starts `ronin setup`, which finds what
it can on your computer and shows the result on one screen. Most people press Enter once.

## Install

**Linux and macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/your-org/ronin/main/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/your-org/ronin/main/install.ps1 | iex
```

Both scripts:

* pick the build for your OS and CPU;
* download it from the project's GitHub releases;
* **check its SHA-256** against the release's `SHA256SUMS` and refuse to install if they differ;
* copy the binary into your user folder, with no admin rights or sudo:
  * `~/.local/bin/ronin`;
  * `%LOCALAPPDATA%\Programs\ronin\ronin.exe` on Windows, which `install.ps1` also adds to your
    user PATH;
* start `ronin setup` when run in a terminal.

Options:

| | `install.sh` | `install.ps1` |
|---|---|---|
| A specific release | `--version v0.2.0` | `-Version v0.2.0` |
| Another folder | `--dir ~/bin` | `-Dir C:\tools\ronin` |
| Leave PATH alone | (never changes it) | `-NoPath` |
| Don't start setup | `--no-setup` | `-NoSetup` |

When piping into `sh` or `iex` you can't pass arguments, so use the environment instead:
`RONIN_VERSION`, `RONIN_INSTALL_DIR`, `RONIN_NO_SETUP=1`. If you'd rather read a script before running it (a good
habit), download it first, read it, then run it.

Prebuilt binaries:

| | Builds |
|---|---|
| Linux (glibc) | x86_64, arm64 |
| macOS | Intel, Apple silicon |
| Windows | x86_64 (Windows on Arm runs it under emulation) |

**From source.** Needs Rust 1.88 or newer, plus git:

```sh
cargo install --locked --path crates/ronin-cli    # from a checkout
```

## Set up: `ronin setup`

```sh
cd ~/work/my-project      # optional: setup reads the repository from the git remote
ronin setup
```

Setup looks first, then asks. It reads:

* **the git remote**: a GitHub repository becomes GitHub Issues for it; an Azure Repos remote
  (`dev.azure.com`, `visualstudio.com`) becomes Azure DevOps with its organization and project.
  Ticket keys in recent commits and branch names (`PROJ-12`) become the default Jira project or
  Linear team;
* **sign-ins you already have**: the GitHub CLI (`gh auth token`) and the Azure CLI
  (`az account show`);
* **API keys you already have**: Ronin's keyring and `RONIN_*` variables, plus
  `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY` and `COPILOT_GITHUB_TOKEN`;
* **coding agents** on your PATH (Claude Code, Codex CLI, Gemini CLI, Copilot CLI, Aider) and a **local
  Ollama** with its models;
* **who you are**: git's name and email, your OS user and computer name. These are shown on the
  screen and used for defaults (your Jira email; `you@acme.com` suggests
  `https://acme.atlassian.net`). Nothing is sent anywhere.

Then it shows one screen:

```
Ronin setup for alice on DESK-42, git: Alice <alice@acme.com>
Found: GitHub repo acme/api, GitHub CLI (signed in), anthropic_api_key, Claude Code

  1  Config       for you, from any folder: C:\Users\alice\AppData\Roaming\ronin\config.toml
  2  Model        Claude, claude-opus-5-5
  3  Tickets      GitHub Issues: acme/api
  4  Writes code  Claude Code, with your Claude login
  5  Cost cap     $5 per run
  6  [x] Start runs from GitHub: label ronin:fix or comment /ronin fix (only you)
  7  [ ] Draft status updates to Slack
  8  [x] Add Ronin to Claude Code, so you can ask for it in chat

Keys and sign-ins:
     GitHub: your GitHub CLI sign-in
     Anthropic API key: found (environment (ANTHROPIC_API_KEY))
Drafts only: nothing is sent, posted or merged without your approval.

Enter: set it up.  A number: change that line.  q: quit.  >
```

* **Enter** accepts it.
* **A number** changes that line: it asks the questions for that line, with the found values as
  defaults, or ticks and unticks a box.
* **q** quits without writing anything.

What it proposes:

| | Proposed |
|---|---|
| Model | Claude if an Anthropic key is set, else OpenAI if an OpenAI key is set, else your local Ollama (free, no key), else OpenAI |
| Tickets | the repository's own tracker (GitHub Issues, Azure DevOps), else none yet |
| Writes code | Claude Code, Codex CLI, Gemini CLI or Copilot CLI if installed, else Ronin's built-in engine. With none installed, the line offers to install one (below) |
| Cost cap | $5 per run |
| Boxes | GitHub triggers on (only you can trigger), Slack off, `.gitignore` on, Claude Code on when installed |

Sign-ins instead of tokens:

* **GitHub.** If the GitHub CLI is signed in, the config gets `github_cli_login = true` and
  Ronin asks `gh` for the token each time it starts. Nothing is copied.
* **Azure DevOps.** If the Azure CLI is signed in, the config gets `auth = "azure_cli"`. Ronin
  asks `az` for a token, keeps it in memory, and gets a new one before it expires, so
  `ronin serve` keeps working. Company SSO and conditional access apply as usual.
* **At a terminal, when a sign-in is missing**, the screen offers it as a box:
  * "Sign in in your browser" (ticked) runs `gh auth login --web` or `az login`;
  * "Install the GitHub CLI and sign in" or "Install the Azure CLI and az login" (unticked)
    installs it, then runs the browser sign-in, so there is no token to paste. It uses winget
    on Windows or Homebrew on macOS. Nothing is installed unless you tick it.

  If a sign-in doesn't finish, setup asks for a token instead.

* **At a terminal, when no coding agent is installed**, the "Writes code" line says "type 4 to
  install one". Typing 4 lists the agents this machine can install, with the command each uses
  and what it needs:

  | Agent | Command | Needs |
  |---|---|---|
  | Claude Code | `winget install --id Anthropic.ClaudeCode --exact` (Windows), `brew install --cask claude-code` (macOS), else `npm install -g @anthropic-ai/claude-code` | a paid Claude plan or an Anthropic API key |
  | Codex CLI | `npm install -g @openai/codex` (`brew install --cask codex` on macOS) | a ChatGPT plan or an OpenAI API key |
  | Gemini CLI | `npm install -g @google/gemini-cli` | a Google sign-in; has a free tier |
  | GitHub Copilot CLI | `npm install -g @github/copilot` | a GitHub Copilot plan and Node.js 22 or later |

  The install runs after you press Enter on the screen. Then sign in to the agent once in a new
  terminal (`claude`, `codex login`, `gemini` or `copilot login`); setup lists it under "Next".
  Copilot CLI can also use a token instead of the login: `ronin secrets set copilot_github_token`
  with a fine-grained token that has only the "Copilot Requests" permission (classic `ghp_`
  tokens are refused, and so is your `github_token`), then `auth = "api_key"` in
  `[agents.copilot]`. If the install
  fails, the built-in engine writes the code. If the Claude desktop app is installed, the line says
  so: the app keeps its own Claude Code, private to the app and not on PATH, so Ronin offers the
  CLI instead. Agents without a route here (no package manager, no
  npm) aren't offered.

Anything still missing is asked after the screen, one key at a time. At a terminal, setup opens
the page that creates the key in your browser, where you are already signed in, and says what to
pick there:

```
GitHub token:
  Opened in your browser: https://github.com/settings/personal-access-tokens/new?name=Ronin&...
  1. Repository access: Only select repositories, then pick acme/api
  2. The permissions are filled in: Contents, Pull requests, Issues (read and write)
  3. Generate token, then copy it. It lasts 90 days; `ronin secrets set github_token` replaces it
Paste it (hidden; kept in the OS keyring; Enter to set it later; github_token):
```

| Key | Page | What setup fills in or tells you to pick |
|---|---|---|
| GitHub token | a new fine-grained token | name, owner, 90 days, Contents and Pull requests (and Issues when the tickets are on GitHub) filled in; you pick the repositories |
| Azure DevOps PAT (without the Azure CLI) | `https://dev.azure.com/<org>/_usersSettings/tokens` | your organization (not "All accessible organizations"), Custom defined, Work Items: Read |
| Jira Cloud API token | `id.atlassian.com` API tokens | "Create API token", the one without scopes: scoped tokens use another address than your site |
| OpenAI, Anthropic | the provider's key page | create a key |

Without a terminal the page is printed instead of opened. On a machine with no OS keyring (CI,
containers), set `RONIN_KEYRING=off` and give the keys as `RONIN_<NAME>` variables or a `.env`
file next to the config. Input is hidden and goes into the
**OS keyring** (Windows Credential Manager, macOS Keychain or the Linux kernel keyring), never
into the config file. Press Enter to set it later with `ronin secrets set <name>`.

Azure DevOps is retiring PATs that cover all accessible organizations; the one setup asks for
covers only your organization, which is what Ronin uses.

Then setup:

* writes the config, always with `send.mode = "draft_only"`;
* creates the data folder;
* stores the keys;
* adds `.ronin/` and `.env` to the checkout's `.gitignore`;
* adds Ronin to Claude Code (`claude mcp add --scope user ronin -- <ronin> mcp`);
* offers to run `ronin config check`, which tries every connection.

If the config already exists, setup asks before replacing it.

**No questions at all:** `ronin setup --yes` takes the proposal, lists the keys still to set, and
runs the connection check. It never replaces an existing config. `--json` prints the result as
JSON and skips the check. Without a terminal (`ronin setup < answers.txt`), the screen reads one
line, so an empty line accepts it. Browser sign-ins and installs are offered only at a terminal.

Where the per-user config lives:

| | |
|---|---|
| Windows | `%APPDATA%\ronin\config.toml` |
| macOS | `~/Library/Application Support/ronin/config.toml` |
| Linux | `$XDG_CONFIG_HOME/ronin/config.toml`, else `~/.config/ronin/config.toml` |

Ronin looks for a config in this order: `--config`, then `RONIN_CONFIG`, then `./config.toml`,
then the per-user config.

Setup writes a short config with only what you chose. `ronin init` (in an empty folder) writes the
full template, with every option commented, for reference.

## After setup: `ronin status`, `ronin enable`, `ronin disable`

`ronin status` shows what this install uses. It reads only: no connection is tried (that is
`ronin config check`) and no key is printed, only where each one comes from.

```text
Ronin 0.1.0, config C:\Users\you\project\config.toml

  Sending      drafts only: nothing leaves without your approval
  Model        Claude claude-opus-5-5 (key: OS keyring)
  Tickets      GitHub Issues you/project (token: GitHub CLI sign-in)
  Writes code  Ronin's built-in engine, with the model
  Cost cap     $3 per run
  Data         C:\Users\you\project\.ronin (memory: local, state: local)

Parts (ronin enable <part>, ronin disable <part>):
  on   prs          draft pull requests on GitHub (token: GitHub CLI sign-in)
  on   triggers     labels (ronin:fix, ronin:review, ronin:triage) and `/ronin <mode>` comments start runs while `ronin serve` runs; allowed: me
  off  slack        status updates drafted to Slack (token: not set: ronin secrets set slack_bot_token)
  on   gh-login     github_token from the GitHub CLI when it is not set elsewhere
   -   az-login     needs Azure DevOps as a tracker
   -   mcp          Claude Code is not installed
   ...
```

`-` means the part can't be used here yet: its program is not installed, or it needs another
tracker.

`ronin enable <part>` and `ronin disable <part>` switch one part:

| Part | What it is | In the config |
|---|---|---|
| `prs` | draft pull requests on GitHub | `[scm.github]` |
| `triggers` | GitHub labels and `/ronin` comments start runs | `[triggers.github]` |
| `slack` | status updates drafted to Slack | `[comm.slack]` |
| `gh-login` | `github_token` from the GitHub CLI's sign-in | `[ronin] github_cli_login` |
| `az-login` | Azure DevOps through `az login` instead of a PAT | `[trackers.azure_devops] auth` |
| `mcp` | Ronin as tools in Claude Code | not in the config: `claude mcp add` / `remove` |
| `claude-code`, `codex`, `gemini`, `copilot`, `aider` | that coding agent writes the code; disable to go back to the built-in engine | `[modes.development] engine` |

The edit is made in place. Comments, order and everything else in the file stay as they are, and
switching a part off removes only what switching it on added. Ronin parses the result before it
writes, and writes nothing if the file would not load. It then tells you what is still missing:
a key (`ronin secrets set …`), a program not on PATH, or a CLI that isn't signed in. Changing the
model or the tracker is a bigger change; rerun `ronin setup` for those. Sending stays draft-only
whatever you enable.

## Upgrade, uninstall

Upgrade by running the install script again. It replaces the binary and leaves your config,
data and secrets alone.

To uninstall:

1. Delete the binary (and, on Windows, its PATH entry).
2. Optionally remove your data: the config folder, the `.ronin/` data folder, and the secrets
   (`ronin secrets list`, then `ronin secrets delete <name>`, before you delete the binary).

## Releasing (maintainers)

1. Bump `version` in `Cargo.toml`, merge, and push a tag that matches: `git tag v0.2.0 && git push
   origin v0.2.0`.
2. `.github/workflows/release.yml` builds the five targets on native runners, smoke-tests each
   binary, and packages it with `scripts/package.sh` as `ronin-<target>.tar.gz` (or `.zip` on
   Windows). It then writes `SHA256SUMS` and opens a **draft** release.
3. Read the draft and publish it. The install scripts serve `releases/latest`, so nobody gets
   the new version before you publish.

Before the first release, replace `your-org/ronin` with the real repository in `install.sh`,
`install.ps1`, this page and the README (or set `RONIN_REPO`).

## Limits

* **The binaries are not code-signed.** Windows SmartScreen or macOS Gatekeeper may warn about a
  binary you download through a browser; the install scripts don't trigger that. Signing needs
  the project's own certificates.
* **The checksum guards against a corrupted or swapped download, not a compromised release.**
  `SHA256SUMS` comes from the same release as the archives. Build provenance (signed
  attestations) is not set up yet.
* **No package managers yet.** No Homebrew tap, winget, Scoop, apt or rpm.
* **Jira, Linear and Slack still need a token.** Browser sign-in without a CLI needs OAuth apps
  registered for the project (GitHub, Microsoft Entra), and Atlassian's needs a hosted server.
  Atlassian's own CLI (`acli`) signs in through the browser but doesn't hand its sign-in to other
  programs, so Ronin can't reuse it the way it reuses `gh` and `az`. For Jira, setup opens the
  token page and fills in your email. Slack needs an app that a workspace admin approves once.
* **Scoped Atlassian API tokens aren't supported yet.** They are called through
  `api.atlassian.com` with your site's cloud ID rather than your site address; use the token
  without scopes for now.
* **The workflows have not run yet.** They need the repository on GitHub. Packaging and both
  install scripts are tested locally against a mirror of a release.
