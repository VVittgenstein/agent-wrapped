use crate::common::files::{
    fixed_metadata, is_dir, is_file, mtime_100ns, open_shared_seq, read_at, read_exact_at_offset,
    read_shared_bytes, write_cache,
};
use crate::common::{
    format_number_full, user_home_dir, CardKind, CollectOptions, InsightRow, ModelStat, ProviderStat,
    UnifiedCardStats,
};
use crate::dates::{
    build_weekday_activity, calculate_streaks, format_date_key, format_date_long,
    make_most_active_day, parse_date_key, parse_iso_timestamp_ms, utc_ms_to_local_ymd, weekday_sun0,
    ymd_to_day_number,
};
use memchr::memchr;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const CLAUDE_CONFIG_DIR_ENV: &str = "CLAUDE_CONFIG_DIR";
const CLAUDE_PROJECTS_DIR: &str = "projects";
const CLAUDE_STATS_CACHE_FILENAME: &str = "stats-cache.json";
const CLAUDE_HISTORY_FILENAME: &str = "history.jsonl";

const SPLIT_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;
const CHUNK_SIZE_BYTES: u64 = 2 * 1024 * 1024;
const CACHE_MAGIC: &[u8; 8] = b"CCWRAPC2";
const CACHE_VERSION_WITHOUT_HISTORY_PATH: u32 = 3;
const CACHE_VERSION: u32 = 4;

const NON_PROMPT_PREFIXES: &[&[u8]] = &[
    b"<local-command-",
    b"<task-notification>",
    b"<system-reminder>",
    b"<bash-stdout>",
    b"<bash-stderr>",
    b"[Request interrupted",
    b"Caveat: The messages below",
];

// ============================================================================
// Path Resolution & Shared-Read File Helpers
// ============================================================================

struct ClaudePaths {
    existing_bases: Vec<PathBuf>,
    project_roots: Vec<PathBuf>,
    stats_cache_path: PathBuf,
    history_path: PathBuf,
}

fn claude_home() -> PathBuf {
    user_home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_abs(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    }
}

fn canonical_or_self(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| resolve_abs(p))
}

fn get_claude_base_candidates(opts: &CollectOptions) -> Vec<PathBuf> {
    if let Some(ref custom) = opts.custom_root {
        return vec![resolve_abs(custom)];
    }

    let configured = std::env::var_os(CLAUDE_CONFIG_DIR_ENV).unwrap_or_default();
    let Some(config) = configured.to_str() else {
        return vec![resolve_abs(Path::new(&configured))];
    };
    let trimmed_cfg = config.trim();
    let raw_entries: Vec<PathBuf> = if !trimmed_cfg.is_empty() {
        trimmed_cfg
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| resolve_abs(Path::new(s)))
            .collect()
    } else {
        let home = claude_home();
        vec![
            home.join(".config").join("claude"),
            home.join(".claude"),
        ]
    };

    let mut seen = FxHashSet::default();
    let mut out = Vec::with_capacity(raw_entries.len());
    for entry in raw_entries {
        if seen.insert(entry.clone()) {
            out.push(entry);
        }
    }
    out
}

fn get_claude_paths(opts: &CollectOptions) -> ClaudePaths {
    resolve_claude_paths_from_candidates(get_claude_base_candidates(opts))
}

fn resolve_claude_paths_from_candidates(base_candidates: Vec<PathBuf>) -> ClaudePaths {
    let mut existing_bases = Vec::with_capacity(base_candidates.len());
    let mut seen_bases = FxHashSet::default();

    for cand in &base_candidates {
        if cand.is_dir() {
            let canon = canonical_or_self(cand);
            if seen_bases.insert(canon.clone()) {
                existing_bases.push(canon);
            }
        }
    }

    let fallback_base = existing_bases
        .first()
        .cloned()
        .or_else(|| base_candidates.first().cloned())
        .unwrap_or_else(|| claude_home().join(".config").join("claude"));

    let stats_cache_path = existing_bases
        .iter()
        .map(|b| b.join(CLAUDE_STATS_CACHE_FILENAME))
        .find(|p| is_file(p))
        .unwrap_or_else(|| fallback_base.join(CLAUDE_STATS_CACHE_FILENAME));

    let history_path = existing_bases
        .iter()
        .map(|b| b.join(CLAUDE_HISTORY_FILENAME))
        .find(|p| is_file(p))
        .unwrap_or_else(|| fallback_base.join(CLAUDE_HISTORY_FILENAME));

    let mut project_roots = Vec::with_capacity(existing_bases.len());
    let mut seen_roots = FxHashSet::default();
    for base in &existing_bases {
        let proj = base.join(CLAUDE_PROJECTS_DIR);
        if is_dir(&proj) {
            let canon = canonical_or_self(&proj);
            if seen_roots.insert(canon.clone()) {
                project_roots.push(canon);
            }
        }
    }

    ClaudePaths {
        existing_bases,
        project_roots,
        stats_cache_path,
        history_path,
    }
}

pub fn check_cc_data_exists(opts: &CollectOptions) -> bool {
    claude_paths_have_data(&get_claude_paths(opts))
}

fn claude_paths_have_data(paths: &ClaudePaths) -> bool {
    !paths.project_roots.is_empty()
        || is_file(&paths.stats_cache_path)
        || is_file(&paths.history_path)
        || paths.existing_bases.iter().any(|b| {
            is_dir(&b.join(CLAUDE_PROJECTS_DIR))
                || is_file(&b.join(CLAUDE_STATS_CACHE_FILENAME))
                || is_file(&b.join(CLAUDE_HISTORY_FILENAME))
        })
}

// ============================================================================
// Fast 128-bit Non-Allocating Hashing (Zero Collision Risk, Zero Heap Allocs)
// ============================================================================

#[inline]
fn mix64(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51afd7ed558ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ceb9fe1a85ec53);
    k ^= k >> 33;
    k
}

#[inline]
fn hash128_bytes(data: &[u8]) -> u128 {
    let mut h1: u64 = 0x9e3779b97f4a7c15 ^ (data.len() as u64);
    let mut h2: u64 = 0xbf58476d1ce4e5b9 ^ ((data.len() as u64).wrapping_mul(0x94d049bb133111eb));
    let mut i = 0;
    while i + 8 <= data.len() {
        let word = u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
        h1 = mix64(h1 ^ word);
        h2 = mix64(h2.wrapping_add(word ^ 0x517cc1b727220a95));
        i += 8;
    }
    if i < data.len() {
        let mut tail = 0u64;
        for (shift, &b) in data[i..].iter().enumerate() {
            tail |= (b as u64) << (shift * 8);
        }
        h1 = mix64(h1 ^ tail);
        h2 = mix64(h2.wrapping_add(tail ^ 0x2545f4914f6cdd1d));
    }
    ((mix64(h1) as u128) << 64) | (mix64(h2) as u128)
}

#[inline]
fn hash128_pair(a: &[u8], b: &[u8]) -> u128 {
    let h_a = hash128_bytes(a);
    let h_b = hash128_bytes(b);
    let lo = mix64((h_a as u64) ^ (h_b >> 64) as u64 ^ 0x3a);
    let hi = mix64(((h_a >> 64) as u64).wrapping_add(h_b as u64) ^ ((a.len() as u64) << 32 | b.len() as u64));
    ((hi as u128) << 64) | (lo as u128)
}

// ============================================================================
// Metadata Files: stats-cache.json & history.jsonl
// ============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct StatsCacheDailyActivity {
    date: Option<String>,
    message_count: Option<u64>,
    session_count: Option<u64>,
    tool_call_count: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct StatsCacheDailyModelTokens {
    date: Option<String>,
    tokens_by_model: BTreeMap<String, u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct StatsCacheModelUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    web_search_requests: Option<u64>,
    context_window: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ClaudeStatsCache {
    daily_activity: Vec<StatsCacheDailyActivity>,
    daily_model_tokens: Vec<StatsCacheDailyModelTokens>,
    model_usage: BTreeMap<String, StatsCacheModelUsage>,
    first_session_date: Option<String>,
}

fn load_stats_cache(path: &Path) -> ClaudeStatsCache {
    let Ok(bytes) = read_shared_bytes(path) else {
        return ClaudeStatsCache::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

#[derive(Deserialize)]
struct HistoryLine {
    timestamp: Option<serde_json::Value>,
    project: Option<String>,
}

fn parse_history_timestamp_ms(val: &serde_json::Value) -> Option<i64> {
    match val {
        serde_json::Value::Number(num) => {
            let f = num.as_f64()?;
            if f.is_finite() && f != 0.0 {
                Some(f.trunc() as i64)
            } else {
                None
            }
        }
        serde_json::Value::String(s) => {
            if s.is_empty() {
                None
            } else {
                parse_iso_timestamp_ms(s.as_bytes())
            }
        }
        _ => None,
    }
}

fn collect_projects_count(history_path: &Path, year: i32) -> Option<u64> {
    let bytes = read_shared_bytes(history_path).ok()?;
    let mut projects = FxHashSet::default();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let nl = memchr(b'\n', &bytes[pos..])
            .map(|off| pos + off)
            .unwrap_or(bytes.len());
        let line = trim_ascii(&bytes[pos..nl]);
        pos = nl + 1;
        if line.is_empty() {
            continue;
        }
        if let Ok(parsed) = serde_json::from_slice::<HistoryLine>(line) {
            let Some(proj) = parsed.project else { continue };
            if proj.is_empty() {
                continue;
            }
            let Some(ref ts_val) = parsed.timestamp else {
                continue;
            };
            let Some(ts_ms) = parse_history_timestamp_ms(ts_val) else {
                continue;
            };
            if utc_ms_to_local_ymd(ts_ms).0 == year {
                projects.insert(proj);
            }
        }
    }
    Some(projects.len() as u64)
}

// ============================================================================
// Pricing & Model Metadata (100% Offline, Exact First-Party Rates)
// ============================================================================

#[derive(Clone, Copy)]
struct TierPricing {
    prompt_threshold: i64,
    input_per_token: f64,
    cache_write_per_token: f64,
    cache_read_per_token: f64,
    output_per_token: f64,
}

#[derive(Clone, Copy)]
struct ModelPricing {
    input_per_token: f64,
    input_above_200k: Option<f64>,
    cache_write_per_token: f64,
    cache_write_above_200k: Option<f64>,
    cache_read_per_token: f64,
    cache_read_above_200k: Option<f64>,
    output_per_token: f64,
    output_above_200k: Option<f64>,
    long_context: Option<TierPricing>,
}

const MILLION: f64 = 1_000_000.0;

const fn flat_rates(inp: f64, cw: f64, cr: f64, out: f64) -> ModelPricing {
    ModelPricing {
        input_per_token: inp / MILLION,
        input_above_200k: None,
        cache_write_per_token: cw / MILLION,
        cache_write_above_200k: None,
        cache_read_per_token: cr / MILLION,
        cache_read_above_200k: None,
        output_per_token: out / MILLION,
        output_above_200k: None,
        long_context: None,
    }
}

fn strip_date_suffix(s: &str) -> &str {
    if s.len() > 9 {
        let tail = &s.as_bytes()[s.len() - 9..];
        if tail[0] == b'-' && tail[1..].iter().all(|b| b.is_ascii_digit()) {
            return &s[..s.len() - 9];
        }
    }
    s
}

#[inline]
pub fn normalize_model_id(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.ends_with(']') {
        if let Some(open) = trimmed.rfind('[') {
            if !trimmed[open + 1..trimmed.len() - 1].contains('[') {
                return &trimmed[..open];
            }
        }
    }
    trimmed
}

fn lookup_model_pricing(normalized_model: &str) -> Option<ModelPricing> {
    let without_prefix = normalized_model
        .strip_prefix("anthropic/")
        .unwrap_or(normalized_model);
    let base = strip_date_suffix(without_prefix);

    match base {
        "claude-fable-5-2" | "claude-mythos-5-2" => Some(flat_rates(8.0, 10.0, 0.2, 40.0)),
        "claude-fable-5-1" | "claude-mythos-5-1" => Some(flat_rates(10.0, 12.5, 0.25, 50.0)),
        "claude-fable-5" | "claude-mythos-5" => Some(flat_rates(10.0, 12.5, 1.0, 50.0)),
        "claude-opus-5-5" => Some(flat_rates(4.0, 5.0, 0.2, 20.0)),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6"
        | "claude-opus-4-5" => Some(flat_rates(5.0, 6.25, 0.5, 25.0)),
        "claude-sonnet-5-5" => Some(flat_rates(2.0, 2.5, 0.1, 10.0)),
        "claude-sonnet-5" => Some(flat_rates(2.0, 2.5, 0.2, 10.0)),
        "claude-sonnet-4-6" => Some(flat_rates(3.0, 3.75, 0.3, 15.0)),
        "claude-haiku-5-5" => Some(ModelPricing {
            input_per_token: 0.1 / MILLION,
            input_above_200k: None,
            cache_write_per_token: 0.125 / MILLION,
            cache_write_above_200k: None,
            cache_read_per_token: 0.01 / MILLION,
            cache_read_above_200k: None,
            output_per_token: 0.5 / MILLION,
            output_above_200k: None,
            long_context: Some(TierPricing {
                prompt_threshold: 100_000,
                input_per_token: 0.5 / MILLION,
                cache_write_per_token: 0.625 / MILLION,
                cache_read_per_token: 0.05 / MILLION,
                output_per_token: 2.5 / MILLION,
            }),
        }),
        "claude-haiku-4-5" => Some(flat_rates(1.0, 1.25, 0.1, 5.0)),
        "claude-opus-4-1" | "claude-opus-4" | "claude-3-opus" => {
            Some(flat_rates(15.0, 18.75, 1.5, 75.0))
        }
        "claude-sonnet-4-5" | "claude-sonnet-4" | "claude-3-7-sonnet" | "claude-3-5-sonnet"
        | "claude-3.5-sonnet" => Some(ModelPricing {
            input_per_token: 3.0 / MILLION,
            input_above_200k: Some(6.0 / MILLION),
            cache_write_per_token: 3.75 / MILLION,
            cache_write_above_200k: Some(7.5 / MILLION),
            cache_read_per_token: 0.3 / MILLION,
            cache_read_above_200k: Some(0.6 / MILLION),
            output_per_token: 15.0 / MILLION,
            output_above_200k: Some(22.5 / MILLION),
            long_context: None,
        }),
        "claude-3-5-haiku" | "claude-3.5-haiku" => Some(flat_rates(0.8, 1.0, 0.08, 4.0)),
        "claude-3-sonnet" => Some(flat_rates(3.0, 3.75, 0.3, 15.0)),
        "claude-3-haiku" => Some(flat_rates(0.25, 0.3, 0.03, 1.25)),
        _ => None,
    }
}

#[inline]
fn calc_tiered_bucket(tokens: i64, base_price: f64, tiered_price: Option<f64>) -> f64 {
    if tokens <= 0 {
        return 0.0;
    }
    let threshold = 200_000i64;
    if tokens > threshold {
        if let Some(tp) = tiered_price {
            let below = threshold as f64;
            let above = (tokens - threshold) as f64;
            let mut cost = above * tp;
            if base_price > 0.0 {
                cost += below * base_price;
            }
            return cost;
        }
    }
    if base_price > 0.0 {
        (tokens as f64) * base_price
    } else {
        0.0
    }
}

#[inline]
fn calculate_cost_usd(
    input_tokens: i64,
    output_tokens: i64,
    cache_creation_tokens: i64,
    cache_creation_1h_tokens: i64,
    cached_input_tokens: i64,
    pricing: &ModelPricing,
) -> f64 {
    let input = input_tokens.max(0);
    let output = output_tokens.max(0);
    let cache_create = cache_creation_tokens.max(0);
    let cache_read = cached_input_tokens.max(0);
    let cache_1h = cache_creation_1h_tokens.max(0).min(cache_create);
    let cache_5m = cache_create - cache_1h;

    if let Some(ref lc) = pricing.long_context {
        let prompt_tokens = input + cache_create + cache_read;
        if prompt_tokens > lc.prompt_threshold {
            return (input as f64) * lc.input_per_token
                + (output as f64) * lc.output_per_token
                + (cache_5m as f64) * lc.cache_write_per_token
                + (cache_1h as f64) * lc.input_per_token * 2.0
                + (cache_read as f64) * lc.cache_read_per_token;
        }
        return (input as f64) * pricing.input_per_token
            + (output as f64) * pricing.output_per_token
            + (cache_5m as f64) * pricing.cache_write_per_token
            + (cache_1h as f64) * pricing.input_per_token * 2.0
            + (cache_read as f64) * pricing.cache_read_per_token;
    }

    let in_cost = calc_tiered_bucket(input, pricing.input_per_token, pricing.input_above_200k);
    let out_cost = calc_tiered_bucket(output, pricing.output_per_token, pricing.output_above_200k);
    let cw_cost = calc_tiered_bucket(
        cache_5m,
        pricing.cache_write_per_token,
        pricing.cache_write_above_200k,
    ) + calc_tiered_bucket(
        cache_1h,
        pricing.input_per_token * 2.0,
        pricing.input_above_200k.map(|p| p * 2.0),
    );
    let cr_cost = calc_tiered_bucket(
        cache_read,
        pricing.cache_read_per_token,
        pricing.cache_read_above_200k,
    );
    in_cost + out_cost + cw_cost + cr_cost
}

fn format_model_id_as_name(model_id: &str) -> String {
    let stripped = strip_date_suffix(model_id);
    let mut words: Vec<String> = Vec::new();
    for part in stripped.split(['-', '_']) {
        if part.is_empty() {
            continue;
        }
        let is_one_or_two_digits =
            (part.len() == 1 || part.len() == 2) && part.bytes().all(|b| b.is_ascii_digit());
        if is_one_or_two_digits {
            if let Some(prev) = words.last_mut() {
                let prev_is_version = !prev.is_empty()
                    && prev
                        .split('.')
                        .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()));
                if prev_is_version {
                    prev.push('.');
                    prev.push_str(part);
                    continue;
                }
            }
        }
        if part.as_bytes()[0].is_ascii_digit() {
            words.push(part.to_string());
        } else {
            let mut chs = part.chars();
            let mut w = String::with_capacity(part.len());
            if let Some(first) = chs.next() {
                for c in first.to_uppercase() {
                    w.push(c);
                }
                w.push_str(chs.as_str());
            }
            words.push(w);
        }
    }
    words.join(" ")
}

fn resolve_provider_id(model_id: &str) -> &'static str {
    if model_id.starts_with("claude") {
        "anthropic"
    } else if model_id.starts_with("gpt") || model_id.starts_with("openai") {
        "openai"
    } else {
        "unknown"
    }
}

fn provider_display_name(provider_id: &str) -> String {
    match provider_id {
        "anthropic" => "Anthropic".to_string(),
        "openai" => "OpenAI".to_string(),
        other => {
            let mut chs = other.chars();
            let mut s = String::with_capacity(other.len());
            if let Some(first) = chs.next() {
                for c in first.to_uppercase() {
                    s.push(c);
                }
                s.push_str(chs.as_str());
            }
            s
        }
    }
}

// ============================================================================
// Parallel Pre-Order Directory Enumeration (Preserves Exact readdir Order!)
// ============================================================================

#[derive(Clone)]
struct FileMeta {
    path: PathBuf,
    size: u64,
    mtime_ticks: u64,
}

