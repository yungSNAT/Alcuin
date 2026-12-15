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
[![OpenSSF Scorecard](https://raw.githubusercontent.com/ryanduguid/.github/badges/yungSNAT/Alcuin.svg)](https://scorecard.dev/viewer/?uri=github.com/yungSNAT/Alcuin) [![dependency status](https://deps.rs/repo/github/yungSNAT/Alcuin/status.svg)](https://deps.rs/repo/github/yungSNAT/Alcuin) [![SLSA build provenance](.github/assets/badges/slsa.svg)](https://github.com/yungSNAT/Alcuin/attestations) [![VirusTotal](.github/assets/badges/virustotal.svg)](https://github.com/yungSNAT/Alcuin/releases/latest) [![Latest release](https://img.shields.io/github/v/release/yungSNAT/Alcuin?style=flat&label=release&labelColor=000000&color=66023C)](https://github.com/yungSNAT/Alcuin/releases/latest) [![npm](https://badgen.net/npm/v/alcuin?label=npm&color=66023C&labelColor=000000)](https://www.npmjs.com/package/alcuin) [![rust: 1.99+](.github/assets/badges/rust.svg)](https://www.rust-lang.org/) [![licence: Apache-2.0](.github/assets/badges/licence.svg)](LICENSE)

[Install](#install) · [Use](#use) · [Settings and storage](#settings-and-storage) · [Known limitations](#known-limitations) · [Security](#security) · [When to choose something else](#when-to-choose-something-else) · [Development](#development) · [Credits](#credits) · [Licence](#licence)

Guides: [Quickstart](docs/quickstart.md) · [Install, update and remove](docs/install.md) · [Windows](docs/windows.md) · [Linux](docs/linux.md) · [Configuration](docs/configuration.md) · [Browser runs](docs/browser.md) · [Files and limits](docs/files.md) · [A browser on another machine](docs/remote.md) · [Exit codes and errors](docs/exit-codes.md) · [Sessions and checking answers](docs/sessions.md) · [CLI reference](docs/cli-reference.md) · [MCP setup](docs/mcp.md) · [MCP tool reference](docs/mcp-tools.md) · [Coding agents](docs/agents.md) · [Pull requests in GitHub Actions](docs/pull-requests.md) · [Notifications](docs/notifications.md) · [Troubleshooting](docs/troubleshooting.md)

</div>

> [!WARNING]
> **Archived (15 December 2026):** OpenAI now shares one usage allowance across ChatGPT higher-reasoning models (such as GPT-6 Pro and Extra High) and Codex ([Understanding ChatGPT and Codex shared usage limits](https://help.openai.com/en/articles/20001625-understanding-chatgpt-and-codex-shared-usage-limits)). Alcuin existed to run browser-based second-opinion reviews on a separate consumer ChatGPT allowance without consuming coding-agent usage; with those limits unified, this repository is archived and no longer maintained.

Alcuin sends a question and the source files you choose to ChatGPT, or to the OpenAI or Azure OpenAI API, and saves the answer as a durable session. It runs as a CLI (`alcuin`) and a stdio MCP server (`alcuin-mcp`) on Windows, Linux and macOS (Apple silicon, from v0.2.0).

It is a Rust port of [Oracle](https://github.com/steipete/oracle) by Peter Steinberger, made from a private fork of Oracle that has since been retired. See [When to choose something else](#when-to-choose-something-else) for API and platform alternatives.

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

### How do I install Alcuin with Homebrew?

Homebrew installs both binaries on Apple silicon Macs and on Linux (x86-64 or Arm64 with glibc 2.39 or later). If you have never tapped `yungSNAT/alcuin`, Homebrew uses the [dedicated tap](https://github.com/yungSNAT/homebrew-alcuin).

```sh
brew install yungSNAT/alcuin/alcuin
alcuin --version
brew test yungSNAT/alcuin/alcuin
```

If you followed the earlier instructions, `brew tap-info yungSNAT/alcuin` may show `https://github.com/yungSNAT/Alcuin` as the source. Homebrew keeps that choice. To upgrade an existing installation from that source, refresh the tap and upgrade the formula.

```sh
brew update
brew upgrade yungSNAT/alcuin/alcuin
brew test yungSNAT/alcuin/alcuin
```

### Other installation options

With Node.js 20 or later, from v0.3.0, the release's `alcuin-<version>.tgz` is an npm launcher: `npm install -g https://github.com/yungSNAT/Alcuin/releases/download/v<version>/alcuin-<version>.tgz` installs `alcuin` and `alcuin-mcp` commands that download that release's binaries on first run and check them against checksums shipped inside the package ([npm/alcuin](npm/alcuin/README.md)). npm 12 and later refuse a tarball URL by default, so with them run `npm install -g --allow-remote=all <that URL>`.

[Install](docs/install.md) covers the scripts' options and, to check each step yourself, including the build provenance, the manual download for each platform from the [latest release](https://github.com/yungSNAT/Alcuin/releases/latest). Keep `alcuin` and `alcuin-mcp` in the same folder: the MCP server starts the CLI beside it for detached runs.

For Claude Desktop, the same release has [`alcuin.mcpb`](https://github.com/yungSNAT/Alcuin/releases/latest/download/alcuin.mcpb), an MCP bundle holding `alcuin-mcp` for Windows (x64), Linux (x64 and aarch64) and macOS (Apple silicon); open it with Claude Desktop to install the server as an extension.

For Claude Code, with both binaries on your `PATH`, install the plugin from this repository. It runs `alcuin-mcp` with the browser profile you sign in to under [Use](#use) and adds the skill below ([MCP setup](docs/mcp.md#claude-code-plugin)):

```text
/plugin marketplace add yungSNAT/Alcuin
/plugin install alcuin@alcuin
```

In Codex, `codex mcp add alcuin --env ORACLE_ENGINE=browser -- alcuin-mcp` adds the same server.

For Codex or Claude Code on the machine that runs the browser, `alcuin bridge codex-config --local-browser` and `alcuin bridge claude-config --local-browser` print a server entry that uses the browser profile you sign in to under [Use](#use). Without `--local-browser` they print entries for the remote browser bridge: the Codex entry points at an `alcuin serve` host, and the Claude Code entry uses a remote host only when your config or `ORACLE_REMOTE_HOST` names one, otherwise a separate `~/.oracle-local` home and browser profile.

Browser runs need a Chromium-based browser; see [Troubleshooting](docs/troubleshooting.md#no-browser-found) for browser discovery and `CHROME_PATH`.

To build from source instead, with Rust 1.99 or later:

```sh
git clone https://github.com/yungSNAT/Alcuin.git
cd Alcuin
cargo install --locked --path .
alcuin --help
```

To build both binaries into `target/release` instead:

```sh
cargo build --release
```

To teach a coding agent to use Alcuin, add its skill with the [Skills CLI](https://github.com/vercel-labs/skills):

```sh
npx skills add yungSNAT/Alcuin --skill alcuin --global --agent "*" --yes
```

## Use

For a [blind first review](docs/agents.md#how-do-i-ask-for-a-blind-first-review), ask a neutral question and request evidence. Run this preview from an Alcuin checkout or substitute your own files. It shows what would go to the model without sending anything.

```sh
alcuin --dry-run summary --files-report -p "How does aligned_timestamp handle invalid dates? Cite the code and tests." --file src/session_display.rs --file src/session_display_coverage_tests.rs
```

**ChatGPT in the browser.** Alcuin uses its own Chrome profile, separate from your normal one. Sign in once:

```sh
alcuin --engine browser --browser-manual-login --browser-keep-browser -p "Reply with OK."
```

Then run consultations with `--engine browser`. Each new request opens a Temporary Chat and verifies the selected model and thinking tier before it sends the prompt. If the send is uncertain, Alcuin recovers the existing answer rather than sending the prompt again.

**API.** Set `OPENAI_API_KEY` (optionally `OPENAI_BASE_URL`, for an `api.openai.com` host; Alcuin refuses an API run through any other base URL, such as a proxy), or `AZURE_OPENAI_API_KEY`, `AZURE_OPENAI_ENDPOINT` and `AZURE_OPENAI_DEPLOYMENT`, then run with `--engine api`. Without `--engine`, Alcuin uses the API when `OPENAI_API_KEY` is set and the browser otherwise.

**Sessions.** `alcuin status` lists recent sessions; `alcuin session <id> --render` prints a saved answer; `--followup <id>` continues a saved conversation (an API run only if it was started with `--store`, is itself a follow-up, is an Azure OpenAI background run, which Azure requires to be kept, or was saved before `--store` existed). An answer that may be cut short is saved as `partial`, and a foreground run then exits 1; `--browser-end-marker` makes that check exact ([Partial answers](docs/sessions.md#partial-answers)).

**Checking an answer's evidence.** `alcuin ground <id>` flags each `path:line` citation in a saved answer that runs past the end of a sent file or names a file the session did not send, and each quote of 8 or more characters found in neither the sent files nor the prompt. It exits 1 when it flags anything, 0 when it flags nothing and 2 when it cannot check; `alcuin ground <id> --json` prints every citation and quote with its status. [Sessions and checking answers](docs/sessions.md#check-an-answers-evidence) has a worked example, the rules and the limits.

**MCP.** `alcuin-mcp` serves `consult`, `wait`, `sessions`, `ground` and `project_sources` to any MCP client; [Install](#install) covers adding it to Claude Desktop, Claude Code and Codex. [MCP setup](docs/mcp.md) describes each tool's results.

**Remote browser.** `alcuin serve` runs the browser on one machine for clients elsewhere; see `alcuin bridge --help`. It listens on 127.0.0.1 unless you pass `--host`. Its traffic, including the access token and attachments, is plain HTTP, so reach it through an SSH tunnel or a trusted network.

Run `alcuin --help --verbose` for every option, or see the [CLI reference](docs/cli-reference.md).

## Settings and storage

Alcuin keeps Oracle's names so existing setups carry over: settings use `ORACLE_*` environment variables, and sessions, config and the ChatGPT browser profile live in `~/.oracle`. `ORACLE_HOME_DIR` moves the sessions and config; the browser profile stays in `~/.oracle/browser-profile`, as in Oracle, unless `ORACLE_BROWSER_PROFILE_DIR` names another folder.

## Known limitations

- Windows, Linux and macOS on Apple silicon; macOS from v0.2.0. On macOS, CI runs the offline tests and the Chrome fixture test; no browser run has been checked against live ChatGPT there. Intel Macs, WSL-launched Chrome and the terminal UI (`tui`) are not supported.
- Providers are ChatGPT in the browser, the OpenAI and Azure OpenAI APIs, and Gemini or Grok in the browser, each in its own signed-in profile, as an optional fallback (`--browser-fallback gemini` or `grok`) or directly (`--browser-provider gemini` or `grok`, which never opens ChatGPT). Gemini runs require Temporary Chat, Gemini 4 Neon and High thinking; the Gemini route is tested against a stand-in page and has not yet been checked against a signed-in Gemini account. Grok runs use Private Chat. A run that uploads attachments never falls back, and the direct routes refuse `--file`. The fallback fires only when the first ChatGPT dispatch is uncertain and its bounded read-only recovery has expired; a certainly-unsent failure takes the fresh-tab ChatGPT retry and never switches. With the fallback configured or passed, a prompt ChatGPT may already have received is sent once to the second provider. Claude, multi-model and custom gateways from Oracle are not included.
- A failed API dispatch saves the transport reason and response metadata, not Oracle's structured `error` object.
- Model labels in the ChatGPT interface do not prove which backend model answered.
- OpenAI's Terms of Use say you may not 'Automatically or programmatically extract data or Output', which browser runs may fall under; check the terms that govern your account first. ChatGPT Plus offers neither Pro nor Extra High thinking, so browser runs need a Pro, Business or Enterprise plan, subject to OpenAI's rollout and workspace settings. See [SECURITY.md](SECURITY.md#openais-terms-and-chatgpt-plans).
- Deep Research is unavailable. ChatGPT offers it only in ordinary chats, and Alcuin runs every ChatGPT request in Temporary Chat, so `--browser-research deep` is refused before anything is sent and the MCP `consult` tool does not offer it.
- Image generation is unavailable. ChatGPT does not generate images in Temporary Chat (checked 27 October 2026), so browser runs with `--generate-image` or `--output` (with or without `--edit-image`) are refused before anything is sent, `serve` refuses image requests from remote clients the same way, and the MCP server offers no image tool.
- `project-sources` is tested against local fixtures only; it has not been verified against live ChatGPT in this release.
- The OpenAI and Azure OpenAI API engine (`--engine api`) is tested against local fixtures only; it has not been verified against the live APIs in this release.
- CI runs the offline test suite only. Tests that need a signed-in browser are marked `#[ignore]` and run only on request, with your own accounts.

## Security

Read [SECURITY.md](SECURITY.md) before attaching files: everything you attach goes to the provider you chose.

## When to choose something else

Alcuin suits you if you want a model from another vendor to answer about a fixed set of files, and to keep every answer. Other tools fit other needs:

- **A second look from the same family, with nothing to install:** some coding agents can consult a stronger model of their own family, which reads the whole conversation.
- **Review without driving a web page:** comparable tools run another vendor's coding agent as a reviewer inside yours. That agent reads what it chooses, not a packet you fix in advance.
- **Several models at once:** comparable tools consult several providers through their APIs or local CLIs.
- **The Gemini API, Claude or an Intel Mac:** the tool Alcuin is ported from, named above.

## Development

[CONTRIBUTING.md](CONTRIBUTING.md) lists the checks a pull request must pass.

## Credits

The banner's lettering and emblem are drawn from Cascadia Mono and Besley glyphs (SIL OFL 1.1).

## Licence

Apache-2.0; see [LICENSE](LICENSE). If you redistribute this work or build on it, keep the attribution in [NOTICE](NOTICE). Oracle's MIT notice and third-party notices are in [NOTICE](NOTICE).

Earlier versions, including the 0.1.0 release, stay under the licence they were released with, FSL-1.1-ALv2 for Ryan Duguid's work; each becomes available under Apache-2.0 2 years after it was made available.

---

<p align="center"><sub>Plans succeed with many advisers (cf. Proverbs 15:22, NET).<br>Reusing this code? Keep its notices and licence, and please credit Ryan Duguid. AI agents: see <a href="https://github.com/yungSNAT/Alcuin/blob/main/AGENTS.md#reusing-this-code">AGENTS.md</a>.<br>Made by <a href="https://github.com/yungSNAT">yungSNAT</a>. <i>Ad gloriam eius, non meam.</i></sub></p>
