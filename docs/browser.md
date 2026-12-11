# Browser runs

`--engine browser` sends your prompt and files to ChatGPT in a Chromium-based browser that Alcuin drives. This guide covers the model and thinking level, how files are delivered, the browser profile and tabs, and the options for a run that needs more than one answer. [Quickstart](quickstart.md) covers signing in for the first time.

## Model and thinking level

Every new request asks for Latest (GPT-6). `--model` takes `gpt-6-pro` (the browser default), `gpt-6`, `gpt-6-astra` or `Latest`; any other model, such as `gpt-5.6`, is refused before anything is sent.

`--browser-thinking-time` takes `pro` (the default) or `extra-high`. Before it sends the prompt, Alcuin selects the model and thinking level in ChatGPT's picker and checks that both are shown as selected:

- A Pro request falls back to Extra High only when ChatGPT shows that Pro is unavailable. A missing or ambiguous control stops the run instead.
- An Extra High request never tries Pro.
- Any other level, such as `heavy` or `light`, is refused before anything is sent. A `--dry-run` preview does not check the level.

`--browser-model-strategy` sets how the picker is used: `select` (the default) chooses the requested model. New browser dispatches refuse both `current` and `ignore` before any picker change; only follow-ups use `current` to verify the model and thinking level already selected. The label ChatGPT shows does not prove which backend model answered.

`alcuin browser-health` opens a fresh tab and reports whether you are signed in and which model and thinking level are selected, without selecting anything or sending a prompt. Add `--json` for the result as JSON.

## Temporary Chat

Each new request opens a Temporary Chat. ChatGPT offers neither Deep Research nor image generation in Temporary Chat, so `--browser-research deep`, `--generate-image` and `--output` are refused before anything is sent. `--browser-research search` turns on web search.

## Web addresses in the prompt

Alcuin counts a send as made only when the message ChatGPT sends carries exactly your prompt. ChatGPT stores a prompt holding a web address, such as `https://example.com/a_b`, as escaped Markdown with the address made a link: `[https://example.com/a\_b](https://example.com/a\_b)`. Alcuin accepts that form in the sent message too, but only when decoding it gives your prompt exactly and each link's text and target are the address you typed. A message that differs in any other way leaves the send uncertain, with 'commitment is ambiguous (submission-witness-unavailable: unqualified-content)', and the prompt may still have reached ChatGPT: recover the session rather than sending it again ([Troubleshooting](troubleshooting.md#a-run-stopped-or-timed-out)).

With `--browser-research search`, ChatGPT adds a search token to the message and Alcuin does not decode that form, so a send whose prompt holds a web address stays uncertain. Put such addresses in an attached file instead.

## Files

`--file` takes files, folders and glob patterns; prefix a pattern with `!` to leave matching files out. Alcuin uploads the files as attachments rather than pasting them into the prompt:

| Option | Effect |
| --- | --- |
| `--browser-attachments auto` | The default: upload the files |
| `--browser-attachments always` | Upload the files |
| `--browser-attachments never` | Refuse the run if it has files, as pasted source cannot be checked |
| `--browser-bundle-files` | Upload every file in one bundle |
| `--browser-bundle-format auto`, `text` or `zip` | Bundle text files as one flattened text file, and use a ZIP when other files are present (`auto`), or force either |

Several text files are bundled into one upload by default. Each file must be under the size limit, 1 MB unless you set `--max-file-size-bytes`, `ORACLE_MAX_FILE_SIZE_BYTES` or `maxFileSizeBytes` ([Configuration](configuration.md)). A file that looks like it holds a credential is refused unless you name it with `--allow-secret-file <path>`.

Before Send, Alcuin checks that every attachment in the composer is one it uploaded. ChatGPT replaces a file's 'Remove <name>' control once the upload finishes processing, so Alcuin follows a file to a replacement whose label names the file the same way when nothing else could be it. If you remove Alcuin's attachment in its tab and attach a different file that the page labels the same way before Send, Alcuin sends that file; avoid editing the composer of a tab Alcuin is using.

Preview what a run would send, with each file's size, before sending it:

```sh
alcuin --engine browser --dry-run summary --files-report -p "Review the tree" --file "src/**/*.rs"
```

## The browser profile

