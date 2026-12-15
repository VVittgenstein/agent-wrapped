# agent-wrapped

Generate year-in-review PNG cards for **Claude Code**, **Codex**, and **Antigravity** on Windows, Linux, and macOS.

`agent-wrapped` scans local session files in parallel and summarizes tokens, sessions, streaks, projects, and models. It skips clients with no activity in the selected year.

## Quick Start

With Node.js 18 or later and npm, run the same command on all five platforms. Add `-t` to include a daily token rate chart covering up to 360 days.

```sh
npx @vvittgenstein/agent-wrapped
npx @vvittgenstein/agent-wrapped -t
```

By default, the command saves `1500x1400` PNG cards under `./wrapped-output/`. Linux and macOS write files without a desktop session. Windows also copies images to the clipboard unless you pass `--no-clipboard`.

To pin this release, run `npx @vvittgenstein/agent-wrapped@1.2.0`. For a global install, keep npm's optional dependencies enabled so it can install the matching native executable.

```sh
npm install -g @vvittgenstein/agent-wrapped
agent-wrapped -t
```

## Supported Platforms

| Host | Target ID | Rust target |
|---|---|---|
| Windows x64 | `win32-x64` | `x86_64-pc-windows-msvc` |
| Linux x64 (glibc) | `linux-x64-gnu` | `x86_64-unknown-linux-gnu` |
| Linux arm64 (glibc) | `linux-arm64-gnu` | `aarch64-unknown-linux-gnu` |
| macOS Intel | `darwin-x64` | `x86_64-apple-darwin` |
| macOS Apple Silicon | `darwin-arm64` | `aarch64-apple-darwin` |

The npm launcher selects the package for the OS and architecture of the running Node.js process. Each native executable embeds the IBM Plex Mono fonts and runs independently of Node.js.

- **Linux**. The prebuilt 1.2.0 binaries for x64 and arm64 require glibc 2.39 or later. The launcher checks the installed version against the native package's `glibcRequired` field. It rejects older versions, musl, and unidentified C libraries.
- **macOS** builds are separate for Intel and Apple Silicon. The test workflow targets macOS 15 on both architectures. Compatibility with untested macOS versions is not guaranteed.

### Standalone Downloads

From the GitHub release, download `agent-wrapped-1.2.0-<ID>.tar.gz` for the target ID above and `SHA256SUMS.txt`. Before extracting, compare the archive's SHA-256 hash with the entry for that exact filename. For example, on Linux x64, run the following in the download directory.

```sh
sha256sum agent-wrapped-1.2.0-linux-x64-gnu.tar.gz
```

On macOS, use `shasum -a 256` with the archive filename. In Windows PowerShell, use `Get-FileHash -Algorithm SHA256` with the filename. If the hashes match, extract the archive and run `./agent-wrapped` on Linux or macOS, or `.\agent-wrapped.exe` on Windows.

## Usage

### Parallel All-Client Mode (Default)

Cards go under `./wrapped-output/` by default, in one subdirectory per client. Set `WRAPPED_OUT_DIR` to change the root or pass `--out-dir` to override it for one run.

```sh
# Generate cards for the current year
agent-wrapped

# Generate cards for a specific year
agent-wrapped --year 2026

# Write PNG files to a custom output folder
agent-wrapped --out-dir ./cards

# Save PNGs without modifying the clipboard (already the default on Linux and macOS)
agent-wrapped --no-clipboard

# Bypass the incremental cache and run a full scan
agent-wrapped --no-cache

# Emit structured JSON execution timings and per-client outcomes
agent-wrapped --json-timings

# Render and report timings without saving PNGs or copying to the clipboard
agent-wrapped --no-save --no-clipboard --json-timings
```

On **Windows**, `--no-save` alone sends cards to the clipboard. With Clipboard History enabled, a background process copies multiple cards in order, with the optional token rate chart last. Use `Win+V` to choose a card or `--sync-clipboard` to wait for the copies to finish. With history disabled, only the last image is copied.

