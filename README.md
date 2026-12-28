<p align="center">
  <picture>
    <source media="(max-width: 600px) and (prefers-color-scheme: light)" srcset=".github/assets/banner-phone-light.svg">
    <source media="(max-width: 600px)" srcset=".github/assets/banner-phone.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/assets/banner-light.svg">
    <img src=".github/assets/banner.svg" width="100%" alt="Alcuin: Ask ChatGPT about your code; keep every answer. Pixel art of a quill in an inkwell beside the Alcuin wordmark in slab-serif block letters.">
  </picture>
</p>

<div align="center">

[![tests](https://github.com/yungSNAT/Alcuin/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/yungSNAT/Alcuin/actions/workflows/ci.yml) [![Codecov](https://codecov.io/gh/yungSNAT/Alcuin/graph/badge.svg)](https://codecov.io/gh/yungSNAT/Alcuin) [![Mutation score (terminal formatting)](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2FyungSNAT%2FAlcuin%2Fmain%2F.github%2Fmutation-score%2Fbadge.json)](.github/mutation-score/report.md) [![SonarCloud](https://sonarcloud.io/api/project_badges/measure?project=EquityBot_Industrious&metric=alert_status)](https://sonarcloud.io/summary/new_code?id=EquityBot_Industrious) [![Codacy code quality](https://app.codacy.com/project/badge/Grade/64b01c5d3b174763951ce4fa40124a84)](https://app.codacy.com/gh/yungSNAT/Alcuin/dashboard) [![CodeQL](https://github.com/yungSNAT/Alcuin/actions/workflows/codeql.yml/badge.svg?branch=main)](https://github.com/yungSNAT/Alcuin/actions/workflows/codeql.yml) [![OSV-Scanner](https://github.com/yungSNAT/Alcuin/actions/workflows/osv-scanner.yml/badge.svg?branch=main)](https://github.com/yungSNAT/Alcuin/actions/workflows/osv-scanner.yml)<br>
[![OpenSSF Scorecard](https://raw.githubusercontent.com/ryanduguid/.github/badges/yungSNAT/Alcuin.svg)](https://scorecard.dev/viewer/?uri=github.com/yungSNAT/Alcuin) [![dependency status](https://deps.rs/repo/github/yungSNAT/Alcuin/status.svg)](https://deps.rs/repo/github/yungSNAT/Alcuin) [![SLSA build provenance](.github/assets/badges/slsa.svg)](https://github.com/yungSNAT/Alcuin/attestations) [![VirusTotal](.github/assets/badges/virustotal.svg)](https://github.com/yungSNAT/Alcuin/releases/latest) [![Latest release](https://img.shields.io/github/v/release/yungSNAT/Alcuin?style=flat&label=release&labelColor=000000&color=66023C)](https://github.com/yungSNAT/Alcuin/releases/latest) [![rust: 1.99+](.github/assets/badges/rust.svg)](https://www.rust-lang.org/) [![licence: Apache-2.0](.github/assets/badges/licence.svg)](LICENSE)

[Install](#install) · [Use](#use) · [Guides](#guides) · [Settings and storage](#settings-and-storage) · [Known limitations](#known-limitations) · [Security](#security) · [When to choose something else](#when-to-choose-something-else) · [Development](#development) · [Credits](#credits) · [Licence](#licence)

</div>

> [!WARNING]
> **Archived on 15 December 2026 and no longer maintained.** Alcuin existed to run second-opinion reviews in the browser on a ChatGPT allowance separate from your coding agent's. OpenAI now shares one allowance across ChatGPT's higher-reasoning models and Codex ([how the shared limits work](https://help.openai.com/en/articles/20001625-understanding-chatgpt-and-codex-shared-usage-limits)).

Alcuin sends a question and the source files you choose to ChatGPT, or to the OpenAI or Azure OpenAI API, and saves the answer as a durable session. It runs as a CLI (`alcuin`) and a stdio MCP server (`alcuin-mcp`) on Windows, Linux and macOS (Apple silicon).

It is a Rust port of [Oracle](https://github.com/steipete/oracle) by Peter Steinberger, made from a private fork of Oracle that has since been retired.

## Install

One command installs both binaries from the latest release, after checking the archive's SHA-256 checksum and that the binary runs on your machine.

Linux, or macOS on Apple silicon, into `~/.local/bin`:

```sh
curl -fsSL https://raw.githubusercontent.com/yungSNAT/Alcuin/main/install.sh | sh
```

Windows, in PowerShell, into `%LOCALAPPDATA%\Programs\Alcuin`, which it adds to your user `Path`:

```powershell
irm https://raw.githubusercontent.com/yungSNAT/Alcuin/main/install.ps1 | iex
```

Keep `alcuin` and `alcuin-mcp` in the same folder: the MCP server starts the CLI beside it for detached runs. Browser runs also need a Chromium-based browser ([browser discovery and `CHROME_PATH`](docs/troubleshooting.md#no-browser-found)).

### How do I install Alcuin with Homebrew?

Homebrew installs both binaries on Apple silicon Macs and on Linux (x86-64 or Arm64 with glibc 2.39 or later), from the [dedicated tap](https://github.com/yungSNAT/homebrew-alcuin):

```sh
brew install yungSNAT/alcuin/alcuin
brew test yungSNAT/alcuin/alcuin
```

If you followed earlier instructions, `brew tap-info yungSNAT/alcuin` may show `https://github.com/yungSNAT/Alcuin` as the source, and Homebrew keeps it. To upgrade, run `brew update`, `brew upgrade yungSNAT/alcuin/alcuin`, then `brew test yungSNAT/alcuin/alcuin`.

### Add it to a coding agent

| Agent | How to add Alcuin |
| --- | --- |
| Claude Desktop | Open [`alcuin.mcpb`](https://github.com/yungSNAT/Alcuin/releases/latest/download/alcuin.mcpb) from the latest release with Claude Desktop. It holds the server for Windows (x64), Linux (x64 and aarch64) and macOS (Apple silicon). |
| Claude Code | Run `/plugin marketplace add yungSNAT/Alcuin`, then `/plugin install alcuin@alcuin`. This also adds the skill below. |
| Codex | Run `codex mcp add alcuin --env ORACLE_ENGINE=browser -- alcuin-mcp`. |

Claude Code and Codex need both binaries on your `PATH`. [MCP setup](docs/mcp.md) covers other clients, and server entries for a browser on this machine or another.

The Codex command adds the server only. To teach Codex or another coding agent to use Alcuin, add its skill with the [Skills CLI](https://github.com/vercel-labs/skills):

```sh
npx skills add yungSNAT/Alcuin --skill alcuin --global --agent "*" --yes
```

### Other ways to install

- **By hand:** [Install](docs/install.md) has the manual download for each platform, with the checksum and build provenance checks, and the install scripts' options.
- **With npm (Node.js 20 or later):** `npm install -g https://github.com/yungSNAT/Alcuin/releases/download/v<version>/alcuin-<version>.tgz` installs a launcher that downloads that release's binaries on first run and checks them against the checksums in the package. npm 12 and later refuse a tarball URL by default, so with them run `npm install -g --allow-remote=all <that URL>` ([npm launcher](npm/alcuin/README.md)).
- **From source (Rust 1.99 or later):**

  ```sh
  git clone https://github.com/yungSNAT/Alcuin.git
  cd Alcuin
  cargo install --locked --path .
  ```

  To leave both binaries in `target/release` instead, run `cargo build --release`.

## Use

Preview a question first. This shows what would go to the model without sending anything; run it from an Alcuin checkout or substitute your own files:

```sh
alcuin --dry-run summary --files-report -p "How does aligned_timestamp handle invalid dates? Cite the code and tests." --file src/session_display.rs --file src/session_display_coverage_tests.rs
```

For a [blind first review](docs/agents.md#how-do-i-ask-for-a-blind-first-review), ask a neutral question and request evidence.

### ChatGPT in the browser

Alcuin uses its own Chrome profile, separate from your normal one. Sign in once:

```sh
alcuin --engine browser --browser-manual-login --browser-keep-browser -p "Reply with OK."
```

Then add `--engine browser` to each run. Each new request opens a Temporary Chat and verifies the selected model and thinking tier before it sends the prompt. If the send is uncertain, Alcuin recovers the existing answer rather than sending the prompt again.

### OpenAI or Azure OpenAI API

Add `--engine api` and set one of these:

- **OpenAI:** `OPENAI_API_KEY`. `OPENAI_BASE_URL` is optional and must be an `api.openai.com` host; Alcuin refuses an API run through any other base URL, such as a proxy.
- **Azure OpenAI:** `AZURE_OPENAI_API_KEY`, `AZURE_OPENAI_ENDPOINT` and `AZURE_OPENAI_DEPLOYMENT`.

With no engine set by `--engine`, `ORACLE_ENGINE` or your config, Alcuin uses the API when `OPENAI_API_KEY` or `OPENROUTER_API_KEY` is set and the browser otherwise.

### Saved sessions

- `alcuin status` lists recent sessions.
- `alcuin session <id> --render` prints a saved answer.
- `--followup <id>` continues a saved conversation. [Sessions](docs/sessions.md) explains which API runs can be continued.

An answer that may be cut short is saved as `partial`, and a foreground run then exits 1. `--browser-end-marker` makes that check exact ([Partial answers](docs/sessions.md#partial-answers)).

### Check an answer's evidence

`alcuin ground <id>` checks a saved answer against the files its session sent. It flags:

- each `path:line` citation that runs past the end of a sent file or names a file the session did not send
- each quote of 8 or more characters found in neither the sent files nor the prompt.

It exits 1 when it flags anything, 0 when it flags nothing and 2 when it cannot check. `alcuin ground <id> --json` prints every citation and quote with its status. [Check an answer's evidence](docs/sessions.md#check-an-answers-evidence) has a worked example, the rules and the limits.

### MCP and remote browsers

`alcuin-mcp` serves `consult`, `wait`, `sessions`, `ground` and `project_sources` to any MCP client. [MCP setup](docs/mcp.md) describes each tool's results.

`alcuin serve` runs the browser on one machine for clients elsewhere ([A browser on another machine](docs/remote.md)). It listens on 127.0.0.1 unless you pass `--host`. Its traffic, including the access token and attachments, is plain HTTP, so reach it through an SSH tunnel or a trusted network.

## Guides

| Topic | Guides |
| --- | --- |
| Start | [Quickstart](docs/quickstart.md) · [Install, update and remove](docs/install.md) · [Windows](docs/windows.md) · [Linux](docs/linux.md) · [Troubleshooting](docs/troubleshooting.md) |
| Run | [Configuration](docs/configuration.md) · [Browser runs](docs/browser.md) · [Files and limits](docs/files.md) · [Sessions and checking answers](docs/sessions.md) · [A browser on another machine](docs/remote.md) · [Notifications](docs/notifications.md) |
| Connect | [Coding agents](docs/agents.md) · [MCP setup](docs/mcp.md) · [MCP tool reference](docs/mcp-tools.md) · [Pull requests in GitHub Actions](docs/pull-requests.md) |
| Look up | [CLI reference](docs/cli-reference.md) · [Exit codes and errors](docs/exit-codes.md) |

`alcuin --help --verbose` prints every option.

## Settings and storage

Alcuin keeps Oracle's names so existing setups carry over. Settings use `ORACLE_*` environment variables, and sessions, config and the ChatGPT browser profile live in `~/.oracle`.

`ORACLE_HOME_DIR` moves the sessions and config. The browser profile stays in `~/.oracle/browser-profile`, as in Oracle, unless `ORACLE_BROWSER_PROFILE_DIR` names another folder.

## Known limitations

**Platforms.** macOS support starts at v0.2.0. Intel Macs, WSL-launched Chrome and the terminal UI (`tui`) are not supported.

**OpenAI's terms and plans.** OpenAI's Terms of Use say you may not 'Automatically or programmatically extract data or Output', which browser runs may fall under; check the terms that govern your account first. ChatGPT Plus offers neither Pro nor Extra High thinking, so browser runs need a Pro, Business or Enterprise plan, subject to OpenAI's rollout and workspace settings ([SECURITY.md](SECURITY.md#openais-terms-and-chatgpt-plans)).

**Not available:**

- Deep Research. ChatGPT offers it only in ordinary chats, and Alcuin runs every ChatGPT request in Temporary Chat, so `--browser-research deep` is refused before anything is sent and the MCP `consult` tool does not offer it.
- Image generation. ChatGPT does not generate images in Temporary Chat (checked 27 October 2026), so browser runs with `--generate-image` or `--output` (with or without `--edit-image`) are refused before anything is sent. `serve` refuses image requests from remote clients the same way, and the MCP server offers no image tool.
- Claude, multi-model runs and custom gateways, which Oracle has.

**Not checked against the live service:**

- Any browser run on macOS, where CI runs the offline tests and the Chrome fixture test.
- The Gemini route, which is tested against a stand-in page.
- `project-sources` and the OpenAI and Azure OpenAI API engine (`--engine api`), which are tested against local fixtures only.

CI runs the offline test suite and Chrome fixture tests that need no sign-in. Tests that need a signed-in browser are marked `#[ignore]` and run only on request, with your own accounts.

**Gemini and Grok.** Both run in the browser, each in its own signed-in profile:

- `--browser-provider gemini` or `grok` asks that provider directly and never opens ChatGPT. It refuses `--file`.
- `--browser-fallback gemini` or `grok`, or `fallbackProvider` under `browser` in your user config, applies only when the first ChatGPT dispatch is uncertain and its bounded read-only recovery has expired. A prompt ChatGPT may already have received is then sent once to the second provider. A failure that certainly sent nothing retries ChatGPT in a fresh tab and never switches, and a run that uploads attachments never falls back.
- Gemini runs require Temporary Chat, Gemini 4 Neon and High thinking. Grok runs use Private Chat.

**Records.** Model labels in the ChatGPT interface do not prove which backend model answered. A failed API dispatch saves the transport reason and response metadata, not Oracle's structured `error` object.

## Security

Read [SECURITY.md](SECURITY.md) before attaching files: everything you attach goes to the provider you chose.

## When to choose something else

Alcuin suits you if you want a model from another vendor to answer about a fixed set of files, and to keep every answer. Other tools fit other needs:

- **A second look from the same family, with nothing to install:** some coding agents can consult a stronger model of their own family, which reads the whole conversation.
- **Review without driving a web page:** comparable tools run another vendor's coding agent as a reviewer inside yours. That agent reads what it chooses, not a packet you fix in advance.
- **Several models at once:** comparable tools consult several providers through their APIs or local CLIs.
- **The Gemini API, Claude or an Intel Mac:** [Oracle](https://github.com/steipete/oracle), which Alcuin is ported from.

## Development

[CONTRIBUTING.md](CONTRIBUTING.md) lists the checks a pull request must pass.

## Credits

The banner's lettering and emblem are drawn from Cascadia Mono and Besley glyphs (SIL OFL 1.1).

## Licence

Apache-2.0; see [LICENSE](LICENSE). If you redistribute this work or build on it, keep the attribution in [NOTICE](NOTICE). Oracle's MIT notice and third-party notices are in [NOTICE](NOTICE).

Earlier versions, including the 0.1.0 release, stay under the licence they were released with, FSL-1.1-ALv2 for Ryan Duguid's work; each becomes available under Apache-2.0 2 years after it was made available.

---

<p align="center"><sub>Plans succeed with many advisers (cf. Proverbs 15:22, NET).<br>Reusing this code? Keep its notices and licence, and please credit Ryan Duguid. AI agents: see <a href="https://github.com/yungSNAT/Alcuin/blob/main/AGENTS.md#reusing-this-code">AGENTS.md</a>.<br>Made by <a href="https://github.com/yungSNAT">yungSNAT</a>. <i>Ad gloriam eius, non meam.</i></sub></p>