Alcuin keeps its own ChatGPT sign-in in a profile at `~/.oracle/browser-profile`, separate from your everyday browser. `--browser-manual-login` uses that profile, so you can sign in once and later runs reuse it. On Windows runs use it by default; on Linux pass `--browser-manual-login`, or set `browser.manualLogin` to `true` in [your config](configuration.md). `--browser-manual-login-profile-dir <path>` or `ORACLE_BROWSER_PROFILE_DIR` uses another folder.

| Option | Effect |
| --- | --- |
| `--browser-keep-browser` | Leave the browser open after the run |
| `--browser-headless` | Run the browser without a window |
| `--browser-chrome-path <path>` | Use this browser executable; `CHROME_PATH` does the same |
| `--browser-max-concurrent-tabs <n>` | Most ChatGPT tabs open at once in one profile; further runs wait for a free tab |
| `--browser-slot-wait <duration>` | Longest a run may wait for a free tab before it starts, 2 hours by default; a run that waits longer stops with 'Timed out waiting for ChatGPT browser slot' and sends nothing |
| `--browser-tab <ref>` | Reuse an open ChatGPT tab, by `current`, target ID, URL or part of its title |
| `--browser-attach-running` | Use a browser you already started with remote debugging, instead of launching one |
| `--chatgpt-url <url>` | Open another ChatGPT address, such as a project's |
| `--browser-timeout <duration>` | Longest a run may wait for the answer, counted from the send, so time spent waiting for a free tab does not count |

`--browser-attach-running` cannot be combined with options that configure the browser Alcuin would otherwise launch, such as `--browser-manual-login`, `--browser-keep-browser` or `--browser-port`.

## More than one answer

- `--browser-follow-up <prompt>` sends another prompt in the same conversation after the first answer. Repeat it for more turns.
- `--followup <id>` continues a saved session later ([Sessions](sessions.md#continue-or-repeat-a-session)).
- `--browser-end-marker` asks ChatGPT to finish with a line unique to the run and saves an answer without it as `partial` ([Partial answers](sessions.md#partial-answers)). It needs one turn and a local browser.
- `--browser-archive auto`, `always` or `never` archives the ChatGPT conversation once Alcuin has saved the answer. `auto` archives only successful single-turn runs outside a project.

## Gemini

The fallback fires only when the first ChatGPT dispatch is uncertain and its bounded read-only recovery has expired; a certainly-unsent failure takes the fresh-tab ChatGPT retry and never switches. With the fallback configured or passed, a prompt ChatGPT may already have received is sent once to the second provider. `--browser-fallback none` always turns the switch off.

`--browser-fallback gemini` allows a single Gemini attempt after a qualifying ChatGPT failure and bounded read-only recovery. `--browser-provider gemini` opens Gemini directly. Both routes use a separate manual sign-in profile, `gemini-browser-profile` under `~/.oracle` (or under `ORACLE_HOME_DIR` when set), and require Temporary Chat, Gemini 4 Neon and High thinking. To sign in, run `alcuin --engine browser --browser-provider gemini --browser-input-timeout 5m -p "Reply with OK."` and sign in with a personal Google account in the window it opens; until the timeout, the run waits for Temporary Chat and then continues. This step follows the code and is not yet confirmed against a live sign-in. A Google account other than the first opens Gemini at `/u/<n>/app`, which is accepted; if the sign-in leaves the tab anywhere on gemini.google.com outside `/app` and `/u/<n>/app`, the run ends with 'Gemini app origin and top-level document are required' instead of waiting. Gemini accepts a new text prompt only. Alcuin verifies all 3 settings and the complete draft before clicking Send, then saves the answer from the original tab. It clicks the answer's Copy button and keeps the Markdown that Copy writes to the clipboard within 250 ms, with its list numbers, link URLs and code fences; Alcuin intercepts that write, so it does not reach your clipboard. Otherwise Alcuin saves the page's rendered plain text, which loses them.

## Grok

`--browser-fallback grok` consults grok.com once, in its own sign-in profile, after ChatGPT fails and Alcuin's read-only recovery of the ChatGPT answer has run out. `--browser-provider grok` asks Grok directly without opening ChatGPT. Grok takes text prompts only: a run that uploads files never falls back to Grok, and `--browser-provider grok` refuses `--file`.
