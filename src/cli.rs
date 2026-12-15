use crate::antigravity::{check_antigravity_data_exists, collect_antigravity_stats};
use crate::cc::{check_cc_data_exists, collect_cc_stats};
#[cfg(windows)]
use crate::clipboard_win::{
    copy_png_and_rgba_to_clipboard, is_clipboard_history_enabled, push_rendered_cards_in_process,
    run_internal_clipboard_pusher_from_stdin, spawn_background_clipboard_pusher,
};
use crate::codex::{check_codex_data_exists, collect_codex_stats};
#[cfg(windows)]
use crate::common::user_home_dir;
use crate::common::{
    format_cost_full, format_number_compact, CardKind, CollectOptions, UnifiedCardStats,
};
use crate::dates::{
    build_weekday_activity, format_date_long, format_local_stamp_now, utc_ms_to_local_ymd,
};
use crate::render::{render_card, RenderedCard};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
#[cfg(windows)]
use std::io::IsTerminal;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliDispatch {
    #[cfg(windows)]
    InternalClipboardPush,
    All(Vec<String>),
    Single(CardKind, Vec<String>),
}

/// Classifies raw process arguments (`raw_args[0]` = `argv[0]`, `raw_args[1..]` = CLI args):
/// 1) Windows only: `--internal-clipboard-push` -> internal background `Win+V` pusher
/// 2) Explicit subcommand (`cc`|`claude`, `codex`, `antigravity`|`agy`, `all`)
/// 3) `argv[0]` stem fallback (`cc-wrapped*`, `codex-wrapped*`, `antigravity-wrapped*`, else `all`)
pub fn classify_cli_args(raw_args: &[String]) -> CliDispatch {
    #[cfg(windows)]
    if raw_args.get(1).map(String::as_str) == Some("--internal-clipboard-push") {
        return CliDispatch::InternalClipboardPush;
    }

    match split_cli_args(raw_args) {
        (Some(kind), args) => CliDispatch::Single(kind, args.to_vec()),
        (None, args) => CliDispatch::All(args.to_vec()),
    }
}

fn split_cli_args<T: AsRef<OsStr>>(raw_args: &[T]) -> (Option<CardKind>, &[T]) {
    let rest = raw_args.get(1..).unwrap_or_default();
    if let Some((sub, tail)) = rest.split_first() {
        match sub.as_ref().to_str() {
            Some("cc" | "claude") => return (Some(CardKind::Cc), tail),
            Some("codex") => return (Some(CardKind::Codex), tail),
            Some("antigravity" | "agy") => return (Some(CardKind::Antigravity), tail),
            Some("all") => return (None, tail),
            _ => {}
        }
    }

    let stem = raw_args
        .first()
        .and_then(|a0| Path::new(a0.as_ref()).file_stem())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let stem = stem.as_encoded_bytes();
    let kind = if stem.starts_with(b"cc-wrapped") {
        Some(CardKind::Cc)
    } else if stem.starts_with(b"codex-wrapped") {
        Some(CardKind::Codex)
    } else if stem.starts_with(b"antigravity-wrapped") {
        Some(CardKind::Antigravity)
    } else {
        None
    };
    (kind, rest)
}

pub fn run_from_env() -> ExitCode {
    let raw_args: Vec<_> = std::env::args_os().collect();
    #[cfg(windows)]
    if raw_args.get(1).is_some_and(|arg| arg == "--internal-clipboard-push") {
        return run_internal_clipboard_pusher_from_stdin();
    }
    let (kind, args) = split_cli_args(&raw_args);
    run_cli(kind, args)
}

pub fn run_single_tool_cli(kind: CardKind) -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    run_cli(Some(kind), &args)
}

pub fn run_all_parallel_cli() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    run_cli(None, &args)
}

fn run_cli(kind: Option<CardKind>, args: &[OsString]) -> ExitCode {
    let env = RunEnv::from_process();
    let mut out = io::stdout();
    let mut err = io::stderr();
    match kind {
        Some(kind) => run_single_tool_with_env(kind, args, &env, &mut out, &mut err),
        None => run_all_parallel_with_env(args, &env, &mut out, &mut err),
    }
}

// Strip only the ASCII option prefix. A Unix path can contain arbitrary non-NUL bytes.
fn inline_path<'a>(arg: &'a OsStr, prefix: &str) -> Option<&'a OsStr> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        arg.as_bytes()
            .strip_prefix(prefix.as_bytes())
            .map(OsStr::from_bytes)
    }
    #[cfg(not(unix))]
    {
        arg.to_str()?.strip_prefix(prefix).map(OsStr::new)
    }
}

fn nonblank_path(path: &OsStr) -> bool {
    !path.to_str().is_some_and(|s| s.trim().is_empty())
}

fn parse_year_value(raw: impl AsRef<OsStr>) -> Result<i32, String> {
    let raw = raw.as_ref().to_str().ok_or("Invalid year: expected UTF-8")?;
    match raw.parse::<i32>() {
        Ok(y) if y >= 2020 => Ok(y),
        _ => Err(format!("Invalid year: {} (must be >= 2020)", raw)),
    }
}

fn path_has_node_modules(path: &Path) -> bool {
    path.components().any(|comp| match comp {
        Component::Normal(s) => s.to_string_lossy().eq_ignore_ascii_case("node_modules"),
        _ => false,
    })
}

/// Resolves the output root for `all` and default single-client PNGs on Unix:
/// 1) Explicit CLI `--out-dir` / `-o` / `-OutRoot` or `WRAPPED_OUT_DIR`
/// 2) Windows only: local `Wrapped.bat` layout outside `node_modules` -> `<exe_dir>/../output`
/// 3) `<cwd>/wrapped-output`
fn resolve_output_root(
    cli_out_dir: Option<&Path>,
    env_out_dir: Option<&Path>,
    exe_path: Option<&Path>,
    cwd: &Path,
) -> PathBuf {
    if let Some(p) = cli_out_dir {
        return p.to_path_buf();
    }
    if let Some(p) = env_out_dir {
        return p.to_path_buf();
    }
    if let Some(exe) = exe_path.filter(|_| cfg!(windows)) {
        if let Some(exe_dir) = exe.parent() {
            if !path_has_node_modules(exe_dir) {
                if let Some(parent_root) = exe_dir.parent() {
                    if parent_root.join("Wrapped.bat").is_file() {
                        return parent_root.join("output");
                    }
                }
            }
        }
    }
    cwd.join("wrapped-output")
}

fn card_file_name(kind: CardKind, year: i32, stamp: &str) -> String {
    format!("{}-wrapped_{}_{}.png", kind.key(), year, stamp)
}

/// Returns `Some(index.ts)` iff `<exe_dir>` has no `node_modules` component AND sibling
/// `{cc,codex}-wrapped-noyrlimit/src/index.ts` exists on disk.
fn resolve_web_dashboard_script(kind: CardKind, exe_path: Option<&Path>) -> Option<PathBuf> {
    let sub_repo = match kind {
        CardKind::Cc => "cc-wrapped-noyrlimit",
        CardKind::Codex => "codex-wrapped-noyrlimit",
        CardKind::Antigravity => return None,
    };
    let exe_dir = exe_path?.parent()?;
    if path_has_node_modules(exe_dir) {
        return None;
    }
    let wrapped_root = exe_dir.parent()?;
    let script = wrapped_root.join(sub_repo).join("src").join("index.ts");
    if script.is_file() {
        Some(script)
    } else {
        None
    }
}

fn empty_zeroed_card_stats(
    kind: CardKind,
    year: i32,
    now_ms: i64,
    now_local_ymd: (i32, u32, u32),
) -> UnifiedCardStats {
    UnifiedCardStats {
        kind,
        year,
        first_session_ms: now_ms,
        first_session_formatted: format_date_long(
            now_local_ymd.0,
            now_local_ymd.1,
            now_local_ymd.2,
        ),
        days_since_first_session: 0,
        total_sessions: 0,
        total_messages: 0,
        total_projects: 0,
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_tokens: 0,
        total_cache_read_tokens: 0,
        total_cache_write_tokens: 0,
        total_reasoning_tokens: 0,
        total_tool_calls: 0,
        total_web_search_requests: 0,
        peak_context_window: 0,
        cache_hit_rate: 0.0,
        total_cost: 0.0,
        has_usage_cost: false,
        top_models: Vec::new(),
        top_providers: Vec::new(),
        max_streak: 0,
        current_streak: 0,
        max_streak_days: BTreeSet::new(),
        daily_activity: BTreeMap::new(),
        most_active_day: None,
        weekday_activity: build_weekday_activity([0u64; 7]),
        insights: Vec::new(),
    }
}

