# alcuin

Ask ChatGPT about the source files you choose, and keep each answer as a durable session. This package installs the `alcuin` CLI and the `alcuin-mcp` server from the [Alcuin](https://github.com/yungSNAT/Alcuin) GitHub release of the same version. Each release from v0.3.0 carries it as `alcuin-<version>.tgz`; install it from the release (npm 12 and later refuse a tarball URL by default, so with them run `npm install -g --allow-remote=all <that URL>`):

```sh
npm install -g https://github.com/yungSNAT/Alcuin/releases/download/v<version>/alcuin-<version>.tgz
alcuin --help
```

The package holds no binaries and runs no install script. The first time you run `alcuin` or `alcuin-mcp`, it says on stderr that it is downloading the release archive for your platform, checks its SHA-256 against the checksum shipped inside this package, and keeps both binaries in a per-user cache (`%LOCALAPPDATA%\alcuin\npm` on Windows, `~/Library/Caches/alcuin/npm` on macOS, `$XDG_CACHE_HOME/alcuin/npm` or `~/.cache/alcuin/npm` on Linux). Later runs start them from the cache without checking them again, so the cache is trusted like the rest of your home folder. A checksum mismatch, a network error or an unsupported platform stops the run with a message and runs nothing. Each package version keeps its own folder in the cache and nothing removes older ones, or a `.partial-*` folder left by a run cut short; delete the cache folder whenever you like, and the next run downloads again.

Releases cover Linux on x64 and arm64 (glibc 2.39 or later; the launcher refuses musl or an older glibc before downloading), macOS on Apple silicon and Windows on x64; Node.js 20 or later runs the launcher. `ALCUIN_DOWNLOAD_URL` names a mirror folder holding the release archives; it must be HTTPS unless it is on this machine, must not hold a user name, password, query or fragment, and the checksum still comes from this package. A relative `XDG_CACHE_HOME` or `%LOCALAPPDATA%` is ignored, and a cache that would fall back to an empty or relative home folder (`HOME=` or `HOME=.`) stops the run with a message instead. On Windows, which delivers no SIGTERM, ending the launcher by force leaves the binary running until its input closes.

See the [install guide](https://github.com/yungSNAT/Alcuin/blob/main/docs/install.md) for the other routes and for checking the build provenance, and the [README](https://github.com/yungSNAT/Alcuin#readme) for signing in and first use.