fn list_jsonl_files_seq(dir: &Path, out: &mut Vec<FileMeta>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry_res in rd {
        let Ok(entry) = entry_res else { continue };
        let Ok(ft) = entry.file_type() else { continue };
        let path = entry.path();
        if ft.is_dir() {
            list_jsonl_files_seq(&path, out);
        } else if ft.is_file() {
            let is_jsonl = path.as_os_str().as_encoded_bytes().ends_with(b".jsonl");
            if is_jsonl {
                if let Ok(md) = entry.metadata() {
                    out.push(FileMeta {
                        path,
                        size: md.len(),
                        mtime_ticks: mtime_100ns(&md),
                    });
                }
            }
        }
    }
}

/// Parallel directory lister using lightweight scoped threads (avoids 32-thread Rayon pool init on warm cache hits)
/// while preserving exact pre-order `readdir` file ordering!
fn list_jsonl_files_fast(root: &Path) -> Vec<FileMeta> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    enum TopItem {
        File(FileMeta),
        Dir(PathBuf),
    }
    let mut items = Vec::new();
    let mut dir_indices = Vec::new();
    for entry_res in rd {
        let Ok(entry) = entry_res else { continue };
        let Ok(ft) = entry.file_type() else { continue };
        let path = entry.path();
        if ft.is_dir() {
            dir_indices.push(items.len());
            items.push(TopItem::Dir(path));
        } else if ft.is_file() {
            let is_jsonl = path.as_os_str().as_encoded_bytes().ends_with(b".jsonl");
            if is_jsonl {
                if let Ok(md) = entry.metadata() {
                    items.push(TopItem::File(FileMeta {
                        path,
                        size: md.len(),
                        mtime_ticks: mtime_100ns(&md),
                    }));
                }
            }
        }
    }

    if dir_indices.len() <= 1 {
        let mut out = Vec::new();
        for item in items {
            match item {
                TopItem::File(fm) => out.push(fm),
                TopItem::Dir(d) => list_jsonl_files_seq(&d, &mut out),
            }
        }
        return out;
    }

    let workers = dir_indices.len().min(16);
    let mut dir_results: Vec<Vec<FileMeta>> = (0..dir_indices.len()).map(|_| Vec::new()).collect();
    struct VecPtr(*mut Vec<FileMeta>);
    unsafe impl Send for VecPtr {}
    unsafe impl Sync for VecPtr {}
    let ptr = VecPtr(dir_results.as_mut_ptr());
    let next = AtomicUsize::new(0);

    std::thread::scope(|s| {
        let items_ref = &items;
        let d_idx_ref = &dir_indices;
        let next_ref = &next;
        let ptr_ref = &ptr;
        for _ in 0..workers {
            s.spawn(move || loop {
                let k = next_ref.fetch_add(1, Ordering::Relaxed);
                if k >= d_idx_ref.len() {
                    break;
                }
                if let TopItem::Dir(ref d) = items_ref[d_idx_ref[k]] {
                    let mut sub = Vec::with_capacity(64);
                    list_jsonl_files_seq(d, &mut sub);
                    unsafe {
                        *ptr_ref.0.add(k) = sub;
                    }
                }
            });
        }
    });

    let sub_total: usize = dir_results.iter().map(|v| v.len()).sum();
    let mut out = Vec::with_capacity(items.len() + sub_total);
    let mut d_iter = dir_results.into_iter();
    for item in items {
        match item {
            TopItem::File(fm) => out.push(fm),
            TopItem::Dir(_) => {
                if let Some(mut sub) = d_iter.next() {
                    out.append(&mut sub);
                }
            }
        }
    }
    out
}

// ============================================================================
// AVX2 Zero-Allocation Structural JSONL Walker
// ============================================================================

#[inline]
fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while !s.is_empty() && s[0].is_ascii_whitespace() {
        s = &s[1..];
    }
    while !s.is_empty() && s[s.len() - 1].is_ascii_whitespace() {
        s = &s[..s.len() - 1];
    }
    s
}

#[inline]
fn skip_ws(buf: &[u8], mut i: usize) -> usize {
    while i < buf.len() {
        match buf[i] {
            b' ' | b'\t' | b'\r' => i += 1,
            _ => break,
        }
    }
    i
}

#[inline]
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut pos = 0usize;
    let max_pos = haystack.len() - needle.len();
    while pos <= max_pos {
        let off = memchr(first, &haystack[pos..=max_pos])?;
        let cand = pos + off;
        if &haystack[cand..cand + needle.len()] == needle {
            return Some(cand);
        }
        pos = cand + 1;
    }
    None
}

#[inline]
fn skip_hspace(buf: &[u8], mut i: usize) -> usize {
    while i < buf.len() && matches!(buf[i], b' ' | b'\t' | b'\r') {
        i += 1;
    }
    i
}