fn run_single_tool_with_env(
    kind: CardKind,
    args: &[OsString],
    env: &RunEnv,
    out_buf: &mut dyn Write,
    err_buf: &mut dyn Write,
) -> ExitCode {
    let base_opts = match kind {
        CardKind::Cc => &env.cc_opts,
        CardKind::Codex => &env.codex_opts,
        CardKind::Antigravity => &env.agy_opts,
    };
    let mut year_arg: Option<i32> = None;
    let mut output_path: Option<PathBuf> = None;
    #[cfg(windows)]
    let mut no_clipboard = false;
    let mut no_cache = base_opts.no_cache;
    let mut json_out = false;
    let mut web_script_to_run: Option<PathBuf> = None;

    let web_script_available = resolve_web_dashboard_script(kind, env.exe_path.as_deref());

    let mut i = 0;
    while i < args.len() {
        if let Some(path) = inline_path(&args[i], "--output=") {
            output_path = Some(path.into());
            i += 1;
            continue;
        }
        let Some(arg) = args[i].to_str() else {
            let _ = writeln!(err_buf, "Invalid option: expected UTF-8");
            return ExitCode::FAILURE;
        };
        match arg {
            "-h" | "--help" => {
                print_single_help(kind, web_script_available.is_some(), out_buf);
                return ExitCode::SUCCESS;
            }
            "-v" | "--version" => {
                let _ = writeln!(out_buf, "agent-wrapped ({}) v{}", kind.key(), VERSION);
                return ExitCode::SUCCESS;
            }
            "-y" | "--year" | "-Year" => {
                i += 1;
                if i >= args.len() {
                    let _ = writeln!(err_buf, "Missing value for --year");
                    return ExitCode::from(1);
                }
                match parse_year_value(&args[i]) {
                    Ok(y) => year_arg = Some(y),
                    Err(msg) => {
                        let _ = writeln!(err_buf, "{}", msg);
                        return ExitCode::from(1);
                    }
                }
            }
            "-o" | "--output" => {
                i += 1;
                if i >= args.len() {
                    let _ = writeln!(err_buf, "Missing value for --output");
                    return ExitCode::from(1);
                }
                output_path = Some(PathBuf::from(&args[i]));
            }
            #[cfg(windows)]
            "--no-clipboard" | "-NoClipboard" => no_clipboard = true,
            #[cfg(not(windows))]
            "--no-clipboard" | "-NoClipboard" => {}
            "--no-cache" | "-NoCache" => no_cache = true,
            "--json" => json_out = true,
            "-w" | "--web" => {
                if let Some(ref script) = web_script_available {
                    web_script_to_run = Some(script.clone());
                } else {
                    let _ = writeln!(
                        err_buf,
                        "Unknown option: {} (--web is unavailable in standalone builds; use --json)",
                        arg
                    );
                    return ExitCode::from(1);
                }
            }
            other => {
                if let Some(rest) = other.strip_prefix("--year=") {
                    match parse_year_value(rest) {
                        Ok(y) => year_arg = Some(y),
                        Err(msg) => {
                            let _ = writeln!(err_buf, "{}", msg);
                            return ExitCode::from(1);
                        }
                    }
                } else {
                    let _ = writeln!(err_buf, "Unknown option: {}", other);
                    return ExitCode::from(1);
                }
            }
        }
        i += 1;
    }

    if let Some(ref script) = web_script_to_run {
        return delegate_web_dashboard(script, year_arg, err_buf);
    }

    let mut opts = base_opts.clone();
    opts.no_cache = no_cache;
    let now_ms = opts.effective_now_ms();
    let now_local_ymd = utc_ms_to_local_ymd(now_ms);
    let requested_year = year_arg.unwrap_or(now_local_ymd.0);

    if requested_year > now_local_ymd.0 {
        if json_out {
            let empty = empty_zeroed_card_stats(kind, requested_year, now_ms, now_local_ymd);
            if let Ok(s) = serde_json::to_string_pretty(&empty) {
                let _ = writeln!(out_buf, "{}", s);
                return ExitCode::SUCCESS;
            }
            return ExitCode::from(1);
        }
        let _ = writeln!(
            out_buf,
            "{} Wrapped {} is not available yet.",
            kind.display_name(),
            requested_year
        );
        return ExitCode::SUCCESS;
    }

    let data_exists = match kind {
        CardKind::Cc => check_cc_data_exists(&opts),
        CardKind::Codex => check_codex_data_exists(&opts),
        CardKind::Antigravity => check_antigravity_data_exists(&opts),
    };
    if !data_exists {
        if json_out {
            let empty = empty_zeroed_card_stats(kind, requested_year, now_ms, now_local_ymd);
            match serde_json::to_string_pretty(&empty) {
                Ok(s) => {
                    let _ = writeln!(out_buf, "{}", s);
                    return ExitCode::SUCCESS;
                }
                Err(e) => {
                    let _ = writeln!(err_buf, "Serialization error: {}", e);
                    return ExitCode::from(1);
                }
            }
        }
        let dir_hint = match kind {
            CardKind::Cc => "~/.claude",
            CardKind::Codex => "~/.codex",
            CardKind::Antigravity => "~/.gemini",
        };
        let _ = writeln!(out_buf, "{} data not found in {}", kind.display_name(), dir_hint);
        return ExitCode::SUCCESS;
    }

    let stats_res = match kind {
        CardKind::Cc => collect_cc_stats(requested_year, &opts),
        CardKind::Codex => collect_codex_stats(requested_year, &opts),
        CardKind::Antigravity => collect_antigravity_stats(requested_year, &opts),
    };
    let stats = match stats_res {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err_buf, "Error: {}", e);
            return ExitCode::from(1);
        }
    };

    if json_out {
        match serde_json::to_string_pretty(&stats) {
            Ok(s) => {
                let _ = writeln!(out_buf, "{}", s);
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                let _ = writeln!(err_buf, "Serialization error: {}", e);
                return ExitCode::from(1);
            }
        }
    }

    if stats.is_empty_for_cli() {
        let _ = writeln!(
            out_buf,
            "No {} activity found for {}",
            kind.display_name(),
            requested_year
        );
        return ExitCode::SUCCESS;
    }

    print_terminal_summary(&stats, out_buf);

    let rendered = match render_card(&stats, now_local_ymd) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err_buf, "Error generating image: {}", e);
            return ExitCode::from(1);
        }
    };

    #[cfg(windows)]
    if !no_clipboard {
        match copy_png_and_rgba_to_clipboard(
            &rendered.png,
            &rendered.rgba,
            rendered.width,
            rendered.height,
        ) {
            Ok(()) => {
                let _ = writeln!(out_buf, "Automatically copied image to clipboard!");
            }
            Err(e) => {
                let _ = writeln!(out_buf, "Clipboard unavailable: {}", e);
            }
        }
    }

    let out = match output_path {
        Some(path) => path,
        #[cfg(windows)]
        None => return prompt_to_save(kind, requested_year, &rendered.png, out_buf, err_buf),
        #[cfg(not(windows))]
        None => env
            .output_root(None)
            .join(kind.key())
            .join(card_file_name(kind, requested_year, &format_local_stamp_now())),
    };
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    if let Err(e) = fs::write(&out, &rendered.png) {
        let _ = writeln!(err_buf, "Failed to save {}: {}", out.display(), e);
        return ExitCode::from(1);
    }
    let _ = writeln!(out_buf, "Saved to {}", out.display());
    ExitCode::SUCCESS
}

#[cfg(windows)]
fn prompt_to_save(
    kind: CardKind,
    year: i32,
    png: &[u8],
    out_buf: &mut dyn Write,
    err_buf: &mut dyn Write,
) -> ExitCode {
    let default_filename = format!("{}-wrapped-{}.png", kind.key(), year);

    if !io::stdin().is_terminal() {
        let _ = writeln!(out_buf, "Cancelled");
        return ExitCode::SUCCESS;
    }

    let _ = write!(out_buf, "Save image to ~/{}? [Y/n]: ", default_filename);
    let _ = out_buf.flush();
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        let _ = writeln!(out_buf, "Cancelled");
        return ExitCode::SUCCESS;
    }
    let trimmed = answer.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "y" || trimmed == "yes" {
        if let Some(home) = user_home_dir() {
            let dest = home.join(&default_filename);
            match fs::write(&dest, png) {
                Ok(()) => {
                    let _ = writeln!(out_buf, "Saved to {}", dest.display());
                }
                Err(e) => {
                    let _ = writeln!(err_buf, "Failed to save: {}", e);
                }
            }
        }
    } else {
        let _ = writeln!(out_buf, "Cancelled");
    }

    ExitCode::SUCCESS
}

fn print_single_help(kind: CardKind, has_web: bool, out_buf: &mut dyn Write) {
    let _ = writeln!(out_buf, "agent-wrapped ({}) v{}\n", kind.key(), VERSION);
    let _ = writeln!(
        out_buf,
        "Generate your {} year-in-review stats card.\n",
        kind.display_name()
    );
    let _ = writeln!(out_buf, "USAGE:\n  agent-wrapped {} [OPTIONS]\n", kind.key());
    let _ = writeln!(out_buf, "OPTIONS:");
    let _ = writeln!(
        out_buf,
        "  --year, -y <YYYY>     Generate wrapped for a specific year (default: current year)"
    );
    if cfg!(windows) {
        let _ = writeln!(
            out_buf,
            "  --output, -o <PATH>   Save PNG directly to the specified path (skips interactive prompt)"
        );
        let _ = writeln!(
            out_buf,
            "  --no-clipboard        Do not copy the generated PNG to the system clipboard"
        );
    } else {
        let _ = writeln!(
            out_buf,
            "  --output, -o <PATH>   Save PNG here (default: ./wrapped-output/{}/ or $WRAPPED_OUT_DIR/{}/)",
            kind.key(),
            kind.key()
        );
        let _ = writeln!(out_buf, "  --no-clipboard        Already the default (PNG files only)");
    }
    let _ = writeln!(
        out_buf,
        "  --no-cache            Bypass incremental stat-verified cache (full cold scan)"
    );
    let _ = writeln!(
        out_buf,
        "  --json                Output computed stats as JSON and exit"
    );
    if has_web {
        let _ = writeln!(
            out_buf,
            "  --web, -w             Open interactive HTML dashboard in browser"
        );
    }
    let _ = writeln!(out_buf, "  --help, -h            Show this help message");
    let _ = writeln!(out_buf, "  --version, -v         Show version number");
}

