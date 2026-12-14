# agent-wrapped

Fast native Rust year-in-review usage card generator for **Claude Code**, **Codex**, and **Antigravity** on Windows x64.

`agent-wrapped` scans local session files in parallel, computes annual token, session, streak, project, and model statistics, saves `1500x1400` PNG summary cards to `./wrapped-output/`, and pushes all generated cards into Windows `Win+V` Clipboard History without slowing down CLI completion.

## Features

- **Single Command for Three Coding Agents**: Run `agent-wrapped` once (`npx @vvittgenstein/agent-wrapped`) to scan `~/.claude`, `~/.codex`, and `~/.gemini` concurrently in native Rust.
- **Graceful Partial Installation Support**: Machines with only 1 or 2 of the supported clients installed (or zero activity for a given client in the target year) skip missing clients cleanly and exit with status code `0`.
- **High-Resolution PNG Output**: Renders crisp `1500x1400` PNG cards with embedded `IBM Plex Mono` typography to `./wrapped-output/` by default.
- **Windows `Win+V` Multi-Card Clipboard History**: Automatically ingests all generated cards in `Claude Code -> Codex -> Antigravity` order into Windows `Win+V` Clipboard History via a zero-blocking background helper, leaving the final generated card at the top of the clipboard for immediate `Ctrl+V` pasting.
- **Portable Baseline x64 with Runtime SIMD Dispatch**: Runs safely on any `win32-x64` processor while dispatching AVX2 and BMI2 fast paths automatically on supported modern CPUs.

## Requirements

- **Operating System**: Windows 10 or Windows 11 (`win32-x64`)
- **Node.js**: `>= 18.0.0` (when running via `npx` or installing via `npm`)

## Quick Start

Run directly without global installation:

```powershell
npx @vvittgenstein/agent-wrapped
```

Add `-t` to generate only the daily token rate chart for up to 360 days.

```powershell
npx @vvittgenstein/agent-wrapped -t
```

Or install globally:

```powershell
npm install -g @vvittgenstein/agent-wrapped
agent-wrapped
```

After installation, run `agent-wrapped -t` for the same chart.

## Usage

### Parallel All-Client Mode (Default)

```powershell
# Generate cards for the current year into ./wrapped-output/ and copy to Win+V
agent-wrapped

# Generate cards for a specific year
agent-wrapped --year 2026

# Write PNG files to a custom output folder
agent-wrapped --out-dir ./cards

# Copy generated cards to clipboard only (skip writing PNG files to disk)
agent-wrapped --no-save

# Write PNG files to disk without modifying the system clipboard
agent-wrapped --no-clipboard

# Wait for multi-card Win+V clipboard history ingestion synchronously before exiting
agent-wrapped --sync-clipboard

# Bypass the incremental stat cache and run a full cold scan
agent-wrapped --no-cache

# Emit structured JSON execution timings and per-client outcomes
agent-wrapped --json-timings
```

### Daily token rate

```powershell
npx @vvittgenstein/agent-wrapped -t
agent-wrapped --token-rate --year 2026 --csv --svg --no-clipboard
```

`-t` (or `--token-rate`) generates one 1500x1400 PNG under `wrapped-output/token-rate/`. It uses the same output directory, clipboard, cache and timing options as the annual cards. Add `--csv` for daily counts, elapsed seconds, raw and smoothed rates, weights and coverage, or `--svg` for a vector copy. Both exports require file output. Running without `-t` still generates the annual cards.

The chart shows daily average consumption in tokens per second for GPT, Claude, Gemini and their sum. Each client supplies its deduplicated usage counters. The model ID determines the series, including Claude calls made in Antigravity. Unidentified models and other model families are excluded.

The chart and CSV cover up to the last 360 calendar days in the selected year, including today or December 31 for a past year. Shorter histories begin on the first recorded day. Totals, peaks and smoothing use only this period. The denominator is the duration of each local day, including daylight saving changes, or elapsed time today.

The curves use a centered three-day weighted mean (25%, 50%, 25%) and a square-root vertical scale labeled in tokens per second. Weights are renormalized at edges, gaps and the first use of each family. The peak is the highest smoothed total. Totals in the summary boxes use the original counts.

Days without usage details are blank. Open circles mark partial totals where Claude activity exists without corresponding usage details. Claude history and the activity calendar provide dates only. A single empty Claude date between two such gaps is marked `inferred_claude_gap` in the CSV. No missing counts are estimated.

### Single-Client Subcommands

Generate or inspect a single client directly (`cc`, `codex`, or `antigravity`):

```powershell
# Render a single client card directly to a specific PNG path
agent-wrapped cc --year 2026 -o ./cc-2026.png
agent-wrapped codex --year 2026 -o ./codex-2026.png
agent-wrapped antigravity --year 2026 -o ./antigravity-2026.png

# Output computed annual statistics as JSON without rendering an image
agent-wrapped cc --json
agent-wrapped codex --json
agent-wrapped antigravity --json
```

Supported subcommand aliases: `claude` for `cc`, `agy` for `antigravity`, and `all` for parallel three-client execution.

## Privacy and Local Cache

- **100% Offline Execution**: `agent-wrapped` reads local session metadata and token counters directly from `~/.claude`, `~/.codex`, and `~/.gemini`. Zero network requests are made at runtime, and zero prompt text, source code, or usage metrics are transmitted anywhere.
- **Incremental Local Cache**: Parsed file summaries keyed by file size and modification timestamp are cached locally under `%LOCALAPPDATA%\wrapped\cache\` to keep repeat runs under a few tens of milliseconds. Pass `--no-cache` to bypass the cache for a full cold rescan.

## Building from Source

Building from source requires the Rust stable toolchain targeting `x86_64-pc-windows-msvc`:

```powershell
cargo test
cargo build --release
Copy-Item target\release\agent-wrapped.exe vendor\agent-wrapped.exe -Force
```

## License and Trademark Disclaimer

- **Code License**: Original code in this repository is licensed under the [MIT License](LICENSE) (`Copyright (c) 2026 VVittgenstein`).
- **Fonts and Third-Party Libraries**: Embedded `IBM Plex Mono` fonts (`SIL Open Font License, Version 1.1`), upstream wrapped attribution, and statically linked Rust/C library notices are documented in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and [assets/fonts/OFL.txt](assets/fonts/OFL.txt).
- **Trademarks**: `Claude` and `Claude Code` are trademarks of Anthropic, PBC. `OpenAI` and `Codex` are trademarks of OpenAI. `Google`, `Gemini`, and `Antigravity` are trademarks of Google LLC. Third-party trademarks and product icons remain the property of their respective owners, are excluded from MIT sublicensing, and are used solely for factual product identification in user-generated local statistics cards. This project is an independent tool with no affiliation, endorsement, or sponsorship from Anthropic, PBC, OpenAI, or Google LLC.