On **Linux and macOS**, clipboard output is unavailable. The command rejects `--sync-clipboard` and requires `--no-clipboard` whenever you pass `--no-save`.

### Daily token rate

```sh
agent-wrapped -t
agent-wrapped --token-rate --year 2026 --no-clipboard
```

`-t` (or `--token-rate`) adds a 1500x1400 PNG in `wrapped-output/token-rate/` to the annual cards. All images share one timestamp and use the same scan. Without `-t`, the command generates the annual cards alone. The chart requires at least one supported model with usage data.

The chart shows daily average consumption in tokens per second for GPT, Claude, Gemini and their sum. Each client supplies its deduplicated usage counters. The model ID determines the series, including Claude calls made in Antigravity. Unidentified models and other model families are excluded.

The chart covers up to the last 360 calendar days in the selected year, including today or December 31 for a past year. Shorter histories begin on the first recorded day. Totals, peaks and smoothing use only this period. The denominator is the duration of each local day, including daylight saving changes, or elapsed time today.

The curves use a centered three-day weighted mean (25%, 50%, 25%) and a square-root vertical scale labeled in tokens per second. Weights are renormalized at edges, gaps and the first use of each family. The peak is the highest smoothed total. Totals in the summary boxes use the original counts.

Days without usage details are blank. Open circles mark partial totals where Claude activity exists without corresponding usage details. Claude history and the activity calendar provide dates only. A single empty Claude date between two such gaps also counts as a gap. No missing counts are estimated.

### Single-Client Subcommands

Use `-o` to name a single PNG file. Without `-o`, Linux and macOS save the card in the client's output subdirectory without prompting. Windows offers to save it in your home directory when standard input is a terminal. On Windows, add `--no-clipboard` to skip copying the image even when `-o` is set.

```sh
# Render a single client card directly to a specific PNG path
agent-wrapped cc --year 2026 -o ./cc-2026.png
agent-wrapped codex --year 2026 -o ./codex-2026.png
agent-wrapped antigravity --year 2026 -o ./antigravity-2026.png

# Output computed annual statistics as JSON without rendering an image
agent-wrapped cc --json
agent-wrapped codex --json
agent-wrapped antigravity --json
```

`claude` is an alias for `cc`, and `agy` is an alias for `antigravity`. Use `all` for the default parallel run.

## Privacy and Local Cache

The native scanner and renderer work offline. By default, the scanner looks for Claude Code data under `~/.config/claude` and `~/.claude`, Codex data under `~/.codex`, and Antigravity data under `~/.gemini`. Installing packages with npm or running `npx` may download files.

The scanner reuses local file summaries based on file size and modification time. Set `WRAPPED_CACHE_DIR` to override the cache directory or pass `--no-cache` to skip reading and writing the incremental cache.

The first run after upgrading to 1.2.0 may rebuild cached summaries from earlier versions. Changing a client's data directory or the local time zone can also invalidate cached results and trigger a rescan.

| Platform | Default cache directory |
|---|---|
| Windows | `%LOCALAPPDATA%\wrapped\cache` |
| Linux | `$XDG_CACHE_HOME/wrapped` if `XDG_CACHE_HOME` is absolute, otherwise `$HOME/.cache/wrapped` |
| macOS | `$HOME/Library/Caches/wrapped` |

## Building from Source

Use stable Rust for the native host target above and a C toolchain for bundled SQLite and Zstandard. Run from the repository root.

```sh
cargo test --locked
cargo build --release --locked
cargo run --release --locked -- -t --no-clipboard
```

The default release path is `target/release/agent-wrapped` (`agent-wrapped.exe` on Windows). Substitute your `CARGO_TARGET_DIR` for `target` if set.

### Local Verification