fn delegate_web_dashboard(
    script: &Path,
    year_arg: Option<i32>,
    err_buf: &mut dyn Write,
) -> ExitCode {
    let mut cmd = Command::new("bun");
    cmd.arg(script).arg("--web");
    if let Some(y) = year_arg {
        cmd.arg("--year").arg(y.to_string());
    }
    match cmd.status() {
        Ok(st) if st.success() => ExitCode::SUCCESS,
        Ok(st) => ExitCode::from(st.code().unwrap_or(1) as u8),
        Err(e) => {
            let _ = writeln!(err_buf, "Failed to launch bun for --web dashboard: {}", e);
            ExitCode::from(1)
        }
    }
}

fn print_terminal_summary(stats: &UnifiedCardStats, out_buf: &mut dyn Write) {
    let _ = writeln!(
        out_buf,
        "\n=== {} ({}) ===",
        stats.kind.display_name(),
        stats.year
    );
    let _ = writeln!(
        out_buf,
        "Sessions:      {}",
        format_number_compact(stats.total_sessions)
    );
    let _ = writeln!(
        out_buf,
        "Messages:      {}",
        format_number_compact(stats.total_messages)
    );
    let _ = writeln!(
        out_buf,
        "Total Tokens:  {}",
        format_number_compact(stats.total_tokens)
    );
    if stats.total_cache_read_tokens > 0 {
        if stats.kind == CardKind::Antigravity {
            let _ = writeln!(
                out_buf,
                "Cache Read:    {} ({:.1}%)",
                format_number_compact(stats.total_cache_read_tokens),
                stats.cache_hit_rate
            );
        } else {
            let _ = writeln!(
                out_buf,
                "Cache Read:    {}",
                format_number_compact(stats.total_cache_read_tokens)
            );
        }
    }
    if stats.total_cache_write_tokens > 0 {
        let _ = writeln!(
            out_buf,
            "Cache Write:   {}",
            format_number_compact(stats.total_cache_write_tokens)
        );
    }
    if stats.total_output_tokens > 0 && stats.kind != CardKind::Antigravity {
        let _ = writeln!(
            out_buf,
            "Output:        {}",
            format_number_compact(stats.total_output_tokens)
        );
    }
    if stats.total_reasoning_tokens > 0 {
        let label = if stats.kind == CardKind::Antigravity {
            "Thinking:"
        } else {
            "Reasoning:"
        };
        let _ = writeln!(
            out_buf,
            "{:<15}{}",
            label,
            format_number_compact(stats.total_reasoning_tokens)
        );
    }
    if stats.total_tool_calls > 0 && stats.kind == CardKind::Antigravity {
        let _ = writeln!(
            out_buf,
            "Tool Calls:    {}",
            format_number_compact(stats.total_tool_calls)
        );
    }
    let _ = writeln!(
        out_buf,
        "Projects:      {}",
        format_number_compact(stats.total_projects)
    );
    let _ = writeln!(out_buf, "Streak:        {} days", stats.max_streak);
    if stats.has_usage_cost {
        let _ = writeln!(out_buf, "Usage Cost:    {}", format_cost_full(stats.total_cost));
    }
    if let Some(ref mad) = stats.most_active_day {
        let _ = writeln!(
            out_buf,
            "Most Active:   {} ({})",
            mad.formatted_date, mad.weekday_name
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    Generated,
    SkippedNoData,
    SkippedNoActivity,
    Failed,
}

#[derive(Debug, serde::Serialize)]
pub struct ToolRunOutcome {
    pub key: &'static str,
    pub name: &'static str,
    pub outcome_kind: OutcomeKind,
    pub status: String,
    pub file_name: Option<String>,
    pub file_bytes: usize,
    pub collect_ms: f64,
    pub render_ms: f64,
    pub write_ms: f64,
}

struct RunEnv {
    cc_opts: CollectOptions,
    codex_opts: CollectOptions,
    agy_opts: CollectOptions,
    exe_path: Option<PathBuf>,
    cwd: PathBuf,
    env_out_dir: Option<PathBuf>,
}

fn env_output_dir(value: OsString) -> Option<PathBuf> {
    match value.to_str() {
        Some(dir) => {
            let dir = dir.trim();
            (!dir.is_empty()).then(|| PathBuf::from(dir))
        }
        None => Some(value.into()),
    }
}

impl RunEnv {
    fn output_root(&self, cli_out_dir: Option<&Path>) -> PathBuf {
        resolve_output_root(
            cli_out_dir,
            self.env_out_dir.as_deref(),
            self.exe_path.as_deref(),
            &self.cwd,
        )
    }

    fn from_process() -> Self {
        let base = CollectOptions::default();
        let env_out_dir = std::env::var_os("WRAPPED_OUT_DIR").and_then(env_output_dir);
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            cc_opts: base.clone(),
            codex_opts: base.clone(),
            agy_opts: base,
            exe_path: std::env::current_exe().ok(),
            cwd,
            env_out_dir,
        }
    }
}

fn print_all_help(out_buf: &mut dyn Write) {
    let _ = writeln!(out_buf, "agent-wrapped v{}\n", VERSION);
    let _ = writeln!(
        out_buf,
        "Parallel year-in-review usage card generator for Claude Code, Codex, and Antigravity.\n"
    );
    let _ = writeln!(
        out_buf,
        "USAGE:\n  agent-wrapped [OPTIONS]\n  agent-wrapped <cc|codex|antigravity|all> [OPTIONS]\n"
    );
    let _ = writeln!(out_buf, "SUBCOMMANDS:");
    let _ = writeln!(
        out_buf,
        "  all                   Generate cards in parallel for all installed clients (default)"
    );
    let _ = writeln!(
        out_buf,
        "  cc, claude            Generate card or JSON stats for Claude Code only"
    );
    let _ = writeln!(
        out_buf,
        "  codex                 Generate card or JSON stats for Codex only"
    );
    let _ = writeln!(
        out_buf,
        "  antigravity, agy      Generate card or JSON stats for Antigravity only\n"
    );
    let _ = writeln!(out_buf, "OPTIONS:");
    let _ = writeln!(
        out_buf,
        "  -t, --token-rate      Add the daily token rate PNG to the annual cards (up to 360 days)"
    );
    let _ = writeln!(
        out_buf,
        "  --year, -y <YYYY>     Target year (>= 2020, default: current year)"
    );
    let _ = writeln!(
        out_buf,
        "  --out-dir, -o <DIR>   Output root directory (default: ./wrapped-output)"
    );
    if cfg!(windows) {
        let _ = writeln!(
            out_buf,
            "  --no-save             Render to clipboard only without writing PNG files to disk"
        );
        let _ = writeln!(
            out_buf,
            "  --no-clipboard        Do not copy generated cards to the Windows clipboard"
        );
        let _ = writeln!(
            out_buf,
            "  --sync-clipboard      Wait synchronously for multi-card Win+V Clipboard History push"
        );
    } else {
        let _ = writeln!(out_buf, "  --no-clipboard        Already the default (PNG files only)");
        let _ = writeln!(
            out_buf,
            "  --no-save             Requires --no-clipboard for a render-only run without PNG files"
        );
        let _ = writeln!(out_buf, "  --sync-clipboard      Unsupported (Windows only)");
    }
    let _ = writeln!(
        out_buf,
        "  --no-cache            Bypass incremental stat-verified cache (full cold scan)"
    );
    let _ = writeln!(
        out_buf,
        "  --stamp <STAMP>       Custom filename timestamp suffix (default: YYYYMMDD-HHMMSS)"
    );
    let _ = writeln!(
        out_buf,
        "  --json-timings        Output structured JSON execution report"
    );
    let _ = writeln!(out_buf, "  --help, -h            Show this help message");
    let _ = writeln!(out_buf, "  --version, -v         Show version number");
}

fn run_all_parallel_with_env(
    args: &[OsString],
    env: &RunEnv,
    out_buf: &mut dyn Write,
    err_buf: &mut dyn Write,
) -> ExitCode {
    let total_t0 = Instant::now();

    let mut year_arg: Option<i32> = None;
    let mut out_root_arg: Option<PathBuf> = None;
    let mut stamp_arg: Option<String> = None;
    let mut no_cache = false;
    let mut no_clipboard = false;
    let mut no_save = false;
    let mut sync_clipboard = false;
    let mut json_timings = false;
    let mut token_rate = false;

    let mut i = 0;
    while i < args.len() {
        if let Some(path) = inline_path(&args[i], "--out-dir=")
            .or_else(|| inline_path(&args[i], "--output="))
        {
            if nonblank_path(path) {
                out_root_arg = Some(path.into());
            }
            i += 1;
            continue;
        }
        let Some(arg) = args[i].to_str() else {
            let _ = writeln!(err_buf, "Invalid argument: expected UTF-8");
            return ExitCode::FAILURE;
        };
        match arg {
            "-h" | "--help" => {
                print_all_help(out_buf);
                return ExitCode::SUCCESS;
            }
            "-v" | "--version" => {
                let _ = writeln!(out_buf, "agent-wrapped v{}", VERSION);
                return ExitCode::SUCCESS;
            }
            "-y" | "--year" | "-Year" => {
                i += 1;
                if i >= args.len() {
                    let _ = writeln!(err_buf, "Missing value for --year");
                    return ExitCode::from(1);
                }
                match parse_year_value(&args[i]) {
                    Ok(y) => year_arg = Some(y),
                    Err(msg) => {
                        let _ = writeln!(err_buf, "{}", msg);
                        return ExitCode::from(1);
                    }
                }
            }
            "--out-dir" | "-o" | "--output" | "-OutRoot" => {
                i += 1;
                if i >= args.len() {
                    let _ = writeln!(err_buf, "Missing value for --out-dir");
                    return ExitCode::from(1);
                }
                if nonblank_path(&args[i]) {
                    out_root_arg = Some(PathBuf::from(&args[i]));
                }
            }
            "--stamp" => {
                i += 1;
                if i >= args.len() {
                    let _ = writeln!(err_buf, "Missing value for --stamp");
                    return ExitCode::from(1);
                }
                let Some(stamp) = args[i].to_str() else {
                    let _ = writeln!(err_buf, "Invalid --stamp: expected UTF-8");
                    return ExitCode::FAILURE;
                };
                stamp_arg = Some(stamp.to_owned());
            }
            "--no-cache" | "-NoCache" => no_cache = true,
            "--no-clipboard" | "-NoClipboard" => no_clipboard = true,
            "--no-save" => no_save = true,
            "--sync-clipboard" => sync_clipboard = true,
            "--json-timings" => json_timings = true,
            "-t" | "--token-rate" => token_rate = true,
            other => {
                if let Some(rest) = other.strip_prefix("--year=") {
                    match parse_year_value(rest) {
                        Ok(y) => year_arg = Some(y),
                        Err(msg) => {
                            let _ = writeln!(err_buf, "{}", msg);
                            return ExitCode::from(1);
                        }
                    }
                } else if let Some(rest) = other.strip_prefix("--stamp=") {
                    stamp_arg = Some(rest.to_string());
                } else if !other.starts_with('-') && other.bytes().all(|b| b.is_ascii_digit()) {
                    match parse_year_value(other) {
                        Ok(y) => year_arg = Some(y),
                        Err(msg) => {
                            let _ = writeln!(err_buf, "{}", msg);
                            return ExitCode::from(1);
                        }
                    }
                } else {
                    let _ = writeln!(err_buf, "Unknown argument: {}", other);
                    return ExitCode::from(1);
                }
            }
        }
        i += 1;
    }

    if !cfg!(windows) {
        if sync_clipboard {
            let _ = writeln!(err_buf, "--sync-clipboard is only supported on Windows.");
            return ExitCode::FAILURE;
        }
        if no_save && !no_clipboard {
            let _ = writeln!(
                err_buf,
                "Clipboard output is unavailable. Omit --no-save to save PNGs or use \
                 --no-save --no-clipboard for a render-only run."
            );
            return ExitCode::FAILURE;
        }
        no_clipboard = true;
    }

    let mut cc_opts = env.cc_opts.clone();
    let mut codex_opts = env.codex_opts.clone();
    let mut agy_opts = env.agy_opts.clone();
    if no_cache {
        cc_opts.no_cache = true;
        codex_opts.no_cache = true;
        agy_opts.no_cache = true;
    }

    let now_ms = cc_opts.effective_now_ms();
    if token_rate {
        for opts in [&mut cc_opts, &mut codex_opts, &mut agy_opts] {
            opts.reference_now_ms = Some(now_ms);
        }
    }
    let now_local_ymd = utc_ms_to_local_ymd(now_ms);
    let year = year_arg.unwrap_or(now_local_ymd.0);

    let out_root = env.output_root(out_root_arg.as_deref());
    let stamp = stamp_arg.unwrap_or_else(format_local_stamp_now);

    if year > now_local_ymd.0 {
        if json_timings {
            let report = serde_json::json!({
                "year": year,
                "stamp": stamp,
                "outDir": if no_save { None } else { Some(out_root.to_string_lossy().into_owned()) },
                "noSave": no_save,
                "noCache": no_cache,
                "noClipboard": no_clipboard,
                "syncClipboard": sync_clipboard,
                "copiedCount": 0usize,
                "totalWallMs": total_t0.elapsed().as_secs_f64() * 1000.0,
                "clipboardMs": 0.0,
                "cards": Vec::<ToolRunOutcome>::new(),
            });
            let _ = writeln!(out_buf, "{}", serde_json::to_string_pretty(&report).unwrap());
        } else {
            let _ = writeln!(out_buf, "Agent Wrapped {} is not available yet.", year);
        }
        return ExitCode::SUCCESS;
    }

    if !json_timings {
        let _ = writeln!(out_buf);
        let _ = writeln!(out_buf, "  ==============================================");
        let _ = writeln!(out_buf, "    Agent Wrapped v{}", VERSION);
        let _ = writeln!(out_buf, "  ==============================================");
        let _ = writeln!(out_buf, "    Year    : {}", year);
        if no_save {
            let _ = writeln!(out_buf, "    Output  : (not saved, --no-save)");
        } else {
            let _ = writeln!(out_buf, "    Output  : {}", out_root.display());
        }
        let _ = writeln!(out_buf);
    }

    use rayon::prelude::*;
    let tasks = [
        (CardKind::Cc, &cc_opts),
        (CardKind::Codex, &codex_opts),
        (CardKind::Antigravity, &agy_opts),
    ];
    let mut daily: [crate::rates::ClientRates; 3] = Default::default();
    // Indexed parallel iteration preserves clipboard order regardless of completion time.
    let mut results: Vec<_> = tasks
        .par_iter()
        .zip(daily.par_iter_mut())
        .map(|(&(kind, opts), rates)| {
            let out_dir = (!no_save).then(|| out_root.join(kind.key()));
            let (outcome, card, stats) = execute_one_card(
                kind, year, opts, now_local_ymd, out_dir.as_deref(), &stamp,
                token_rate.then_some(rates),
            );
            // Release the PNG and RGBA buffers as soon as file-only output is complete.
            (outcome, card.filter(|_| !no_clipboard), stats)
        })
        .collect();
    if token_rate {
        let dir = (!no_save).then(|| out_root.join("token-rate"));
        let (outcome, card) = execute_rate_chart(year, now_ms, daily, dir.as_deref(), &stamp);
        results.push((outcome, card.filter(|_| !no_clipboard), None));
    }

    #[cfg(windows)]
    let succeeded_cards: Vec<&RenderedCard> = results
        .iter()
        .filter_map(|(outcome, maybe_rendered, _)| {
            if outcome.outcome_kind == OutcomeKind::Generated {
                maybe_rendered.as_ref()
            } else {
                None
            }
        })
        .collect();

    #[cfg(windows)]
    let (mut clipboard_ms, mut copied_count, mut history_multi_used) = (0.0, 0usize, false);
    #[cfg(not(windows))]
    let (clipboard_ms, copied_count) = (0.0, 0usize);

    #[cfg(windows)]
    if !no_clipboard && !succeeded_cards.is_empty() {
        let cb_t0 = Instant::now();
        let card_refs = succeeded_cards;
        let history_enabled = card_refs.len() >= 2 && is_clipboard_history_enabled();

        if card_refs.len() == 1 || !history_enabled {
            let last = *card_refs.last().unwrap();
            match copy_png_and_rgba_to_clipboard(&last.png, &last.rgba, last.width, last.height) {
                Ok(()) => copied_count = 1,
                Err(e) => {
                    if !json_timings {
                        let _ = writeln!(err_buf, "  [WARN] Clipboard write failed: {}", e);
                    }
                }
            }
        } else if sync_clipboard {
            match push_rendered_cards_in_process(&card_refs) {
                Ok(n) => {
                    copied_count = n;
                    history_multi_used = n >= 2;
                }
                Err(e) => {
                    if !json_timings {
                        let _ = writeln!(err_buf, "  [WARN] Clipboard push failed: {}", e);
                    }
                }
            }
        } else {
            match spawn_background_clipboard_pusher(&card_refs) {
                Ok(()) => {
                    copied_count = card_refs.len();
                    history_multi_used = true;
                }
                Err(_) => {
                    // Fallback to direct single-card write so Ctrl+V still receives the top card
                    let last = *card_refs.last().unwrap();
                    match copy_png_and_rgba_to_clipboard(
                        &last.png,
                        &last.rgba,
                        last.width,
                        last.height,
                    ) {
                        Ok(()) => copied_count = 1,
                        Err(e) => {
                            if !json_timings {
                                let _ =
                                    writeln!(err_buf, "  [WARN] Clipboard write failed: {}", e);
                            }
                        }
                    }
                }
            }
        }
        clipboard_ms = cb_t0.elapsed().as_secs_f64() * 1000.0;
    }

    let total_ms = total_t0.elapsed().as_secs_f64() * 1000.0;
    let any_failed = results
        .iter()
        .any(|(o, _, _)| o.outcome_kind == OutcomeKind::Failed);
    let exit_code = if any_failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    };

    if json_timings {
        let outcomes: Vec<&ToolRunOutcome> = results.iter().map(|(o, _, _)| o).collect();
        let report = serde_json::json!({
            "year": year,
            "stamp": stamp,
            "outDir": if no_save { None } else { Some(out_root.to_string_lossy().into_owned()) },
            "noSave": no_save,
            "noCache": no_cache,
            "noClipboard": no_clipboard,
            "syncClipboard": sync_clipboard,
            "copiedCount": copied_count,
            "totalWallMs": total_ms,
            "clipboardMs": clipboard_ms,
            "cards": outcomes,
        });
        let _ = writeln!(out_buf, "{}", serde_json::to_string_pretty(&report).unwrap());
        return exit_code;
    }

    let unsaved = if copied_count == 0 {
        "not saved or copied"
    } else {
        "clipboard only"
    };
    for (outcome, _, maybe_stats) in &results {
        let _ = writeln!(out_buf, "  ---------------- {} ----------------", outcome.name);
        match outcome.outcome_kind {
            OutcomeKind::Generated => {
                if let Some(st) = maybe_stats {
                    let _ = writeln!(
                        out_buf,
                        "  Sessions: {} | Messages: {} | Tokens: {} | Cost: {}",
                        format_number_compact(st.total_sessions),
                        format_number_compact(st.total_messages),
                        format_number_compact(st.total_tokens),
                        if st.has_usage_cost {
                            format_cost_full(st.total_cost)
                        } else {
                            "N/A".to_string()
                        }
                    );
                }
                let card_ms = outcome.collect_ms + outcome.render_ms + outcome.write_ms;
                let kb = (outcome.file_bytes as f64) / 1024.0;
                if let Some(ref fname) = outcome.file_name {
                    let _ = writeln!(
                        out_buf,
                        "  [OK] {}   1500x1400, {:.0} KB ({:.1} ms)\n",
                        fname, kb, card_ms
                    );
                } else {
                    let _ = writeln!(
                        out_buf,
                        "  [OK] Rendered ({unsaved})   1500x1400, {:.0} KB ({:.1} ms)\n",
                        kb, card_ms
                    );
                }
            }
            OutcomeKind::SkippedNoData | OutcomeKind::SkippedNoActivity => {
                let _ = writeln!(out_buf, "  [SKIP] {}\n", outcome.status);
            }
            OutcomeKind::Failed => {
                let _ = writeln!(out_buf, "  [FAIL] {}\n", outcome.status);
            }
        }
    }

    let _ = writeln!(out_buf, "  ==============================================");
    let _ = writeln!(out_buf, "    Summary ({:.1} ms)", total_ms);
    let _ = writeln!(out_buf, "  ==============================================");
    for (outcome, _, _) in &results {
        match outcome.outcome_kind {
            OutcomeKind::Generated => {
                if let Some(target) = &outcome.file_name {
                    let _ = writeln!(out_buf, "    [OK]   {:<12} -> {}", outcome.name, target);
                } else {
                    let _ = writeln!(
                        out_buf,
                        "    [OK]   {:<12} -> {unsaved} (--no-save)",
                        outcome.name
                    );
                }
            }
            OutcomeKind::SkippedNoData | OutcomeKind::SkippedNoActivity => {
                let _ = writeln!(
                    out_buf,
                    "    [SKIP] {:<12} -> {}",
                    outcome.name, outcome.status
                );
            }
            OutcomeKind::Failed => {
                let _ = writeln!(
                    out_buf,
                    "    [FAIL] {:<12} -> {}",
                    outcome.name, outcome.status
                );
            }
        }
    }
    if !no_save {
        let _ = writeln!(out_buf, "  Output: {}", out_root.display());
    }
    #[cfg(windows)]
    if copied_count > 0 {
        if let Some((top, _, _)) = results.iter().rev().find(|(_, card, _)| card.is_some()) {
            if history_multi_used && copied_count >= 2 {
                let _ = writeln!(
                    out_buf,
                    "  Clipboard: {} ready for Ctrl+V ({} cards added to Win+V Clipboard History)",
                    top.name,
                    copied_count
                );
            } else {
                let _ = writeln!(
                    out_buf,
                    "  Clipboard: {} ready for Ctrl+V",
                    top.name
                );
            }
        }
    }
    let _ = writeln!(out_buf);

    exit_code
}