#[inline]
fn jump_past_newline(buf: &[u8], from: usize) -> usize {
    if from >= buf.len() {
        return buf.len();
    }
    match memchr(b'\n', &buf[from..]) {
        Some(off) => from + off + 1,
        None => buf.len(),
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
#[inline]
unsafe fn skip_json_string_content_avx2(buf: &[u8], start: usize) -> Option<usize> {
    use std::arch::x86_64::*;
    let len = buf.len();
    let mut i = start;
    // Invariant at top of loop: `buf[i]` is NOT escaped by a preceding backslash.
    // Also rejects raw unescaped '\n' (illegal in JSON strings) so malformed lines never cross JSONL line boundaries!
    let quote = _mm256_set1_epi8(b'"' as i8);
    let slash = _mm256_set1_epi8(b'\\' as i8);
    let lf = _mm256_set1_epi8(b'\n' as i8);
    while i + 32 <= len {
        let chunk = _mm256_loadu_si256(buf.as_ptr().add(i) as *const __m256i);
        let qm = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, quote)) as u32;
        let sm = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, slash)) as u32;
        let nm = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, lf)) as u32;
        if (qm | nm) == 0 {
            if (sm & 0x8000_0000) == 0 {
                i += 32;
                continue;
            }
            let trailing_slashes = (!sm).leading_zeros();
            if (trailing_slashes & 1) == 1 {
                if i + 32 >= len || buf[i + 32] == b'\n' {
                    return None;
                }
                i += 33;
            } else {
                i += 32;
            }
            continue;
        }
        if (sm | nm) == 0 {
            return Some(i + qm.trailing_zeros() as usize + 1);
        }
        let first = (qm | sm | nm).trailing_zeros() as usize;
        if (nm & (1u32 << first)) != 0 {
            return None; // Unescaped newline inside string -> malformed line
        }
        if (qm & (1u32 << first)) != 0 {
            return Some(i + first + 1);
        }
        if i + first + 1 >= len || buf[i + first + 1] == b'\n' {
            return None;
        }
        i += first + 2;
    }
    while i < len {
        let b = buf[i];
        if b == b'"' {
            return Some(i + 1);
        }
        if b == b'\n' {
            return None;
        }
        if b == b'\\' {
            if i + 1 >= len || buf[i + 1] == b'\n' {
                return None;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    None
}

/// Rejects raw `\n` outside strings as well so single-pass JSONL cursor never crosses a newline on malformed objects!
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
unsafe fn skip_json_value_single_line_avx2(buf: &[u8], pos: usize) -> Option<usize> {
    use std::arch::x86_64::*;
    let mut i = skip_hspace(buf, pos);
    if i >= buf.len() || buf[i] == b'\n' {
        return None;
    }
    match buf[i] {
        b'"' => skip_json_string_content_avx2(buf, i + 1),
        b'{' | b'[' => {
            let mut depth: i32 = 1;
            i += 1;
            let len = buf.len();
            let quote = _mm256_set1_epi8(b'"' as i8);
            let lf = _mm256_set1_epi8(b'\n' as i8);
            let lbrace = _mm256_set1_epi8(b'{' as i8);
            let rbrace = _mm256_set1_epi8(b'}' as i8);
            let lbrack = _mm256_set1_epi8(b'[' as i8);
            let rbrack = _mm256_set1_epi8(b']' as i8);
            while i + 32 <= len {
                let c = _mm256_loadu_si256(buf.as_ptr().add(i) as *const __m256i);
                let qm = _mm256_movemask_epi8(_mm256_cmpeq_epi8(c, quote)) as u32;
                let nm = _mm256_movemask_epi8(_mm256_cmpeq_epi8(c, lf)) as u32;
                let ob = _mm256_movemask_epi8(_mm256_or_si256(
                    _mm256_cmpeq_epi8(c, lbrace),
                    _mm256_cmpeq_epi8(c, lbrack),
                )) as u32;
                let cb = _mm256_movemask_epi8(_mm256_or_si256(
                    _mm256_cmpeq_epi8(c, rbrace),
                    _mm256_cmpeq_epi8(c, rbrack),
                )) as u32;
                if (qm | nm) == 0 {
                    let mut m = ob | cb;
                    while m != 0 {
                        let bit = m.trailing_zeros();
                        let bit_mask = 1u32 << bit;
                        if (ob & bit_mask) != 0 {
                            depth += 1;
                        } else {
                            depth -= 1;
                            if depth == 0 {
                                return Some(i + bit as usize + 1);
                            }
                        }
                        m &= m - 1;
                    }
                    i += 32;
                    continue;
                }
                let first_stop = (qm | nm).trailing_zeros();
                let before_mask = if first_stop == 0 {
                    0
                } else {
                    (1u32 << first_stop) - 1
                };
                let mut m = (ob | cb) & before_mask;
                while m != 0 {
                    let bit = m.trailing_zeros();
                    let bit_mask = 1u32 << bit;
                    if (ob & bit_mask) != 0 {
                        depth += 1;
                    } else {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i + bit as usize + 1);
                        }
                    }
                    m &= m - 1;
                }
                if (nm & (1u32 << first_stop)) != 0 {
                    return None; // Unclosed brace/bracket hit newline -> malformed single-line JSONL record!
                }
                i = skip_json_string_content_avx2(buf, i + first_stop as usize + 1)?;
            }
            while i < len {
                match buf[i] {
                    b'\n' => return None,
                    b'"' => i = skip_json_string_content_avx2(buf, i + 1)?,
                    b'{' | b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        i += 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    _ => i += 1,
                }
            }
            None
        }
        b't' => buf[i..].starts_with(b"true").then_some(i + 4),
        b'f' => buf[i..].starts_with(b"false").then_some(i + 5),
        b'n' => buf[i..].starts_with(b"null").then_some(i + 4),
        b'-' | b'0'..=b'9' => {
            i += 1;
            while i < buf.len()
                && matches!(buf[i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
            {
                i += 1;
            }
            Some(i)
        }
        _ => None,
    }
}

/// Pure baseline (`x86_64` SSE2 / portable) JSON string skipper using `memchr3` (zero AVX/AVX2/BMI).
#[inline]
unsafe fn skip_json_string_content_baseline(buf: &[u8], start: usize) -> Option<usize> {
    let len = buf.len();
    let mut i = start;
    while i < len {
        let off = memchr::memchr3(b'"', b'\\', b'\n', &buf[i..])?;
        let hit = i + off;
        match buf[hit] {
            b'"' => return Some(hit + 1),
            b'\n' => return None,
            _ => {
                if hit + 1 >= len || buf[hit + 1] == b'\n' {
                    return None;
                }
                i = hit + 2;
            }
        }
    }
    None
}

/// Pure baseline (`x86_64` SSE2 / portable) JSON value skipper rejecting raw `\n` outside strings.
unsafe fn skip_json_value_single_line_baseline(buf: &[u8], pos: usize) -> Option<usize> {
    let mut i = skip_hspace(buf, pos);
    if i >= buf.len() || buf[i] == b'\n' {
        return None;
    }
    match buf[i] {
        b'"' => skip_json_string_content_baseline(buf, i + 1),
        b'{' | b'[' => {
            let mut depth: i32 = 1;
            i += 1;
            let len = buf.len();
            while i < len {
                match buf[i] {
                    b'\n' => return None,
                    b'"' => i = skip_json_string_content_baseline(buf, i + 1)?,
                    b'{' | b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        i += 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    _ => i += 1,
                }
            }
            None
        }
        b't' => buf[i..].starts_with(b"true").then_some(i + 4),
        b'f' => buf[i..].starts_with(b"false").then_some(i + 5),
        b'n' => buf[i..].starts_with(b"null").then_some(i + 4),
        b'-' | b'0'..=b'9' => {
            i += 1;
            while i < buf.len()
                && matches!(buf[i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
            {
                i += 1;
            }
            Some(i)
        }
        _ => None,
    }
}

#[inline]
fn decode_cow_bytes<'a>(raw: &'a [u8]) -> Option<std::borrow::Cow<'a, [u8]>> {
    if memchr(b'\\', raw).is_none() {
        return Some(std::borrow::Cow::Borrowed(raw));
    }
    let mut quoted = Vec::with_capacity(raw.len() + 2);
    quoted.push(b'"');
    quoted.extend_from_slice(raw);
    quoted.push(b'"');
    let decoded: String = serde_json::from_slice(&quoted).ok()?;
    Some(std::borrow::Cow::Owned(decoded.into_bytes()))
}

#[inline]
fn fast_utc_z_year(raw: &[u8]) -> Option<i32> {
    // If ISO string ends with 'Z' and is not Jan 01 or Dec 31 UTC, local year == UTC year everywhere on Earth!
    if raw.len() >= 20 && raw[raw.len() - 1] == b'Z' && raw[4] == b'-' && raw[7] == b'-' {
        let mo = (raw[5].wrapping_sub(b'0') as u32) * 10 + (raw[6].wrapping_sub(b'0') as u32);
        let d = (raw[8].wrapping_sub(b'0') as u32) * 10 + (raw[9].wrapping_sub(b'0') as u32);
        if (2..=11).contains(&mo) || (mo == 1 && d >= 2) || (mo == 12 && d <= 30) {
            let y = (raw[0].wrapping_sub(b'0') as i32) * 1000
                + (raw[1].wrapping_sub(b'0') as i32) * 100
                + (raw[2].wrapping_sub(b'0') as i32) * 10
                + (raw[3].wrapping_sub(b'0') as i32);
            return Some(y);
        }
    }
    None
}

fn check_prompt_text_valid(raw_text: &[u8], has_origin_str: bool) -> bool {
    // Fast stack-based prefix decode (avoids heap-allocating 100+ MiB of prompt strings!)
    if memchr(b'\\', raw_text).is_none() {
        let Ok(s) = std::str::from_utf8(raw_text) else {
            return false;
        };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return false;
        }
        if !has_origin_str {
            let tb = trimmed.as_bytes();
            for p in NON_PROMPT_PREFIXES {
                if tb.starts_with(p) {
                    return false;
                }
            }
        }
        return true;
    }

    // Decode leading non-whitespace characters (up to 64 UTF-8 bytes) without allocating full string
    let mut prefix_buf = [0u8; 96];
    let mut plen = 0usize;
    let mut started = false;
    let mut i = 0usize;
    let mut saw_complex_escape = false;

    while i < raw_text.len() && plen < 64 {
        let b = raw_text[i];
        if b == b'\\' {
            if i + 1 >= raw_text.len() {
                return false;
            }
            i += 1;
            let decoded_byte = match raw_text[i] {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'"' => b'"',
                b'\\' => b'\\',
                b'/' => b'/',
                b'b' => 0x08,
                b'f' => 0x0c,
                b'u' => {
                    saw_complex_escape = true;
                    break;
                }
                _ => {
                    saw_complex_escape = true;
                    break;
                }
            };
            if !started && decoded_byte.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            started = true;
            prefix_buf[plen] = decoded_byte;
            plen += 1;
            i += 1;
        } else {
            if !started && b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            // Check UTF-8 whitespace (e.g. NBSP / BOM) only if high bit at start
            if !started && b >= 0x80 {
                saw_complex_escape = true;
                break;
            }
            started = true;
            prefix_buf[plen] = b;
            plen += 1;
            i += 1;
        }
    }

    if !saw_complex_escape {
        if plen == 0 {
            return false;
        }
        if !has_origin_str {
            let slice = &prefix_buf[..plen];
            for p in NON_PROMPT_PREFIXES {
                if slice.starts_with(p) {
                    return false;
                }
            }
        }
        return true;
    }

    // Fallback for `\uXXXX` or leading non-ASCII whitespace in first 64 chars
    let Some(cow) = decode_cow_bytes(raw_text) else {
        return false;
    };
    let Ok(s) = std::str::from_utf8(&cow) else {
        return false;
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return false;
    }
    if !has_origin_str {
        let tb = trimmed.as_bytes();
        for p in NON_PROMPT_PREFIXES {
            if tb.starts_with(p) {
                return false;
            }
        }
    }
    true
}

// ============================================================================
// Compact Per-Entry / Per-Chunk / Per-File Structures (Zero Per-Line Allocs!)
// ============================================================================

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct CompactEntry {
    timestamp_ms: i64,
    session_hash: u128,
    has_session: bool,
    model_idx: u16, // 0 = none, 1 = <synthetic>, >=2 = interned real model
    is_assistant: bool,
    anon_tool_calls: u32,
    has_cost: bool,
    cost_usd: f64,
    has_usage: bool,
    input_tokens: i64,
    output_tokens: i64,
    cache_create_tokens: i64,
    cache_read_tokens: i64,
    cache_create_1h_tokens: i64,
    reasoning_tokens: i64,
    web_search_requests: i64,
}

#[derive(Default)]
struct ModelInterner {
    to_idx: FxHashMap<String, u16>,
    names: Vec<String>,
}

const PREINTERNED_MODELS: &[&str] = &[
    "",
    "<synthetic>",
    "claude-opus-5-5",
    "claude-fable-5-2",
    "claude-opus-5",
    "claude-fable-5-1",
    "claude-fable-5",
    "claude-haiku-5-5",
    "claude-opus-4-8",
    "claude-sonnet-5-5",
    "claude-haiku-4-5-20251001",
];

impl ModelInterner {
    #[inline]
    fn new() -> Self {
        // Zero heap allocations until an unknown non-preinterned model ID is actually encountered!
        Self {
            to_idx: FxHashMap::default(),
            names: Vec::new(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        PREINTERNED_MODELS.len() + self.names.len()
    }

    #[inline]
    fn name_at(&self, idx: u16) -> &str {
        let i = idx as usize;
        if i < PREINTERNED_MODELS.len() {
            PREINTERNED_MODELS[i]
        } else {
            &self.names[i - PREINTERNED_MODELS.len()]
        }
    }

    #[inline]
    fn intern(&mut self, raw_bytes: &[u8]) -> u16 {
        // Zero-hash, zero-alloc fast path for 99.99% of assistant records
        match raw_bytes {
            b"" => return 0,
            b"<synthetic>" => return 1,
            b"claude-opus-5-5" | b"claude-opus-5-5[1m]" => return 2,
            b"claude-fable-5-2" | b"claude-fable-5-2[1m]" => return 3,
            b"claude-opus-5" | b"claude-opus-5[1m]" => return 4,
            b"claude-fable-5-1" | b"claude-fable-5-1[1m]" => return 5,
            b"claude-fable-5" | b"claude-fable-5[1m]" => return 6,
            b"claude-haiku-5-5" => return 7,
            b"claude-opus-4-8" => return 8,
            b"claude-sonnet-5-5" | b"claude-sonnet-5-5[1m]" => return 9,
            b"claude-haiku-4-5-20251001" => return 10,
            _ => {}
        }
        let Some(cow) = decode_cow_bytes(raw_bytes) else {
            return 0;
        };
        let Ok(raw_str) = std::str::from_utf8(&cow) else {
            return 0;
        };
        let norm = normalize_model_id(raw_str);
        self.intern_str(norm)
    }

    #[inline]
    fn intern_str(&mut self, norm: &str) -> u16 {
        for (i, &pm) in PREINTERNED_MODELS.iter().enumerate() {
            if norm == pm {
                return i as u16;
            }
        }
        if let Some(&idx) = self.to_idx.get(norm) {
            return idx;
        }
        let idx = (PREINTERNED_MODELS.len() + self.names.len()) as u16;
        let owned = norm.to_string();
        self.names.push(owned.clone());
        self.to_idx.insert(owned, idx);
        idx
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PromptRecord {
    uuid_hash: u128,
    has_uuid: bool,
    month: u8,
    day: u8,
}

struct ChunkSummary {
    interner: ModelInterner,
    min_ts_ms: Option<i64>,
    nohash_sessions: FxHashSet<u128>,
    prompts: Vec<PromptRecord>,
    tool_use_ids: FxHashSet<u128>,
    hashed_index: FxHashMap<u128, u32>,
    hashed_entries: Vec<(u128, CompactEntry)>,
    nohash_entries: Vec<CompactEntry>,
}

impl ChunkSummary {
    fn new() -> Self {
        Self {
            interner: ModelInterner::new(),
            min_ts_ms: None,
            nohash_sessions: FxHashSet::default(),
            prompts: Vec::new(),
            tool_use_ids: FxHashSet::default(),
            hashed_index: FxHashMap::default(),
            hashed_entries: Vec::new(),
            nohash_entries: Vec::new(),
        }
    }

    #[inline]
    fn upsert_hashed(&mut self, key: u128, entry: CompactEntry) {
        if let Some(&idx) = self.hashed_index.get(&key) {
            self.hashed_entries[idx as usize].1 = entry;
        } else {
            let idx = self.hashed_entries.len() as u32;
            self.hashed_entries.push((key, entry));
            self.hashed_index.insert(key, idx);
        }
    }
}

enum UserContentKind<'a> {
    None,
    ToolResult,
    RawString(&'a [u8]),
    ImageOnly,
}

macro_rules! impl_jsonl_chunk_scanner {
    (
        mod_name: $mod_name:ident,
        fn_attr: [ $(#[$tf:meta])* ],
        skip_str_fn: $skip_str:ident,
        skip_val_fn: $skip_val:ident
    ) => {
        mod $mod_name {
            #![allow(unused_unsafe)]
            use super::*;

            $(#[$tf])*
            #[inline]
            unsafe fn skip_json_string_content(buf: &[u8], start: usize) -> Option<usize> {
                super::$skip_str(buf, start)
            }

            $(#[$tf])*
            #[inline]
            unsafe fn skip_json_value_single_line(buf: &[u8], pos: usize) -> Option<usize> {
                super::$skip_val(buf, pos)
            }

            $(#[$tf])*
            #[inline]
            unsafe fn skip_json_value(buf: &[u8], pos: usize) -> Option<usize> {
                skip_json_value_single_line(buf, pos)
            }

            $(#[$tf])*
            #[inline]
            unsafe fn read_raw_json_str<'a>(buf: &'a [u8], pos: usize) -> Option<(&'a [u8], usize)> {
                let i = skip_ws(buf, pos);
                if i >= buf.len() || buf[i] != b'"' {
                    return None;
                }
                let end = skip_json_string_content(buf, i + 1)?;
                Some((&buf[i + 1..end - 1], end))
            }

            $(#[$tf])*
            #[inline]
            unsafe fn parse_json_number_as_i64(buf: &[u8], pos: usize) -> Option<(i64, usize)> {
                let mut i = skip_ws(buf, pos);
                if i >= buf.len() {
                    return None;
                }
                if !matches!(buf[i], b'-' | b'0'..=b'9') {
                    let end = skip_json_value(buf, i)?;
                    return Some((0, end));
                }
                let start = i;
                let mut neg = false;
                if buf[i] == b'-' {
                    neg = true;
                    i += 1;
                }
                if i >= buf.len() || !buf[i].is_ascii_digit() {
                    return None;
                }
                let mut val: i64 = 0;
                let mut overflow = false;
                while i < buf.len() && buf[i].is_ascii_digit() {
                    if let Some(next_v) = val
                        .checked_mul(10)
                        .and_then(|v| v.checked_add((buf[i] - b'0') as i64))
                    {
                        val = next_v;
                    } else {
                        overflow = true;
                    }
                    i += 1;
                }
                if i < buf.len() && matches!(buf[i], b'.' | b'e' | b'E') {
                    while i < buf.len() && matches!(buf[i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                        i += 1;
                    }
                    let s = std::str::from_utf8(&buf[start..i]).ok()?;
                    let f: f64 = s.parse().ok()?;
                    return Some((if f.is_finite() { f as i64 } else { 0 }, i));
                }
                if overflow {
                    let s = std::str::from_utf8(&buf[start..i]).ok()?;
                    let f: f64 = s.parse().ok()?;
                    return Some((if f.is_finite() { f as i64 } else { 0 }, i));
                }
                Some((if neg { -val } else { val }, i))
            }

            $(#[$tf])*
            #[inline]
            unsafe fn parse_json_f64_opt(buf: &[u8], pos: usize) -> Option<(Option<f64>, usize)> {
                let i = skip_ws(buf, pos);
                if i >= buf.len() {
                    return None;
                }
                if !matches!(buf[i], b'-' | b'0'..=b'9') {
                    let end = skip_json_value(buf, i)?;
                    return Some((None, end));
                }
                let mut end = i + 1;
                while end < buf.len() && matches!(buf[end], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                    end += 1;
                }
                let s = std::str::from_utf8(&buf[i..end]).ok()?;
                let v: f64 = s.parse().ok()?;
                Some((if v.is_finite() { Some(v) } else { None }, end))
            }

            $(#[$tf])*
            #[inline]
            unsafe fn parse_json_truthy_bool(buf: &[u8], pos: usize) -> Option<(bool, usize)> {
                let i = skip_ws(buf, pos);
                if i >= buf.len() {
                    return None;
                }
                if buf[i] == b't' && buf[i..].starts_with(b"true") {
                    Some((true, i + 4))
                } else if buf[i] == b'f' && buf[i..].starts_with(b"false") {
                    Some((false, i + 5))
                } else if buf[i] == b'n' && buf[i..].starts_with(b"null") {
                    Some((false, i + 4))
                } else if buf[i] == b'"' {
                    let (s, end) = read_raw_json_str(buf, i)?;
                    Some((!s.is_empty(), end))
                } else if matches!(buf[i], b'-' | b'0'..=b'9') {
                    let (v, end) = parse_json_f64_opt(buf, i)?;
                    Some((v.map(|x| x != 0.0).unwrap_or(false), end))
                } else {
                    let end = skip_json_value(buf, i)?;
                    Some((true, end))
                }
            }

            $(#[$tf])*
            unsafe fn parse_entry_timestamp_ms_and_year(
                buf: &[u8],
                pos: usize,
            ) -> Option<(Option<(i64, i32)>, usize)> {
                let i = skip_ws(buf, pos);
                if i >= buf.len() {
                    return None;
                }
                if buf[i] == b'"' {
                    let (raw, end) = read_raw_json_str(buf, i)?;
                    if raw.is_empty() {
                        return Some((None, end));
                    }
                    if memchr(b'\\', raw).is_none() {
                        let Some(ms) = parse_iso_timestamp_ms(raw) else {
                            return Some((None, end));
                        };
                        let lyr = fast_utc_z_year(raw).unwrap_or_else(|| utc_ms_to_local_ymd(ms).0);
                        return Some((Some((ms, lyr)), end));
                    }
                    let cow = decode_cow_bytes(raw)?;
                    let Some(ms) = parse_iso_timestamp_ms(&cow) else {
                        return Some((None, end));
                    };
                    let lyr = utc_ms_to_local_ymd(ms).0;
                    return Some((Some((ms, lyr)), end));
                }
                if matches!(buf[i], b'-' | b'0'..=b'9') {
                    let (val_opt, end) = parse_json_f64_opt(buf, i)?;
                    if let Some(v) = val_opt {
                        if v != 0.0 {
                            let ms = v.trunc() as i64;
                            let lyr = utc_ms_to_local_ymd(ms).0;
                            return Some((Some((ms, lyr)), end));
                        }
                    }
                    return Some((None, end));
                }
                let end = skip_json_value(buf, i)?;
                Some((None, end))
            }

$(#[$tf])*
unsafe fn parse_usage_obj(buf: &[u8], pos: usize, entry: &mut CompactEntry) -> Option<usize> {
    let mut i = skip_ws(buf, pos);
    if i >= buf.len() {
        return None;
    }
    if buf[i] == b'n' && buf[i..].starts_with(b"null") {
        return Some(i + 4);
    }
    if buf[i] != b'{' {
        return skip_json_value(buf, i);
    }
    entry.has_usage = true;
    i = skip_ws(buf, i + 1);
    if i < buf.len() && buf[i] == b'}' {
        return Some(i + 1);
    }
    loop {
        let (key, after_key) = read_raw_json_str(buf, i)?;
        i = skip_ws(buf, after_key);
        if i >= buf.len() || buf[i] != b':' {
            return None;
        }
        i += 1;
        match key {
            b"input_tokens" => {
                let (v, next) = parse_json_number_as_i64(buf, i)?;
                entry.input_tokens = v;
                i = next;
            }
            b"output_tokens" => {
                let (v, next) = parse_json_number_as_i64(buf, i)?;
                entry.output_tokens = v;
                i = next;
            }
            b"cache_creation_input_tokens" => {
                let (v, next) = parse_json_number_as_i64(buf, i)?;
                entry.cache_create_tokens = v;
                i = next;
            }
            b"cache_read_input_tokens" => {
                let (v, next) = parse_json_number_as_i64(buf, i)?;
                entry.cache_read_tokens = v;
                i = next;
            }
            b"cache_creation" => {
                let mut j = skip_ws(buf, i);
                if j < buf.len() && buf[j] == b'{' {
                    j = skip_ws(buf, j + 1);
                    if j < buf.len() && buf[j] == b'}' {
                        i = j + 1;
                    } else {
                        loop {
                            let (ck, ak) = read_raw_json_str(buf, j)?;
                            j = skip_ws(buf, ak);
                            if j >= buf.len() || buf[j] != b':' {
                                return None;
                            }
                            j += 1;
                            if ck == b"ephemeral_1h_input_tokens" {
                                let (v, next) = parse_json_number_as_i64(buf, j)?;
                                entry.cache_create_1h_tokens = v;
                                j = next;
                            } else {
                                j = skip_json_value(buf, j)?;
                            }
                            j = skip_ws(buf, j);
                            if j < buf.len() && buf[j] == b',' {
                                j += 1;
                            } else if j < buf.len() && buf[j] == b'}' {
                                i = j + 1;
                                break;
                            } else {
                                return None;
                            }
                        }
                    }
                } else {
                    i = skip_json_value(buf, i)?;
                }
            }
            b"output_tokens_details" => {
                let mut j = skip_ws(buf, i);
                if j < buf.len() && buf[j] == b'{' {
                    j = skip_ws(buf, j + 1);
                    if j < buf.len() && buf[j] == b'}' {
                        i = j + 1;
                    } else {
                        loop {
                            let (ck, ak) = read_raw_json_str(buf, j)?;
                            j = skip_ws(buf, ak);
                            if j >= buf.len() || buf[j] != b':' {
                                return None;
                            }
                            j += 1;
                            if ck == b"thinking_tokens" {
                                let (v, next) = parse_json_number_as_i64(buf, j)?;
                                entry.reasoning_tokens = v;
                                j = next;
                            } else {
                                j = skip_json_value(buf, j)?;
                            }
                            j = skip_ws(buf, j);
                            if j < buf.len() && buf[j] == b',' {
                                j += 1;
                            } else if j < buf.len() && buf[j] == b'}' {
                                i = j + 1;
                                break;
                            } else {
                                return None;
                            }
                        }
                    }
                } else {
                    i = skip_json_value(buf, i)?;
                }
            }
            b"server_tool_use" => {
                let mut j = skip_ws(buf, i);
                if j < buf.len() && buf[j] == b'{' {
                    j = skip_ws(buf, j + 1);
                    if j < buf.len() && buf[j] == b'}' {
                        i = j + 1;
                    } else {
                        loop {
                            let (ck, ak) = read_raw_json_str(buf, j)?;
                            j = skip_ws(buf, ak);
                            if j >= buf.len() || buf[j] != b':' {
                                return None;
                            }
                            j += 1;
                            if ck == b"web_search_requests" {
                                let (v, next) = parse_json_number_as_i64(buf, j)?;
                                entry.web_search_requests = v;
                                j = next;
                            } else {
                                j = skip_json_value(buf, j)?;
                            }
                            j = skip_ws(buf, j);
                            if j < buf.len() && buf[j] == b',' {
                                j += 1;
                            } else if j < buf.len() && buf[j] == b'}' {
                                i = j + 1;
                                break;
                            } else {
                                return None;
                            }
                        }
                    }
                } else {
                    i = skip_json_value(buf, i)?;
                }
            }
            _ => {
                i = skip_json_value(buf, i)?;
            }
        }
        i = skip_ws(buf, i);
        if i < buf.len() && buf[i] == b',' {
            i += 1;
        } else if i < buf.len() && buf[i] == b'}' {
            return Some(i + 1);
        } else {
            return None;
        }
    }
}

$(#[$tf])*
unsafe fn parse_assistant_content(
    buf: &[u8],
    pos: usize,
    tool_hashes_out: &mut Vec<u128>,
    anon_tools: &mut u32,
) -> Option<usize> {
    let mut i = skip_ws(buf, pos);
    if i >= buf.len() || buf[i] != b'[' {
        return skip_json_value(buf, i);
    }
    i = skip_ws(buf, i + 1);
    if i < buf.len() && buf[i] == b']' {
        return Some(i + 1);
    }
    loop {
        i = skip_ws(buf, i);
        if i < buf.len() && buf[i] == b'{' {
            let mut j = skip_ws(buf, i + 1);
            if j < buf.len() && buf[j] == b'}' {
                i = j + 1;
            } else {
                let mut is_tool_use = false;
                let mut id_slice: Option<&[u8]> = None;
                loop {
                    let (bk, ak) = read_raw_json_str(buf, j)?;
                    j = skip_ws(buf, ak);
                    if j >= buf.len() || buf[j] != b':' {
                        return None;
                    }
                    j += 1;
                    match bk {
                        b"type" => {
                            if let Some((tv, next)) = read_raw_json_str(buf, j) {
                                is_tool_use = tv == b"tool_use";
                                j = next;
                            } else {
                                j = skip_json_value(buf, j)?;
                            }
                        }
                        b"id" => {
                            if let Some((iv, next)) = read_raw_json_str(buf, j) {
                                id_slice = Some(iv);
                                j = next;
                            } else {
                                j = skip_json_value(buf, j)?;
                            }
                        }
                        _ => {
                            j = skip_json_value(buf, j)?;
                        }
                    }
                    j = skip_ws(buf, j);
                    if j < buf.len() && buf[j] == b',' {
                        j += 1;
                    } else if j < buf.len() && buf[j] == b'}' {
                        i = j + 1;
                        break;
                    } else {
                        return None;
                    }
                }
                if is_tool_use {
                    match id_slice {
                        Some(raw_id) if !raw_id.is_empty() => {
                            if let Some(cow) = decode_cow_bytes(raw_id) {
                                if !cow.is_empty() {
                                    tool_hashes_out.push(hash128_bytes(&cow));
                                } else {
                                    *anon_tools += 1;
                                }
                            } else {
                                *anon_tools += 1;
                            }
                        }
                        _ => *anon_tools += 1,
                    }
                }
            }
        } else {
            i = skip_json_value(buf, i)?;
        }
        i = skip_ws(buf, i);
        if i < buf.len() && buf[i] == b',' {
            i += 1;
        } else if i < buf.len() && buf[i] == b']' {
            return Some(i + 1);
        } else {
            return None;
        }
    }
}

$(#[$tf])*
unsafe fn parse_user_content<'a>(buf: &'a [u8], pos: usize) -> Option<(UserContentKind<'a>, usize)> {
    let mut i = skip_ws(buf, pos);
    if i >= buf.len() {
        return None;
    }
    if buf[i] == b'"' {
        let (s, end) = read_raw_json_str(buf, i)?;
        return Some((UserContentKind::RawString(s), end));
    }
    if buf[i] != b'[' {
        let end = skip_json_value(buf, i)?;
        return Some((UserContentKind::None, end));
    }
    let arr_start = i;
    i = skip_ws(buf, i + 1);
    if i < buf.len() && buf[i] == b']' {
        return Some((UserContentKind::None, i + 1));
    }
    let mut first_text: Option<&'a [u8]> = None;
    let mut has_image = false;
    loop {
        i = skip_ws(buf, i);
        if i < buf.len() && buf[i] == b'{' {
            let mut j = skip_ws(buf, i + 1);
            if j < buf.len() && buf[j] == b'}' {
                i = j + 1;
            } else {
                let mut btype: Option<&'a [u8]> = None;
                let mut btext: Option<&'a [u8]> = None;
                loop {
                    let (bk, ak) = read_raw_json_str(buf, j)?;
                    j = skip_ws(buf, ak);
                    if j >= buf.len() || buf[j] != b':' {
                        return None;
                    }
                    j += 1;
                    match bk {
                        b"type" => {
                            if let Some((tv, next)) = read_raw_json_str(buf, j) {
                                if tv == b"tool_result" {
                                    let arr_end = skip_json_value(buf, arr_start)?;
                                    return Some((UserContentKind::ToolResult, arr_end));
                                }
                                btype = Some(tv);
                                j = next;
                            } else {
                                j = skip_json_value(buf, j)?;
                            }
                        }
                        b"text" => {
                            if first_text.is_none() {
                                if let Some((tx, next)) = read_raw_json_str(buf, j) {
                                    btext = Some(tx);
                                    j = next;
                                } else {
                                    j = skip_json_value(buf, j)?;
                                }
                            } else {
                                j = skip_json_value(buf, j)?;
                            }
                        }
                        _ => {
                            j = skip_json_value(buf, j)?;
                        }
                    }
                    j = skip_ws(buf, j);
                    if j < buf.len() && buf[j] == b',' {
                        j += 1;
                    } else if j < buf.len() && buf[j] == b'}' {
                        i = j + 1;
                        break;
                    } else {
                        return None;
                    }
                }
                if btype == Some(b"text") && first_text.is_none() && btext.is_some() {
                    first_text = btext;
                } else if btype == Some(b"image") {
                    has_image = true;
                }
            }
        } else {
            i = skip_json_value(buf, i)?;
        }
        i = skip_ws(buf, i);
        if i < buf.len() && buf[i] == b',' {
            i += 1;
        } else if i < buf.len() && buf[i] == b']' {
            let kind = if let Some(tx) = first_text {
                UserContentKind::RawString(tx)
            } else if has_image {
                UserContentKind::ImageOnly
            } else {
                UserContentKind::None
            };
            return Some((kind, i + 1));
        } else {
            return None;
        }
    }
}

/// Single-pass streaming JSONL record parser starting at `line_start` inside `data`.
/// Touches each byte AT MOST ONCE (no separate pre-`memchr(b'\n')` pass that evicts L1/L2 cache!),
/// returning the byte index immediately following this line's `\n` (or `data.len()`).
$(#[$tf])*
unsafe fn process_streaming_record(
    data: &[u8],
    line_start: usize,
    target_year: i32,
    out: &mut ChunkSummary,
    tool_scratch: &mut Vec<u128>,
) -> usize {
    let start = skip_hspace(data, line_start);
    if start >= data.len() {
        return data.len();
    }
    if data[start] == b'\n' {
        return start + 1;
    }
    if data[start] != b'{' {
        return jump_past_newline(data, start);
    }

    let rem = &data[start..];
    // Fast header reject for timestamp-less bulk record types (saves >1.25 GiB in 1 pass!)
    if rem.starts_with(b"{\"type\":\"api-request-blob\",")
        || rem.starts_with(b"{\"type\":\"file-history-snapshot\",")
        || rem.starts_with(b"{\"type\":\"last-prompt\",")
        || rem.starts_with(b"{\"type\":\"atis-latch\",")
        || rem.starts_with(b"{\"type\":\"custom-title\",")
        || rem.starts_with(b"{\"type\":\"agent-name\",")
        || rem.starts_with(b"{\"type\":\"mode\",")
    {
        return jump_past_newline(data, start + 20);
    }

    // Note: keep all indices relative to `rem` (`&data[start..]`), aborting via `jump_past_newline(data, start + cur)` on skip/malformed!
    let mut i = skip_hspace(rem, 1);
    if i >= rem.len() {
        return data.len();
    }
    if rem[i] == b'}' {
        let after = skip_hspace(rem, i + 1);
        if after >= rem.len() {
            return data.len();
        }
        if rem[after] == b'\n' {
            return start + after + 1;
        }
        return jump_past_newline(data, start + after);
    }

    let line = rem;
    let mut top_type: Option<&[u8]> = None;
    let mut has_top_type = false;
    let mut msg_role: Option<&[u8]> = None;
    let mut msg_id: Option<&[u8]> = None;
    let mut msg_model: Option<&[u8]> = None;
    let mut req_id: Option<&[u8]> = None;
    let mut uuid: Option<&[u8]> = None;
    let mut session_id: Option<&[u8]> = None;
    let mut origin_kind: Option<&[u8]> = None;
    let mut is_meta = false;
    let mut is_compact = false;
    let mut is_sidechain = false;
    let mut has_tool_use_result = false;
    let mut ts_ms_parsed: Option<i64> = None;
    let mut user_content_kind: UserContentKind = UserContentKind::None;
    let mut content_pos_deferred: Option<usize> = None;

    let mut compact = CompactEntry::default();
    tool_scratch.clear();
    let end_after_record: usize;

    loop {
        let Some((key, after_key)) = read_raw_json_str(line, i) else {
            return jump_past_newline(data, start + i);
        };
        i = skip_hspace(line, after_key);
        if i >= line.len() || line[i] != b':' {
            return jump_past_newline(data, start + i);
        }
        i += 1;

        match key {
            b"type" => {
                let vi = skip_hspace(line, i);
                if vi < line.len() && line[vi] == b'n' && line[vi..].starts_with(b"null") {
                    i = vi + 4;
                } else if let Some((s, next)) = read_raw_json_str(line, vi) {
                    has_top_type = true;
                    top_type = Some(s);
                    i = next;
                } else {
                    has_top_type = true;
                    let Some(next) = skip_json_value_single_line(line, vi) else {
                        return jump_past_newline(data, start + vi);
                    };
                    i = next;
                }
            }
            b"timestamp" => {
                let Some((ts_opt, next)) = parse_entry_timestamp_ms_and_year(line, i) else {
                    return jump_past_newline(data, start + i);
                };
                match ts_opt {
                    Some((ms, lyr)) if lyr == target_year => {
                        ts_ms_parsed = Some(ms);
                    }
                    _ => return jump_past_newline(data, start + next),
                }
                i = next;
            }
            b"sessionId" => {
                if let Some((s, next)) = read_raw_json_str(line, i) {
                    session_id = Some(s);
                    i = next;
                } else {
                    let Some(next) = skip_json_value_single_line(line, i) else {
                        return jump_past_newline(data, start + i);
                    };
                    i = next;
                }
            }
            b"requestId" => {
                if let Some((s, next)) = read_raw_json_str(line, i) {
                    req_id = Some(s);
                    i = next;
                } else {
                    let Some(next) = skip_json_value_single_line(line, i) else {
                        return jump_past_newline(data, start + i);
                    };
                    i = next;
                }
            }
            b"uuid" => {
                if let Some((s, next)) = read_raw_json_str(line, i) {
                    uuid = Some(s);
                    i = next;
                } else {
                    let Some(next) = skip_json_value_single_line(line, i) else {
                        return jump_past_newline(data, start + i);
                    };
                    i = next;
                }
            }
            b"isSidechain" => {
                let Some((b, next)) = parse_json_truthy_bool(line, i) else {
                    return jump_past_newline(data, start + i);
                };
                is_sidechain = b;
                i = next;
            }
            b"isMeta" => {
                let Some((b, next)) = parse_json_truthy_bool(line, i) else {
                    return jump_past_newline(data, start + i);
                };
                is_meta = b;
                i = next;
            }
            b"isCompactSummary" => {
                let Some((b, next)) = parse_json_truthy_bool(line, i) else {
                    return jump_past_newline(data, start + i);
                };
                is_compact = b;
                i = next;
            }
            b"toolUseResult" => {
                has_tool_use_result = true;
                // Fast tail shortcut: on huge user tool_result lines (>4 KB) where timestamp & role="user" are already known,
                // nothing after `toolUseResult` matters except `sessionId` at the very tail of the line!
                if has_top_type
                    && top_type == Some(b"user")
                    && ts_ms_parsed.is_some()
                    && line.len().saturating_sub(i) > 4096
                {
                    if let Some(nl_rel) = memchr(b'\n', &line[i..]) {
                        let line_end = i + nl_rel;
                        let record_slice = trim_ascii(&line[..line_end]);
                        if record_slice.ends_with(b"}") {
                            let tail_start = record_slice.len().saturating_sub(512);
                            let tail = &record_slice[tail_start..];
                            if let Some(sid_pos) = find_subslice(tail, b"\"sessionId\":\"") {
                                let val_start = tail_start + sid_pos + 13;
                                if let Some(end_q) = skip_json_string_content(record_slice, val_start) {
                                    session_id = Some(&record_slice[val_start..end_q - 1]);
                                    end_after_record = start + line_end + 1;
                                    break;
                                }
                            }
                        }
                    }
                }
                let Some(next) = skip_json_value_single_line(line, i) else {
                    return jump_past_newline(data, start + i);
                };
                i = next;
            }
            b"costUSD" => {
                let Some((v, next)) = parse_json_f64_opt(line, i) else {
                    return jump_past_newline(data, start + i);
                };
                if let Some(c) = v {
                    compact.has_cost = true;
                    compact.cost_usd = c;
                }
                i = next;
            }
            b"origin" => {
                let mut j = skip_hspace(line, i);
                if j < line.len() && line[j] == b'{' {
                    j = skip_hspace(line, j + 1);
                    if j < line.len() && line[j] == b'}' {
                        i = j + 1;
                    } else {
                        loop {
                            let Some((ok, ak)) = read_raw_json_str(line, j) else {
                                return jump_past_newline(data, start + j);
                            };
                            j = skip_hspace(line, ak);
                            if j >= line.len() || line[j] != b':' {
                                return jump_past_newline(data, start + j);
                            }
                            j += 1;
                            if ok == b"kind" {
                                if let Some((kv, next)) = read_raw_json_str(line, j) {
                                    origin_kind = Some(kv);
                                    j = next;
                                } else {
                                    let Some(next) = skip_json_value_single_line(line, j) else {
                                        return jump_past_newline(data, start + j);
                                    };
                                    j = next;
                                }
                            } else {
                                let Some(next) = skip_json_value_single_line(line, j) else {
                                    return jump_past_newline(data, start + j);
                                };
                                j = next;
                            }
                            j = skip_hspace(line, j);
                            if j < line.len() && line[j] == b',' {
                                j += 1;
                            } else if j < line.len() && line[j] == b'}' {
                                i = j + 1;
                                break;
                            } else {
                                return jump_past_newline(data, start + j);
                            }
                        }
                    }
                } else {
                    let Some(next) = skip_json_value_single_line(line, i) else {
                        return jump_past_newline(data, start + i);
                    };
                    i = next;
                }
            }
            b"message" => {
                let mut j = skip_hspace(line, i);
                if j < line.len() && line[j] == b'{' {
                    j = skip_hspace(line, j + 1);
                    if j < line.len() && line[j] == b'}' {
                        i = j + 1;
                    } else {
                        loop {
                            let Some((mk, ak)) = read_raw_json_str(line, j) else {
                                return jump_past_newline(data, start + j);
                            };
                            j = skip_hspace(line, ak);
                            if j >= line.len() || line[j] != b':' {
                                return jump_past_newline(data, start + j);
                            }
                            j += 1;
                            match mk {
                                b"role" => {
                                    if let Some((rv, next)) = read_raw_json_str(line, j) {
                                        msg_role = Some(rv);
                                        j = next;
                                    } else {
                                        let Some(next) = skip_json_value_single_line(line, j) else {
                                            return jump_past_newline(data, start + j);
                                        };
                                        j = next;
                                    }
                                }
                                b"id" => {
                                    if let Some((iv, next)) = read_raw_json_str(line, j) {
                                        msg_id = Some(iv);
                                        j = next;
                                    } else {
                                        let Some(next) = skip_json_value_single_line(line, j) else {
                                            return jump_past_newline(data, start + j);
                                        };
                                        j = next;
                                    }
                                }
                                b"model" => {
                                    if let Some((mv, next)) = read_raw_json_str(line, j) {
                                        msg_model = Some(mv);
                                        j = next;
                                    } else {
                                        let Some(next) = skip_json_value_single_line(line, j) else {
                                            return jump_past_newline(data, start + j);
                                        };
                                        j = next;
                                    }
                                }
                                b"usage" => {
                                    let Some(next) = parse_usage_obj(line, j, &mut compact) else {
                                        return jump_past_newline(data, start + j);
                                    };
                                    j = next;
                                }
                                b"content" => {
                                    let eff_role = if has_top_type { top_type } else { msg_role };
                                    if eff_role == Some(b"user") {
                                        if is_sidechain || is_meta || is_compact || has_tool_use_result
                                        {
                                            let Some(next) = skip_json_value_single_line(line, j)
                                            else {
                                                return jump_past_newline(data, start + j);
                                            };
                                            j = next;
                                        } else {
                                            let Some((uk, next)) = parse_user_content(line, j)
                                            else {
                                                return jump_past_newline(data, start + j);
                                            };
                                            user_content_kind = uk;
                                            j = next;
                                        }
                                    } else if eff_role == Some(b"assistant") {
                                        let is_synth = msg_model
                                            .map(|m| trim_ascii(m) == b"<synthetic>")
                                            .unwrap_or(false);
                                        if is_synth {
                                            let Some(next) = skip_json_value_single_line(line, j)
                                            else {
                                                return jump_past_newline(data, start + j);
                                            };
                                            j = next;
                                        } else {
                                            let Some(next) = parse_assistant_content(
                                                line,
                                                j,
                                                tool_scratch,
                                                &mut compact.anon_tool_calls,
                                            ) else {
                                                return jump_past_newline(data, start + j);
                                            };
                                            j = next;
                                        }
                                    } else if !has_top_type && msg_role.is_none() {
                                        content_pos_deferred = Some(j);
                                        let Some(next) = skip_json_value_single_line(line, j) else {
                                            return jump_past_newline(data, start + j);
                                        };
                                        j = next;
                                    } else {
                                        let Some(next) = skip_json_value_single_line(line, j) else {
                                            return jump_past_newline(data, start + j);
                                        };
                                        j = next;
                                    }
                                }
                                _ => {
                                    let Some(next) = skip_json_value_single_line(line, j) else {
                                        return jump_past_newline(data, start + j);
                                    };
                                    j = next;
                                }
                            }
                            j = skip_hspace(line, j);
                            if j < line.len() && line[j] == b',' {
                                j += 1;
                            } else if j < line.len() && line[j] == b'}' {
                                i = j + 1;
                                break;
                            } else {
                                return jump_past_newline(data, start + j);
                            }
                        }
                    }
                } else {
                    let Some(next) = skip_json_value_single_line(line, i) else {
                        return jump_past_newline(data, start + i);
                    };
                    i = next;
                }
            }
            b"shape" | b"params" => {
                if has_top_type
                    && top_type != Some(b"user")
                    && top_type != Some(b"assistant")
                    && ts_ms_parsed.is_some()
                    && session_id.is_some()
                    && line.len().saturating_sub(i) > 2048
                {
                    if let Some(nl_rel) = memchr(b'\n', &line[i..]) {
                        let line_end = i + nl_rel;
                        if trim_ascii(&line[..line_end]).ends_with(b"}") {
                            end_after_record = start + line_end + 1;
                            break;
                        }
                    }
                }
                let Some(next) = skip_json_value_single_line(line, i) else {
                    return jump_past_newline(data, start + i);
                };
                i = next;
            }
            _ => {
                let Some(next) = skip_json_value_single_line(line, i) else {
                    return jump_past_newline(data, start + i);
                };
                i = next;
            }
        }

        i = skip_hspace(line, i);
        if i < line.len() && line[i] == b',' {
            i += 1;
        } else if i < line.len() && line[i] == b'}' {
            let after = skip_hspace(line, i + 1);
            if after >= line.len() {
                end_after_record = data.len();
                break;
            } else if line[after] == b'\n' {
                end_after_record = start + after + 1;
                break;
            } else {
                // Trailing garbage before newline -> reject line
                return jump_past_newline(data, start + after);
            }
        } else {
            return jump_past_newline(data, start + i);
        }
    }

    let Some(epoch_ms) = ts_ms_parsed else {
        return end_after_record;
    };

    out.min_ts_ms = Some(match out.min_ts_ms {
        Some(cur) => cur.min(epoch_ms),
        None => epoch_ms,
    });

    let eff_role = if has_top_type { top_type } else { msg_role };
    let model_idx = msg_model.map(|m| out.interner.intern(m)).unwrap_or(0);

    if let Some(cpos) = content_pos_deferred {
        if eff_role == Some(b"user")
            && !is_sidechain
            && !is_meta
            && !is_compact
            && !has_tool_use_result
        {
            if let Some((uk, _)) = parse_user_content(line, cpos) {
                user_content_kind = uk;
            }
        } else if eff_role == Some(b"assistant") && model_idx != 1 {
            let _ = parse_assistant_content(line, cpos, tool_scratch, &mut compact.anon_tool_calls);
        }
    }

    if eff_role == Some(b"user")
        && !is_sidechain
        && !is_meta
        && !is_compact
        && !has_tool_use_result
    {
        let origin_ok = match origin_kind {
            Some(k) => decode_cow_bytes(k)
                .map(|c| c.as_ref() == b"human")
                .unwrap_or(false),
            None => true,
        };
        if origin_ok {
            let is_prompt = match user_content_kind {
                UserContentKind::RawString(raw) => check_prompt_text_valid(raw, origin_kind.is_some()),
                UserContentKind::ImageOnly => true,
                _ => false,
            };
            if is_prompt {
                let (_ly, lm, ld) = utc_ms_to_local_ymd(epoch_ms);
                let (uuid_hash, has_uuid) = match uuid {
                    Some(raw_u) => match decode_cow_bytes(raw_u) {
                        Some(cow) => (hash128_bytes(&cow), true),
                        None => (0, false),
                    },
                    None => (0, false),
                };
                out.prompts.push(PromptRecord {
                    uuid_hash,
                    has_uuid,
                    month: lm as u8,
                    day: ld as u8,
                });
            }
        }
    }

    if eff_role == Some(b"assistant") && model_idx != 1 {
        for &th in tool_scratch.iter() {
            out.tool_use_ids.insert(th);
        }
    }

    if let Some(raw_sid) = session_id {
        if !raw_sid.is_empty() {
            if let Some(cow) = decode_cow_bytes(raw_sid) {
                if !cow.is_empty() {
                    compact.session_hash = hash128_bytes(&cow);
                    compact.has_session = true;
                }
            }
        }
    }
    compact.timestamp_ms = epoch_ms;
    compact.model_idx = model_idx;
    compact.is_assistant = eff_role == Some(b"assistant");

    if let (Some(raw_mid), Some(raw_rid)) = (msg_id, req_id) {
        if !raw_mid.is_empty() && !raw_rid.is_empty() {
            if let (Some(cm), Some(cr)) = (decode_cow_bytes(raw_mid), decode_cow_bytes(raw_rid)) {
                if !cm.is_empty() && !cr.is_empty() {
                    let h = hash128_pair(&cm, &cr);
                    out.upsert_hashed(h, compact);
                    return end_after_record;
                }
            }
        }
    }

    if compact.has_usage
        || compact.has_cost
        || (compact.is_assistant && model_idx != 1 && compact.anon_tool_calls > 0)
    {
        out.nohash_entries.push(compact);
    } else if compact.has_session {
        out.nohash_sessions.insert(compact.session_hash);
    }

    end_after_record
}

            $(#[$tf])*
            pub(super) unsafe fn scan_bytes_slice_inner(data: &[u8], target_year: i32) -> ChunkSummary {
                let mut summary = ChunkSummary::new();
                let mut tool_scratch = Vec::with_capacity(32);
                let mut pos = 0usize;
                while pos < data.len() {
                    pos = process_streaming_record(data, pos, target_year, &mut summary, &mut tool_scratch);
                }
                summary
            }
        }
    };
}

#[cfg(target_arch = "x86_64")]
impl_jsonl_chunk_scanner!(
    mod_name: scanner_avx2,
    fn_attr: [ #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")] ],
    skip_str_fn: skip_json_string_content_avx2,
    skip_val_fn: skip_json_value_single_line_avx2
);

impl_jsonl_chunk_scanner!(
    mod_name: scanner_baseline,
    fn_attr: [],
    skip_str_fn: skip_json_string_content_baseline,
    skip_val_fn: skip_json_value_single_line_baseline
);

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
unsafe fn scan_bytes_slice_avx2(data: &[u8], target_year: i32) -> ChunkSummary {
    scanner_avx2::scan_bytes_slice_inner(data, target_year)
}

fn scan_bytes_slice_baseline(data: &[u8], target_year: i32) -> ChunkSummary {
    // SAFETY: baseline scanner uses pure scalar + memchr3 operations with zero arch intrinsics.
    unsafe { scanner_baseline::scan_bytes_slice_inner(data, target_year) }
}

fn scan_bytes_slice(data: &[u8], target_year: i32) -> ChunkSummary {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("bmi1")
            && std::arch::is_x86_feature_detected!("bmi2")
            && std::arch::is_x86_feature_detected!("lzcnt")
        {
            // SAFETY: avx2, bmi1, bmi2, and lzcnt CPU features were verified at runtime.
            return unsafe { scan_bytes_slice_avx2(data, target_year) };
        }
    }
    scan_bytes_slice_baseline(data, target_year)
}

// ============================================================================
// Per-File Summary & Deterministic Reduction
// ============================================================================

struct FileSummary {
    extra_model_names: Vec<String>, // indices >= PREINTERNED_MODELS.len()
    min_ts_ms: Option<i64>,
    nohash_sessions: Vec<u128>,
    prompts: Vec<PromptRecord>,
    tool_use_ids: Vec<u128>,
    hashed_entries: Vec<(u128, CompactEntry)>,
    nohash_entries: Vec<CompactEntry>,
}

fn chunk_to_file_summary(chunk: ChunkSummary) -> FileSummary {
    let mut seen_p = FxHashSet::default();
    let mut dedup_prompts = Vec::with_capacity(chunk.prompts.len());
    for p in chunk.prompts {
        if p.has_uuid {
            if seen_p.insert(p.uuid_hash) {
                dedup_prompts.push(p);
            }
        } else {
            dedup_prompts.push(p);
        }
    }

    FileSummary {
        extra_model_names: chunk.interner.names,
        min_ts_ms: chunk.min_ts_ms,
        nohash_sessions: chunk.nohash_sessions.into_iter().collect(),
        prompts: dedup_prompts,
        tool_use_ids: chunk.tool_use_ids.into_iter().collect(),
        hashed_entries: chunk.hashed_entries,
        nohash_entries: chunk.nohash_entries,
    }
}

fn merge_chunks_into_file_summary(chunks: Vec<ChunkSummary>) -> FileSummary {
    if chunks.len() == 1 {
        return chunk_to_file_summary(chunks.into_iter().next().unwrap());
    }
    let mut master = ChunkSummary::new();
    let mut seen_p = FxHashSet::default();
    let mut remap = Vec::with_capacity(8);
    let base_len = PREINTERNED_MODELS.len() as u16;

    for ch in chunks {
        if let Some(ts) = ch.min_ts_ms {
            master.min_ts_ms = Some(match master.min_ts_ms {
                Some(cur) => cur.min(ts),
                None => ts,
            });
        }
        master.nohash_sessions.extend(ch.nohash_sessions);
        for p in ch.prompts {
            if p.has_uuid {
                if seen_p.insert(p.uuid_hash) {
                    master.prompts.push(p);
                }
            } else {
                master.prompts.push(p);
            }
        }
        master.tool_use_ids.extend(ch.tool_use_ids);

        let has_extra = !ch.interner.names.is_empty();
        if has_extra {
            remap.clear();
            for name in &ch.interner.names {
                remap.push(master.interner.intern_str(name));
            }
        }
        for (h, mut ce) in ch.hashed_entries {
            if has_extra && ce.model_idx >= base_len {
                ce.model_idx = remap[(ce.model_idx - base_len) as usize];
            }
            master.upsert_hashed(h, ce);
        }
        for mut ce in ch.nohash_entries {
            if has_extra && ce.model_idx >= base_len {
                ce.model_idx = remap[(ce.model_idx - base_len) as usize];
            }
            master.nohash_entries.push(ce);
        }
    }

    FileSummary {
        extra_model_names: master.interner.names,
        min_ts_ms: master.min_ts_ms,
        nohash_sessions: master.nohash_sessions.into_iter().collect(),
        prompts: master.prompts,
        tool_use_ids: master.tool_use_ids.into_iter().collect(),
        hashed_entries: master.hashed_entries,
        nohash_entries: master.nohash_entries,
    }
}

#[derive(Clone, Default)]
struct ModelUsageSummary {
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    web_search_requests: i64,
}

#[derive(Clone, Default)]
struct MergedUsageSummary {
    rates: crate::rates::Usage,
    total_input_tokens: i64,
    total_output_tokens: i64,
    total_cache_creation_tokens: i64,
    total_cache_read_tokens: i64,
    total_reasoning_tokens: i64,
    total_tokens: i64,
    total_cost_usd: f64,
    first_timestamp_ms: Option<i64>,
    daily_activity_ordered: Vec<(String, u64)>,
    model_token_totals_ordered: Vec<(String, i64)>,
    model_usage_ordered: Vec<(String, ModelUsageSummary)>,
    total_messages: u64,
    total_sessions: u64,
    total_tool_calls: u64,
    total_web_search_requests: i64,
}

fn reduce_file_summaries(year: i32, files: &[FileSummary], until: i64) -> MergedUsageSummary {
    let mut rates = crate::rates::Usage::default();
    let mut interner = ModelInterner::new();
    let mut min_ts_ms: Option<i64> = None;
    let mut session_ids: FxHashSet<u128> = FxHashSet::with_capacity_and_hasher(1024, Default::default());
    let mut seen_prompts: FxHashSet<u128> = FxHashSet::with_capacity_and_hasher(8192, Default::default());
    let mut day_counts = [[0u64; 32]; 13];
    let mut day_order: Vec<(u8, u8)> = Vec::with_capacity(366);
    let mut total_messages = 0u64;

    let mut tool_use_ids: FxHashSet<u128> =
        FxHashSet::with_capacity_and_hasher(262_144, Default::default());
    let mut hashed_index: FxHashMap<u128, u32> =
        FxHashMap::with_capacity_and_hasher(200_000, Default::default());
    let mut hashed_entries: Vec<CompactEntry> = Vec::with_capacity(180_000);
    let mut nohash_entries: Vec<CompactEntry> = Vec::new();
    let mut remap: Vec<u16> = Vec::with_capacity(16);

    let base_len = PREINTERNED_MODELS.len() as u16;
    for fs_item in files {
        if let Some(ts) = fs_item.min_ts_ms {
            min_ts_ms = Some(match min_ts_ms {
                Some(cur) => cur.min(ts),
                None => ts,
            });
        }
        for &sid in &fs_item.nohash_sessions {
            session_ids.insert(sid);
        }
        for p in &fs_item.prompts {
            let accept = if p.has_uuid {
                seen_prompts.insert(p.uuid_hash)
            } else {
                true
            };
            if accept {
                let m = (p.month as usize).min(12);
                let d = (p.day as usize).min(31);
                if day_counts[m][d] == 0 {
                    day_order.push((p.month, p.day));
                }
                day_counts[m][d] += 1;
                total_messages += 1;
            }
        }
        for &tid in &fs_item.tool_use_ids {
            tool_use_ids.insert(tid);
        }

        let has_extra = !fs_item.extra_model_names.is_empty();
        if has_extra {
            remap.clear();
            for name in &fs_item.extra_model_names {
                remap.push(interner.intern_str(name));
            }
        }

        for &(h, mut ce) in &fs_item.hashed_entries {
            if has_extra && ce.model_idx >= base_len {
                ce.model_idx = remap[(ce.model_idx - base_len) as usize];
            }
            if let Some(&idx) = hashed_index.get(&h) {
                hashed_entries[idx as usize] = ce;
            } else {
                let idx = hashed_entries.len() as u32;
                hashed_entries.push(ce);
                hashed_index.insert(h, idx);
            }
        }
        for &(mut ce) in &fs_item.nohash_entries {
            if has_extra && ce.model_idx >= base_len {
                ce.model_idx = remap[(ce.model_idx - base_len) as usize];
            }
            nohash_entries.push(ce);
        }
    }

    let model_count = interner.len();
    let mut pricing_by_idx: Vec<Option<ModelPricing>> = Vec::with_capacity(model_count);
    for idx in 0..model_count {
        let name = interner.name_at(idx as u16);
        pricing_by_idx.push(if name.is_empty() || name == "<synthetic>" {
            None
        } else {
            lookup_model_pricing(name)
        });
    }

    let mut model_seen_order: Vec<u16> = Vec::with_capacity(model_count);
    let mut model_seen_flag = vec![false; model_count];
    let mut model_totals = vec![0i64; model_count];
    let mut model_usages = vec![ModelUsageSummary::default(); model_count];

    let mut total_input_tokens: i64 = 0;
    let mut total_output_tokens: i64 = 0;
    let mut total_cache_creation_tokens: i64 = 0;
    let mut total_cache_read_tokens: i64 = 0;
    let mut total_reasoning_tokens: i64 = 0;
    let mut total_tokens: i64 = 0;
    let mut total_cost_usd: f64 = 0.0;
    let mut anon_tool_calls: u64 = 0;
    let mut total_web_search_requests: i64 = 0;

    for ce in hashed_entries.iter().chain(nohash_entries.iter()) {
        if ce.has_session {
            session_ids.insert(ce.session_hash);
        }
        if ce.is_assistant && ce.model_idx != 1 {
            anon_tool_calls += ce.anon_tool_calls as u64;
        }
        if ce.has_cost {
            total_cost_usd += ce.cost_usd;
        }
        if !ce.has_usage {
            continue;
        }

        let entry_total =
            ce.input_tokens + ce.output_tokens + ce.cache_creation_tokens_val() + ce.cache_read_tokens;
        total_input_tokens += ce.input_tokens;
        total_output_tokens += ce.output_tokens;
        total_cache_creation_tokens += ce.cache_create_tokens;
        total_cache_read_tokens += ce.cache_read_tokens;
        total_reasoning_tokens += ce.reasoning_tokens;
        total_tokens += entry_total;
        total_web_search_requests += ce.web_search_requests;

        let midx = ce.model_idx as usize;
        if midx >= 1 && midx < model_count && !interner.name_at(ce.model_idx).is_empty() {
            rates.record(ce.timestamp_ms, interner.name_at(ce.model_idx), entry_total.max(0) as u64, until);
            if !model_seen_flag[midx] {
                model_seen_flag[midx] = true;
                model_seen_order.push(ce.model_idx);
            }
            model_totals[midx] += entry_total;
            let mu = &mut model_usages[midx];
            mu.input_tokens += ce.input_tokens;
            mu.output_tokens += ce.output_tokens;
            mu.cache_read_input_tokens += ce.cache_read_tokens;
            mu.cache_creation_input_tokens += ce.cache_create_tokens;
            mu.web_search_requests += ce.web_search_requests;

            if !ce.has_cost && entry_total > 0 {
                if let Some(ref pricing) = pricing_by_idx[midx] {
                    total_cost_usd += calculate_cost_usd(
                        ce.input_tokens,
                        ce.output_tokens,
                        ce.cache_create_tokens,
                        ce.cache_create_1h_tokens,
                        ce.cache_read_tokens,
                        pricing,
                    );
                }
            }
        }
    }

    let daily_activity_ordered: Vec<(String, u64)> = day_order
        .into_iter()
        .map(|(m, d)| {
            (
                format_date_key(year, m as u32, d as u32),
                day_counts[m as usize][d as usize],
            )
        })
        .collect();

    let mut model_token_totals_ordered = Vec::with_capacity(model_seen_order.len());
    let mut model_usage_ordered = Vec::with_capacity(model_seen_order.len());
    for midx_u16 in model_seen_order {
        let midx = midx_u16 as usize;
        let mname = interner.name_at(midx_u16).to_string();
        model_token_totals_ordered.push((mname.clone(), model_totals[midx]));
        model_usage_ordered.push((mname, model_usages[midx].clone()));
    }

    MergedUsageSummary {
        rates,
        total_input_tokens,
        total_output_tokens,
        total_cache_creation_tokens,
        total_cache_read_tokens,
        total_reasoning_tokens,
        total_tokens,
        total_cost_usd,
        first_timestamp_ms: min_ts_ms,
        daily_activity_ordered,
        model_token_totals_ordered,
        model_usage_ordered,
        total_messages,
        total_sessions: session_ids.len() as u64,
        total_tool_calls: (tool_use_ids.len() as u64) + anon_tool_calls,
        total_web_search_requests,
    }
}

impl CompactEntry {
    #[inline]
    fn cache_creation_tokens_val(&self) -> i64 {
        self.cache_create_tokens
    }
}

// ============================================================================
// Multi-Threaded LPT Scanner over Arbitrary Subset of Files
// ============================================================================

fn scan_files_parallel(files: &[FileMeta], year: i32) -> (Vec<FileSummary>, bool) {
    if files.is_empty() {
        return (Vec::new(), true);
    }

    // 1. Open >2 MiB files once and find \n-aligned 2 MiB chunk boundaries via tiny 64 KiB boundary probes (zero mmap, zero TLB shootdowns!)
    const PROBE_LEN: usize = 64 * 1024;
    let large_files: Vec<Option<(fs::File, Vec<(u64, u64)>)>> = files
        .par_iter()
        .map(|fm| {
            if fm.size <= SPLIT_THRESHOLD_BYTES {
                return None;
            }
            let f = open_shared_seq(&fm.path).ok()?;
            let mut ranges = Vec::with_capacity(((fm.size / CHUNK_SIZE_BYTES) as usize) + 2);
            let mut probe = vec![0u8; PROBE_LEN];
            let mut pos = 0u64;
            while pos < fm.size {
                let mut search_at = (pos + CHUNK_SIZE_BYTES).min(fm.size);
                if search_at >= fm.size {
                    ranges.push((pos, fm.size));
                    break;
                }
                let mut end = fm.size;
                while search_at < fm.size {
                    let to_read = ((fm.size - search_at) as usize).min(PROBE_LEN);
                    match read_at(&f, &mut probe[..to_read], search_at) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Some(off) = memchr(b'\n', &probe[..n]) {
                                end = search_at + (off as u64) + 1;
                                break;
                            }
                            search_at += n as u64;
                        }
                        Err(_) => break,
                    }
                }
                ranges.push((pos, end));
                pos = end;
            }
            Some((f, ranges))
        })
        .collect();

    struct WorkChunk {
        file_idx: usize,
        chunk_in_file: usize,
        start: u64,
        end: u64,
    }

    let mut work: Vec<WorkChunk> = Vec::with_capacity(files.len() + 2048);
    let mut chunks_per_file: Vec<usize> = Vec::with_capacity(files.len());

    for (fidx, fm) in files.iter().enumerate() {
        if let Some((_, ref ranges)) = large_files[fidx] {
            chunks_per_file.push(ranges.len());
            for (cidx, &(start, end)) in ranges.iter().enumerate() {
                work.push(WorkChunk {
                    file_idx: fidx,
                    chunk_in_file: cidx,
                    start,
                    end,
                });
            }
        } else {
            chunks_per_file.push(1);
            work.push(WorkChunk {
                file_idx: fidx,
                chunk_in_file: 0,
                start: 0,
                end: fm.size,
            });
        }
    }

    let mut file_chunk_offsets = Vec::with_capacity(files.len());
    let mut running = 0usize;
    for &cnt in &chunks_per_file {
        file_chunk_offsets.push(running);
        running += cnt;
    }

    // LPT schedule: largest chunks first so 9950X3D cores never idle at the tail
    let total_work = work.len();
    let mut sched: Vec<usize> = (0..total_work).collect();
    sched.sort_unstable_by_key(|&wi| std::cmp::Reverse(work[wi].end - work[wi].start));

    let mut chunk_outputs: Vec<Option<ChunkSummary>> = (0..total_work).map(|_| None).collect();
    struct OutPtr(*mut Option<ChunkSummary>);
    unsafe impl Send for OutPtr {}
    unsafe impl Sync for OutPtr {}
    let out_ptr = OutPtr(chunk_outputs.as_mut_ptr());

    let next_ticket = AtomicUsize::new(0);
    let num_threads = rayon::current_num_threads().max(1);

    rayon::scope(|s| {
        let files_ref = files;
        let large_ref = &large_files;
        let work_ref = &work;
        let sched_ref = &sched;
        let offsets_ref = &file_chunk_offsets;
        let ticket_ref = &next_ticket;
        let ptr_ref = &out_ptr;

        for _ in 0..num_threads {
            s.spawn(move |_| {
                // Reusable 2 MiB V-Cache-resident buffer per worker thread!
                let mut read_buf: Vec<u8> = vec![0u8; (CHUNK_SIZE_BYTES as usize) + 65536];
                loop {
                    let t = ticket_ref.fetch_add(1, Ordering::Relaxed);
                    if t >= sched_ref.len() {
                        break;
                    }
                    let wi = sched_ref[t];
                    let wc = &work_ref[wi];
                    let chunk_len = (wc.end - wc.start) as usize;
                    if read_buf.len() < chunk_len {
                        read_buf.resize(chunk_len, 0);
                    }
                    let buf = &mut read_buf[..chunk_len];
                    if chunk_len > 0 {
                        let single;
                        let file = if let Some((ref lf, _)) = large_ref[wc.file_idx] {
                            lf
                        } else {
                            let Ok(f) = open_shared_seq(&files_ref[wc.file_idx].path) else {
                                continue;
                            };
                            single = f;
                            &single
                        };
                        if !read_exact_at_offset(file, buf, wc.start) {
                            continue;
                        }
                    }
                    let summary = scan_bytes_slice(buf, year);
                    let slot_idx = offsets_ref[wc.file_idx] + wc.chunk_in_file;
                    unsafe {
                        *ptr_ref.0.add(slot_idx) = Some(summary);
                    }
                }
            });
        }
    });

    // Group chunks per file in parallel and reduce multi-chunk files
    let mut per_file_chunks: Vec<Vec<ChunkSummary>> = chunks_per_file
        .iter()
        .map(|&cnt| Vec::with_capacity(cnt))
        .collect();
    let mut complete = true;
    for (fidx, &cnt) in chunks_per_file.iter().enumerate() {
        let base = file_chunk_offsets[fidx];
        for c in 0..cnt {
            if let Some(ch) = chunk_outputs[base + c].take() {
                per_file_chunks[fidx].push(ch);
            } else {
                complete = false;
            }
        }
    }

    let summaries = per_file_chunks
        .into_par_iter()
        .map(merge_chunks_into_file_summary)
        .collect();
    (summaries, complete)
}

// ============================================================================
// Binary Stat-Verified Per-File Incremental Cache (cc-v1-{year}.bin)
// Layout:
//   [Header + Manifest + MergedUsageSummary] -> read alone (~460 KB) on 100% hit!
//   [PerFileBody blobs]                      -> read ONLY when >=1 file changed!
// ============================================================================

struct BinWriter {
    buf: Vec<u8>,
}

impl BinWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }
    #[inline]
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    #[inline]
    fn bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }
    #[inline]
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn u128(&mut self, v: u128) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.buf.extend_from_slice(b);
    }
    #[inline]
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
}

struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    #[inline]
    fn u8(&mut self) -> Option<u8> {
        if self.pos + 1 > self.buf.len() {
            return None;
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Some(v)
    }
    #[inline]
    fn bool(&mut self) -> Option<bool> {
        Some(self.u8()? != 0)
    }
    #[inline]
    fn u16(&mut self) -> Option<u16> {
        if self.pos + 2 > self.buf.len() {
            return None;
        }
        let v = u16::from_le_bytes(self.buf[self.pos..self.pos + 2].try_into().ok()?);
        self.pos += 2;
        Some(v)
    }
    #[inline]
    fn u32(&mut self) -> Option<u32> {
        if self.pos + 4 > self.buf.len() {
            return None;
        }
        let v = u32::from_le_bytes(self.buf[self.pos..self.pos + 4].try_into().ok()?);
        self.pos += 4;
        Some(v)
    }
    #[inline]
    fn i32(&mut self) -> Option<i32> {
        if self.pos + 4 > self.buf.len() {
            return None;
        }
        let v = i32::from_le_bytes(self.buf[self.pos..self.pos + 4].try_into().ok()?);
        self.pos += 4;
        Some(v)
    }
    #[inline]
    fn u64(&mut self) -> Option<u64> {
        if self.pos + 8 > self.buf.len() {
            return None;
        }
        let v = u64::from_le_bytes(self.buf[self.pos..self.pos + 8].try_into().ok()?);
        self.pos += 8;
        Some(v)
    }
    #[inline]
    fn i64(&mut self) -> Option<i64> {
        if self.pos + 8 > self.buf.len() {
            return None;
        }
        let v = i64::from_le_bytes(self.buf[self.pos..self.pos + 8].try_into().ok()?);
        self.pos += 8;
        Some(v)
    }
    #[inline]
    fn u128(&mut self) -> Option<u128> {
        if self.pos + 16 > self.buf.len() {
            return None;
        }
        let v = u128::from_le_bytes(self.buf[self.pos..self.pos + 16].try_into().ok()?);
        self.pos += 16;
        Some(v)
    }
    #[inline]
    fn f64(&mut self) -> Option<f64> {
        if self.pos + 8 > self.buf.len() {
            return None;
        }
        let v = f64::from_le_bytes(self.buf[self.pos..self.pos + 8].try_into().ok()?);
        self.pos += 8;
        Some(v)
    }
    #[inline]
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        if self.pos + len > self.buf.len() {
            return None;
        }
        let s = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Some(s)
    }
    #[inline]
    fn string(&mut self) -> Option<String> {
        let b = self.bytes()?;
        std::str::from_utf8(b).ok().map(String::from)
    }
}

fn encode_compact_entry(w: &mut BinWriter, ce: &CompactEntry) {
    let mut flags: u8 = 0;
    if ce.has_session {
        flags |= 1;
    }
    if ce.is_assistant {
        flags |= 2;
    }
    if ce.has_cost {
        flags |= 4;
    }
    if ce.has_usage {
        flags |= 8;
    }
    if ce.anon_tool_calls > 0 {
        flags |= 16;
    }
    w.u8(flags);
    if ce.has_session {
        w.u128(ce.session_hash);
    }
    w.u16(ce.model_idx);
    if ce.anon_tool_calls > 0 {
        w.u32(ce.anon_tool_calls);
    }
    if ce.has_cost {
        w.f64(ce.cost_usd);
    }
    if ce.has_usage {
        w.i64(ce.timestamp_ms);
        w.i64(ce.input_tokens);
        w.i64(ce.output_tokens);
        w.i64(ce.cache_create_tokens);
        w.i64(ce.cache_read_tokens);
        w.i64(ce.cache_create_1h_tokens);
        w.i64(ce.reasoning_tokens);
        w.i64(ce.web_search_requests);
    }
}

fn decode_compact_entry(r: &mut BinReader) -> Option<CompactEntry> {
    let flags = r.u8()?;
    let mut ce = CompactEntry::default();
    ce.has_session = (flags & 1) != 0;
    ce.is_assistant = (flags & 2) != 0;
    ce.has_cost = (flags & 4) != 0;
    ce.has_usage = (flags & 8) != 0;
    if ce.has_session {
        ce.session_hash = r.u128()?;
    }
    ce.model_idx = r.u16()?;
    if (flags & 16) != 0 {
        ce.anon_tool_calls = r.u32()?;
    }
    if ce.has_cost {
        ce.cost_usd = r.f64()?;
    }
    if ce.has_usage {
        ce.timestamp_ms = r.i64()?;
        ce.input_tokens = r.i64()?;
        ce.output_tokens = r.i64()?;
        ce.cache_create_tokens = r.i64()?;
        ce.cache_read_tokens = r.i64()?;
        ce.cache_create_1h_tokens = r.i64()?;
        ce.reasoning_tokens = r.i64()?;
        ce.web_search_requests = r.i64()?;
    }
    Some(ce)
}

fn encode_file_summary(fs_item: &FileSummary) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(128 + fs_item.hashed_entries.len() * 64);
    w.u32(fs_item.extra_model_names.len() as u32);
    for m in &fs_item.extra_model_names {
        w.str(m);
    }
    match fs_item.min_ts_ms {
        Some(ts) => {
            w.bool(true);
            w.i64(ts);
        }
        None => w.bool(false),
    }
    w.u32(fs_item.nohash_sessions.len() as u32);
    for &s in &fs_item.nohash_sessions {
        w.u128(s);
    }
    w.u32(fs_item.prompts.len() as u32);
    for p in &fs_item.prompts {
        w.bool(p.has_uuid);
        if p.has_uuid {
            w.u128(p.uuid_hash);
        }
        w.u8(p.month);
        w.u8(p.day);
    }
    w.u32(fs_item.tool_use_ids.len() as u32);
    for &t in &fs_item.tool_use_ids {
        w.u128(t);
    }
    w.u32(fs_item.hashed_entries.len() as u32);
    for (h, ce) in &fs_item.hashed_entries {
        w.u128(*h);
        encode_compact_entry(&mut w, ce);
    }
    w.u32(fs_item.nohash_entries.len() as u32);
    for ce in &fs_item.nohash_entries {
        encode_compact_entry(&mut w, ce);
    }
    w.buf
}

fn decode_file_summary(blob: &[u8]) -> Option<FileSummary> {
    let mut r = BinReader::new(blob);
    let m_len = r.u32()? as usize;
    let mut extra_model_names = Vec::with_capacity(m_len);
    for _ in 0..m_len {
        extra_model_names.push(r.string()?);
    }
    let min_ts_ms = if r.bool()? { Some(r.i64()?) } else { None };
    let nhs_len = r.u32()? as usize;
    let mut nohash_sessions = Vec::with_capacity(nhs_len);
    for _ in 0..nhs_len {
        nohash_sessions.push(r.u128()?);
    }
    let p_len = r.u32()? as usize;
    let mut prompts = Vec::with_capacity(p_len);
    for _ in 0..p_len {
        let has_uuid = r.bool()?;
        let uuid_hash = if has_uuid { r.u128()? } else { 0 };
        let month = r.u8()?;
        let day = r.u8()?;
        prompts.push(PromptRecord {
            uuid_hash,
            has_uuid,
            month,
            day,
        });
    }
    let t_len = r.u32()? as usize;
    let mut tool_use_ids = Vec::with_capacity(t_len);
    for _ in 0..t_len {
        tool_use_ids.push(r.u128()?);
    }
    let he_len = r.u32()? as usize;
    let mut hashed_entries = Vec::with_capacity(he_len);
    for _ in 0..he_len {
        let h = r.u128()?;
        let ce = decode_compact_entry(&mut r)?;
        hashed_entries.push((h, ce));
    }
    let nhe_len = r.u32()? as usize;
    let mut nohash_entries = Vec::with_capacity(nhe_len);
    for _ in 0..nhe_len {
        nohash_entries.push(decode_compact_entry(&mut r)?);
    }
    Some(FileSummary {
        extra_model_names,
        min_ts_ms,
        nohash_sessions,
        prompts,
        tool_use_ids,
        hashed_entries,
        nohash_entries,
    })
}

fn encode_merged_summary(w: &mut BinWriter, ms: &MergedUsageSummary) {
    w.str(&serde_json::to_string(&ms.rates).expect("daily token counters"));
    w.i64(ms.total_input_tokens);
    w.i64(ms.total_output_tokens);
    w.i64(ms.total_cache_creation_tokens);
    w.i64(ms.total_cache_read_tokens);
    w.i64(ms.total_reasoning_tokens);
    w.i64(ms.total_tokens);
    w.f64(ms.total_cost_usd);
    match ms.first_timestamp_ms {
        Some(ts) => {
            w.bool(true);
            w.i64(ts);
        }
        None => w.bool(false),
    }
    w.u64(ms.total_messages);
    w.u64(ms.total_sessions);
    w.u64(ms.total_tool_calls);
    w.i64(ms.total_web_search_requests);

    w.u32(ms.daily_activity_ordered.len() as u32);
    for (k, v) in &ms.daily_activity_ordered {
        w.str(k);
        w.u64(*v);
    }
    w.u32(ms.model_token_totals_ordered.len() as u32);
    for (k, v) in &ms.model_token_totals_ordered {
        w.str(k);
        w.i64(*v);
    }
    w.u32(ms.model_usage_ordered.len() as u32);
    for (k, u) in &ms.model_usage_ordered {
        w.str(k);
        w.i64(u.input_tokens);
        w.i64(u.output_tokens);
        w.i64(u.cache_read_input_tokens);
        w.i64(u.cache_creation_input_tokens);
        w.i64(u.web_search_requests);
    }
}

fn decode_merged_summary(r: &mut BinReader) -> Option<MergedUsageSummary> {
    let rates = serde_json::from_str(&r.string()?).ok()?;
    let total_input_tokens = r.i64()?;
    let total_output_tokens = r.i64()?;
    let total_cache_creation_tokens = r.i64()?;
    let total_cache_read_tokens = r.i64()?;
    let total_reasoning_tokens = r.i64()?;
    let total_tokens = r.i64()?;
    let total_cost_usd = r.f64()?;
    let first_timestamp_ms = if r.bool()? { Some(r.i64()?) } else { None };
    let total_messages = r.u64()?;
    let total_sessions = r.u64()?;
    let total_tool_calls = r.u64()?;
    let total_web_search_requests = r.i64()?;

    let da_len = r.u32()? as usize;
    let mut daily_activity_ordered = Vec::with_capacity(da_len);
    for _ in 0..da_len {
        daily_activity_ordered.push((r.string()?, r.u64()?));
    }
    let mt_len = r.u32()? as usize;
    let mut model_token_totals_ordered = Vec::with_capacity(mt_len);
    for _ in 0..mt_len {
        model_token_totals_ordered.push((r.string()?, r.i64()?));
    }
    let mu_len = r.u32()? as usize;
    let mut model_usage_ordered = Vec::with_capacity(mu_len);
    for _ in 0..mu_len {
        let k = r.string()?;
        let u = ModelUsageSummary {
            input_tokens: r.i64()?,
            output_tokens: r.i64()?,
            cache_read_input_tokens: r.i64()?,
            cache_creation_input_tokens: r.i64()?,
            web_search_requests: r.i64()?,
        };
        model_usage_ordered.push((k, u));
    }

    Some(MergedUsageSummary {
        rates,
        total_input_tokens,
        total_output_tokens,
        total_cache_creation_tokens,
        total_cache_read_tokens,
        total_reasoning_tokens,
        total_tokens,
        total_cost_usd,
        first_timestamp_ms,
        daily_activity_ordered,
        model_token_totals_ordered,
        model_usage_ordered,
        total_messages,
        total_sessions,
        total_tool_calls,
        total_web_search_requests,
    })
}

fn roots_fingerprint(roots: &[PathBuf]) -> u128 {
    let mut combined = Vec::new();
    for r in roots {
        combined.extend_from_slice(r.as_os_str().as_encoded_bytes());
        combined.push(b'\0');
    }
    hash128_bytes(&combined)
}

// A base supplying history.jsonl may have no projects/ directory. Keep its
// identity separate so changing history can reuse verified project summaries.
struct CacheKey<'a> {
    roots_fp: u128,
    history_path: &'a [u8],
}

fn write_cache_file(
    cache_path: &Path,
    year: i32,
    key: &CacheKey<'_>,
    history_meta: (bool, u64, u64, u64), // (exists, size, mtime_ticks, projects_count)
    files: &[FileMeta],
    summaries: &[FileSummary],
    merged: &MergedUsageSummary,
) {
    let encoded_blobs: Vec<Vec<u8>> = summaries.par_iter().map(encode_file_summary).collect();
    let mut header = BinWriter::with_capacity(files.len() * 140 + 8192);
    // Reserve 16 bytes: magic(8) + version(4) + header_len(4)
    header.buf.extend_from_slice(CACHE_MAGIC);
    header.u32(CACHE_VERSION);
    header.u32(0); // placeholder for header_len
    header.bytes(key.history_path);
    header.i32(year);
    header.u128(key.roots_fp);
    header.bool(history_meta.0);
    header.u64(history_meta.1);
    header.u64(history_meta.2);
    header.u64(history_meta.3);
    header.u32(files.len() as u32);

    let mut body_offset = 0u64;
    for (fm, blob) in files.iter().zip(encoded_blobs.iter()) {
        header.bytes(fm.path.as_os_str().as_encoded_bytes());
        header.u64(fm.size);
        header.u64(fm.mtime_ticks);
        header.u64(body_offset);
        header.u32(blob.len() as u32);
        body_offset += blob.len() as u64;
    }

    encode_merged_summary(&mut header, merged);
    let header_len = header.buf.len() as u32;
    header.buf[12..16].copy_from_slice(&header_len.to_le_bytes());

    let _ = write_cache(cache_path, |f| {
        f.write_all(&header.buf)?;
        for blob in &encoded_blobs {
            f.write_all(blob)?;
        }
        f.flush()
    });
}

struct CachedManifestEntry {
    size: u64,
    mtime_ticks: u64,
    body_offset: u64,
    body_len: u32,
}

fn stat_file_meta(path: &Path) -> (bool, u64, u64) {
    match fixed_metadata(path) {
        Ok(md) if md.is_file() => (true, md.len(), mtime_100ns(&md)),
        _ => (false, 0, 0),
    }
}

fn collect_usage_and_projects(
    year: i32,
    roots: &[PathBuf],
    history_path: &Path,
    cache_dir: Option<&Path>,
    until: i64,
) -> (MergedUsageSummary, u64) {
    let mut all_files = Vec::new();
    for root in roots {
        all_files.extend(list_jsonl_files_fast(root));
    }

    let (hist_exists, hist_size, hist_mtime) = stat_file_meta(history_path);

    let Some(cdir) = cache_dir else {
        let (projects_count, (file_summaries, _)) = rayon::join(
            || {
                if hist_exists {
                    collect_projects_count(history_path, year).unwrap_or(0)
                } else {
                    0
                }
            },
            || scan_files_parallel(&all_files, year),
        );
        return (reduce_file_summaries(year, &file_summaries, until), projects_count);
    };

    let cache_path = cdir.join(format!("cc-v1-{}.bin", year));
    let key = CacheKey {
        roots_fp: roots_fingerprint(roots) ^ crate::rates::zone_key(year),
        history_path: history_path.as_os_str().as_encoded_bytes(),
    };

    if let Ok(mut f) = open_shared_seq(&cache_path) {
        let mut prefix = [0u8; 16];
        if f.read_exact(&mut prefix).is_ok() && &prefix[0..8] == CACHE_MAGIC {
            let ver = u32::from_le_bytes(prefix[8..12].try_into().unwrap());
            let header_len = u32::from_le_bytes(prefix[12..16].try_into().unwrap()) as usize;
            if matches!(ver, CACHE_VERSION | CACHE_VERSION_WITHOUT_HISTORY_PATH)
                && (16..=64 * 1024 * 1024).contains(&header_len)
            {
                let mut hbuf = vec![0u8; header_len];
                hbuf[0..16].copy_from_slice(&prefix);
                if f.read_exact(&mut hbuf[16..]).is_ok() {
                    let mut r = BinReader::new(&hbuf[16..]);
                    // v3 has no history identity. Read its manifest unchanged,
                    // but always recompute the project count before writing v4.
                    let cached_path = if ver == CACHE_VERSION { r.bytes() } else { None };
                    if let (
                        Some(c_year),
                        Some(c_fp),
                        Some(c_hexists),
                        Some(c_hsize),
                        Some(c_hmtime),
                        Some(c_hproj),
                        Some(c_count),
                    ) = (
                        r.i32(),
                        r.u128(),
                        r.bool(),
                        r.u64(),
                        r.u64(),
                        r.u64(),
                        r.u32(),
                    ) {
                        if c_year == year && c_fp == key.roots_fp
                            && (ver == CACHE_VERSION_WITHOUT_HISTORY_PATH || cached_path.is_some())
                        {
                            let hist_matches = cached_path == Some(key.history_path)
                                && c_hexists == hist_exists
                                && c_hsize == hist_size
                                && c_hmtime == hist_mtime;
                            let history = if hist_matches {
                                Some(c_hproj)
                            } else if hist_exists {
                                collect_projects_count(history_path, year)
                            } else {
                                Some(0)
                            };
                            let projects_count = history.unwrap_or(0);

                            let c_count = c_count as usize;
                            let mut exact_all_match = c_count == all_files.len();
                            let mut parse_ok = true;

                            // First check exact_all_match in-place without allocating HashMap!
                            let manifest_start_pos = r.pos;
                            for idx in 0..c_count {
                                let Some(p_bytes) = r.bytes() else {
                                    parse_ok = false;
                                    break;
                                };
                                let (Some(sz), Some(mt), Some(_boff), Some(_blen)) =
                                    (r.u64(), r.u64(), r.u64(), r.u32())
                                else {
                                    parse_ok = false;
                                    break;
                                };
                                if exact_all_match {
                                    let cur = &all_files[idx];
                                    if cur.size != sz
                                        || cur.mtime_ticks != mt
                                        || cur.path.as_os_str().as_encoded_bytes() != p_bytes
                                    {
                                        exact_all_match = false;
                                    }
                                }
                            }

                            if parse_ok {
                                if exact_all_match && hist_matches {
                                    if let Some(merged) = decode_merged_summary(&mut r) {
                                        if until == i64::MAX || merged.rates.valid_at(until) {
                                            return (merged, projects_count);
                                        }
                                    }
                                }

                                // Rebuild cached_map only when >=1 file or history changed
                                r.pos = manifest_start_pos;
                                let mut cached_map: FxHashMap<&[u8], CachedManifestEntry> =
                                    FxHashMap::with_capacity_and_hasher(c_count, Default::default());
                                for _ in 0..c_count {
                                    let p_bytes = r.bytes().unwrap();
                                    let (sz, mt, boff, blen) = (
                                        r.u64().unwrap(),
                                        r.u64().unwrap(),
                                        r.u64().unwrap(),
                                        r.u32().unwrap(),
                                    );
                                    cached_map.insert(
                                        p_bytes,
                                        CachedManifestEntry {
                                            size: sz,
                                            mtime_ticks: mt,
                                            body_offset: boff,
                                            body_len: blen,
                                        },
                                    );
                                }

                                let mut body = Vec::new();
                                if f.read_to_end(&mut body).is_ok() {
                                    let mut full_summaries: Vec<Option<FileSummary>> =
                                        (0..all_files.len()).map(|_| None).collect();
                                    let mut dirty_indices = Vec::new();
                                    let mut dirty_metas = Vec::new();

                                    for (idx, fm) in all_files.iter().enumerate() {
                                        let reused = cached_map
                                            .get(fm.path.as_os_str().as_encoded_bytes())
                                            .filter(|ce| {
                                                ce.size == fm.size && ce.mtime_ticks == fm.mtime_ticks
                                            })
                                            .and_then(|ce| {
                                                let s = ce.body_offset as usize;
                                                let e = s.checked_add(ce.body_len as usize)?;
                                                body.get(s..e).and_then(decode_file_summary)
                                            });
                                        if let Some(fs_item) = reused {
                                            full_summaries[idx] = Some(fs_item);
                                        } else {
                                            dirty_indices.push(idx);
                                            dirty_metas.push(fm.clone());
                                        }
                                    }

                                    let (scanned_dirty, complete) = scan_files_parallel(&dirty_metas, year);
                                    for (slot_i, fs_item) in
                                        dirty_indices.into_iter().zip(scanned_dirty.into_iter())
                                    {
                                        full_summaries[slot_i] = Some(fs_item);
                                    }

                                    let resolved: Vec<FileSummary> =
                                        full_summaries.into_iter().map(|o| o.unwrap()).collect();
                                    let merged = reduce_file_summaries(year, &resolved, until);
                                    if !complete || history.is_none() {
                                        return (merged, projects_count);
                                    }
                                    write_cache_file(
                                        &cache_path,
                                        year,
                                        &key,
                                        (hist_exists, hist_size, hist_mtime, projects_count),
                                        &all_files,
                                        &resolved,
                                        &merged,
                                    );
                                    return (merged, projects_count);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let (history, (file_summaries, complete)) = rayon::join(
        || {
            if hist_exists {
                collect_projects_count(history_path, year)
            } else {
                Some(0)
            }
        },
        || scan_files_parallel(&all_files, year),
    );
    let merged = reduce_file_summaries(year, &file_summaries, until);
    let projects_count = history.unwrap_or(0);
    if !complete || history.is_none() {
        return (merged, projects_count);
    }
    write_cache_file(
        &cache_path,
        year,
        &key,
        (hist_exists, hist_size, hist_mtime, projects_count),
        &all_files,
        &file_summaries,
        &merged,
    );
    (merged, projects_count)
}

// ============================================================================
// Top-Level Stats Calculation (100% Parity with stats.ts `1c25a79`)
// ============================================================================

#[inline]
fn js_math_round_nonneg(x: f64) -> i64 {
    if !x.is_finite() || x <= 0.0 {
        0
    } else {
        (x + 0.5).floor() as i64
    }
}

fn rate_hints(year: i32, now: i64, paths: &ClaudePaths) -> std::collections::BTreeSet<i64> {
    // Activity is evidence of a missing day, never a substitute for deduplicated token counts.
    let calendar = load_stats_cache(&paths.stats_cache_path);
    let mut hints: std::collections::BTreeSet<i64> = calendar.daily_activity.iter().filter_map(|row| row.date.as_deref())
        .chain(calendar.daily_model_tokens.iter().filter_map(|row| row.date.as_deref()))
        .filter_map(parse_date_key)
        .filter(|&(y, m, d)| y == year && (1..=12).contains(&m) && (1..=31).contains(&d))
        .map(|(y, m, d)| crate::dates::ymd_to_day_number(y, m, d))
        .collect();
    if let Ok(history) = read_shared_bytes(&paths.history_path) {
        for line in history.split(|&b| b == b'\n') {
            let Ok(record) = serde_json::from_slice::<HistoryLine>(line) else { continue };
            let Some(ts) = record.timestamp.as_ref().and_then(parse_history_timestamp_ms) else {
                continue;
            };
            let (y, m, d) = utc_ms_to_local_ymd(ts);
            if y == year && ts <= now {
                hints.insert(crate::dates::ymd_to_day_number(y, m, d));
            }
        }
    }
    hints
}

pub fn collect_cc_stats(year: i32, opts: &CollectOptions) -> Result<UnifiedCardStats, String> {
    collect_with_rates(year, opts, None)
}

pub(crate) fn collect_with_rates(
    year: i32,
    opts: &CollectOptions,
    output: Option<&mut crate::rates::ClientRates>,
) -> Result<UnifiedCardStats, String> {
    let paths = get_claude_paths(opts);
    let cache_dir = opts.effective_cache_dir();

    let until = if output.is_some() { opts.effective_now_ms() } else { i64::MAX };
    let (mut usage_summary, total_projects) = collect_usage_and_projects(
        year,
        &paths.project_roots,
        &paths.history_path,
        cache_dir.as_deref(),
        until,
    );
    if let Some(out) = output {
        out.usage = std::mem::take(&mut usage_summary.rates);
        out.hints = rate_hints(year, until, &paths);
    }

    // Only read stats-cache.json when raw logs lack any primary aggregate (saves file I/O + JSON parse on 100% of active years!)
    let needs_stats_cache = usage_summary.total_sessions == 0
        || usage_summary.total_tool_calls == 0
        || usage_summary.model_token_totals_ordered.is_empty()
        || usage_summary.first_timestamp_ms.is_none();
    let stats_cache = if needs_stats_cache {
        load_stats_cache(&paths.stats_cache_path)
    } else {
        ClaudeStatsCache::default()
    };

    let mut daily_activity = BTreeMap::<String, u64>::new();
    let mut daily_order_for_max: Vec<(String, u64)> = Vec::new();
    let mut weekday_counts = [0u64; 7];

    let mut total_messages = 0u64;
    let mut total_sessions = 0u64;
    let mut total_tool_calls = 0u64;

    if usage_summary.total_sessions > 0 {
        for (entry_date, msg_count) in &usage_summary.daily_activity_ordered {
            let Some((py, pm, pd)) = parse_date_key(entry_date) else {
                continue;
            };
            if py != year {
                continue;
            }
            daily_activity.insert(entry_date.clone(), *msg_count);
            daily_order_for_max.push((entry_date.clone(), *msg_count));
            total_messages += *msg_count;
            weekday_counts[weekday_sun0(py, pm, pd)] += *msg_count;
        }
        total_sessions = usage_summary.total_sessions;
        total_tool_calls = usage_summary.total_tool_calls;
    } else {
        for entry in &stats_cache.daily_activity {
            let Some(ref entry_date) = entry.date else {
                continue;
            };
            let Some((py, pm, pd)) = parse_date_key(entry_date) else {
                continue;
            };
            if py != year {
                continue;
            }
            let msg_count = entry.message_count.unwrap_or(0);
            daily_activity.insert(entry_date.clone(), msg_count);
            daily_order_for_max.push((entry_date.clone(), msg_count));
            total_messages += msg_count;
            total_sessions += entry.session_count.unwrap_or(0);
            total_tool_calls += entry.tool_call_count.unwrap_or(0);
            weekday_counts[weekday_sun0(py, pm, pd)] += msg_count;
        }
    }

    if total_tool_calls == 0 {
        for entry in &stats_cache.daily_activity {
            let Some(ref d) = entry.date else { continue };
            if parse_date_key(d).map(|(y, _, _)| y == year).unwrap_or(false) {
                total_tool_calls += entry.tool_call_count.unwrap_or(0);
            }
        }
    }

    if total_sessions == 0 {
        for entry in &stats_cache.daily_activity {
            let Some(ref d) = entry.date else { continue };
            if parse_date_key(d).map(|(y, _, _)| y == year).unwrap_or(false) {
                total_sessions += entry.session_count.unwrap_or(0);
            }
        }
    }

    let mut model_token_totals_ordered: Vec<(String, i64)> = Vec::new();
    let mut model_pos: FxHashMap<String, usize> = FxHashMap::default();
    fn add_model_tok(
        vec: &mut Vec<(String, i64)>,
        pos_map: &mut FxHashMap<String, usize>,
        m: &str,
        t: i64,
    ) {
        if let Some(&idx) = pos_map.get(m) {
            vec[idx].1 += t;
        } else {
            let idx = vec.len();
            pos_map.insert(m.to_string(), idx);
            vec.push((m.to_string(), t));
        }
    }

    if !usage_summary.model_token_totals_ordered.is_empty() {
        for (mid, tok) in &usage_summary.model_token_totals_ordered {
            add_model_tok(&mut model_token_totals_ordered, &mut model_pos, mid, *tok);
        }
    } else {
        for entry in &stats_cache.daily_model_tokens {
            let Some(ref d) = entry.date else { continue };
            if parse_date_key(d).map(|(y, _, _)| y == year).unwrap_or(false) {
                for (mid, &tok) in &entry.tokens_by_model {
                    add_model_tok(
                        &mut model_token_totals_ordered,
                        &mut model_pos,
                        mid,
                        tok as i64,
                    );
                }
            }
        }
    }

    if model_token_totals_ordered.is_empty() {
        for (mid, usage) in &stats_cache.model_usage {
            let tok = (usage.input_tokens.unwrap_or(0) + usage.output_tokens.unwrap_or(0)) as i64;
            if tok > 0 {
                add_model_tok(&mut model_token_totals_ordered, &mut model_pos, mid, tok);
            }
        }
    }

    let raw_usage_map: FxHashMap<&str, &ModelUsageSummary> = usage_summary
        .model_usage_ordered
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    let has_raw_model_usage = !raw_usage_map.is_empty();
    let has_usage_summary_tokens = usage_summary.total_tokens > 0
        || usage_summary.total_input_tokens > 0
        || usage_summary.total_output_tokens > 0
        || usage_summary.total_cache_read_tokens > 0
        || usage_summary.total_cache_creation_tokens > 0;

    let mut total_tokens = usage_summary.total_tokens;
    let mut total_input_tokens = usage_summary.total_input_tokens;
    let mut total_output_tokens = usage_summary.total_output_tokens;
    let total_cost = usage_summary.total_cost_usd;
    let mut total_cache_read_tokens = usage_summary.total_cache_read_tokens;
    let mut total_cache_write_tokens = usage_summary.total_cache_creation_tokens;
    let mut total_web_search_requests = if has_raw_model_usage {
        usage_summary.total_web_search_requests
    } else {
        0
    };
    let mut peak_context_window = 0u64;

    let mut model_stats_raw: Vec<ModelStat> = Vec::new();
    let mut provider_order: Vec<(String, u64)> = Vec::new();
    let mut provider_pos: FxHashMap<String, usize> = FxHashMap::default();

    for (model_id, tokens) in &model_token_totals_ordered {
        let tokens = *tokens;
        if tokens <= 0 {
            continue;
        }
        if !has_usage_summary_tokens {
            total_tokens += tokens;
        }

        let mut input_tokens = tokens;
        let mut output_tokens = 0i64;
        let mut cached_input_tokens = 0i64;
        let mut cache_creation_tokens = 0i64;

        let raw_u = raw_usage_map.get(model_id.as_str()).copied();
        let cache_u = stats_cache.model_usage.get(model_id);

        if raw_u.is_some() || cache_u.is_some() {
            let u_in = raw_u
                .map(|r| r.input_tokens)
                .unwrap_or_else(|| cache_u.and_then(|c| c.input_tokens).unwrap_or(0) as i64);
            let u_out = raw_u
                .map(|r| r.output_tokens)
                .unwrap_or_else(|| cache_u.and_then(|c| c.output_tokens).unwrap_or(0) as i64);
            let u_cr = raw_u.map(|r| r.cache_read_input_tokens).unwrap_or_else(|| {
                cache_u.and_then(|c| c.cache_read_input_tokens).unwrap_or(0) as i64
            });
            let u_cw = raw_u
                .map(|r| r.cache_creation_input_tokens)
                .unwrap_or_else(|| {
                    cache_u
                        .and_then(|c| c.cache_creation_input_tokens)
                        .unwrap_or(0) as i64
                });
            let u_total = u_in + u_out + u_cr + u_cw;
            if u_total > 0 {
                let ratio = (tokens as f64) / (u_total as f64);
                input_tokens = js_math_round_nonneg((u_in as f64) * ratio);
                output_tokens = js_math_round_nonneg((u_out as f64) * ratio);
                cached_input_tokens = js_math_round_nonneg((u_cr as f64) * ratio);
                cache_creation_tokens = js_math_round_nonneg((u_cw as f64) * ratio);

                let scaled_total =
                    input_tokens + output_tokens + cached_input_tokens + cache_creation_tokens;
                if scaled_total != tokens {
                    input_tokens += tokens - scaled_total;
                }
            }

            if !has_usage_summary_tokens {
                total_cache_read_tokens += cached_input_tokens;
                total_cache_write_tokens += cache_creation_tokens;
            }
            if !has_raw_model_usage {
                total_web_search_requests +=
                    cache_u.and_then(|c| c.web_search_requests).unwrap_or(0) as i64;
            }
            if raw_u.is_none() {
                peak_context_window =
                    peak_context_window.max(cache_u.and_then(|c| c.context_window).unwrap_or(0));
            }
        }

        if !has_usage_summary_tokens {
            total_input_tokens += input_tokens;
            total_output_tokens += output_tokens;
        }

        let pid = resolve_provider_id(model_id);
        let tok_u64 = tokens as u64;
        if let Some(&pidx) = provider_pos.get(pid) {
            provider_order[pidx].1 += tok_u64;
        } else {
            let pidx = provider_order.len();
            provider_pos.insert(pid.to_string(), pidx);
            provider_order.push((pid.to_string(), tok_u64));
        }

        model_stats_raw.push(ModelStat {
            id: model_id.clone(),
            name: format_model_id_as_name(model_id),
            provider_id: Some(pid.to_string()),
            count: tok_u64,
            percentage: 0.0,
        });
    }

    let total_tokens_u64 = total_tokens.max(0) as u64;
    model_stats_raw.sort_by(|a, b| b.count.cmp(&a.count));
    model_stats_raw.truncate(3);
    for m in &mut model_stats_raw {
        m.percentage = if total_tokens_u64 > 0 {
            (m.count as f64 / total_tokens_u64 as f64) * 100.0
        } else {
            0.0
        };
    }

    provider_order.sort_by(|a, b| b.1.cmp(&a.1));
    provider_order.truncate(3);
    let top_providers: Vec<ProviderStat> = provider_order
        .into_iter()
        .map(|(id, count)| ProviderStat {
            name: provider_display_name(&id),
            id,
            count,
            percentage: if total_tokens_u64 > 0 {
                (count as f64 / total_tokens_u64 as f64) * 100.0
            } else {
                0.0
            },
        })
        .collect();

    let now_ms = opts.effective_now_ms();
    let now_local_ymd = utc_ms_to_local_ymd(now_ms);

    let (max_streak, current_streak, max_streak_days) =
        calculate_streaks(&daily_activity, year, now_local_ymd, false);

    let mut best_date = String::new();
    let mut best_count = 0u64;
    for (d, c) in &daily_order_for_max {
        if *c > best_count {
            best_count = *c;
            best_date = d.clone();
        }
    }
    let most_active_day = make_most_active_day(&best_date, best_count);
    let weekday_activity = build_weekday_activity(weekday_counts);

    let total_cr_u64 = total_cache_read_tokens.max(0) as u64;
    let total_cw_u64 = total_cache_write_tokens.max(0) as u64;
    let cache_denom = total_cr_u64 + total_cw_u64;
    let cache_hit_rate = if cache_denom > 0 {
        (total_cr_u64 as f64 / cache_denom as f64) * 100.0
    } else {
        0.0
    };

    let (first_session_ms, first_local_ymd) = if let Some(ts) = usage_summary.first_timestamp_ms {
        (ts, utc_ms_to_local_ymd(ts))
    } else if let Some(ts) = stats_cache
        .first_session_date
        .as_deref()
        .and_then(|s| parse_iso_timestamp_ms(s.as_bytes()))
    {
        (ts, utc_ms_to_local_ymd(ts))
    } else if let Some(first_key) = daily_activity.keys().next() {
        if let Some((fy, fm, fd)) = parse_date_key(first_key) {
            // Noon UTC on (fy, fm, fd) maps safely to local (fy, fm, fd) across standard timezones,
            // and we pass explicit (fy, fm, fd) for formatting & day diff.
            let approx_ms = ymd_to_day_number(fy, fm, fd) * 86_400_000 + 43_200_000;
            (approx_ms, (fy, fm, fd))
        } else {
            (now_ms, now_local_ymd)
        }
    } else {
        (now_ms, now_local_ymd)
    };

    let first_session_formatted =
        format_date_long(first_local_ymd.0, first_local_ymd.1, first_local_ymd.2);
    let days_since_first_session = (ymd_to_day_number(now_local_ymd.0, now_local_ymd.1, now_local_ymd.2)
        - ymd_to_day_number(first_local_ymd.0, first_local_ymd.1, first_local_ymd.2))
    .max(0);

    let total_web_u64 = total_web_search_requests.max(0) as u64;
    let mut insights = Vec::with_capacity(6);
    if total_cr_u64 > 0 {
        insights.push(InsightRow {
            label: "Cache Read".to_string(),
            value: format!("{} tok", format_number_full(total_cr_u64)),
        });
    }
    if total_cw_u64 > 0 {
        insights.push(InsightRow {
            label: "Cache Write".to_string(),
            value: format!("{} tok", format_number_full(total_cw_u64)),
        });
    }
    if cache_hit_rate > 0.0 {
        insights.push(InsightRow {
            label: "Cache Hit".to_string(),
            value: format!("{:.1}%", cache_hit_rate),
        });
    }
    if total_tool_calls > 0 {
        insights.push(InsightRow {
            label: "Tool Calls".to_string(),
            value: format_number_full(total_tool_calls),
        });
    }
    if total_web_u64 > 0 {
        insights.push(InsightRow {
            label: "Web Searches".to_string(),
            value: format_number_full(total_web_u64),
        });
    }
    if peak_context_window > 0 {
        insights.push(InsightRow {
            label: "Peak Context".to_string(),
            value: format!("{} tok", format_number_full(peak_context_window)),
        });
    }

    Ok(UnifiedCardStats {
        kind: CardKind::Cc,
        year,
        first_session_ms,
        first_session_formatted,
        days_since_first_session,
        total_sessions,
        total_messages,
        total_projects,
        total_input_tokens: total_input_tokens.max(0) as u64,
        total_output_tokens: total_output_tokens.max(0) as u64,
        total_tokens: total_tokens_u64,
        total_cache_read_tokens: total_cr_u64,
        total_cache_write_tokens: total_cw_u64,
        total_reasoning_tokens: usage_summary.total_reasoning_tokens.max(0) as u64,
        total_tool_calls,
        total_web_search_requests: total_web_u64,
        peak_context_window,
        cache_hit_rate,
        total_cost,
        has_usage_cost: total_cost > 0.0,
        top_models: model_stats_raw,
        top_providers,
        max_streak,
        current_streak,
        max_streak_days,
        daily_activity,
        most_active_day,
        weekday_activity,
        insights,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "wrapped-cc-test-{}-{}-{}",
                prefix,
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_model_normalization_and_pricing() {
        assert_eq!(normalize_model_id("claude-opus-5-5[1m]"), "claude-opus-5-5");
        assert_eq!(format_model_id_as_name("claude-opus-5-5"), "Claude Opus 5.5");
        assert_eq!(format_model_id_as_name("claude-fable-5-2"), "Claude Fable 5.2");
        assert_eq!(
            format_model_id_as_name("claude-haiku-4-5-20251001"),
            "Claude Haiku 4.5"
        );
        assert_eq!(
            format_model_id_as_name("claude-3-5-sonnet"),
            "Claude 3.5 Sonnet"
        );

        let opus55 = lookup_model_pricing("claude-opus-5-5").unwrap();
        let cost = calculate_cost_usd(1_000, 10_000, 400_000, 300_000, 2_000_000, &opus55);
        let expected =
            (1_000.0 * 4.0 + 100_000.0 * 5.0 + 300_000.0 * 8.0 + 2_000_000.0 * 0.2 + 10_000.0 * 20.0)
                / 1e6;
        assert!((cost - expected).abs() < 1e-12);

        let haiku55 = lookup_model_pricing("claude-haiku-5-5").unwrap();
        let at_thresh = calculate_cost_usd(10_000, 1_000, 10_000, 0, 80_000, &haiku55);
        let over_thresh = calculate_cost_usd(10_001, 1_000, 10_000, 0, 80_000, &haiku55);
        assert!(
            (at_thresh - (10_000.0 * 0.1 + 10_000.0 * 0.125 + 80_000.0 * 0.01 + 1_000.0 * 0.5) / 1e6)
                .abs()
                < 1e-12
        );
        assert!(
            (over_thresh
                - (10_001.0 * 0.5 + 10_000.0 * 0.625 + 80_000.0 * 0.05 + 1_000.0 * 2.5) / 1e6)
                .abs()
                < 1e-12
        );
    }

    #[test]
    fn test_streaming_dedup_tool_calls_and_incremental_cache() {
        let root = TempDirGuard::new("data");
        let cache = TempDirGuard::new("cache");

        let proj_dir = root.path().join("projects").join("proj-a");
        fs::create_dir_all(&proj_dir).unwrap();

        let chunk1 = r#"{"type":"assistant","timestamp":"2026-11-07T15:00:00.000Z","sessionId":"s1","requestId":"req-1","message":{"id":"msg-1","role":"assistant","model":"claude-opus-5-5[1m]","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}],"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;
        let chunk2 = r#"{"type":"assistant","timestamp":"2026-11-07T15:00:01.000Z","sessionId":"s1","requestId":"req-1","message":{"id":"msg-1","role":"assistant","model":"claude-opus-5-5","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}},{"type":"tool_use","id":"toolu_2","name":"Read","input":{}}],"usage":{"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":100,"cache_creation_input_tokens":50,"cache_creation":{"ephemeral_1h_input_tokens":40},"output_tokens_details":{"thinking_tokens":8}}}}"#;
        let p0 = r#"{"type":"user","timestamp":"2026-08-19T20:00:00.000Z","sessionId":"s0","uuid":"p0","origin":{"kind":"human"},"message":{"role":"user","content":"hello"}}"#;
        let p1 = r#"{"type":"user","timestamp":"2026-11-07T14:59:00.000Z","sessionId":"s1","uuid":"p1","origin":{"kind":"human"},"message":{"role":"user","content":"build it"}}"#;
        let tr = r#"{"type":"user","timestamp":"2026-11-07T15:00:02.000Z","sessionId":"s1","uuid":"tr1","toolUseResult":{"stdout":"ok"},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#;
        let injected = r#"{"type":"user","timestamp":"2026-11-07T15:05:00.000Z","sessionId":"s1","uuid":"inj1","origin":{"kind":"task-notification"},"message":{"role":"user","content":"<task-notification>done</task-notification>"}}"#;

        fs::write(
            proj_dir.join("s1.jsonl"),
            format!("{}\n{}\n{}\n{}\n{}\n{{not-json\n", p0, p1, chunk1, chunk2, tr),
        )
        .unwrap();
        // Resumed session copying p1 and chunk2 must not double-count prompt or tool calls or usage!
        fs::write(
            proj_dir.join("s2.jsonl"),
            format!("{}\n{}\n{}\n", p1, injected, chunk2),
        )
        .unwrap();
        fs::write(
            root.path().join("history.jsonl"),
            r#"{"timestamp":1787169600000,"project":"C:\\Sys M"}"#,
        )
        .unwrap();

        let ref_now_ms = parse_iso_timestamp_ms(b"2026-11-22T10:15:00.000Z").unwrap();

        let opts_cold = CollectOptions {
            custom_root: Some(root.path().to_path_buf()),
            cache_dir: None,
            no_cache: true,
            reference_now_ms: Some(ref_now_ms),
        };
        assert!(check_cc_data_exists(&opts_cold));
        let s_cold = collect_cc_stats(2026, &opts_cold).unwrap();

        assert_eq!(s_cold.total_sessions, 2);
        assert_eq!(s_cold.total_messages, 2);
        assert_eq!(s_cold.total_projects, 1);
        assert_eq!(s_cold.total_tool_calls, 2);
        assert_eq!(s_cold.total_input_tokens, 10);
        assert_eq!(s_cold.total_output_tokens, 20);
        assert_eq!(s_cold.total_cache_read_tokens, 100);
        assert_eq!(s_cold.total_cache_write_tokens, 50);
        assert_eq!(s_cold.total_reasoning_tokens, 8);
        assert_eq!(s_cold.total_tokens, 180);

        // Cache write + full hit
        let opts_cached = CollectOptions {
            custom_root: Some(root.path().to_path_buf()),
            cache_dir: Some(cache.path().to_path_buf()),
            no_cache: false,
            reference_now_ms: Some(ref_now_ms),
        };
        let s_write = collect_cc_stats(2026, &opts_cached).unwrap();
        let s_hit = collect_cc_stats(2026, &opts_cached).unwrap();
        assert_eq!(s_cold, s_write);
        assert_eq!(s_cold, s_hit);

        // Append a new session file to test partial incremental cache update!
        let p2 = r#"{"type":"user","timestamp":"2026-11-08T16:00:00.000Z","sessionId":"s3","uuid":"p2","message":{"role":"user","content":"another prompt"}}"#;
        fs::write(proj_dir.join("s3.jsonl"), format!("{}\n", p2)).unwrap();

        let s_inc = collect_cc_stats(2026, &opts_cached).unwrap();
        let s_cold2 = collect_cc_stats(2026, &opts_cold).unwrap();
        assert_eq!(s_inc, s_cold2);
        assert_eq!(s_inc.total_messages, 3);
        assert_eq!(s_inc.total_sessions, 3);
    }

    #[test]
    fn test_stats_cache_fallback() {
        let root = TempDirGuard::new("fallback");
        let sc = serde_json::json!({
            "firstSessionDate": "2025-02-01T00:00:00.000Z",
            "dailyActivity": [
                { "date": "2025-03-04", "messageCount": 2, "sessionCount": 1, "toolCallCount": 3 },
                { "date": "2025-03-05", "messageCount": 3, "sessionCount": 1, "toolCallCount": 4 },
                { "date": "2025-03-06", "messageCount": 1, "sessionCount": 1, "toolCallCount": 0 }
            ],
            "dailyModelTokens": [
                { "date": "2025-03-04", "tokensByModel": { "claude-sonnet-4": 100, "gpt-4o": 50 } },
                { "date": "2025-03-05", "tokensByModel": { "claude-sonnet-4": 100, "gpt-4o": 50 } }
            ],
            "modelUsage": {
                "claude-sonnet-4": {
                    "inputTokens": 120,
                    "outputTokens": 60,
                    "cacheReadInputTokens": 20,
                    "cacheCreationInputTokens": 10,
                    "webSearchRequests": 2,
                    "contextWindow": 150000
                },
                "gpt-4o": {
                    "inputTokens": 80,
                    "outputTokens": 20,
                    "cacheReadInputTokens": 10,
                    "cacheCreationInputTokens": 0,
                    "webSearchRequests": 1,
                    "contextWindow": 200000
                }
            }
        });
        fs::write(
            root.path().join("stats-cache.json"),
            serde_json::to_string(&sc).unwrap(),
        )
        .unwrap();

        let opts = CollectOptions {
            custom_root: Some(root.path().to_path_buf()),
            cache_dir: None,
            no_cache: true,
            reference_now_ms: Some(parse_iso_timestamp_ms(b"2025-03-06T12:00:00.000Z").unwrap()),
        };
        let stats = collect_cc_stats(2025, &opts).unwrap();
        assert_eq!(stats.total_messages, 6);
        assert_eq!(stats.total_sessions, 3);
        assert_eq!(stats.total_tool_calls, 7);
        assert_eq!(stats.total_tokens, 300);
        assert_eq!(stats.total_input_tokens, 187);
        assert_eq!(stats.total_output_tokens, 75);
        assert_eq!(stats.total_cache_read_tokens, 28);
        assert_eq!(stats.total_cache_write_tokens, 10);
        assert_eq!(stats.total_web_search_requests, 3);
        assert_eq!(stats.peak_context_window, 200000);
        assert_eq!(stats.max_streak, 3);
        assert_eq!(stats.current_streak, 3);
    }

    fn normalize_chunk_for_comparison(c: &ChunkSummary) -> (
        Option<i64>,
        Vec<u128>,
        Vec<PromptRecord>,
        Vec<u128>,
        Vec<(u128, String, CompactEntry)>,
        Vec<(String, CompactEntry)>,
    ) {
        let mut nohash_sessions: Vec<u128> = c.nohash_sessions.iter().copied().collect();
        nohash_sessions.sort_unstable();
        let mut tool_ids: Vec<u128> = c.tool_use_ids.iter().copied().collect();
        tool_ids.sort_unstable();
        let hashed: Vec<(u128, String, CompactEntry)> = c
            .hashed_entries
            .iter()
            .map(|(h, e)| {
                let m = c.interner.name_at(e.model_idx).to_string();
                let mut e_norm = *e;
                e_norm.model_idx = 0;
                (*h, m, e_norm)
            })
            .collect();
        let nohash: Vec<(String, CompactEntry)> = c
            .nohash_entries
            .iter()
            .map(|e| {
                let m = c.interner.name_at(e.model_idx).to_string();
                let mut e_norm = *e;
                e_norm.model_idx = 0;
                (m, e_norm)
            })
            .collect();
        (
            c.min_ts_ms,
            nohash_sessions,
            c.prompts.clone(),
            tool_ids,
            hashed,
            nohash,
        )
    }

    #[test]
    fn test_scan_bytes_slice_avx2_vs_baseline_parity() {
        // Construct multi-record JSONL exercising:
        // - 31/32/33/64-byte boundary escapes (`\"`, `\\`, `\n`, `\u0041`)
        // - deeply nested arrays/objects (>128 bytes) inside skipped values & tool inputs
        // - tool_use deduplication, anonymous tool_use, tool_result (>4 KB fast tail shortcut)
        // - human prompts, image-only prompts, sidechain/meta/injected prompt rejection
        // - streaming msg_id + requestId upsert, costUSD, 1h cache tokens, thinking tokens, web_search_requests
        // - malformed lines (unescaped newline inside string, unclosed object before newline)
        let boundary_escapes: Vec<String> = (28..=38)
            .map(|pad_len| {
                let pad = "x".repeat(pad_len);
                format!(
                    r#"{{"type":"user","timestamp":"2026-10-15T14:20:00.000Z","sessionId":"s-esc","uuid":"u-{}","extra":"{}\\\"\\\\end","nested":{{"arr":[1,2,{{"deep":"{}\\n\"quoted\"","more":[true,false,null,123.45e2]}}]}},"origin":{{"kind":"human"}},"message":{{"role":"user","content":"{}\\\"prompt text\\\\ok"}}}}"#,
                    pad_len, pad, "y".repeat(45), pad
                )
            })
            .collect();

        let big_stdout = "Z".repeat(5000);
        let records = vec![
            boundary_escapes.join("\n"),
            r#"{"type":"api-request-blob","blob":"ignored_fast_header_reject"}"#.to_string(),
            r#"{"type":"assistant","timestamp":"2026-10-15T14:21:00.000Z","sessionId":"s-esc","requestId":"r-100","costUSD":0.125,"message":{"id":"m-100","role":"assistant","model":"claude-opus-5-5[1m]","content":[{"type":"thinking","thinking":"long thinking block with { braces } and [ brackets ] and \"escaped quotes\" spanning well past sixty-four bytes of AVX2 chunks!"},{"type":"tool_use","id":"tu-1","name":"Bash","input":{"cmd":"echo \"hello \\\\ world\"","env":{"A":"1","B":["x","y","z"]}}},{"type":"tool_use","name":"AnonTool","input":{}}],"usage":{"input_tokens":500,"output_tokens":120,"cache_read_input_tokens":4000,"cache_creation_input_tokens":300,"cache_creation":{"ephemeral_1h_input_tokens":200},"output_tokens_details":{"thinking_tokens":55},"server_tool_use":{"web_search_requests":2}}}}"#.to_string(),
            r#"{"type":"assistant","timestamp":"2026-10-15T14:21:02.000Z","sessionId":"s-esc","requestId":"r-100","costUSD":0.25,"message":{"id":"m-100","role":"assistant","model":"claude-custom-model-9-1","content":[{"type":"tool_use","id":"tu-1","name":"Bash","input":{}},{"type":"tool_use","id":"tu-2","name":"Read","input":{"path":"C:\\Sys M\\AGENTS.md"}}],"usage":{"input_tokens":500,"output_tokens":240,"cache_read_input_tokens":4000,"cache_creation_input_tokens":300,"cache_creation":{"ephemeral_1h_input_tokens":200},"output_tokens_details":{"thinking_tokens":90},"server_tool_use":{"web_search_requests":3}}}}"#.to_string(),
            format!(
                r#"{{"type":"user","timestamp":"2026-10-15T14:21:03.000Z","sessionId":"s-esc","uuid":"tr-big","toolUseResult":{{"stdout":"{}"}},"message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"tu-1","content":"ok"}}]}}}}"#,
                big_stdout
            ),
            r#"{"type":"user","timestamp":"2026-10-15T14:22:00.000Z","sessionId":"s-img","uuid":"u-img","message":{"role":"user","content":[{"type":"image","source":{"type":"base64","data":"AAAA"}}]}}"#.to_string(),
            "{\"type\":\"user\",\"timestamp\":\"2026-10-15T14:23:00.000Z\",\"broken\":\"unescaped\nnewline\",\"sessionId\":\"s-bad\"}".to_string(),
            "{\"type\":\"user\",\"timestamp\":\"2026-10-15T14:23:05.000Z\",\"unclosed\":{\"a\":[1,2\n{\"type\":\"user\",\"timestamp\":\"2026-10-15T14:24:00.000Z\",\"sessionId\":\"s-after-bad\",\"uuid\":\"u-after\",\"message\":{\"role\":\"user\",\"content\":\"recovered after malformed line\"}}".to_string(),
            r#"{"type":"user","timestamp":"2025-05-01T10:00:00.000Z","sessionId":"s-other-year","uuid":"u-2025","message":{"role":"user","content":"wrong year"}}"#.to_string(),
        ];
        let payload = format!("{}\n", records.join("\n"));

        let base_res = scan_bytes_slice_baseline(payload.as_bytes(), 2026);
        let disp_res = scan_bytes_slice(payload.as_bytes(), 2026);
        assert_eq!(
            normalize_chunk_for_comparison(&base_res),
            normalize_chunk_for_comparison(&disp_res)
        );
        // 11 boundary prompts + 1 image prompt + 1 recovered prompt = 13 prompts
        assert_eq!(base_res.prompts.len(), 13);
        // tu-1 and tu-2 deduplicated = 2 named tool_use IDs
        assert_eq!(base_res.tool_use_ids.len(), 2);
        assert_eq!(base_res.hashed_entries.len(), 1);

        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("bmi1")
                && std::arch::is_x86_feature_detected!("bmi2")
                && std::arch::is_x86_feature_detected!("lzcnt")
            {
                let avx2_res = unsafe { scan_bytes_slice_avx2(payload.as_bytes(), 2026) };
                assert_eq!(
                    normalize_chunk_for_comparison(&avx2_res),
                    normalize_chunk_for_comparison(&base_res)
                );
            }
        }
    }

    #[test]
    fn split_scan_reports_truncation_and_recovers() {
        let temp = crate::common::files::PrivateDir::new().unwrap();
        let path = temp.path().join("split.jsonl");
        let mut data = vec![b'\n'; SPLIT_THRESHOLD_BYTES as usize + 128];
        data.extend_from_slice(br#"{"type":"user","timestamp":"2026-06-01T12:00:00Z","sessionId":"one","uuid":"one","message":{"role":"user","content":"prompt"}}"#);
        fs::write(&path, &data).unwrap();
        let files = list_jsonl_files_fast(temp.path());
        assert_eq!(files.len(), 1);
        fs::write(&path, b"").unwrap();
        assert!(!scan_files_parallel(&files, 2026).1);
        fs::write(&path, &data).unwrap();
        let (summaries, complete) = scan_files_parallel(&files, 2026);
        assert!(complete);
        assert_eq!(summaries[0].prompts.len(), 1);
    }

    #[test]
    fn history_keeps_case_distinct() {
        let temp = crate::common::files::PrivateDir::new().unwrap();
        let path = temp.path().join("history.jsonl");
        assert_eq!(collect_projects_count(&path, 2026), None);
        fs::write(&path, concat!(
            "{\"timestamp\":1787169600000,\"project\":\"/src/Case\"}\n",
            "{\"timestamp\":1787169600000,\"project\":\"/src/case\"}\n",
        )).unwrap();
        assert_eq!(collect_projects_count(&path, 2026), Some(2));
    }

    #[test]
    fn switching_history_with_identical_stamps_keeps_project_count_current() {
        use std::time::{Duration, UNIX_EPOCH};
        let temp = crate::common::files::PrivateDir::new().unwrap();
        let cache = temp.path().join("cache");
        let shared = temp.path().join("shared");
        fs::create_dir_all(shared.join(CLAUDE_PROJECTS_DIR)).unwrap();
        let source = |name: &str, second: &str| {
            let base = temp.path().join(name);
            fs::create_dir(&base).unwrap();
            let mut file = fs::File::create(base.join(CLAUDE_HISTORY_FILENAME)).unwrap();
            for project in ["a", second] {
                writeln!(file, r#"{{"timestamp":1787169600000,"project":"{project}"}}"#).unwrap();
            }
            file.set_modified(UNIX_EPOCH + Duration::from_secs(1_787_169_600))
                .unwrap();
            drop(file);
            resolve_claude_paths_from_candidates(vec![shared.clone(), base])
        };
        let a = source("first", "a");
        let b = source("second", "b");
        assert_eq!(a.project_roots, b.project_roots);
        assert_eq!(
            stat_file_meta(&a.history_path),
            stat_file_meta(&b.history_path)
        );
        let count = |paths: &ClaudePaths, cached: bool| {
            collect_usage_and_projects(
                2026,
                &paths.project_roots,
                &paths.history_path,
                cached.then_some(cache.as_path()),
                i64::MAX,
            )
            .1
        };
        assert_eq!(count(&a, true), 1);
        let cache_path = cache.join("cc-v1-2026.bin");
        let mut legacy = fs::read(&cache_path).unwrap();
        assert_eq!(count(&b, false), 2);
        assert_eq!(count(&b, true), 2);
        assert_eq!(count(&b, true), 2);
        assert_eq!(count(&a, true), 1);

        // Emulate a v3 cache for source A by dropping the length-prefixed path.
        let header_len = u32::from_le_bytes(legacy[12..16].try_into().unwrap());
        let path_len = u32::from_le_bytes(legacy[16..20].try_into().unwrap());
        legacy.drain(16..20 + path_len as usize);
        legacy[8..12].copy_from_slice(&CACHE_VERSION_WITHOUT_HISTORY_PATH.to_le_bytes());
        legacy[12..16].copy_from_slice(&(header_len - path_len - 4).to_le_bytes());
        fs::write(&cache_path, legacy).unwrap();
        assert_eq!(count(&b, true), 2);
        let upgraded = fs::read(&cache_path).unwrap();
        assert_eq!(upgraded[8..12], CACHE_VERSION.to_le_bytes());
        assert_eq!(count(&b, true), 2);
    }

    #[cfg(unix)]
    #[test]
    fn configured_base_link_is_resolved_once() {
        let temp = crate::common::files::PrivateDir::new().unwrap();
        let base = temp.path().join("base");
        let alias = temp.path().join("configured");
        fs::create_dir_all(base.join(CLAUDE_PROJECTS_DIR)).unwrap();
        fs::write(base.join(CLAUDE_HISTORY_FILENAME), b"").unwrap();
        std::os::unix::fs::symlink(&base, &alias).unwrap();
        let paths = resolve_claude_paths_from_candidates(vec![alias, base.clone()]);
        assert_eq!(paths.existing_bases, [base.clone()]);
        assert_eq!(paths.project_roots, [base.join(CLAUDE_PROJECTS_DIR)]);
        assert_eq!(paths.history_path, base.join(CLAUDE_HISTORY_FILENAME));
    }

    #[test]
    fn test_multi_base_claude_paths_resolution() {
        let empty_first = TempDirGuard::new("empty-config-claude");
        let populated_second = TempDirGuard::new("populated-dot-claude");

        let paths_empty = resolve_claude_paths_from_candidates(vec![
            empty_first.path().to_path_buf(),
            populated_second.path().to_path_buf(),
        ]);
        assert!(!claude_paths_have_data(&paths_empty));

        fs::write(
            populated_second.path().join(CLAUDE_HISTORY_FILENAME),
            r#"{"timestamp":1787169600000,"project":"Z:\\agent-wrapped"}"#,
        )
        .unwrap();
        fs::write(
            populated_second.path().join(CLAUDE_STATS_CACHE_FILENAME),
            "{}",
        )
        .unwrap();

        let paths = resolve_claude_paths_from_candidates(vec![
            empty_first.path().to_path_buf(),
            populated_second.path().to_path_buf(),
        ]);
        assert!(claude_paths_have_data(&paths));
        assert_eq!(
            paths.history_path,
            canonical_or_self(populated_second.path()).join(CLAUDE_HISTORY_FILENAME)
        );
        assert_eq!(
            paths.stats_cache_path,
            canonical_or_self(populated_second.path()).join(CLAUDE_STATS_CACHE_FILENAME)
        );
    }
}