The npm tests install local archives offline and use a temporary registry on `127.0.0.1` to check that `npx` downloads only the root and matching native archives with an empty cache. Set `AGENT_WRAPPED_TEST_BINARY` to test a fresh native build. CI requires this setting. Local runs can omit it to use Node.js as a stand-in.

The Python 3.10+ acceptance test uses synthetic sessions, a private cache, and `--no-clipboard`. On Linux and macOS, run both checks from the repository root.

```sh
AGENT_WRAPPED_TEST_BINARY=target/release/agent-wrapped node --test tests/npm.test.mjs
python3 tests/cross_platform.py --binary target/release/agent-wrapped --iterations 5
```

On Windows x64, use PowerShell to compare a fresh build with `vendor/agent-wrapped.exe`. That file is the historical Windows 1.1.2 baseline for regression tests. The 1.2.0 launcher uses the native npm package.

```powershell
$env:AGENT_WRAPPED_TEST_BINARY = 'target\release\agent-wrapped.exe'
node --test tests/npm.test.mjs
python tests/cross_platform.py --binary $env:AGENT_WRAPPED_TEST_BINARY --baseline vendor/agent-wrapped.exe --iterations 5
```

The JSON report includes PNG hashes and timings for full and cached scans with and without `-t`. Add `--large` for larger synthetic logs. With `--baseline`, statistics must agree and corresponding PNGs must match byte for byte. Timing differences do not determine pass or fail.

The [native test workflow](.github/workflows/platforms.yml) defines jobs for all five hosts, including Linux binary checks for required glibc versions. Desktop `Win+V` behavior needs separate verification.

### Local npm Packaging

The root package contains the launcher, metadata, and documentation. It pins five optional `@vvittgenstein/agent-wrapped-<ID>` packages to its own version. The matching native package is required at runtime. Keep optional dependencies enabled (`--include=optional`) when installing local tarballs.

Use a fresh release executable for each target. The packer rejects the legacy `vendor/agent-wrapped.exe`. For example, on Linux x64 with glibc, create the root and matching native archives in separate directories.

```sh
out=$(mktemp -d)
node scripts/pack-npm.mjs --target root --out-dir "$out/root"
node scripts/pack-npm.mjs --target linux-x64-gnu --binary target/release/agent-wrapped --out-dir "$out/linux-x64-gnu"
```

Each invocation writes one local `.tgz` and prints a JSON summary with its SHA-256 hash. For Linux, the packer reads the glibc requirements from the executable and records `glibcRequired` in the native manifest and summary. Both archives include `LICENSE` and `THIRD_PARTY_NOTICES.md`.

To check the Linux x64 example offline, switch to a separate, empty npm project in the same shell. Install both archives together so npm can resolve the matching local version.

```sh
npm install --offline --ignore-scripts --no-package-lock --include=optional "$out/root/"*.tgz "$out/linux-x64-gnu/"*.tgz
npx --offline @vvittgenstein/agent-wrapped --version
```

## License and Trademark Disclaimer

- **Code License**: Original code in this repository is licensed under the [MIT License](LICENSE) (`Copyright (c) 2026 VVittgenstein`).
- **Fonts and Third-Party Libraries**: Embedded `IBM Plex Mono` fonts (`SIL Open Font License, Version 1.1`), upstream wrapped attribution, and statically linked Rust/C library notices are documented in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and [assets/fonts/OFL.txt](assets/fonts/OFL.txt).
- **Trademarks**: `Claude` and `Claude Code` are trademarks of Anthropic, PBC. `OpenAI` and `Codex` are trademarks of OpenAI. `Google`, `Gemini`, and `Antigravity` are trademarks of Google LLC. Third-party trademarks and product icons remain the property of their respective owners, are excluded from MIT sublicensing, and are used solely for factual product identification in user-generated local statistics cards. This project is an independent tool with no affiliation, endorsement, or sponsorship from Anthropic, PBC, OpenAI, or Google LLC.