fn execute_rate_chart(
    year: i32,
    now_ms: i64,
    [cc, codex, agy]: [crate::rates::ClientRates; 3],
    dir: Option<&Path>,
    stamp: &str,
) -> (ToolRunOutcome, Option<RenderedCard>) {
    let start = Instant::now();
    let chart = crate::rates::Chart::build(
        year, now_ms, [cc.usage, codex.usage, agy.usage], cc.hints,
    );
    let mut outcome = ToolRunOutcome {
        key: "token-rate",
        name: "Token Rate",
        outcome_kind: OutcomeKind::Failed,
        status: String::new(),
        file_name: None,
        file_bytes: 0,
        collect_ms: start.elapsed().as_secs_f64() * 1000.0,
        render_ms: 0.0,
        write_ms: 0.0,
    };
    let Some(chart) = chart else {
        outcome.outcome_kind = OutcomeKind::SkippedNoActivity;
        outcome.status = format!("No GPT, Claude or Gemini token records for {year}");
        return (outcome, None);
    };
    let render = Instant::now();
    let image = crate::render::render_rate(&chart);
    outcome.render_ms = render.elapsed().as_secs_f64() * 1000.0;
    let card = match image {
        Ok(image) => image,
        Err(err) => {
            outcome.status = err;
            return (outcome, None);
        }
    };
    outcome.file_bytes = card.png.len();
    if let Some(dir) = dir {
        let write = Instant::now();
        let path = dir.join(format!("token-rate_{year}_{stamp}.png"));
        let saved = fs::create_dir_all(dir).and_then(|_| fs::write(&path, &card.png));
        outcome.write_ms = write.elapsed().as_secs_f64() * 1000.0;
        if let Err(err) = saved {
            outcome.status = format!("{}: {err}", path.display());
            return (outcome, None);
        }
        outcome.file_name = Some(path.to_string_lossy().into_owned());
    }
    outcome.outcome_kind = OutcomeKind::Generated;
    outcome.status = format!("{} calendar days", chart.days.len());
    (outcome, Some(card))
}

