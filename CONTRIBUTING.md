# Contributing

Report bugs and request features in
[GitHub issues](https://github.com/yungSNAT/Alcuin/issues). For a suspected
security vulnerability, follow [SECURITY.md](SECURITY.md) instead of opening an
issue.

## Pull requests

Propose changes as a pull request against `main`. A change lands on `main` only
when the `check (ubuntu-latest)`, `check (windows-latest, 1/2)`,
`check (windows-latest, 2/2)` and `native-chrome` checks from
[ci.yml](.github/workflows/ci.yml), the `audit` check from
[audit.yml](.github/workflows/audit.yml) and the `Attribution policy` check
pass. The
attribution check fails a pull request whose title, commit trailers or
identities credit an AI tool.

Run what CI runs before opening one:

```bash
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo audit --deny warnings
```

New functionality and bug fixes come with automated tests, in `tests/` or the
module's `#[cfg(test)]` tests, run by `cargo test --locked` in CI.

Changes to the remote JSON canonical form or the notification preview should also
survive the fuzz targets in `fuzz/`, which CI runs for 5 minutes each every
Monday. They need a nightly toolchain and `cargo install cargo-fuzz`; run one
with `cargo +nightly fuzz run remote_json` (or `preview`). A crash leaves its
input in `fuzz/artifacts/`; turn it into a test before fixing it.

CI runs the offline tests only. Tests that need a signed-in browser or a live
provider are marked `#[ignore]` and run only on request, with your own
accounts. One ignored test needs only an installed Chrome: CI's `native-chrome`
job runs it, and
`cargo test --locked native_temporary_chat_predicate_and_retained_send_guard -- --ignored`
runs it locally.

## Releases

Set the new `version` in `Cargo.toml` and `Cargo.lock`, and the plugin entry's
`version` and `ref` in `.claude-plugin/marketplace.json`, date its `CHANGELOG.md`
heading and merge that change. Then push a tag `v<version>` on the merge commit.
[release.yml](.github/workflows/release.yml) refuses a tag that does not match
`Cargo.toml`, builds `alcuin` and `alcuin-mcp` for Linux, macOS and Windows, bundles
`alcuin-mcp` as `alcuin.mcpb` from `packaging/mcpb/manifest.json`, attests the
archives and publishes the release. A pull request that changes the workflow or
that manifest builds and bundles without publishing.

The release also carries `alcuin-<version>.tgz`, the npm launcher in `npm/alcuin`
packed with that release's archive checksums. Nothing publishes it to npm, and the
checked-in `npm/alcuin/package.json` is private and only a tag push packs it public,
so `npm publish` refuses a checkout and a manual or pull request run's package (whose
checksums match no release archive). To publish, download the tag's
`alcuin-<version>.tgz` from the release, check it with
`gh attestation verify alcuin-<version>.tgz --repo yungSNAT/Alcuin`, then run
`npm publish alcuin-<version>.tgz --access public`.

After the release publishes, set the version in the 3 `url` lines of
`Formula/alcuin.rb` and their `sha256` lines from the release's `.tar.gz.sha256` files for
`aarch64-apple-darwin`, `aarch64-unknown-linux-gnu` and `x86_64-unknown-linux-gnu`.
[homebrew.yml](.github/workflows/homebrew.yml) installs, tests and audits the
formula on that pull request.