fn execute_one_card(
    kind: CardKind,
    year: i32,
    opts: &CollectOptions,
    now_local_ymd: (i32, u32, u32),
    out_dir: Option<&Path>,
    stamp: &str,
    daily: Option<&mut crate::rates::ClientRates>,
) -> (
    ToolRunOutcome,
    Option<RenderedCard>,
    Option<UnifiedCardStats>,
) {
    let exists = match kind {
        CardKind::Cc => check_cc_data_exists(opts),
        CardKind::Codex => check_codex_data_exists(opts),
        CardKind::Antigravity => check_antigravity_data_exists(opts),
    };
    if !exists {
        return (
            ToolRunOutcome {
                key: kind.key(),
                name: kind.display_name(),
                outcome_kind: OutcomeKind::SkippedNoData,
                status: "No data directory found".to_string(),
                file_name: None,
                file_bytes: 0,
                collect_ms: 0.0,
                render_ms: 0.0,
                write_ms: 0.0,
            },
            None,
            None,
        );
    }

    let t_col = Instant::now();
    let stats_res = match kind {
        CardKind::Cc => crate::cc::collect_with_rates(year, opts, daily),
        CardKind::Codex => crate::codex::collect_with_rates(year, opts, daily.map(|d| &mut d.usage)),
        CardKind::Antigravity => crate::antigravity::collect_with_rates(
            year, opts, daily.map(|d| (&mut d.usage, opts.effective_now_ms())),
        ),
    };
    let collect_ms = t_col.elapsed().as_secs_f64() * 1000.0;

    let stats = match stats_res {
        Ok(s) => s,
        Err(e) => {
            return (
                ToolRunOutcome {
                    key: kind.key(),
                    name: kind.display_name(),
                    outcome_kind: OutcomeKind::Failed,
                    status: format!("Stats collection failed: {}", e),
                    file_name: None,
                    file_bytes: 0,
                    collect_ms,
                    render_ms: 0.0,
                    write_ms: 0.0,
                },
                None,
                None,
            );
        }
    };

    if stats.is_empty_for_cli() {
        return (
            ToolRunOutcome {
                key: kind.key(),
                name: kind.display_name(),
                outcome_kind: OutcomeKind::SkippedNoActivity,
                status: format!("No activity found for {}", year),
                file_name: None,
                file_bytes: 0,
                collect_ms,
                render_ms: 0.0,
                write_ms: 0.0,
            },
            None,
            Some(stats),
        );
    }

    let t_ren = Instant::now();
    let rendered = match render_card(&stats, now_local_ymd) {
        Ok(r) => r,
        Err(e) => {
            return (
                ToolRunOutcome {
                    key: kind.key(),
                    name: kind.display_name(),
                    outcome_kind: OutcomeKind::Failed,
                    status: format!("Render failed: {}", e),
                    file_name: None,
                    file_bytes: 0,
                    collect_ms,
                    render_ms: t_ren.elapsed().as_secs_f64() * 1000.0,
                    write_ms: 0.0,
                },
                None,
                Some(stats),
            );
        }
    };
    let render_ms = t_ren.elapsed().as_secs_f64() * 1000.0;
    let file_bytes = rendered.png.len();

    let Some(dir) = out_dir else {
        return (
            ToolRunOutcome {
                key: kind.key(),
                name: kind.display_name(),
                outcome_kind: OutcomeKind::Generated,
                status: "Rendered (--no-save)".to_string(),
                file_name: None,
                file_bytes,
                collect_ms,
                render_ms,
                write_ms: 0.0,
            },
            Some(rendered),
            Some(stats),
        );
    };

    let t_wr = Instant::now();
    if let Err(e) = fs::create_dir_all(dir) {
        return (
            ToolRunOutcome {
                key: kind.key(),
                name: kind.display_name(),
                outcome_kind: OutcomeKind::Failed,
                status: format!("Directory creation failed: {}", e),
                file_name: None,
                file_bytes: 0,
                collect_ms,
                render_ms,
                write_ms: t_wr.elapsed().as_secs_f64() * 1000.0,
            },
            None,
            Some(stats),
        );
    }
    let fname = card_file_name(kind, year, stamp);
    let fpath = dir.join(&fname);
    if let Err(e) = fs::write(&fpath, &rendered.png) {
        return (
            ToolRunOutcome {
                key: kind.key(),
                name: kind.display_name(),
                outcome_kind: OutcomeKind::Failed,
                status: format!("File write failed: {}", e),
                file_name: None,
                file_bytes: 0,
                collect_ms,
                render_ms,
                write_ms: t_wr.elapsed().as_secs_f64() * 1000.0,
            },
            None,
            Some(stats),
        );
    }
    let write_ms = t_wr.elapsed().as_secs_f64() * 1000.0;

    (
        ToolRunOutcome {
            key: kind.key(),
            name: kind.display_name(),
            outcome_kind: OutcomeKind::Generated,
            status: "Saved".to_string(),
            file_name: Some(fname),
            file_bytes,
            collect_ms,
            render_ms,
            write_ms,
        },
        Some(rendered),
        Some(stats),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dates::parse_iso_timestamp_ms;
    use std::sync::atomic::{AtomicU64, Ordering};

    static CLI_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = CLI_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "agent-wrapped-cli-test-{}-{}-{}",
                tag,
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn svec<'a, S: From<&'a str>>(items: &[&'a str]) -> Vec<S> {
        items.iter().copied().map(S::from).collect()
    }

    fn fixture_env(root: &Path) -> RunEnv {
        let opts = |name: &str| CollectOptions {
            custom_root: Some(root.join(name)),
            cache_dir: Some(root.join("cache")),
            no_cache: true,
            reference_now_ms: parse_iso_timestamp_ms(b"2026-12-07T12:00:00Z"),
        };
        RunEnv {
            cc_opts: opts("cc"),
            codex_opts: opts("codex"),
            agy_opts: opts("agy"),
            exe_path: None,
            cwd: root.to_owned(),
            env_out_dir: None,
        }
    }

    fn seed_cc_fixture(root: &Path) {
        let proj = root.join("projects").join("p1");
        fs::create_dir_all(&proj).unwrap();
        let u = r#"{"type":"user","timestamp":"2026-10-10T15:00:00.000Z","sessionId":"s1","uuid":"u1","origin":{"kind":"human"},"message":{"role":"user","content":"hello cc"}}"#;
        let a = r#"{"type":"assistant","timestamp":"2026-10-10T15:00:05.000Z","sessionId":"s1","requestId":"r1","message":{"id":"m1","role":"assistant","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":200,"cache_creation_input_tokens":0}}}"#;
        fs::write(proj.join("s1.jsonl"), format!("{}\n{}\n", u, a)).unwrap();
    }

    fn seed_codex_fixture(root: &Path) {
        let day = root.join("sessions").join("2026").join("10").join("10");
        fs::create_dir_all(&day).unwrap();
        let meta = r#"{"timestamp":"2026-10-10T15:00:00.000Z","type":"session_meta","payload":{"id":"cdx1","cwd":"Z:\\agent-wrapped","timestamp":"2026-10-10T15:00:00.000Z"}}"#;
        let turn = r#"{"timestamp":"2026-10-10T15:00:00.000Z","type":"turn_context","payload":{"model":"gpt-6.2-astra"}}"#;
        let msg = r#"{"timestamp":"2026-10-10T15:00:01.000Z","type":"event_msg","payload":{"type":"user_message","message":"hello codex"}}"#;
        let tok = r#"{"timestamp":"2026-10-10T15:00:02.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"cached_input_tokens":500,"output_tokens":100,"reasoning_output_tokens":20,"total_tokens":1100}}}}"#;
        fs::write(
            day.join("rollout-1.jsonl"),
            format!("{}\n{}\n{}\n{}\n", meta, turn, msg, tok),
        )
        .unwrap();
    }

    fn seed_agy_fixture(root: &Path) {
        let cid = "11111111-1111-4111-8111-111111111111";
        let logs = root
            .join("antigravity")
            .join("brain")
            .join(cid)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let u = r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-10-10T15:00:00Z","content":"hello agy"}"#;
        let p = r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-10-10T15:00:05Z","model":"gemini-4-carbon-high","input_tokens":500,"cache_read_tokens":1500,"output_tokens":100,"tool_calls":[]}"#;
        fs::write(logs.join("transcript.jsonl"), format!("{}\n{}\n", u, p)).unwrap();
    }

    #[test]
    fn rate_flag_appends_one_png_after_annual_cards_with_or_without_cache() {
        let sb = TempDir::new("rate");
        let root = sb.path();
        let opts = |name: &str| CollectOptions {
            custom_root: Some(root.join(name)),
            cache_dir: Some(root.join("cache")),
            no_cache: false,
            reference_now_ms: parse_iso_timestamp_ms(b"2026-10-11T12:00:00Z"),
        };
        let env = RunEnv {
            cc_opts: opts("cc"), codex_opts: opts("codex"), agy_opts: opts("agy"),
            exe_path: None, cwd: root.to_owned(), env_out_dir: Some(root.join("out")),
        };
        let run = |args: &[&str]| {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_all_parallel_with_env(&svec(args), &env, &mut out, &mut err);
            (code, String::from_utf8(out).unwrap())
        };
        assert_eq!(run(&["-t", "--no-clipboard"]).0, ExitCode::SUCCESS);
        assert!(!root.join("out").exists());
        seed_cc_fixture(&root.join("cc"));
        seed_codex_fixture(&root.join("codex"));
        seed_agy_fixture(&root.join("agy"));
        let mut opts = vec!["--stamp", "test", "--json-timings"];
        if cfg!(windows) {
            opts.push("--no-clipboard");
        }
        let (code, text) = run(&opts);
        assert_eq!(code, ExitCode::SUCCESS, "{text}");
        let baseline: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(baseline["cards"].as_array().unwrap().len(), 3);
        assert_eq!(baseline["noClipboard"], true);
        assert_eq!(baseline["syncClipboard"], false);
        assert_eq!(baseline["copiedCount"], 0);
        assert_eq!(baseline["clipboardMs"], 0.0);
        assert!(!root.join("out/token-rate").exists());
        let read_card = |key: &str| {
            let stem = if key == "token-rate" { key.to_owned() } else { format!("{key}-wrapped") };
            let dir = root.join("out").join(key);
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
            fs::read(dir.join(format!("{stem}_2026_test.png"))).unwrap()
        };
        let clients = ["cc", "codex", "antigravity"];
        let originals = clients.map(read_card);
        let mut prior = None;
        for flag in ["-t", "--token-rate", "-t"] {
            let mut args = opts.clone();
            args.push(flag);
            if flag == "--token-rate" { args.push("--no-cache"); }
            let (code, text) = run(&args);
            assert_eq!(code, ExitCode::SUCCESS, "{text}");
            let report: serde_json::Value = serde_json::from_str(&text).unwrap();
            let keys: Vec<_> = report["cards"].as_array().unwrap().iter()
                .map(|card| card["key"].as_str().unwrap()).collect();
            assert_eq!(keys, ["cc", "codex", "antigravity", "token-rate"]);
            assert_eq!(report["copiedCount"], 0);
            assert_eq!(clients.map(read_card), originals);
            let png = read_card("token-rate");
            assert!(png.starts_with(b"\x89PNG"));
            if let Some(ref last) = prior { assert_eq!(&png, last); }
            prior = Some(png);
        }
        assert_eq!(fs::read_dir(root.join("out")).unwrap().count(), 4);
        for removed in ["--csv", "--svg"] {
            assert_eq!(run(&["-t", removed, "--no-clipboard"]).0, ExitCode::FAILURE);
        }
        let none = root.join("none");
        let (code, text) = run(&["-t", "--no-save", "--no-clipboard", "-o", none.to_str().unwrap()]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(text.contains("not saved or copied"));
        assert!(!text.contains("clipboard only"));
        assert!(!text.contains("Ctrl+V"));
        assert!(!none.exists());
    }

    #[test]
    fn test_argv0_stem_and_subcommand_dispatch() {
        #[cfg(windows)]
        assert_eq!(
            classify_cli_args(&svec(&["agent-wrapped.exe", "--internal-clipboard-push"])),
            CliDispatch::InternalClipboardPush
        );
        #[cfg(not(windows))]
        assert_eq!(
            classify_cli_args(&svec(&["agent-wrapped", "--internal-clipboard-push"])),
            CliDispatch::All(svec(&["--internal-clipboard-push"]))
        );
        assert_eq!(
            classify_cli_args(&svec(&["/usr/local/bin/cc-wrapped", "--json"])),
            CliDispatch::Single(CardKind::Cc, svec(&["--json"]))
        );
        assert_eq!(
            classify_cli_args(&svec(&["agent-wrapped.exe", "cc", "--json"])),
            CliDispatch::Single(CardKind::Cc, svec(&["--json"]))
        );
        assert_eq!(
            classify_cli_args(&svec(&["agent-wrapped.exe", "claude", "-y", "2026"])),
            CliDispatch::Single(CardKind::Cc, svec(&["-y", "2026"]))
        );
        assert_eq!(
            classify_cli_args(&svec(&["agent-wrapped.exe", "codex", "--no-clipboard"])),
            CliDispatch::Single(CardKind::Codex, svec(&["--no-clipboard"]))
        );
        assert_eq!(
            classify_cli_args(&svec(&["agent-wrapped.exe", "agy", "--json"])),
            CliDispatch::Single(CardKind::Antigravity, svec(&["--json"]))
        );
        assert_eq!(
            classify_cli_args(&svec(&["agent-wrapped.exe", "all", "--no-save"])),
            CliDispatch::All(svec(&["--no-save"]))
        );

        // argv[0] stem fallbacks when no subcommand is given
        #[cfg(windows)]
        assert_eq!(
            classify_cli_args(&svec(&["C:\\bin\\cc-wrapped-noyrlimit.exe", "--json"])),
            CliDispatch::Single(CardKind::Cc, svec(&["--json"]))
        );
        assert_eq!(
            classify_cli_args(&svec(&["codex-wrapped-noyrlimit", "--year=2026"])),
            CliDispatch::Single(CardKind::Codex, svec(&["--year=2026"]))
        );
        assert_eq!(
            classify_cli_args(&svec(&["antigravity-wrapped.exe", "-o", "a.png"])),
            CliDispatch::Single(CardKind::Antigravity, svec(&["-o", "a.png"]))
        );
        assert_eq!(
            classify_cli_args(&svec(&["wrapped-run.exe", "2026"])),
            CliDispatch::All(svec(&["2026"]))
        );
        assert_eq!(
            classify_cli_args(&svec(&["agent-wrapped.exe", "--year", "2026"])),
            CliDispatch::All(svec(&["--year", "2026"]))
        );
    }

    #[test]
    fn test_output_root_resolution_priorities_and_web_gate() {
        let base = TempDir::new("out-prio");
        let cwd = base.path().join("user-cwd");
        fs::create_dir_all(&cwd).unwrap();

        // Local Wrapped.bat layout outside node_modules -> Priority 2 (<wrapped>/output)
        let local_wrapped = base.path().join("tools").join("wrapped");
        let local_bin_exe = local_wrapped.join("bin").join("wrapped-run.exe");
        fs::create_dir_all(local_bin_exe.parent().unwrap()).unwrap();
        fs::write(local_wrapped.join("Wrapped.bat"), "@echo off\r\n").unwrap();

        assert_eq!(
            resolve_output_root(None, None, Some(&local_bin_exe), &cwd),
            if cfg!(windows) {
                local_wrapped.join("output")
            } else {
                cwd.join("wrapped-output")
            }
        );

        // Priority 1 overrides Priority 2
        let explicit = base.path().join("explicit-out");
        let env_dir = base.path().join("env-out");
        assert_eq!(
            resolve_output_root(Some(&explicit), Some(&env_dir), Some(&local_bin_exe), &cwd),
            explicit
        );
        assert_eq!(
            resolve_output_root(None, Some(&env_dir), Some(&local_bin_exe), &cwd),
            env_dir
        );

        // Inside node_modules -> NEVER use Priority 2; fall through to Priority 3 (<cwd>/wrapped-output)
        let npx_root = base
            .path()
            .join("node_modules")
            .join("@vvittgenstein")
            .join("agent-wrapped");
        let npx_exe = npx_root.join("vendor").join("agent-wrapped.exe");
        fs::create_dir_all(npx_exe.parent().unwrap()).unwrap();
        fs::write(npx_root.join("Wrapped.bat"), "@echo off\r\n").unwrap();
        assert_eq!(
            resolve_output_root(None, None, Some(&npx_exe), &cwd),
            cwd.join("wrapped-output")
        );

        // --web gate: unavailable inside node_modules or without sibling index.ts; available only in local layout
        assert!(resolve_web_dashboard_script(CardKind::Cc, Some(&local_bin_exe)).is_none());
        let cc_ts = local_wrapped
            .join("cc-wrapped-noyrlimit")
            .join("src")
            .join("index.ts");
        fs::create_dir_all(cc_ts.parent().unwrap()).unwrap();
        fs::write(&cc_ts, "// ts").unwrap();
        assert_eq!(
            resolve_web_dashboard_script(CardKind::Cc, Some(&local_bin_exe)),
            Some(cc_ts)
        );

        let npx_cc_ts = npx_root
            .join("cc-wrapped-noyrlimit")
            .join("src")
            .join("index.ts");
        fs::create_dir_all(npx_cc_ts.parent().unwrap()).unwrap();
        fs::write(&npx_cc_ts, "// ts").unwrap();
        assert!(resolve_web_dashboard_script(CardKind::Cc, Some(&npx_exe)).is_none());
    }

    #[test]
    fn test_single_tool_json_on_missing_data_and_year_validation() {
        let missing = TempDir::new("missing-single");
        let env = fixture_env(missing.path());

        for kind in [CardKind::Cc, CardKind::Codex, CardKind::Antigravity] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_single_tool_with_env(
                kind,
                &svec(&["--json", "--year=2026", "--no-clipboard"]),
                &env,
                &mut out,
                &mut err,
            );
            assert_eq!(code, ExitCode::SUCCESS);
            assert!(err.is_empty());
            let parsed: UnifiedCardStats =
                serde_json::from_slice(&out).expect("must emit valid UnifiedCardStats JSON");
            assert_eq!(parsed.kind, kind);
            assert_eq!(parsed.year, 2026);
            assert_eq!(parsed.total_sessions, 0);
            assert_eq!(parsed.total_tokens, 0);
        }

        // Invalid year (< 2020) returns ExitCode 1
        let mut out = Vec::new();
        let mut err = Vec::new();
        let bad = run_single_tool_with_env(
            CardKind::Cc,
            &svec(&["--year=2019"]),
            &env,
            &mut out,
            &mut err,
        );
        assert_eq!(bad, ExitCode::from(1));
    }

    #[test]
    fn output_paths_survive_dispatch_and_override_the_environment() {
        let sb = TempDir::new("native-paths");
        let mut env = fixture_env(sb.path());
        seed_cc_fixture(&sb.path().join("cc"));
        #[cfg(target_os = "linux")]
        let root = {
            use std::os::unix::ffi::OsStrExt;
            sb.path().join(OsStr::from_bytes(b"cards \xff"))
        };
        #[cfg(not(target_os = "linux"))]
        let root = sb.path().join("cards \u{03bb}");
        env.env_out_dir = env_output_dir(root.join("env").into_os_string());

        for (option, name) in [("", "env"), ("--out-dir", "separate"), ("--output=", "inline")] {
            let dir = root.join(name);
            let mut args: Vec<OsString> = svec(&["--stamp=test", "--no-clipboard"]);
            if option.ends_with('=') {
                let mut arg = OsString::from(option);
                arg.push(&dir);
                args.push(arg);
            } else if !option.is_empty() {
                args.extend([option.into(), dir.clone().into_os_string()]);
            }
            let mut err = Vec::new();
            let code = run_all_parallel_with_env(&args, &env, &mut io::sink(), &mut err);
            assert_eq!(code, ExitCode::SUCCESS, "{}", String::from_utf8_lossy(&err));
            assert!(dir.join("cc/cc-wrapped_2026_test.png").is_file());
        }
        let png = root.join("single.png");
        let argv = [
            root.join("cc-wrapped").into_os_string(),
            "--no-clipboard".into(),
            "-o".into(),
            png.clone().into_os_string(),
        ];
        let (kind, args) = split_cli_args(&argv);
        assert_eq!(kind, Some(CardKind::Cc));
        let mut err = Vec::new();
        let code = run_single_tool_with_env(kind.unwrap(), args, &env, &mut io::sink(), &mut err);
        assert_eq!(code, ExitCode::SUCCESS, "{}", String::from_utf8_lossy(&err));
        assert!(fs::read(png).unwrap().starts_with(b"\x89PNG"));
        assert!(!sb.path().join("wrapped-output").exists());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn non_unicode_paths_are_preserved_but_text_options_fail_cleanly() {
        #[cfg(unix)]
        let raw = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(b"dir-\xff".to_vec())
        };
        #[cfg(windows)]
        let raw = {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[0xd800])
        };
        assert!(raw.to_str().is_none());
        assert!(nonblank_path(&raw));
        assert_eq!(env_output_dir(raw.clone()), Some(PathBuf::from(&raw)));
        assert_eq!(env_output_dir("  ".into()), None);
        assert_eq!(env_output_dir("  cards  ".into()), Some("cards".into()));
        #[cfg(unix)]
        for prefix in ["--out-dir=", "--output="] {
            let mut arg = OsString::from(prefix);
            arg.push(&raw);
            assert_eq!(inline_path(&arg, prefix), Some(raw.as_os_str()));
        }

        let sb = TempDir::new("invalid-text");
        let env = fixture_env(sb.path());
        for args in [
            vec!["--year".into(), raw.clone()],
            vec!["--stamp".into(), raw.clone()],
            vec![raw],
        ] {
            let mut err = Vec::new();
            let code = run_all_parallel_with_env(&args, &env, &mut io::sink(), &mut err);
            assert_eq!(code, ExitCode::FAILURE);
            assert!(String::from_utf8(err).unwrap().contains("UTF-8"));
        }
        assert_eq!(fs::read_dir(sb.path()).unwrap().count(), 0);
    }

    #[test]
    fn single_output_overrides_default_and_reports_write_errors() {
        let sb = TempDir::new("single-output");
        let mut env = fixture_env(sb.path());
        seed_cc_fixture(&sb.path().join("cc"));
        let default_dir = sb.path().join("unused");
        env.env_out_dir = Some(default_dir.clone());
        let explicit = sb.path().join("custom dir/card.png");
        let run = |path: &Path| {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_single_tool_with_env(
                CardKind::Cc,
                &svec(&["--no-clipboard", "-o", path.to_str().unwrap()]),
                &env,
                &mut out,
                &mut err,
            );
            (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
        };
        let (code, out, err) = run(&explicit);
        assert_eq!(code, ExitCode::SUCCESS, "{err}");
        assert!(out.contains("Saved to"));
        assert!(!out.contains("clipboard"));
        assert!(fs::read(&explicit).unwrap().starts_with(b"\x89PNG"));
        let (code, _, err) = run(&explicit.join("blocked.png"));
        assert_eq!(code, ExitCode::FAILURE);
        assert!(err.contains("Failed to save"));
        assert!(!default_dir.exists());
    }

    #[cfg(not(windows))]
    #[test]
    fn single_client_saves_without_a_terminal_or_clipboard() {
        let sb = TempDir::new("single-default");
        let mut env = fixture_env(sb.path());
        seed_cc_fixture(&sb.path().join("cc"));
        seed_codex_fixture(&sb.path().join("codex"));
        seed_agy_fixture(&sb.path().join("agy"));
        for kind in [CardKind::Cc, CardKind::Codex, CardKind::Antigravity] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_single_tool_with_env(kind, &[], &env, &mut out, &mut err);
            assert_eq!(code, ExitCode::SUCCESS, "{}", String::from_utf8_lossy(&err));
            let text = String::from_utf8(out).unwrap();
            assert!(!text.contains("clipboard"));
            assert!(!text.contains("Cancelled"));
            let root = if kind == CardKind::Cc { "wrapped-output" } else { "custom" };
            let dir = sb.path().join(root).join(kind.key());
            let mut files = fs::read_dir(dir).unwrap();
            let png = files.next().unwrap().unwrap().path();
            assert!(files.next().is_none());
            assert!(text.contains(&format!("Saved to {}", png.display())));
            assert!(fs::read(png).unwrap().starts_with(b"\x89PNG"));
            env.env_out_dir = Some(sb.path().join("custom"));
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn clipboard_only_options_fail_before_collecting_or_writing() {
        let sb = TempDir::new("no-clipboard");
        let env = fixture_env(sb.path());
        for (flag, hint) in [
            ("--no-save", "--no-save --no-clipboard"),
            ("--sync-clipboard", "Windows"),
            ("--internal-clipboard-push", "Unknown argument"),
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_all_parallel_with_env(&svec(&[flag]), &env, &mut out, &mut err);
            assert_eq!(code, ExitCode::FAILURE);
            assert!(out.is_empty());
            assert!(String::from_utf8(err).unwrap().contains(hint));
        }
        assert_eq!(fs::read_dir(sb.path()).unwrap().count(), 0);
    }

    #[test]
    fn test_missing_clients_exit_zero_and_no_save_across_0_1_2_3_clients() {
        let ref_now = parse_iso_timestamp_ms(b"2026-12-07T12:00:00Z").unwrap();

        for active_count in 0..=3usize {
            let sb = TempDir::new(&format!("all-clients-{}", active_count));
            let cc_root = sb.path().join("cc");
            let codex_root = sb.path().join("codex");
            let agy_root = sb.path().join("agy");
            let out_dir = sb.path().join("out");
            let cwd = sb.path().join("cwd");
            fs::create_dir_all(&cwd).unwrap();

            if active_count >= 1 {
                seed_cc_fixture(&cc_root);
            }
            if active_count >= 2 {
                seed_codex_fixture(&codex_root);
            }
            if active_count >= 3 {
                seed_agy_fixture(&agy_root);
            }

            let make_opts = |root: PathBuf| CollectOptions {
                custom_root: Some(root),
                cache_dir: None,
                no_cache: true,
                reference_now_ms: Some(ref_now),
            };
            let env = RunEnv {
                cc_opts: make_opts(cc_root),
                codex_opts: make_opts(codex_root),
                agy_opts: make_opts(agy_root),
                exe_path: None,
                cwd,
                env_out_dir: None,
            };

            // 1) Normal run with --out-dir and --no-clipboard
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_all_parallel_with_env(
                &svec(&[
                    "--year=2026",
                    "--out-dir",
                    out_dir.to_str().unwrap(),
                    "--stamp",
                    "teststamp",
                    "--no-clipboard",
                ]),
                &env,
                &mut out,
                &mut err,
            );
            assert_eq!(
                code,
                ExitCode::SUCCESS,
                "active_count={} failed: {}",
                active_count,
                String::from_utf8_lossy(&err)
            );
            let stdout_txt = String::from_utf8(out).unwrap();
            assert!(stdout_txt.contains("Agent Wrapped"));
            // Must NOT print misleading clipboard hint when --no-clipboard or 0 cards
            assert!(!stdout_txt.contains("ready for Ctrl+V"));

            let expected_files = [
                out_dir.join("cc").join("cc-wrapped_2026_teststamp.png"),
                out_dir
                    .join("codex")
                    .join("codex-wrapped_2026_teststamp.png"),
                out_dir
                    .join("antigravity")
                    .join("antigravity-wrapped_2026_teststamp.png"),
            ];
            for (idx, fpath) in expected_files.iter().enumerate() {
                assert_eq!(
                    fpath.is_file(),
                    idx < active_count,
                    "mismatch for card {} when active_count={}",
                    idx,
                    active_count
                );
            }

            // 2) --json-timings + --no-save + --no-clipboard: zero disk files created, exit code 0!
            let no_save_dir = sb.path().join("must-not-be-created");
            let mut j_out = Vec::new();
            let mut j_err = Vec::new();
            let j_code = run_all_parallel_with_env(
                &svec(&[
                    "--year",
                    "2026",
                    "--out-dir",
                    no_save_dir.to_str().unwrap(),
                    "--no-save",
                    "--no-clipboard",
                    "--json-timings",
                ]),
                &env,
                &mut j_out,
                &mut j_err,
            );
            assert_eq!(j_code, ExitCode::SUCCESS);
            assert!(!no_save_dir.exists(), "--no-save must not create output directories");
            let parsed: serde_json::Value = serde_json::from_slice(&j_out).unwrap();
            assert_eq!(parsed["noSave"], serde_json::json!(true));
            let cards = parsed["cards"].as_array().unwrap();
            assert_eq!(cards.len(), 3);
            let gen_count = cards
                .iter()
                .filter(|c| c["outcome_kind"] == "generated")
                .count();
            let skip_count = cards
                .iter()
                .filter(|c| c["outcome_kind"] == "skipped_no_data")
                .count();
            assert_eq!(gen_count, active_count);
            assert_eq!(skip_count, 3 - active_count);
        }
    }

    #[test]
    fn test_skipped_no_activity_and_write_failure_exit_codes() {
        let sb = TempDir::new("no-act-and-fail");
        let ref_now = parse_iso_timestamp_ms(b"2026-12-07T12:00:00Z").unwrap();

        // CC directory exists (`projects/` present) with 2025 activity only -> SkippedNoActivity for 2026
        let cc_root = sb.path().join("cc");
        fs::create_dir_all(cc_root.join("projects").join("p")).unwrap();
        fs::write(
            cc_root.join("projects").join("p").join("old.jsonl"),
            "{\"type\":\"user\",\"timestamp\":\"2025-05-01T12:00:00.000Z\",\"sessionId\":\"s0\",\"uuid\":\"u0\",\"message\":{\"role\":\"user\",\"content\":\"old\"}}\n",
        )
        .unwrap();

        let make_opts = |root: PathBuf| CollectOptions {
            custom_root: Some(root),
            cache_dir: None,
            no_cache: true,
            reference_now_ms: Some(ref_now),
        };

        let env_skip = RunEnv {
            cc_opts: make_opts(cc_root.clone()),
            codex_opts: make_opts(sb.path().join("no-codex")),
            agy_opts: make_opts(sb.path().join("no-agy")),
            exe_path: None,
            cwd: sb.path().to_path_buf(),
            env_out_dir: None,
        };

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_all_parallel_with_env(
            &svec(&["--year=2026", "--no-save", "--no-clipboard"]),
            &env_skip,
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        let txt = String::from_utf8(out).unwrap();
        assert!(txt.contains("[SKIP] No activity found for 2026"));
        // Must NOT print zeroed Sessions | Messages | Tokens | Cost line on skipped card!
        assert!(!txt.contains("Sessions: 0"));

        // Now force a real disk write failure (output dir is an existing regular file) -> ExitCode 1 in both modes!
        let active_cc = sb.path().join("cc-active");
        seed_cc_fixture(&active_cc);
        let blocker_file = sb.path().join("blocker-file");
        fs::write(&blocker_file, b"not a directory").unwrap();

        let env_fail = RunEnv {
            cc_opts: make_opts(active_cc),
            codex_opts: make_opts(sb.path().join("no-codex")),
            agy_opts: make_opts(sb.path().join("no-agy")),
            exe_path: None,
            cwd: sb.path().to_path_buf(),
            env_out_dir: None,
        };

        for extra_flag in [None, Some("--json-timings")] {
            let mut args = svec(&[
                "--year=2026",
                "--out-dir",
                blocker_file.to_str().unwrap(),
                "--no-clipboard",
            ]);
            if let Some(f) = extra_flag {
                args.push(f.into());
            }
            let mut f_out = Vec::new();
            let mut f_err = Vec::new();
            let f_code = run_all_parallel_with_env(&args, &env_fail, &mut f_out, &mut f_err);
            assert_eq!(f_code, ExitCode::from(1));
        }
    }
}
