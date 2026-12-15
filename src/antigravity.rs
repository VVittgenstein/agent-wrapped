use crate::common::files::{
    create_private_file, env_path, is_dir, mtime_100ns, mtime_unix_ms, normalize_workspace_path,
    open_shared_read, path_key, read_at, read_dir, read_exact_at_offset, read_shared_bytes,
    write_cache, PrivateDir,
};
use crate::common::{
    format_number_full, user_home_dir, CardKind, CollectOptions, InsightRow, ModelStat, UnifiedCardStats,
};
use crate::dates::{
    build_weekday_activity, calculate_streaks, format_date_key, format_date_long,
    make_most_active_day, parse_iso_timestamp_ms, utc_ms_to_local_ymd, ymd_to_day_number,
};
use memchr::{memchr, memchr2};
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CACHE_FILE_NAME: &str = "antigravity-v1.bin";
const CACHE_MAGIC: &[u8; 8] = b"AGYWCV04";

const PROVIDER_PREFIXES: &[&str] = &[
    "google/",
    "vertex_ai/anthropic/",
    "vertex_ai/",
    "models/",
    "gemini_api/",
    "openrouter/google/",
    "openrouter/anthropic/",
    "anthropic/",
    "openai/",
];

const STRIP_SUFFIXES: &[&str] = &[
    "-customtools",
    "-extended-thinking",
    "-thinking",
    "-sonar",
    "-tiered-high",
    "-tiered-medium",
    "-tiered-low",
    "-tiered",
    "-minimal",
    "-xhigh",
    "-high",
    "-medium",
    "-low",
    "-max",
    "-latest",
    "-exp",
    "-preview",
];

#[derive(Debug, Clone)]
struct SummaryInfo {
    conversation_id: String,
    normalized_workspaces: Vec<String>,
    project_id: String,
    parent_conversation_id: String,
    nesting_depth: i64,
    last_modified_time: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenMetaTurn {
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    pub base_model_id: Option<String>,
    pub used_non_gemini_model: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct FileStamp {
    exists: bool,
    size: u64,
    mtime_100ns: u64,
}

// A UUID can occur on both surfaces. The transcript and DB are selected independently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ConvSources {
    transcript: u8,
    db: u8,
}

#[derive(Debug, Clone)]
struct RawConvFiles {
    conversation_id: String,
    sources: ConvSources,
    transcript_path: Option<PathBuf>,
    tf_stamp: FileStamp,
    db_path: Option<PathBuf>,
    db_stamp: FileStamp,
    wal_stamp: FileStamp,
    has_journal: bool,
}

#[derive(Debug, Clone, Copy)]
struct CompactTurn {
    timestamp_ms: i64,
    model_id: u16,
    tool_calls: u32,
    input_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
    thinking_tokens: u64,
}

#[derive(Debug, Clone)]
struct FreshTurn {
    timestamp_ms: i64,
    canonical_model: String,
    tool_calls: u32,
    input_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
    thinking_tokens: u64,
}

#[derive(Debug, Clone)]
enum CachedConvData {
    Transcript {
        earliest_ms: Option<i64>,
        turns: Vec<CompactTurn>,
        user_prompt_dates_ms: Vec<i64>,
        used_chunks: bool,
        chunks_dir_mtime_100ns: u64,
    },
    DbOnly {
        gen_turns: Vec<GenMetaTurn>,
        step14_prompt_count: Option<u64>,
    },
    Empty,
}

#[derive(Debug, Clone)]
enum FreshConvData {
    Transcript {
        earliest_ms: Option<i64>,
        turns: Vec<FreshTurn>,
        user_prompt_dates_ms: Vec<i64>,
        used_chunks: bool,
        chunks_dir_mtime_100ns: u64,
    },
    DbOnly {
        gen_turns: Vec<GenMetaTurn>,
        step14_prompt_count: Option<u64>,
    },
    Empty,
}

#[derive(Debug, Clone)]
struct CachedConvEntry {
    sources: ConvSources,
    tf_stamp: FileStamp,
    db_stamp: FileStamp,
    wal_stamp: FileStamp,
    data: CachedConvData,
}

#[derive(Debug, Clone)]
struct CachedSummaryDb {
    db_stamp: FileStamp,
    wal_stamp: FileStamp,
    summaries: Vec<SummaryInfo>,
    parents: Vec<(String, String)>,
}

#[derive(Debug, Default)]
struct ModelInterner {
    to_id: FxHashMap<String, u16>,
    names: Vec<String>,
}

impl ModelInterner {
    fn intern(&mut self, canonical: &str) -> u16 {
        if let Some(&id) = self.to_id.get(canonical) {
            id
        } else {
            let id = self.names.len() as u16;
            let owned = canonical.to_string();
            self.names.push(owned.clone());
            self.to_id.insert(owned, id);
            id
        }
    }

    #[inline]
    fn get_str(&self, id: u16) -> &str {
        &self.names[id as usize]
    }
}

#[derive(Debug, Default)]
struct AntigravityCacheFile {
    models: ModelInterner,
    summary_dbs: FxHashMap<String, CachedSummaryDb>,
    conversations: FxHashMap<String, CachedConvEntry>,
}

#[derive(Debug, Clone, Copy)]
struct OrderedUsageEvent {
    timestamp_ms: i64,
    seq: u32,
    model_id: u16,
    input_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
    thinking_tokens: u64,
}

pub fn get_antigravity_root_path(opts: &CollectOptions) -> PathBuf {
    if let Some(ref custom) = opts.custom_root {
        return custom.clone();
    }
    env_path("ANTIGRAVITY_WRAPPED_HOME")
        .or_else(|| env_path("GEMINI_WRAPPED_HOME"))
        .unwrap_or_else(|| user_home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".gemini"))
}

pub fn check_antigravity_data_exists(opts: &CollectOptions) -> bool {
    let root = get_antigravity_root_path(opts);
    is_dir(&root.join("antigravity"))
        || is_dir(&root.join("antigravity-cli"))
        || is_dir(&root.join("tmp"))
}

thread_local! {
    static TL_IO_BUF: RefCell<Vec<u8>> = RefCell::new(Vec::with_capacity(512 * 1024));
    static TL_SQLITE_HEAD: RefCell<Vec<u8>> = RefCell::new(vec![0u8; 65_536]);
    static TL_SQLITE_OVFL: RefCell<Vec<u8>> = RefCell::new(vec![0u8; 65_536]);
}

#[inline]
fn with_shared_file_bytes<R, F: FnOnce(&[u8]) -> R>(
    path: &Path,
    size_hint: usize,
    f: F,
) -> std::io::Result<R> {
    let mut file = open_shared_read(path)?;
    TL_IO_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        if size_hint > 0 {
            buf.reserve(size_hint.saturating_add(64));
        }
        if file.read_to_end(&mut buf)? < size_hint {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(f(&buf))
    })
}

#[inline]
fn stamp_from_meta(meta: &fs::Metadata) -> FileStamp {
    FileStamp {
        exists: true,
        size: meta.len(),
        mtime_100ns: mtime_100ns(meta),
    }
}

#[inline]
fn stamp_of_path(path: &Path) -> FileStamp {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => stamp_from_meta(&m),
        _ => FileStamp::default(),
    }
}

#[inline]
fn dir_mtime_100ns(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => mtime_100ns(&m),
        _ => 0,
    }
}

#[inline]
fn is_uuid_ascii(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        if i == 8 || i == 13 || i == 18 || i == 23 {
            if c != b'-' {
                return false;
            }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub fn collect_antigravity_stats(
    year: i32,
    opts: &CollectOptions,
) -> Result<UnifiedCardStats, String> {
    collect_with_rates(year, opts, None)
}

// A transcript caches every year, including the first session in an earlier year.
// Use the whole hourly table in dates.rs so switching report years keeps a warm cache.
fn cache_zone_key(year: i32) -> u128 {
    const YEARS: std::ops::Range<i32> = 2020..2032;
    static ZONE: std::sync::OnceLock<u128> = std::sync::OnceLock::new();
    let zone = *ZONE.get_or_init(|| {
        YEARS.fold(0u128, |key, y| {
            key.wrapping_mul(16_777_619) ^ crate::rates::zone_key(y)
        })
    });
    if YEARS.contains(&year) {
        zone
    } else {
        zone.wrapping_mul(16_777_619) ^ crate::rates::zone_key(year)
    }
}

pub(crate) fn collect_with_rates(
    year: i32,
    opts: &CollectOptions,
    rates: Option<(&mut crate::rates::Usage, i64)>,
) -> Result<UnifiedCardStats, String> {
    let root = get_antigravity_root_path(opts);
    let now_ms = opts.effective_now_ms();
    let now_local_ymd = utc_ms_to_local_ymd(now_ms);
    let cache_file = opts.effective_cache_dir().and_then(|dir| {
        // Resolve relative roots and directory aliases once, before reusing any entries.
        let absolute = fs::canonicalize(&root).ok()?;
        // Offset-free transcript timestamps and the first-session cutoff use local time.
        let zone = cache_zone_key(year);
        let key = format!("{zone:032x}:{}", path_key(&absolute));
        Some((dir.join(CACHE_FILE_NAME), key))
    });

    let mut cache = cache_file
        .as_ref()
        .and_then(|(path, key)| load_cache_file(path, key))
        .unwrap_or_default();
    let mut cache_dirty = false;

    let surfaces = [root.join("antigravity"), root.join("antigravity-cli")];
    let surf_exists = [is_dir(&surfaces[0]), is_dir(&surfaces[1])];

    // Step 1: Fast parallel filesystem listing of brain/ and conversations/ (~2 ms total).
    // Note: We do NOT block conversation file parsing on `conversation_summaries.db`!
    let fs_lists: Vec<(
        Vec<(String, Option<PathBuf>, FileStamp)>,
        Vec<(String, PathBuf, FileStamp, FileStamp, bool)>,
    )> = (0..2)
        .into_par_iter()
        .map(|i| {
            if !surf_exists[i] {
                return (Vec::new(), Vec::new());
            }
            rayon::join(
                || scan_brain_dir(&surfaces[i].join("brain")),
                || scan_conversations_dir(&surfaces[i].join("conversations")),
            )
        })
        .collect();

    // Build deterministic conversation file list in exact discovery order.
    let mut ordered_cids: Vec<String> = Vec::with_capacity(1024);
    let mut raw_map: FxHashMap<String, RawConvFiles> =
        FxHashMap::with_capacity_and_hasher(1024, Default::default());

    for (surface, (brain_entries, db_entries)) in fs_lists.into_iter().enumerate() {
        let surface = surface as u8;
        for (cid, tf_path_opt, tf_stamp) in brain_entries {
            if let Some(existing) = raw_map.get_mut(&cid) {
                if let Some(tp) = tf_path_opt {
                    existing.sources.transcript = surface;
                    existing.transcript_path = Some(tp);
                    existing.tf_stamp = tf_stamp;
                }
            } else {
                ordered_cids.push(cid.clone());
                raw_map.insert(
                    cid.clone(),
                    RawConvFiles {
                        conversation_id: cid,
                        sources: ConvSources {
                            transcript: surface,
                            db: 0,
                        },
                        transcript_path: tf_path_opt,
                        tf_stamp,
                        db_path: None,
                        db_stamp: FileStamp::default(),
                        wal_stamp: FileStamp::default(),
                        has_journal: false,
                    },
                );
            }
        }
        for (cid, db_path, db_stamp, wal_stamp, has_journal) in db_entries {
            if let Some(existing) = raw_map.get_mut(&cid) {
                if existing.db_path.is_none() {
                    existing.sources.db = surface;
                    existing.db_path = Some(db_path);
                    existing.db_stamp = db_stamp;
                    existing.wal_stamp = wal_stamp;
                    existing.has_journal = has_journal;
                }
            } else {
                ordered_cids.push(cid.clone());
                raw_map.insert(
                    cid.clone(),
                    RawConvFiles {
                        conversation_id: cid,
                        sources: ConvSources {
                            transcript: 0,
                            db: surface,
                        },
                        transcript_path: None,
                        tf_stamp: FileStamp::default(),
                        db_path: Some(db_path),
                        db_stamp,
                        wal_stamp,
                        has_journal,
                    },
                );
            }
        }
    }

    let ordered_files: Vec<RawConvFiles> = ordered_cids
        .into_iter()
        .filter_map(|cid| raw_map.remove(&cid))
        .collect();

    // LPT work order: schedule active-WAL & largest files first so no tail straggler stalls!
    let mut schedule: Vec<usize> = (0..ordered_files.len()).collect();
    schedule.sort_unstable_by_key(|&idx| {
        let c = &ordered_files[idx];
        let active_wal_weight = if c.wal_stamp.size > 0 || c.has_journal {
            1_000_000_000u64
        } else {
            0
        };
        let weight = active_wal_weight + c.tf_stamp.size * 4 + (c.db_stamp.size >> 4);
        std::cmp::Reverse(weight)
    });

    enum ConvOutcome<'a> {
        Cached(&'a CachedConvEntry),
        Fresh {
            cacheable: bool,
            data: FreshConvData,
        },
    }

    // Step 2: Run (a) config/projects + both conversation_summaries.db AND (b) all 849 conversation
    // parses CONCURRENTLY on the shared rayon pool!
    let ((project_map, sum_results), scheduled_outcomes) = rayon::join(
        || {
            rayon::join(
                || load_config_project_map(&root.join("config").join("projects")),
                || {
                    (0..2)
                        .into_par_iter()
                        .map(|i| {
                            if !surf_exists[i] {
                                return None;
                            }
                            let key = path_key(&surfaces[i]).into_owned();
                            Some((
                                key.clone(),
                                load_or_read_summary_db(&surfaces[i], cache.summary_dbs.get(&key)),
                            ))
                        })
                        .collect::<Vec<_>>()
                },
            )
        },
        || {
            schedule
                .par_iter()
                .map(|&orig_idx| {
                    let conv = &ordered_files[orig_idx];
                    if let Some(cached) = cache.conversations.get(&conv.conversation_id) {
                        if is_conv_cache_valid(conv, cached) {
                            return (orig_idx, ConvOutcome::Cached(cached));
                        }
                    }
                    let (data, cacheable) = parse_conversation_fresh(conv, opts.no_cache.then_some(year));
                    (orig_idx, ConvOutcome::Fresh { cacheable, data })
                })
                .collect::<Vec<_>>()
        },
    );

    // Reconstruct conversation metadata (`summary` & `is_subagent`) across surfaces in exact order.
    let mut conv_meta: FxHashMap<&str, (Option<SummaryInfo>, bool)> =
        FxHashMap::with_capacity_and_hasher(ordered_files.len(), Default::default());
    for c in &ordered_files {
        conv_meta.insert(c.conversation_id.as_str(), (None, false));
    }

    let mut summary_cache_updates: Vec<(String, CachedSummaryDb)> = Vec::new();
    for item in sum_results.into_iter().flatten() {
        let (surf_key, (summaries, parents, cache_entry, recomputed)) = item;
        if recomputed {
            summary_cache_updates.push((surf_key, cache_entry));
        }
        // Apply summary & subagent status matching `discoverAntigravityConversations`
        for (cid_str, slot) in conv_meta.iter_mut() {
            if let Some(sum) = summaries.get(*cid_str) {
                let replace = match slot.0 {
                    None => true,
                    Some(ref ex) => {
                        ex.normalized_workspaces.is_empty() && !sum.normalized_workspaces.is_empty()
                    }
                };
                if replace {
                    slot.0 = Some(sum.clone());
                }
                if compute_is_subagent(cid_str, Some(sum), &parents) {
                    slot.1 = true;
                }
            } else if parents.contains_key(*cid_str) {
                slot.1 = true;
            }
        }
    }

    // Restore original discovery order for outcomes.
    let mut outcomes_by_orig: Vec<Option<ConvOutcome<'_>>> =
        (0..ordered_files.len()).map(|_| None).collect();
    for (orig_idx, out) in scheduled_outcomes {
        outcomes_by_orig[orig_idx] = Some(out);
    }

    let mut events: Vec<OrderedUsageEvent> = Vec::with_capacity(40_000);
    let mut daily_activity: BTreeMap<String, u64> = BTreeMap::new();
    let mut projects: FxHashSet<String> = FxHashSet::default();
    let mut total_messages = 0u64;
    let mut total_sessions = 0u64;
    let mut total_tool_calls = 0u64;
    let mut earliest_session_ms: Option<i64> = None;
    let mut event_seq = 0u32;

    let mut fresh_to_insert = Vec::new();
    let mut db_only_prompt_updates: Vec<(String, u64)> = Vec::new();

    let mut record_ts = |ms_opt: Option<i64>| {
        if let Some(ms) = ms_opt {
            let (ly, _, _) = utc_ms_to_local_ymd(ms);
            if ly >= 2020 {
                earliest_session_ms = Some(match earliest_session_ms {
                    Some(cur) if cur <= ms => cur,
                    _ => ms,
                });
            }
        }
    };

    let mut add_daily_msg = |ms: i64, count: u64| {
        if count == 0 {
            return;
        }
        total_messages += count;
        let (y, m, d) = utc_ms_to_local_ymd(ms);
        let key = format_date_key(y, m, d);
        *daily_activity.entry(key).or_insert(0) += count;
    };

    // Borrow `cache.models` mutably only after converting borrowed outcomes, so collect fresh model IDs in a staging interner if needed,
    // OR clone the small `ModelInterner` (~15 strings = <500 bytes!) up front!
    let mut models = ModelInterner {
        to_id: cache.models.to_id.clone(),
        names: cache.models.names.clone(),
    };

    for (idx, conv) in ordered_files.iter().enumerate() {
        let (ref summary_opt, is_subagent) = conv_meta[conv.conversation_id.as_str()];
        let outcome = outcomes_by_orig[idx].take().unwrap();
        let mut has_year_activity = false;

        match outcome {
            ConvOutcome::Cached(cached_entry) => match &cached_entry.data {
                CachedConvData::Transcript {
                    earliest_ms,
                    turns,
                    user_prompt_dates_ms,
                    ..
                } => {
                    record_ts(*earliest_ms);
                    for t in turns {
                        let (ty, _, _) = utc_ms_to_local_ymd(t.timestamp_ms);
                        if ty != year {
                            continue;
                        }
                        has_year_activity = true;
                        total_tool_calls += t.tool_calls as u64;
                        if t.input_tokens > 0
                            || t.cache_read_tokens > 0
                            || t.output_tokens > 0
                            || t.tool_calls > 0
                        {
                            events.push(OrderedUsageEvent {
                                timestamp_ms: t.timestamp_ms,
                                seq: event_seq,
                                model_id: t.model_id,
                                input_tokens: t.input_tokens,
                                cache_read_tokens: t.cache_read_tokens,
                                output_tokens: t.output_tokens,
                                thinking_tokens: t.thinking_tokens,
                            });
                            event_seq = event_seq.wrapping_add(1);
                        }
                    }
                    if !is_subagent {
                        for &u_ms in user_prompt_dates_ms {
                            let (uy, _, _) = utc_ms_to_local_ymd(u_ms);
                            if uy == year {
                                has_year_activity = true;
                                add_daily_msg(u_ms, 1);
                            }
                        }
                    }
                }
                CachedConvData::DbOnly {
                    gen_turns,
                    step14_prompt_count,
                } => {
                    if !gen_turns.is_empty() {
                        let fb_ms = resolve_fallback_conversation_ms(summary_opt.as_ref(), conv.db_stamp);
                        record_ts(fb_ms);
                        if let Some(ms) = fb_ms {
                            let (fy, _, _) = utc_ms_to_local_ymd(ms);
                            if fy == year {
                                for turn in gen_turns {
                                    let model = turn
                                        .base_model_id
                                        .as_deref()
                                        .unwrap_or("gemini-4-carbon");
                                    if !is_supported_model(model) {
                                        continue;
                                    }
                                    has_year_activity = true;
                                    let mid = models.intern(&canonicalize_model_id(model));
                                    events.push(OrderedUsageEvent {
                                        timestamp_ms: ms,
                                        seq: event_seq,
                                        model_id: mid,
                                        input_tokens: turn.input_tokens,
                                        cache_read_tokens: turn.cache_read_tokens,
                                        output_tokens: turn.output_tokens,
                                        thinking_tokens: turn.thinking_tokens.min(turn.output_tokens),
                                    });
                                    event_seq = event_seq.wrapping_add(1);
                                }
                                if has_year_activity && !is_subagent {
                                    let cnt = match *step14_prompt_count {
                                        Some(c) => c,
                                        None => {
                                            let count = conv.db_path.as_deref().and_then(count_sqlite_user_prompts);
                                            if let Some(c) = count {
                                                db_only_prompt_updates.push((conv.conversation_id.clone(), c));
                                            }
                                            count.unwrap_or(0)
                                        }
                                    };
                                    add_daily_msg(ms, cnt);
                                }
                            }
                        }
                    }
                }
                CachedConvData::Empty => {}
            },
            ConvOutcome::Fresh { cacheable, mut data } => {
                match &mut data {
                    FreshConvData::Transcript {
                        earliest_ms,
                        turns,
                        user_prompt_dates_ms,
                        ..
                    } => {
                        record_ts(*earliest_ms);
                        for t in turns.iter() {
                            let mid = models.intern(&t.canonical_model);
                            let (ty, _, _) = utc_ms_to_local_ymd(t.timestamp_ms);
                            if ty != year {
                                continue;
                            }
                            has_year_activity = true;
                            total_tool_calls += t.tool_calls as u64;
                            if t.input_tokens > 0
                                || t.cache_read_tokens > 0
                                || t.output_tokens > 0
                                || t.tool_calls > 0
                            {
                                events.push(OrderedUsageEvent {
                                    timestamp_ms: t.timestamp_ms,
                                    seq: event_seq,
                                    model_id: mid,
                                    input_tokens: t.input_tokens,
                                    cache_read_tokens: t.cache_read_tokens,
                                    output_tokens: t.output_tokens,
                                    thinking_tokens: t.thinking_tokens,
                                });
                                event_seq = event_seq.wrapping_add(1);
                            }
                        }
                        if !is_subagent {
                            for &u_ms in user_prompt_dates_ms.iter() {
                                let (uy, _, _) = utc_ms_to_local_ymd(u_ms);
                                if uy == year {
                                    has_year_activity = true;
                                    add_daily_msg(u_ms, 1);
                                }
                            }
                        }
                    }
                    FreshConvData::DbOnly {
                        gen_turns,
                        step14_prompt_count,
                    } => {
                        if !gen_turns.is_empty() {
                            let fb_ms =
                                resolve_fallback_conversation_ms(summary_opt.as_ref(), conv.db_stamp);
                            record_ts(fb_ms);
                            if let Some(ms) = fb_ms {
                                let (fy, _, _) = utc_ms_to_local_ymd(ms);
                                if fy == year {
                                    for turn in gen_turns.iter() {
                                        let model = turn
                                            .base_model_id
                                            .as_deref()
                                            .unwrap_or("gemini-4-carbon");
                                        if !is_supported_model(model) {
                                            continue;
                                        }
                                        has_year_activity = true;
                                        let mid = models.intern(&canonicalize_model_id(model));
                                        events.push(OrderedUsageEvent {
                                            timestamp_ms: ms,
                                            seq: event_seq,
                                            model_id: mid,
                                            input_tokens: turn.input_tokens,
                                            cache_read_tokens: turn.cache_read_tokens,
                                            output_tokens: turn.output_tokens,
                                            thinking_tokens: turn
                                                .thinking_tokens
                                                .min(turn.output_tokens),
                                        });
                                        event_seq = event_seq.wrapping_add(1);
                                    }
                                    if has_year_activity && !is_subagent {
                                        *step14_prompt_count = conv
                                            .db_path
                                            .as_deref()
                                            .and_then(count_sqlite_user_prompts);
                                        add_daily_msg(ms, step14_prompt_count.unwrap_or(0));
                                    }
                                }
                            }
                        }
                    }
                    FreshConvData::Empty => {}
                }
                if cacheable && cache_file.is_some() {
                    fresh_to_insert.push((conv, data));
                }
            }
        }

        if has_year_activity {
            if !is_subagent {
                total_sessions += 1;
            }
            if let Some(ref sum) = summary_opt {
                if !sum.normalized_workspaces.is_empty() {
                    for ws in &sum.normalized_workspaces {
                        projects.insert(ws.clone());
                    }
                } else if !sum.project_id.is_empty() && sum.project_id != "outside-of-project" {
                    if let Some(mapped) = project_map.get(&sum.project_id) {
                        for ws in mapped {
                            projects.insert(ws.clone());
                        }
                    }
                }
            }
        }
    }
    drop(outcomes_by_orig);

    // Also scan @google/gemini-cli sessions under <root>/tmp/<projectHash>/chats/*.json if present.
    collect_gemini_cli_sessions(
        &root.join("tmp"),
        year,
        &mut models,
        &mut events,
        &mut event_seq,
        &mut daily_activity,
        &mut projects,
        &mut record_ts,
        &mut total_messages,
        &mut total_sessions,
        &mut total_tool_calls,
    );

    // Persist cache updates if enabled and anything changed.
    if let Some((path, key)) = &cache_file {
        if !summary_cache_updates.is_empty()
            || !fresh_to_insert.is_empty()
            || !db_only_prompt_updates.is_empty()
        {
            cache_dirty = true;
        }
        if cache_dirty {
            for (k, v) in summary_cache_updates {
                cache.summary_dbs.insert(k, v);
            }
            for (conv, fdata) in fresh_to_insert {
                let cdata = match fdata {
                    FreshConvData::Empty => CachedConvData::Empty,
                    FreshConvData::DbOnly {
                        gen_turns,
                        step14_prompt_count,
                    } => CachedConvData::DbOnly {
                        gen_turns,
                        step14_prompt_count,
                    },
                    FreshConvData::Transcript {
                        earliest_ms,
                        turns,
                        user_prompt_dates_ms,
                        used_chunks,
                        chunks_dir_mtime_100ns,
                    } => {
                        let cturns = turns
                            .into_iter()
                            .map(|t| CompactTurn {
                                timestamp_ms: t.timestamp_ms,
                                model_id: models.intern(&t.canonical_model),
                                tool_calls: t.tool_calls,
                                input_tokens: t.input_tokens,
                                cache_read_tokens: t.cache_read_tokens,
                                output_tokens: t.output_tokens,
                                thinking_tokens: t.thinking_tokens,
                            })
                            .collect();
                        CachedConvData::Transcript {
                            earliest_ms,
                            turns: cturns,
                            user_prompt_dates_ms,
                            used_chunks,
                            chunks_dir_mtime_100ns,
                        }
                    }
                };
                cache.conversations.insert(
                    conv.conversation_id.clone(),
                    CachedConvEntry {
                        sources: conv.sources,
                        tf_stamp: conv.tf_stamp,
                        db_stamp: conv.db_stamp,
                        wal_stamp: conv.wal_stamp,
                        data: cdata,
                    },
                );
            }
            for (cid, cnt) in db_only_prompt_updates {
                if let Some(ex) = cache.conversations.get_mut(&cid) {
                    if let CachedConvData::DbOnly {
                        step14_prompt_count,
                        ..
                    } = &mut ex.data
                    {
                        *step14_prompt_count = Some(cnt);
                    }
                }
            }
            cache.models = models.clone_interner();
            let _ = save_cache_file(path, key, &cache);
        }
    }

    // Stable chronological sort matching JS `events.sort((a, b) => Date.parse(a.timestamp) - Date.parse(b.timestamp))`
    events.sort_unstable_by_key(|e| (e.timestamp_ms, e.seq));

    if let Some((daily, until)) = rates {
        for ev in &events {
            daily.record(ev.timestamp_ms, models.get_str(ev.model_id),
                ev.input_tokens + ev.cache_read_tokens + ev.output_tokens, until);
        }
    }

    Ok(build_stats_from_events(
        year,
        now_ms,
        now_local_ymd,
        &models,
        &events,
        daily_activity,
        total_messages,
        total_sessions,
        total_tool_calls,
        projects.len() as u64,
        earliest_session_ms,
    ))
}

impl ModelInterner {
    fn clone_interner(&self) -> Self {
        Self {
            to_id: self.to_id.clone(),
            names: self.names.clone(),
        }
    }
}

fn load_or_read_summary_db(
    surface: &Path,
    cached_sum: Option<&CachedSummaryDb>,
) -> (
    FxHashMap<String, SummaryInfo>,
    FxHashMap<String, String>,
    CachedSummaryDb,
    bool,
) {
    let sum_db_path = surface.join("conversation_summaries.db");
    let sum_wal_path = surface.join("conversation_summaries.db-wal");
    let sum_db_stamp = stamp_of_path(&sum_db_path);
    let sum_wal_stamp = stamp_of_path(&sum_wal_path);

    if let Some(cs) = cached_sum {
        if cs.db_stamp == sum_db_stamp && cs.wal_stamp == sum_wal_stamp {
            let mut sm =
                FxHashMap::with_capacity_and_hasher(cs.summaries.len(), Default::default());
            for s in &cs.summaries {
                sm.insert(s.conversation_id.clone(), s.clone());
            }
            let mut pm = FxHashMap::with_capacity_and_hasher(cs.parents.len(), Default::default());
            for (k, v) in &cs.parents {
                pm.insert(k.clone(), v.clone());
            }
            return (sm, pm, cs.clone(), false);
        }
    }

    let result = sum_db_stamp.exists.then(|| read_summary_database(&sum_db_path)).flatten();
    let cacheable = !sum_db_stamp.exists || result.is_some();
    let (sm, pm) = result.unwrap_or_default();
    let cache_entry = CachedSummaryDb {
        db_stamp: sum_db_stamp,
        wal_stamp: sum_wal_stamp,
        summaries: sm.values().cloned().collect(),
        parents: pm.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
    };
    (sm, pm, cache_entry, cacheable)
}

fn scan_brain_dir(brain_dir: &Path) -> Vec<(String, Option<PathBuf>, FileStamp)> {
    let Ok(rd) = read_dir(brain_dir) else {
        return Vec::new();
    };
    let mut cids: Vec<String> = Vec::with_capacity(640);
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name == "tempmediaStorage" || !is_uuid_ascii(&name) {
            continue;
        }
        cids.push(name);
    }

    cids.into_par_iter()
        .map(|cid| {
            let tf_candidate = brain_dir
                .join(&cid)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            let st = stamp_of_path(&tf_candidate);
            let tf_opt = if st.exists { Some(tf_candidate) } else { None };
            (cid, tf_opt, st)
        })
        .collect()
}

fn scan_conversations_dir(
    convs_dir: &Path,
) -> Vec<(String, PathBuf, FileStamp, FileStamp, bool)> {
    let Ok(rd) = read_dir(convs_dir) else {
        return Vec::new();
    };
    let mut dbs: Vec<(String, PathBuf, FileStamp)> = Vec::with_capacity(640);
    let mut wals: FxHashMap<String, FileStamp> = FxHashMap::default();
    let mut journals: FxHashSet<String> = FxHashSet::default();

    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some((cid, suffix)) = name.split_once('.') else { continue };
        if !is_uuid_ascii(cid) || !matches!(suffix, "db" | "db-wal" | "db-journal") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        match suffix {
            "db" => dbs.push((cid.to_owned(), entry.path(), stamp_from_meta(&meta))),
            "db-wal" => {
                wals.insert(cid.to_owned(), stamp_from_meta(&meta));
            }
            _ => {
                journals.insert(cid.to_owned());
            }
        }
    }

    dbs.into_iter()
        .map(|(cid, path, db_st)| {
            let wal_st = wals.get(&cid).copied().unwrap_or_default();
            let has_j = journals.contains(&cid);
            (cid, path, db_st, wal_st, has_j)
        })
        .collect()
}

#[inline]
fn compute_is_subagent(
    cid: &str,
    summary: Option<&SummaryInfo>,
    parents: &FxHashMap<String, String>,
) -> bool {
    if parents.contains_key(cid) {
        return true;
    }
    let Some(s) = summary else { return false };
    !s.parent_conversation_id.is_empty() || s.nesting_depth > 0
}

fn is_conv_cache_valid(conv: &RawConvFiles, cached: &CachedConvEntry) -> bool {
    if conv.sources != cached.sources
        || conv.tf_stamp != cached.tf_stamp
        || conv.db_stamp != cached.db_stamp
        || conv.wal_stamp != cached.wal_stamp
        || conv.has_journal
    {
        return false;
    }
    if let CachedConvData::Transcript {
        used_chunks: true,
        chunks_dir_mtime_100ns,
        ..
    } = &cached.data
    {
        if let Some(ref tf_path) = conv.transcript_path {
            let cdir = tf_path
                .parent()
                .map(|p| p.join("chunks").join("transcript"))
                .unwrap_or_default();
            if dir_mtime_100ns(&cdir) != *chunks_dir_mtime_100ns {
                return false;
            }
        }
    }
    true
}

fn parse_conversation_fresh(conv: &RawConvFiles, filter_year_only: Option<i32>) -> (FreshConvData, bool) {
    let mut cacheable = !conv.has_journal;
    let read_turns = |path: &Path, cacheable: &mut bool| {
        try_read_gen_metadata_turns(path, conv.wal_stamp.size == 0 && !conv.has_journal)
            .unwrap_or_else(|| {
                *cacheable = false;
                Vec::new()
            })
    };
    let data = if let Some(ref tf_path) = conv.transcript_path {
        let Some((records, used_chunks, chunks_dir_mtime_100ns)) =
            read_transcript_records(tf_path, conv.tf_stamp.size as usize, &mut cacheable)
        else {
            return (FreshConvData::Empty, false);
        };

        // In --no-cache mode (`filter_year_only = Some(y)`), check if any PLANNER_RESPONSE actually needs gen_metadata!
        let need_gen_meta = match filter_year_only {
            None => true,
            Some(target_yr) => records.iter().any(|r| match &r.kind {
                TranscriptRecKind::PlannerResponse {
                    model,
                    output_tokens,
                    ..
                } => {
                    if model.is_empty() {
                        return true;
                    }
                    if *output_tokens == 0 {
                        return false;
                    }
                    r.created_at_ms
                        .map(|ms| utc_ms_to_local_ymd(ms).0 == target_yr)
                        .unwrap_or(false)
                }
                _ => false,
            }),
        };

        let gen_turns = match (need_gen_meta, conv.db_path.as_ref()) {
            (true, Some(p)) => read_turns(p, &mut cacheable),
            _ => Vec::new(),
        };

        let mut gen_queues: FxHashMap<(u64, u64, u64), VecDeque<GenMetaTurn>> =
            FxHashMap::with_capacity_and_hasher(gen_turns.len(), Default::default());
        for t in gen_turns {
            let sig = (t.input_tokens, t.cache_read_tokens, t.output_tokens);
            gen_queues.entry(sig).or_default().push_back(t);
        }
        let mut active_step_prompts: BTreeMap<i64, i64> = BTreeMap::new();
        let mut unindexed_user_dates: Vec<i64> = Vec::new();
        let mut turns: Vec<FreshTurn> = Vec::with_capacity(records.len() / 2 + 1);
        let mut earliest_ms: Option<i64> = None;
        let mut current_model: Option<String> = None;

        let mut record_earliest = |ms_opt: Option<i64>| {
            if let Some(ms) = ms_opt {
                let (ly, _, _) = utc_ms_to_local_ymd(ms);
                if ly >= 2020 {
                    earliest_ms = Some(match earliest_ms {
                        Some(cur) if cur <= ms => cur,
                        _ => ms,
                    });
                }
            }
        };

        for rec in records {
            if let Some(si) = rec.step_index {
                let _ = active_step_prompts.split_off(&si);
            }

            match rec.kind {
                TranscriptRecKind::Other => {}
                TranscriptRecKind::UserInput { is_system } => {
                    record_earliest(rec.created_at_ms);
                    if !is_system {
                        if let Some(ms) = rec.created_at_ms {
                            if let Some(si) = rec.step_index {
                                active_step_prompts.insert(si, ms);
                            } else {
                                unindexed_user_dates.push(ms);
                            }
                        }
                    }
                }
                TranscriptRecKind::PlannerResponse {
                    model,
                    input_tokens,
                    cache_read_tokens,
                    output_tokens,
                    tool_calls,
                } => {
                    record_earliest(rec.created_at_ms);
                    let sig = (input_tokens, cache_read_tokens, output_tokens);
                    let matched_gen = gen_queues.get_mut(&sig).and_then(|q| q.pop_front());

                    let effective_model = if !model.is_empty() {
                        model
                    } else if let Some(bm) = matched_gen
                        .as_ref()
                        .and_then(|g| g.base_model_id.as_ref())
                    {
                        bm.clone()
                    } else if let Some(ref cm) = current_model {
                        cm.clone()
                    } else {
                        String::new()
                    };

                    if !effective_model.is_empty() {
                        current_model = Some(effective_model.clone());
                    }

                    if !is_supported_model(&effective_model) {
                        continue;
                    }
                    let Some(ms) = rec.created_at_ms else { continue };
                    let thinking_tokens = matched_gen
                        .map(|g| g.thinking_tokens.min(output_tokens))
                        .unwrap_or(0);

                    turns.push(FreshTurn {
                        timestamp_ms: ms,
                        canonical_model: canonicalize_model_id(&effective_model),
                        tool_calls: tool_calls.min(u32::MAX as u64) as u32,
                        input_tokens,
                        cache_read_tokens,
                        output_tokens,
                        thinking_tokens,
                    });
                }
                TranscriptRecKind::Checkpoint {
                    model,
                    input_tokens,
                    cache_read_tokens,
                    output_tokens,
                } => {
                    record_earliest(rec.created_at_ms);
                    let effective_model = if !model.is_empty() {
                        model
                    } else if let Some(ref cm) = current_model {
                        cm.clone()
                    } else {
                        String::new()
                    };

                    if !is_supported_model(&effective_model) {
                        continue;
                    }
                    let Some(ms) = rec.created_at_ms else { continue };
                    if input_tokens > 0 || cache_read_tokens > 0 || output_tokens > 0 {
                        turns.push(FreshTurn {
                            timestamp_ms: ms,
                            canonical_model: canonicalize_model_id(&effective_model),
                            tool_calls: 0,
                            input_tokens,
                            cache_read_tokens,
                            output_tokens,
                            thinking_tokens: 0,
                        });
                    }
                }
            }
        }

        let mut user_prompt_dates_ms: Vec<i64> =
            Vec::with_capacity(active_step_prompts.len() + unindexed_user_dates.len());
        user_prompt_dates_ms.extend(active_step_prompts.into_values());
        user_prompt_dates_ms.extend(unindexed_user_dates);

        FreshConvData::Transcript {
            earliest_ms,
            turns,
            user_prompt_dates_ms,
            used_chunks,
            chunks_dir_mtime_100ns,
        }
    } else if let Some(ref p) = conv.db_path {
        let gen_turns = read_turns(p, &mut cacheable);
        if !gen_turns.is_empty() {
            FreshConvData::DbOnly {
                gen_turns,
                step14_prompt_count: None,
            }
        } else {
            FreshConvData::Empty
        }
    } else {
        FreshConvData::Empty
    };
    (data, cacheable)
}

// ============================================================================
// Fast Lockless SQLite B-tree Reader for quiescent 0-WAL `.db` files + rusqlite fallback
// ============================================================================

pub fn read_gen_metadata_turns(db_path: &Path, allow_lockless_btree: bool) -> Vec<GenMetaTurn> {
    let quiescent = allow_lockless_btree
        && sqlite_file_stamp(&sidecar(db_path, "-wal")).is_ok_and(|s| s.size == 0)
        && sqlite_file_stamp(&sidecar(db_path, "-journal")).is_ok_and(|s| !s.exists);
    try_read_gen_metadata_turns(db_path, quiescent).unwrap_or_default()
}

// The directory scan already collected WAL and journal metadata for internal calls.
fn try_read_gen_metadata_turns(db_path: &Path, allow_lockless_btree: bool) -> Option<Vec<GenMetaTurn>> {
    if allow_lockless_btree {
        if let Some(turns) = read_gen_metadata_btree_fast(db_path) {
            return Some(turns);
        }
    }
    read_gen_metadata_rusqlite(db_path)
}

fn read_gen_metadata_btree_fast(db_path: &Path) -> Option<Vec<GenMetaTurn>> {
    let file = open_shared_read(db_path).ok()?;
    TL_SQLITE_HEAD.with(|head_cell| {
        let mut head_buf = head_cell.borrow_mut();
        if head_buf.len() < 65_536 {
            head_buf.resize(65_536, 0);
        }
        let mut head_read = read_at(&file, &mut head_buf[..65_536], 0).ok()?;
        if head_read < 100 {
            if !read_exact_at_offset(&file, &mut head_buf[head_read..100], head_read as u64) {
                return None;
            }
            head_read = 100;
        }
        if &head_buf[0..16] != b"SQLite format 3\0" {
            return None;
        }

        let raw_ps = u16::from_be_bytes([head_buf[16], head_buf[17]]) as usize;
        let page_size = if raw_ps == 1 { 65_536 } else { raw_ps };
        if !(512..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
            return None;
        }
        if head_read < page_size {
            if !read_exact_at_offset(&file, &mut head_buf[head_read..page_size], head_read as u64) {
                return None;
            }
            head_read = page_size;
        }
        let reserved = head_buf[20] as usize;
        let usable_size = page_size.checked_sub(reserved)?;
        if usable_size < 480 {
            return None;
        }
        let text_encoding =
            u32::from_be_bytes([head_buf[56], head_buf[57], head_buf[58], head_buf[59]]);
        if text_encoding != 1 {
            return None;
        }

        let head_valid = &head_buf[..head_read];
        let gen_meta_root =
            find_schema_page(&file, head_valid, 1, page_size, usable_size, b"gen_metadata", 0)?;
        let Some(root_page) = gen_meta_root else {
            return Some(Vec::new());
        };
        if root_page == 0 {
            return None;
        }

        let mut turns = Vec::with_capacity(64);
        let mut page_pool: Vec<Vec<u8>> = Vec::with_capacity(4);
        TL_SQLITE_OVFL.with(|ovfl_cell| {
            let mut ovfl_scratch = ovfl_cell.borrow_mut();
            if ovfl_scratch.len() < usable_size {
                ovfl_scratch.resize(usable_size, 0);
            }
            walk_gen_metadata_btree(
                &file,
                head_valid,
                root_page,
                page_size,
                usable_size,
                &mut page_pool,
                &mut ovfl_scratch[..usable_size],
                &mut turns,
                0,
            )
        })?;
        Some(turns)
    })
}

#[inline]
fn head_cached_page<'a>(
    head_valid: &'a [u8],
    page_no: u32,
    page_size: usize,
    usable_size: usize,
) -> Option<&'a [u8]> {
    if page_no == 0 {
        return None;
    }
    let start = ((page_no as usize) - 1).checked_mul(page_size)?;
    let end = start.checked_add(usable_size)?;
    head_valid.get(start..end)
}

fn find_schema_page(
    file: &File,
    head_valid: &[u8],
    page_no: u32,
    page_size: usize,
    usable_size: usize,
    target_table: &[u8],
    depth: usize,
) -> Option<Option<u32>> {
    if depth > 12 || page_no == 0 {
        return None;
    }
    let mut owned_buf = Vec::new();
    let page: &[u8] = if let Some(b) = head_cached_page(head_valid, page_no, page_size, usable_size) {
        b
    } else {
        owned_buf.resize(page_size, 0);
        let off = ((page_no as u64) - 1) * (page_size as u64);
        if !read_exact_at_offset(file, &mut owned_buf[..usable_size], off) {
            return None;
        }
        &owned_buf
    };

    let hdr_off = if page_no == 1 { 100 } else { 0 };
    if hdr_off + 8 > usable_size {
        return None;
    }
    let page_type = page[hdr_off];
    let cell_count = u16::from_be_bytes([page[hdr_off + 3], page[hdr_off + 4]]) as usize;

    if page_type == 0x05 {
        if hdr_off + 12 + cell_count * 2 > usable_size {
            return None;
        }
        let right_child = u32::from_be_bytes([
            page[hdr_off + 8],
            page[hdr_off + 9],
            page[hdr_off + 10],
            page[hdr_off + 11],
        ]);
        for i in 0..cell_count {
            let ptr_pos = hdr_off + 12 + i * 2;
            let c_off = u16::from_be_bytes([page[ptr_pos], page[ptr_pos + 1]]) as usize;
            if c_off + 4 > usable_size {
                return None;
            }
            let left_child = u32::from_be_bytes([
                page[c_off],
                page[c_off + 1],
                page[c_off + 2],
                page[c_off + 3],
            ]);
            if let Some(found) = find_schema_page(
                file,
                head_valid,
                left_child,
                page_size,
                usable_size,
                target_table,
                depth + 1,
            )? {
                return Some(Some(found));
            }
        }
        return find_schema_page(
            file,
            head_valid,
            right_child,
            page_size,
            usable_size,
            target_table,
            depth + 1,
        );
    }

    if page_type != 0x0d || hdr_off + 8 + cell_count * 2 > usable_size {
        return None;
    }

    let max_local = usable_size - 35;
    let min_local = ((usable_size - 12) * 32 / 255) - 23;

    for i in 0..cell_count {
        let ptr_pos = hdr_off + 8 + i * 2;
        let c_off = u16::from_be_bytes([page[ptr_pos], page[ptr_pos + 1]]) as usize;
        let (payload_len_u64, p1) = read_sqlite_varint(page, c_off)?;
        let (_rowid, rec_start) = read_sqlite_varint(page, p1)?;
        let payload_len = payload_len_u64 as usize;

        let local_len = if payload_len <= max_local {
            payload_len
        } else {
            let k = min_local + ((payload_len - min_local) % (usable_size - 4));
            if k <= max_local { k } else { min_local }
        };
        if rec_start + local_len > usable_size {
            return None;
        }
        let rec = &page[rec_start..rec_start + local_len];
        let (hdr_len_u64, mut st_pos) = read_sqlite_varint(rec, 0)?;
        let hdr_len = hdr_len_u64 as usize;
        if hdr_len > rec.len() {
            return None;
        }

        let (st0, p) = read_sqlite_varint(rec, st_pos)?;
        st_pos = p;
        let (st1, p) = read_sqlite_varint(rec, st_pos)?;
        st_pos = p;
        let (st2, p) = read_sqlite_varint(rec, st_pos)?;
        st_pos = p;
        let (st3, _) = read_sqlite_varint(rec, st_pos)?;

        let l0 = sqlite_serial_len(st0)?;
        let l1 = sqlite_serial_len(st1)?;
        let l2 = sqlite_serial_len(st2)?;
        let l3 = sqlite_serial_len(st3)?;

        let end3 = hdr_len
            .checked_add(l0)?
            .checked_add(l1)?
            .checked_add(l2)?
            .checked_add(l3)?;
        if end3 > rec.len() {
            return None;
        }

        let col0 = &rec[hdr_len..hdr_len + l0];
        let col1 = &rec[hdr_len + l0..hdr_len + l0 + l1];
        if col0 == b"table" && col1 == target_table {
            let rp_slice = &rec[hdr_len + l0 + l1 + l2..end3];
            let rp = decode_sqlite_int(st3, rp_slice)?;
            if rp <= 0 {
                return None;
            }
            return Some(Some(rp as u32));
        }
    }

    Some(None)
}

#[allow(clippy::too_many_arguments)]
fn walk_gen_metadata_btree(
    file: &File,
    head_valid: &[u8],
    page_no: u32,
    page_size: usize,
    usable_size: usize,
    page_pool: &mut Vec<Vec<u8>>,
    ovfl_scratch: &mut [u8],
    turns: &mut Vec<GenMetaTurn>,
    depth: usize,
) -> Option<()> {
    if depth > 16 || page_no == 0 {
        return None;
    }

    let mut owned_opt: Option<Vec<u8>> = None;
    let page: &[u8] = if let Some(cached) = head_cached_page(head_valid, page_no, page_size, usable_size) {
        cached
    } else {
        let mut pbuf = page_pool.pop().unwrap_or_else(|| vec![0u8; page_size]);
        if pbuf.len() != page_size {
            pbuf.resize(page_size, 0);
        }
        let off = ((page_no as u64) - 1) * (page_size as u64);
        if !read_exact_at_offset(file, &mut pbuf[..usable_size], off) {
            page_pool.push(pbuf);
            return None;
        }
        owned_opt = Some(pbuf);
        owned_opt.as_deref().unwrap()
    };

    let res = (|| -> Option<()> {
        let hdr_off = if page_no == 1 { 100 } else { 0 };
        if hdr_off + 8 > usable_size {
            return None;
        }
        let page_type = page[hdr_off];
        let cell_count = u16::from_be_bytes([page[hdr_off + 3], page[hdr_off + 4]]) as usize;

        if page_type == 0x05 {
            if hdr_off + 12 + cell_count * 2 > usable_size {
                return None;
            }
            let right_child = u32::from_be_bytes([
                page[hdr_off + 8],
                page[hdr_off + 9],
                page[hdr_off + 10],
                page[hdr_off + 11],
            ]);
            for i in 0..cell_count {
                let ptr_pos = hdr_off + 12 + i * 2;
                let c_off = u16::from_be_bytes([page[ptr_pos], page[ptr_pos + 1]]) as usize;
                if c_off + 4 > usable_size {
                    return None;
                }
                let left_child = u32::from_be_bytes([
                    page[c_off],
                    page[c_off + 1],
                    page[c_off + 2],
                    page[c_off + 3],
                ]);
                walk_gen_metadata_btree(
                    file,
                    head_valid,
                    left_child,
                    page_size,
                    usable_size,
                    page_pool,
                    ovfl_scratch,
                    turns,
                    depth + 1,
                )?;
            }
            return walk_gen_metadata_btree(
                file,
                head_valid,
                right_child,
                page_size,
                usable_size,
                page_pool,
                ovfl_scratch,
                turns,
                depth + 1,
            );
        }

        if page_type != 0x0d || hdr_off + 8 + cell_count * 2 > usable_size {
            return None;
        }

        let max_local = usable_size - 35;
        let min_local = ((usable_size - 12) * 32 / 255) - 23;

        for i in 0..cell_count {
            let ptr_pos = hdr_off + 8 + i * 2;
            let c_off = u16::from_be_bytes([page[ptr_pos], page[ptr_pos + 1]]) as usize;
            let (payload_len_u64, p1) = read_sqlite_varint(page, c_off)?;
            let (_rowid, rec_start) = read_sqlite_varint(page, p1)?;
            let payload_len = payload_len_u64 as usize;

            if payload_len <= max_local {
                if rec_start + payload_len > usable_size {
                    return None;
                }
                let rec = &page[rec_start..rec_start + payload_len];
                let (hdr_len_u64, st_pos) = read_sqlite_varint(rec, 0)?;
                let hdr_len = hdr_len_u64 as usize;
                if hdr_len > rec.len() {
                    return None;
                }
                let (st0, st_pos2) = read_sqlite_varint(rec, st_pos)?;
                let (st1, _) = read_sqlite_varint(rec, st_pos2)?;
                if st1 < 12 {
                    continue;
                }
                let l0 = sqlite_serial_len(st0)?;
                let blob_len = sqlite_serial_len(st1)?;
                let blob_off = hdr_len.checked_add(l0)?;
                if blob_len == 0 || blob_off.checked_add(blob_len)? > rec.len() {
                    continue;
                }
                if let Some(turn) = decode_gen_metadata_proto(&rec[blob_off..blob_off + blob_len])
                {
                    turns.push(turn);
                }
            } else {
                let k = min_local + ((payload_len - min_local) % (usable_size - 4));
                let local_len = if k <= max_local { k } else { min_local };
                if rec_start + local_len + 4 > usable_size {
                    return None;
                }
                let inline_rec = &page[rec_start..rec_start + local_len];
                let ovfl_ptr_pos = rec_start + local_len;
                let first_ovfl_page = u32::from_be_bytes([
                    page[ovfl_ptr_pos],
                    page[ovfl_ptr_pos + 1],
                    page[ovfl_ptr_pos + 2],
                    page[ovfl_ptr_pos + 3],
                ]);
                if first_ovfl_page == 0 {
                    return None;
                }

                let (hdr_len_u64, st_pos) = read_sqlite_varint(inline_rec, 0)?;
                let hdr_len = hdr_len_u64 as usize;
                if hdr_len > inline_rec.len() {
                    return None;
                }
                let (st0, st_pos2) = read_sqlite_varint(inline_rec, st_pos)?;
                let (st1, _) = read_sqlite_varint(inline_rec, st_pos2)?;
                if st1 < 12 {
                    continue;
                }
                let l0 = sqlite_serial_len(st0)?;
                let blob_len = sqlite_serial_len(st1)?;
                let blob_off = hdr_len.checked_add(l0)?;
                if blob_len == 0 || blob_off.checked_add(blob_len)? > payload_len {
                    continue;
                }

                let mut cursor = VirtualOverflowBlob {
                    file,
                    head_valid,
                    page_size,
                    usable_size,
                    inline_rec,
                    blob_off,
                    blob_len,
                    ovfl_pages: vec![first_ovfl_page],
                    loaded_ovfl_idx: None,
                    ovfl_buf: ovfl_scratch,
                };
                if let Some(turn) = decode_gen_metadata_proto_virtual(&mut cursor)? {
                    turns.push(turn);
                }
            }
        }
        Some(())
    })();

    if let Some(pbuf) = owned_opt {
        page_pool.push(pbuf);
    }
    res
}

struct VirtualOverflowBlob<'a> {
    file: &'a File,
    head_valid: &'a [u8],
    page_size: usize,
    usable_size: usize,
    inline_rec: &'a [u8],
    blob_off: usize,
    blob_len: usize,
    ovfl_pages: Vec<u32>,
    loaded_ovfl_idx: Option<usize>,
    ovfl_buf: &'a mut [u8],
}

impl<'a> VirtualOverflowBlob<'a> {
    fn ensure_ovfl_page(&mut self, target_idx: usize) -> Option<u32> {
        while self.ovfl_pages.len() <= target_idx {
            let prev_idx = self.ovfl_pages.len() - 1;
            let prev_page = self.ovfl_pages[prev_idx];
            if prev_page == 0 {
                return None;
            }
            let next_page = if self.loaded_ovfl_idx == Some(prev_idx) {
                u32::from_be_bytes([
                    self.ovfl_buf[0],
                    self.ovfl_buf[1],
                    self.ovfl_buf[2],
                    self.ovfl_buf[3],
                ])
            } else if let Some(cached) = head_cached_page(self.head_valid, prev_page, self.page_size, 4) {
                u32::from_be_bytes([cached[0], cached[1], cached[2], cached[3]])
            } else {
                let mut link = [0u8; 4];
                let file_off = ((prev_page as u64) - 1) * (self.page_size as u64);
                if !read_exact_at_offset(self.file, &mut link, file_off) {
                    return None;
                }
                u32::from_be_bytes(link)
            };
            if next_page == 0 {
                return None;
            }
            self.ovfl_pages.push(next_page);
        }
        Some(self.ovfl_pages[target_idx])
    }

    fn read_exact_at(&mut self, blob_pos: usize, out: &mut [u8]) -> Option<()> {
        if blob_pos.checked_add(out.len())? > self.blob_len {
            return None;
        }
        let mut rec_pos = self.blob_off + blob_pos;
        let mut dst_off = 0usize;
        let local_len = self.inline_rec.len();
        let ovfl_cap = self.usable_size - 4;

        while dst_off < out.len() {
            let need = out.len() - dst_off;
            if rec_pos < local_len {
                let avail = (local_len - rec_pos).min(need);
                out[dst_off..dst_off + avail]
                    .copy_from_slice(&self.inline_rec[rec_pos..rec_pos + avail]);
                rec_pos += avail;
                dst_off += avail;
            } else {
                let ovfl_rel = rec_pos - local_len;
                let target_idx = ovfl_rel / ovfl_cap;
                let in_page_off = 4 + (ovfl_rel % ovfl_cap);

                let page_no = self.ensure_ovfl_page(target_idx)?;
                if let Some(cached) =
                    head_cached_page(self.head_valid, page_no, self.page_size, self.usable_size)
                {
                    let avail = (self.usable_size - in_page_off).min(need);
                    out[dst_off..dst_off + avail]
                        .copy_from_slice(&cached[in_page_off..in_page_off + avail]);
                    rec_pos += avail;
                    dst_off += avail;
                } else {
                    if self.loaded_ovfl_idx != Some(target_idx) {
                        let file_off = ((page_no as u64) - 1) * (self.page_size as u64);
                        if !read_exact_at_offset(self.file, self.ovfl_buf, file_off) {
                            return None;
                        }
                        self.loaded_ovfl_idx = Some(target_idx);
                    }
                    let avail = (self.usable_size - in_page_off).min(need);
                    out[dst_off..dst_off + avail]
                        .copy_from_slice(&self.ovfl_buf[in_page_off..in_page_off + avail]);
                    rec_pos += avail;
                    dst_off += avail;
                }
            }
        }
        Some(())
    }

    fn read_proto_varint(&mut self, start_pos: usize, limit: usize) -> Option<(u64, usize)> {
        if start_pos >= limit {
            return None;
        }
        let max_bytes = (limit - start_pos).min(10);
        let mut tmp = [0u8; 10];
        self.read_exact_at(start_pos, &mut tmp[..max_bytes])?;
        let (v, used) = read_proto_varint_slice(&tmp[..max_bytes], 0)?;
        Some((v, start_pos + used))
    }
}

fn decode_gen_metadata_proto_virtual(
    cursor: &mut VirtualOverflowBlob<'_>,
) -> Option<Option<GenMetaTurn>> {
    let total_len = cursor.blob_len;
    let mut offset = 0usize;
    let mut outer1_range: Option<(usize, usize)> = None;

    while offset < total_len {
        let Some((tag, next_off)) = cursor.read_proto_varint(offset, total_len) else {
            break;
        };
        offset = next_off;
        let field_no = tag >> 3;
        let wire_type = (tag & 7) as u8;
        match wire_type {
            2 => {
                let Some((len_u64, start)) = cursor.read_proto_varint(offset, total_len) else {
                    break;
                };
                let Some(end) = start.checked_add(len_u64 as usize) else {
                    break;
                };
                if end > total_len {
                    break;
                }
                if field_no == 1 {
                    outer1_range = Some((start, end));
                }
                offset = end;
            }
            0 => {
                let Some((_, next)) = cursor.read_proto_varint(offset, total_len) else {
                    break;
                };
                offset = next;
            }
            1 => {
                if offset + 8 > total_len {
                    break;
                }
                offset += 8;
            }
            5 => {
                if offset + 4 > total_len {
                    break;
                }
                offset += 4;
            }
            _ => break,
        }
    }

    let Some((o_start, o_end)) = outer1_range else {
        return Some(None);
    };

    let mut state = InnerGenMetaAccum::default();
    let mut small_buf: Vec<u8> = Vec::with_capacity(512);
    let mut pos = o_start;

    while pos < o_end {
        let Some((tag, next_pos)) = cursor.read_proto_varint(pos, o_end) else {
            break;
        };
        pos = next_pos;
        let field_no = tag >> 3;
        let wire_type = (tag & 7) as u8;

        match wire_type {
            2 => {
                let Some((len_u64, start)) = cursor.read_proto_varint(pos, o_end) else {
                    break;
                };
                let len = len_u64 as usize;
                let Some(end) = start.checked_add(len) else {
                    break;
                };
                if end > o_end {
                    break;
                }
                if field_no == 4 || field_no == 19 || field_no == 20 {
                    small_buf.resize(len, 0);
                    cursor.read_exact_at(start, &mut small_buf)?;
                    state.consume_inner_len_field(field_no, &small_buf);
                }
                pos = end;
            }
            0 => {
                let Some((_, next)) = cursor.read_proto_varint(pos, o_end) else {
                    break;
                };
                pos = next;
            }
            1 => {
                if pos + 8 > o_end {
                    break;
                }
                pos += 8;
            }
            5 => {
                if pos + 4 > o_end {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }

    Some(state.finish())
}

#[derive(Default)]
struct InnerGenMetaAccum {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    thinking_tokens: u64,
    base_model_id: Option<String>,
    used_non_gemini_model: bool,
    has_usage_msg: bool,
}

impl InnerGenMetaAccum {
    fn consume_inner_len_field(&mut self, field_no: u64, slice: &[u8]) {
        if field_no == 4 {
            self.has_usage_msg = true;
            let mut u_pos = 0usize;
            while u_pos < slice.len() {
                let Some((u_tag, next)) = read_proto_varint_slice(slice, u_pos) else {
                    break;
                };
                u_pos = next;
                let u_field = u_tag >> 3;
                let u_wire = (u_tag & 7) as u8;
                if u_wire == 0 {
                    let Some((num, v_next)) = read_proto_varint_slice(slice, u_pos) else {
                        break;
                    };
                    u_pos = v_next;
                    match u_field {
                        2 => self.input_tokens = num,
                        3 => self.output_tokens = num,
                        5 => self.cache_read_tokens = num,
                        9 => self.thinking_tokens = num,
                        _ => {}
                    }
                } else {
                    let Some(sk) = skip_proto_wire(slice, u_pos, u_wire) else {
                        break;
                    };
                    u_pos = sk;
                }
            }
        } else if field_no == 19 {
            let s = String::from_utf8_lossy(slice);
            let trimmed = s.trim();
            self.base_model_id = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        } else if field_no == 20 {
            let mut k = std::borrow::Cow::Borrowed("");
            let mut v = std::borrow::Cow::Borrowed("");
            let mut kv_pos = 0usize;
            while kv_pos < slice.len() {
                let Some((kv_tag, next)) = read_proto_varint_slice(slice, kv_pos) else {
                    break;
                };
                kv_pos = next;
                let kv_field = kv_tag >> 3;
                let kv_wire = (kv_tag & 7) as u8;
                if kv_wire == 2 {
                    let Some((l, s_start)) = read_proto_varint_slice(slice, kv_pos) else {
                        break;
                    };
                    let Some(s_end) = s_start.checked_add(l as usize) else {
                        break;
                    };
                    if s_end > slice.len() {
                        break;
                    }
                    let text = String::from_utf8_lossy(&slice[s_start..s_end]);
                    if kv_field == 1 {
                        k = text;
                    } else if kv_field == 2 {
                        v = text;
                    }
                    kv_pos = s_end;
                } else {
                    let Some(sk) = skip_proto_wire(slice, kv_pos, kv_wire) else {
                        break;
                    };
                    kv_pos = sk;
                }
            }
            if k == "used_non_gemini_model" && v == "true" {
                self.used_non_gemini_model = true;
            }
        }
    }

    fn finish(self) -> Option<GenMetaTurn> {
        if !self.has_usage_msg && self.base_model_id.is_none() {
            return None;
        }
        Some(GenMetaTurn {
            input_tokens: self.input_tokens,
            cache_read_tokens: self.cache_read_tokens,
            output_tokens: self.output_tokens,
            thinking_tokens: self.thinking_tokens,
            base_model_id: self.base_model_id,
            used_non_gemini_model: self.used_non_gemini_model,
        })
    }
}

pub fn decode_gen_metadata_proto(buf: &[u8]) -> Option<GenMetaTurn> {
    let mut outer_msg1: Option<&[u8]> = None;
    let mut offset = 0usize;

    while offset < buf.len() {
        let Some((tag, next_off)) = read_proto_varint_slice(buf, offset) else {
            break;
        };
        offset = next_off;
        let field_no = tag >> 3;
        let wire_type = (tag & 7) as u8;
        if wire_type == 2 {
            let Some((len, start)) = read_proto_varint_slice(buf, offset) else {
                break;
            };
            let Some(end) = start.checked_add(len as usize) else {
                break;
            };
            if end > buf.len() {
                break;
            }
            if field_no == 1 {
                outer_msg1 = Some(&buf[start..end]);
            }
            offset = end;
        } else {
            let Some(sk) = skip_proto_wire(buf, offset, wire_type) else {
                break;
            };
            offset = sk;
        }
    }

    let outer = outer_msg1?;
    let mut state = InnerGenMetaAccum::default();
    let mut pos = 0usize;

    while pos < outer.len() {
        let Some((tag, next_off)) = read_proto_varint_slice(outer, pos) else {
            break;
        };
        pos = next_off;
        let field_no = tag >> 3;
        let wire_type = (tag & 7) as u8;
        if wire_type == 2 {
            let Some((len, start)) = read_proto_varint_slice(outer, pos) else {
                break;
            };
            let Some(end) = start.checked_add(len as usize) else {
                break;
            };
            if end > outer.len() {
                break;
            }
            if field_no == 4 || field_no == 19 || field_no == 20 {
                state.consume_inner_len_field(field_no, &outer[start..end]);
            }
            pos = end;
        } else {
            let Some(sk) = skip_proto_wire(outer, pos, wire_type) else {
                break;
            };
            pos = sk;
        }
    }

    state.finish()
}

#[inline]
fn read_sqlite_varint(buf: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for i in 0..9 {
        let idx = start + i;
        if idx >= buf.len() {
            return None;
        }
        let b = buf[idx];
        if i == 8 {
            v = (v << 8) | (b as u64);
            return Some((v, idx + 1));
        }
        v = (v << 7) | ((b & 0x7f) as u64);
        if (b & 0x80) == 0 {
            return Some((v, idx + 1));
        }
    }
    None
}

#[inline]
fn sqlite_serial_len(st: u64) -> Option<usize> {
    match st {
        0 | 8 | 9 => Some(0),
        1 => Some(1),
        2 => Some(2),
        3 => Some(3),
        4 => Some(4),
        5 => Some(6),
        6 | 7 => Some(8),
        10 | 11 => None,
        n if n >= 12 && n % 2 == 0 => Some(((n - 12) / 2) as usize),
        n if n >= 13 => Some(((n - 13) / 2) as usize),
        _ => None,
    }
}

#[inline]
fn decode_sqlite_int(st: u64, bytes: &[u8]) -> Option<i64> {
    match st {
        0 | 8 => Some(0),
        9 => Some(1),
        1 if bytes.len() == 1 => Some((bytes[0] as i8) as i64),
        2 if bytes.len() == 2 => Some(i16::from_be_bytes([bytes[0], bytes[1]]) as i64),
        3 if bytes.len() == 3 => {
            let sign = if (bytes[0] & 0x80) != 0 { 0xff } else { 0x00 };
            Some(i32::from_be_bytes([sign, bytes[0], bytes[1], bytes[2]]) as i64)
        }
        4 if bytes.len() == 4 => {
            Some(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64)
        }
        5 if bytes.len() == 6 => {
            let sign = if (bytes[0] & 0x80) != 0 { 0xff } else { 0x00 };
            Some(i64::from_be_bytes([
                sign, sign, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5],
            ]))
        }
        6 if bytes.len() == 8 => Some(i64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])),
        _ => None,
    }
}

#[inline]
fn read_proto_varint_slice(buf: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut res = 0u64;
    let mut shift = 0u32;
    let mut idx = start;
    while idx < buf.len() {
        let b = buf[idx];
        idx += 1;
        if shift < 64 {
            res |= ((b & 0x7f) as u64) << shift;
        }
        if (b & 0x80) == 0 {
            return Some((res, idx));
        }
        shift += 7;
        if shift > 70 {
            return None;
        }
    }
    None
}

#[inline]
fn skip_proto_wire(buf: &[u8], offset: usize, wire_type: u8) -> Option<usize> {
    match wire_type {
        0 => read_proto_varint_slice(buf, offset).map(|(_, next)| next),
        1 => offset.checked_add(8).filter(|&e| e <= buf.len()),
        2 => {
            let (len, start) = read_proto_varint_slice(buf, offset)?;
            start.checked_add(len as usize).filter(|&e| e <= buf.len())
        }
        5 => offset.checked_add(4).filter(|&e| e <= buf.len()),
        _ => None,
    }
}

// ============================================================================
// SQLite fallback. Keep WAL recovery and shared-memory files off the source tree.
// ============================================================================

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn sqlite_file_stamp(path: &Path) -> io::Result<FileStamp> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(stamp_from_meta(&m)),
        Ok(_) => Err(io::ErrorKind::InvalidInput.into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(FileStamp::default()),
        Err(err) => Err(err),
    }
}

fn copy_sqlite_snapshot(source: &Path, target: &Path) -> io::Result<()> {
    // The -shm index is specific to the live database. SQLite rebuilds it on the copy.
    let inputs = [
        (source.to_owned(), target.to_owned()),
        (sidecar(source, "-wal"), sidecar(target, "-wal")),
        (sidecar(source, "-journal"), sidecar(target, "-journal")),
    ];
    let mut stamps = [FileStamp::default(); 3];
    for ((src, _), stamp) in inputs.iter().zip(&mut stamps) {
        *stamp = sqlite_file_stamp(src)?;
    }
    if !stamps[0].exists {
        return Err(io::ErrorKind::NotFound.into());
    }
    for ((src, dst), stamp) in inputs.iter().zip(stamps) {
        if stamp.exists {
            let mut reader = open_shared_read(src)?.take(stamp.size);
            let mut writer = create_private_file(dst)?;
            if io::copy(&mut reader, &mut writer)? != stamp.size {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
    }
    for ((src, _), stamp) in inputs.iter().zip(stamps) {
        if sqlite_file_stamp(src)? != stamp {
            return Err(io::ErrorKind::WouldBlock.into());
        }
    }
    Ok(())
}

fn with_readonly_sqlite<T, F>(db_path: &Path, mut f: F) -> Option<T>
where
    F: FnMut(&Connection) -> rusqlite::Result<T>,
{
    // Even a read-only SQLite connection can create a WAL or a shared-memory index.
    let mut header = [0u8; 20];
    if !read_exact_at_offset(&open_shared_read(db_path).ok()?, &mut header, 0) {
        return None;
    }
    let flags = OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if header[18..20] == [1, 1]
        && !sqlite_file_stamp(&sidecar(db_path, "-journal")).ok()?.exists
    {
        if let Ok(conn) = Connection::open_with_flags(db_path, flags | OpenFlags::SQLITE_OPEN_READ_ONLY)
        {
            let _ = conn.busy_timeout(Duration::from_millis(250));
            if let Ok(val) = f(&conn) {
                return Some(val);
            }
        }
    }

    for _ in 0..2 {
        let temp = PrivateDir::new().ok()?;
        let target = temp.path().join("copy.db");
        match copy_sqlite_snapshot(db_path, &target) {
            Ok(()) => {}
            Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::UnexpectedEof) => {
                continue;
            }
            Err(_) => return None,
        }
        // Only the private copy may need write access for rollback-journal recovery.
        let conn =
            Connection::open_with_flags(&target, flags | OpenFlags::SQLITE_OPEN_READ_WRITE).ok()?;
        conn.pragma_update(None, "query_only", true).ok()?;
        return f(&conn).ok();
    }
    None
}

fn sqlite_has_table(conn: &Connection, table_name: &str) -> rusqlite::Result<bool> {
    let mut stmt =
        conn.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1")?;
    let mut rows = stmt.query([table_name])?;
    Ok(rows.next()?.is_some())
}

fn read_gen_metadata_rusqlite(db_path: &Path) -> Option<Vec<GenMetaTurn>> {
    with_readonly_sqlite(db_path, |conn| {
        if !sqlite_has_table(conn, "gen_metadata")? {
            return Ok(Vec::new());
        }
        // Fetch <= 8KB blobs inline; for the single >8KB turn-0 row, step over field_1/field_2 via SUBSTR
        let mut stmt = conn.prepare(
            "SELECT idx, CASE WHEN LENGTH(data) <= 8192 THEN data ELSE NULL END, LENGTH(data) FROM gen_metadata ORDER BY idx ASC",
        )?;
        let mut substr_stmt =
            conn.prepare("SELECT SUBSTR(data, ?2, ?3) FROM gen_metadata WHERE idx = ?1")?;

        let mut rows = stmt.query([])?;
        let mut turns = Vec::new();
        while let Some(row) = rows.next()? {
            let idx: i64 = row.get(0)?;
            let total_len: usize = row.get::<_, Option<i64>>(2)?.unwrap_or(0).max(0) as usize;
            if total_len == 0 {
                continue;
            }
            if total_len <= 8192 {
                if let Ok(rusqlite::types::ValueRef::Blob(bytes)) = row.get_ref(1) {
                    if let Some(parsed) = decode_gen_metadata_proto(bytes) {
                        turns.push(parsed);
                    }
                }
            } else if let Some(parsed) =
                decode_large_rusqlite_row(&mut substr_stmt, idx, total_len)
            {
                turns.push(parsed);
            } else {
                // Ultimate fallback: read full row
                if let Ok(full_bytes) = conn.query_row(
                    "SELECT data FROM gen_metadata WHERE idx = ?1",
                    [idx],
                    |r| r.get::<_, Vec<u8>>(0),
                ) {
                    if let Some(parsed) = decode_gen_metadata_proto(&full_bytes) {
                        turns.push(parsed);
                    }
                }
            }
        }
        Ok(turns)
    })
}

fn decode_large_rusqlite_row(
    substr_stmt: &mut rusqlite::Statement<'_>,
    idx: i64,
    total_len: usize,
) -> Option<GenMetaTurn> {
    let read_chunk = |stmt: &mut rusqlite::Statement<'_>, pos0: usize, len: usize| -> Option<Vec<u8>> {
        if len == 0 || pos0 >= total_len {
            return Some(Vec::new());
        }
        let clamp = len.min(total_len - pos0);
        // SQLite SUBSTR is 1-indexed!
        stmt.query_row(
            rusqlite::params![idx, (pos0 + 1) as i64, clamp as i64],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .ok()
    };

    let head = read_chunk(substr_stmt, 0, 24)?;
    let (tag, next0) = read_proto_varint_slice(&head, 0)?;
    if (tag >> 3) != 1 || (tag & 7) != 2 {
        return None;
    }
    let (outer_len_u64, o_start) = read_proto_varint_slice(&head, next0)?;
    let o_end = o_start.checked_add(outer_len_u64 as usize)?;
    if o_end != total_len {
        return None; // multiple outer fields -> let full fallback handle
    }

    let mut state = InnerGenMetaAccum::default();
    let mut pos = o_start;
    while pos < o_end {
        if o_end - pos <= 16_384 {
            // Once within the final 16 KB tail, fetch the remainder in 1 query!
            let rem = read_chunk(substr_stmt, pos, o_end - pos)?;
            let mut rpos = 0usize;
            while rpos < rem.len() {
                let Some((t, n)) = read_proto_varint_slice(&rem, rpos) else {
                    break;
                };
                rpos = n;
                let fno = t >> 3;
                let wt = (t & 7) as u8;
                if wt == 2 {
                    let Some((l, s)) = read_proto_varint_slice(&rem, rpos) else {
                        break;
                    };
                    let Some(e) = s.checked_add(l as usize) else {
                        break;
                    };
                    if e > rem.len() {
                        break;
                    }
                    if fno == 4 || fno == 19 || fno == 20 {
                        state.consume_inner_len_field(fno, &rem[s..e]);
                    }
                    rpos = e;
                } else {
                    let Some(sk) = skip_proto_wire(&rem, rpos, wt) else {
                        break;
                    };
                    rpos = sk;
                }
            }
            break;
        }

        let hdr = read_chunk(substr_stmt, pos, 24)?;
        let Some((t, n)) = read_proto_varint_slice(&hdr, 0) else {
            break;
        };
        let fno = t >> 3;
        let wt = (t & 7) as u8;
        match wt {
            2 => {
                let Some((l, s)) = read_proto_varint_slice(&hdr, n) else {
                    break;
                };
                let start = pos + s;
                let end = start.checked_add(l as usize)?;
                if end > o_end {
                    break;
                }
                if fno == 4 || fno == 19 || fno == 20 {
                    let slice = read_chunk(substr_stmt, start, l as usize)?;
                    state.consume_inner_len_field(fno, &slice);
                }
                pos = end;
            }
            0 => {
                let Some((_, s)) = read_proto_varint_slice(&hdr, n) else {
                    break;
                };
                pos += s;
            }
            1 => pos += n + 8,
            5 => pos += n + 4,
            _ => return None,
        }
    }

    state.finish()
}

fn count_sqlite_user_prompts(db_path: &Path) -> Option<u64> {
    with_readonly_sqlite(db_path, |conn| {
        if !sqlite_has_table(conn, "steps")? {
            return Ok(0);
        }
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM steps WHERE step_type = 14",
            [],
            |r| r.get(0),
        )?;
        Ok(cnt.max(0) as u64)
    })
}

fn read_summary_database(
    db_path: &Path,
) -> Option<(FxHashMap<String, SummaryInfo>, FxHashMap<String, String>)> {
    with_readonly_sqlite(db_path, |conn| {
        let mut summaries = FxHashMap::default();
        let mut parents = FxHashMap::default();
        if sqlite_has_table(conn, "conversation_summaries")? {
            let mut cols = FxHashSet::default();
            {
                let mut ti = conn.prepare("PRAGMA table_info(conversation_summaries)")?;
                let mut r = ti.query([])?;
                while let Some(row) = r.next()? {
                    if let Ok(name) = row.get::<_, String>(1) {
                        cols.insert(name);
                    }
                }
            }
            let select_cols = [
                "conversation_id",
                if cols.contains("workspace_uris") {
                    "workspace_uris"
                } else {
                    "'' AS workspace_uris"
                },
                if cols.contains("project_id") {
                    "project_id"
                } else {
                    "'' AS project_id"
                },
                if cols.contains("parent_conversation_id") {
                    "parent_conversation_id"
                } else {
                    "'' AS parent_conversation_id"
                },
                if cols.contains("nesting_depth") {
                    "nesting_depth"
                } else {
                    "0 AS nesting_depth"
                },
                if cols.contains("last_modified_time") {
                    "last_modified_time"
                } else {
                    "'' AS last_modified_time"
                },
            ];
            let sql = format!(
                "SELECT {} FROM conversation_summaries",
                select_cols.join(", ")
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let cid: String = row.get::<_, Option<String>>(0)?.unwrap_or_default();
                if cid.is_empty() {
                    continue;
                }
                let raw_ws: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
                let mut norm_ws: Vec<String> = Vec::new();
                let ws_trimmed = raw_ws.trim();
                if !ws_trimmed.is_empty() {
                    if let Ok(serde_json::Value::Array(arr)) =
                        serde_json::from_str::<serde_json::Value>(ws_trimmed)
                    {
                        for v in arr {
                            if let Some(s) = v.as_str() {
                                if !s.trim().is_empty() {
                                    if let Some(n) = normalize_workspace_uri(s) {
                                        norm_ws.push(n);
                                    }
                                }
                            }
                        }
                    } else if let Some(n) = normalize_workspace_uri(ws_trimmed) {
                        norm_ws.push(n);
                    }
                }
                let project_id = row.get::<_, Option<String>>(2)?.unwrap_or_default();
                let parent_id = row.get::<_, Option<String>>(3)?.unwrap_or_default();
                let nesting_depth = row.get::<_, Option<i64>>(4)?.unwrap_or(0);
                let last_mod = row.get::<_, Option<String>>(5)?.unwrap_or_default();
                summaries.insert(
                    cid.clone(),
                    SummaryInfo {
                        conversation_id: cid,
                        normalized_workspaces: norm_ws,
                        project_id,
                        parent_conversation_id: parent_id,
                        nesting_depth,
                        last_modified_time: last_mod,
                    },
                );
            }
        }

        if sqlite_has_table(conn, "conversation_parents")? {
            let mut stmt =
                conn.prepare("SELECT conversation_id, parent_id FROM conversation_parents")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let cid: String = row.get::<_, Option<String>>(0)?.unwrap_or_default();
                let pid: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
                if !cid.is_empty() && !pid.is_empty() {
                    parents.insert(cid, pid);
                }
            }
        }
        Ok((summaries, parents))
    })
}

// ============================================================================
// High-Speed Structural Byte-Level `transcript.jsonl` Scanner
// ============================================================================

#[derive(Debug, Clone)]
enum TranscriptRecKind {
    Other,
    UserInput {
        is_system: bool,
    },
    PlannerResponse {
        model: String,
        input_tokens: u64,
        cache_read_tokens: u64,
        output_tokens: u64,
        tool_calls: u64,
    },
    Checkpoint {
        model: String,
        input_tokens: u64,
        cache_read_tokens: u64,
        output_tokens: u64,
    },
}

#[derive(Debug, Clone)]
struct TranscriptRecord {
    step_index: Option<i64>,
    created_at_ms: Option<i64>,
    kind: TranscriptRecKind,
}

fn read_transcript_records(
    tf_path: &Path,
    size_hint: usize,
    cacheable: &mut bool,
) -> Option<(Vec<TranscriptRecord>, bool, u64)> {
    let main_records = with_shared_file_bytes(tf_path, size_hint, parse_jsonl_transcript_bytes).ok()?;
    if main_records.is_empty() {
        return Some((main_records, false, 0));
    }

    let first_step = main_records[0].step_index.unwrap_or(0);
    if first_step <= 0 {
        return Some((main_records, false, 0));
    }

    let Some(logs_dir) = tf_path.parent() else {
        return Some((main_records, false, 0));
    };
    let chunks_dir = logs_dir.join("chunks").join("transcript");
    let chunks_mtime = dir_mtime_100ns(&chunks_dir);
    if chunks_mtime == 0 {
        return Some((main_records, true, 0));
    }
    let Ok(rd) = fs::read_dir(&chunks_dir) else {
        *cacheable = false;
        return Some((main_records, true, chunks_mtime));
    };
    let mut chunk_names = Vec::new();
    for entry in rd {
        let Ok(entry) = entry else {
            *cacheable = false;
            continue;
        };
        let name = entry.file_name();
        if name.as_encoded_bytes().ends_with(b".jsonl") {
            match entry.file_type() {
                Ok(ft) if ft.is_file() => chunk_names.push(name),
                Err(_) => *cacheable = false,
                _ => {}
            }
        }
    }
    chunk_names.sort();
    if chunk_names.is_empty() {
        return Some((main_records, true, chunks_mtime));
    }

    let mut combined: Vec<u8> = Vec::new();
    for name in chunk_names {
        match read_shared_bytes(&chunks_dir.join(name)) {
            Ok(bytes) => combined.extend_from_slice(&bytes),
            Err(_) => *cacheable = false,
        }
    }
    let chunk_records = parse_jsonl_transcript_bytes(&combined);
    let mut prefix: Vec<TranscriptRecord> = chunk_records
        .into_iter()
        .filter(|r| r.step_index.map(|s| s < first_step).unwrap_or(false))
        .collect();

    if prefix.is_empty() {
        Some((main_records, true, chunks_mtime))
    } else {
        prefix.extend(main_records);
        Some((prefix, true, chunks_mtime))
    }
}

fn parse_jsonl_transcript_bytes(raw: &[u8]) -> Vec<TranscriptRecord> {
    let mut out = Vec::with_capacity(raw.len() / 1500 + 8);
    let mut pos = 0usize;
    while pos < raw.len() {
        let line_end = memchr(b'\n', &raw[pos..])
            .map(|rel| pos + rel)
            .unwrap_or(raw.len());
        let line = trim_ascii_ws(&raw[pos..line_end]);
        if !line.is_empty() {
            if let Some(rec) = parse_transcript_line_fast(line) {
                out.push(rec);
            }
        }
        pos = line_end + 1;
    }
    out
}

#[inline]
fn trim_ascii_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if b == b' ' || b == b'\t' || b == b'\r' || b == b'\n' {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if b == b' ' || b == b'\t' || b == b'\r' || b == b'\n' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

fn parse_transcript_line_fast(line: &[u8]) -> Option<TranscriptRecord> {
    if line.len() < 2 || line[0] != b'{' || line[line.len() - 1] != b'}' {
        return parse_transcript_line_fallback(line);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SeenType {
        Unknown,
        Other,
        UserInput,
        PlannerResponse,
        Checkpoint,
    }

    let mut step_index: Option<i64> = None;
    let mut seen_step = false;
    let mut seen_type = SeenType::Unknown;
    let mut is_system_source = false;
    let mut created_at_ms: Option<i64> = None;
    let mut model = String::new();
    let mut input_tokens = 0u64;
    let mut cache_read_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut tool_calls = 0u64;

    let mut p = skip_ws(line, 1);
    if p < line.len() && line[p] == b'}' {
        return Some(TranscriptRecord {
            step_index: None,
            created_at_ms: None,
            kind: TranscriptRecKind::Other,
        });
    }

    loop {
        if p >= line.len() || line[p] != b'"' {
            return parse_transcript_line_fallback(line);
        }
        let Some((key, has_esc, after_key)) = scan_json_string(line, p) else {
            return parse_transcript_line_fallback(line);
        };
        if has_esc {
            return parse_transcript_line_fallback(line);
        }
        p = skip_ws(line, after_key);
        if p >= line.len() || line[p] != b':' {
            return parse_transcript_line_fallback(line);
        }
        p = skip_ws(line, p + 1);
        if p >= line.len() {
            return parse_transcript_line_fallback(line);
        }

        match key {
            b"step_index" => {
                seen_step = true;
                match parse_json_nonneg_int_or_skip(line, p) {
                    Some((val_opt, next_p)) => {
                        step_index = val_opt;
                        p = next_p;
                    }
                    None => return parse_transcript_line_fallback(line),
                }
                if seen_type == SeenType::Other {
                    return Some(TranscriptRecord {
                        step_index,
                        created_at_ms: None,
                        kind: TranscriptRecKind::Other,
                    });
                }
            }
            b"type" => {
                if line[p] == b'"' {
                    let Some((val, esc, next_p)) = scan_json_string(line, p) else {
                        return parse_transcript_line_fallback(line);
                    };
                    if esc {
                        return parse_transcript_line_fallback(line);
                    }
                    p = next_p;
                    seen_type = match val {
                        b"USER_INPUT" => SeenType::UserInput,
                        b"PLANNER_RESPONSE" => SeenType::PlannerResponse,
                        b"CHECKPOINT" => SeenType::Checkpoint,
                        _ => SeenType::Other,
                    };
                    if seen_type == SeenType::Other && seen_step {
                        return Some(TranscriptRecord {
                            step_index,
                            created_at_ms: None,
                            kind: TranscriptRecKind::Other,
                        });
                    }
                } else {
                    p = skip_json_value(line, p)?;
                    seen_type = SeenType::Other;
                }
            }
            b"source" => {
                if line[p] == b'"' {
                    let Some((val, esc, next_p)) = scan_json_string(line, p) else {
                        return parse_transcript_line_fallback(line);
                    };
                    if esc {
                        return parse_transcript_line_fallback(line);
                    }
                    is_system_source = val == b"SYSTEM";
                    p = next_p;
                } else {
                    p = skip_json_value(line, p)?;
                }
            }
            b"created_at" => {
                if line[p] == b'"' {
                    let Some((val, esc, next_p)) = scan_json_string(line, p) else {
                        return parse_transcript_line_fallback(line);
                    };
                    if esc {
                        return parse_transcript_line_fallback(line);
                    }
                    created_at_ms = parse_iso_timestamp_ms(val);
                    p = next_p;
                } else {
                    p = skip_json_value(line, p)?;
                }
            }
            b"model" => {
                if line[p] == b'"' {
                    let Some((val, esc, next_p)) = scan_json_string(line, p) else {
                        return parse_transcript_line_fallback(line);
                    };
                    if esc {
                        return parse_transcript_line_fallback(line);
                    }
                    let trimmed = trim_ascii_ws(val);
                    if !trimmed.is_empty() {
                        model = String::from_utf8_lossy(trimmed).into_owned();
                    }
                    p = next_p;
                } else {
                    p = skip_json_value(line, p)?;
                }
            }
            b"input_tokens" => {
                let Some((v, next_p)) = parse_json_u64_clamped_or_skip(line, p) else {
                    return parse_transcript_line_fallback(line);
                };
                input_tokens = v;
                p = next_p;
            }
            b"cache_read_tokens" => {
                let Some((v, next_p)) = parse_json_u64_clamped_or_skip(line, p) else {
                    return parse_transcript_line_fallback(line);
                };
                cache_read_tokens = v;
                p = next_p;
            }
            b"output_tokens" => {
                let Some((v, next_p)) = parse_json_u64_clamped_or_skip(line, p) else {
                    return parse_transcript_line_fallback(line);
                };
                output_tokens = v;
                p = next_p;
            }
            b"tool_calls" => {
                if line[p] == b'[' {
                    let Some((cnt, next_p)) = count_json_array_elements(line, p) else {
                        return parse_transcript_line_fallback(line);
                    };
                    tool_calls = cnt;
                    p = next_p;
                } else {
                    p = skip_json_value(line, p)?;
                }
            }
            _ => {
                let Some(next_p) = skip_json_value(line, p) else {
                    return parse_transcript_line_fallback(line);
                };
                p = next_p;
            }
        }

        p = skip_ws(line, p);
        if p >= line.len() {
            return parse_transcript_line_fallback(line);
        }
        if line[p] == b',' {
            p = skip_ws(line, p + 1);
        } else if line[p] == b'}' {
            break;
        } else {
            return parse_transcript_line_fallback(line);
        }
    }

    let kind = match seen_type {
        SeenType::UserInput => TranscriptRecKind::UserInput {
            is_system: is_system_source,
        },
        SeenType::PlannerResponse => TranscriptRecKind::PlannerResponse {
            model,
            input_tokens,
            cache_read_tokens,
            output_tokens,
            tool_calls,
        },
        SeenType::Checkpoint => TranscriptRecKind::Checkpoint {
            model,
            input_tokens,
            cache_read_tokens,
            output_tokens,
        },
        SeenType::Unknown | SeenType::Other => TranscriptRecKind::Other,
    };

    Some(TranscriptRecord {
        step_index,
        created_at_ms,
        kind,
    })
}

fn parse_transcript_line_fallback(line: &[u8]) -> Option<TranscriptRecord> {
    let val: serde_json::Value = serde_json::from_slice(line).ok()?;
    let obj = val.as_object()?;

    let step_index = obj.get("step_index").and_then(|v| {
        v.as_f64().and_then(|f| {
            if f.is_finite() && f >= 0.0 {
                Some(f.floor() as i64)
            } else {
                None
            }
        })
    });
    let created_at_ms = obj
        .get("created_at")
        .and_then(|v| v.as_str())
        .and_then(|s| parse_iso_timestamp_ms(s.as_bytes()));

    let ensure_u64 = |k: &str| -> u64 {
        obj.get(k)
            .and_then(|v| v.as_f64())
            .filter(|f| f.is_finite() && *f > 0.0)
            .map(|f| f.floor() as u64)
            .unwrap_or(0)
    };

    let kind = match obj.get("type").and_then(|v| v.as_str()) {
        Some("USER_INPUT") => TranscriptRecKind::UserInput {
            is_system: obj.get("source").and_then(|v| v.as_str()) == Some("SYSTEM"),
        },
        Some("PLANNER_RESPONSE") => TranscriptRecKind::PlannerResponse {
            model: obj
                .get("model")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .unwrap_or_default(),
            input_tokens: ensure_u64("input_tokens"),
            cache_read_tokens: ensure_u64("cache_read_tokens"),
            output_tokens: ensure_u64("output_tokens"),
            tool_calls: obj
                .get("tool_calls")
                .and_then(|v| v.as_array())
                .map(|a| a.len() as u64)
                .unwrap_or(0),
        },
        Some("CHECKPOINT") => TranscriptRecKind::Checkpoint {
            model: obj
                .get("model")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .unwrap_or_default(),
            input_tokens: ensure_u64("input_tokens"),
            cache_read_tokens: ensure_u64("cache_read_tokens"),
            output_tokens: ensure_u64("output_tokens"),
        },
        _ => TranscriptRecKind::Other,
    };

    Some(TranscriptRecord {
        step_index,
        created_at_ms,
        kind,
    })
}

#[inline]
fn skip_ws(buf: &[u8], mut p: usize) -> usize {
    while p < buf.len() {
        let b = buf[p];
        if b == b' ' || b == b'\t' || b == b'\r' || b == b'\n' {
            p += 1;
        } else {
            break;
        }
    }
    p
}

#[inline]
fn scan_json_string(buf: &[u8], quote_pos: usize) -> Option<(&[u8], bool, usize)> {
    let start = quote_pos + 1;
    let mut cur = start;
    let mut has_esc = false;
    while cur < buf.len() {
        let rel = memchr2(b'"', b'\\', &buf[cur..])?;
        let hit = cur + rel;
        if buf[hit] == b'"' {
            return Some((&buf[start..hit], has_esc, hit + 1));
        }
        has_esc = true;
        if hit + 1 >= buf.len() {
            return None;
        }
        cur = hit + 2;
    }
    None
}

fn skip_json_value(buf: &[u8], p: usize) -> Option<usize> {
    if p >= buf.len() {
        return None;
    }
    match buf[p] {
        b'"' => scan_json_string(buf, p).map(|(_, _, next)| next),
        b'{' | b'[' => {
            let mut depth = 1usize;
            let mut cur = p + 1;
            while cur < buf.len() {
                match buf[cur] {
                    b'"' => {
                        let (_, _, next) = scan_json_string(buf, cur)?;
                        cur = next;
                    }
                    b'{' | b'[' => {
                        depth += 1;
                        cur += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        cur += 1;
                        if depth == 0 {
                            return Some(cur);
                        }
                    }
                    _ => cur += 1,
                }
            }
            None
        }
        _ => {
            let mut cur = p;
            while cur < buf.len() {
                match buf[cur] {
                    b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n' => break,
                    _ => cur += 1,
                }
            }
            if cur > p {
                Some(cur)
            } else {
                None
            }
        }
    }
}

fn count_json_array_elements(buf: &[u8], bracket_pos: usize) -> Option<(u64, usize)> {
    let mut p = skip_ws(buf, bracket_pos + 1);
    if p >= buf.len() {
        return None;
    }
    if buf[p] == b']' {
        return Some((0, p + 1));
    }
    let mut count = 0u64;
    loop {
        p = skip_json_value(buf, p)?;
        count += 1;
        p = skip_ws(buf, p);
        if p >= buf.len() {
            return None;
        }
        if buf[p] == b',' {
            p = skip_ws(buf, p + 1);
        } else if buf[p] == b']' {
            return Some((count, p + 1));
        } else {
            return None;
        }
    }
}

fn parse_json_nonneg_int_or_skip(buf: &[u8], p: usize) -> Option<(Option<i64>, usize)> {
    if p >= buf.len() {
        return None;
    }
    if buf[p].is_ascii_digit() {
        let mut cur = p;
        let mut acc = 0i64;
        while cur < buf.len() && buf[cur].is_ascii_digit() {
            acc = acc.checked_mul(10)?.checked_add((buf[cur] - b'0') as i64)?;
            cur += 1;
        }
        if cur < buf.len() && (buf[cur] == b'.' || buf[cur] == b'e' || buf[cur] == b'E') {
            return None;
        }
        Some((Some(acc), cur))
    } else {
        let next = skip_json_value(buf, p)?;
        Some((None, next))
    }
}

fn parse_json_u64_clamped_or_skip(buf: &[u8], p: usize) -> Option<(u64, usize)> {
    if p >= buf.len() {
        return None;
    }
    if buf[p].is_ascii_digit() {
        let mut cur = p;
        let mut acc = 0u64;
        while cur < buf.len() && buf[cur].is_ascii_digit() {
            acc = acc.checked_mul(10)?.checked_add((buf[cur] - b'0') as u64)?;
            cur += 1;
        }
        if cur < buf.len() && (buf[cur] == b'.' || buf[cur] == b'e' || buf[cur] == b'E') {
            return None;
        }
        Some((acc, cur))
    } else {
        let next = skip_json_value(buf, p)?;
        Some((0, next))
    }
}

// ============================================================================
// Project URIs, Fallback Dates, and @google/gemini-cli `tmp/` Sessions
// ============================================================================

fn load_config_project_map(projects_dir: &Path) -> FxHashMap<String, Vec<String>> {
    let mut map = FxHashMap::default();
    let Ok(rd) = read_dir(projects_dir) else {
        return map;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.ends_with(".json") {
            continue;
        }
        let Ok(raw) = read_shared_bytes(&projects_dir.join(name)) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(id) = parsed.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        if let Some(sc) = parsed.get("sidecar") {
            let truthy = match sc {
                serde_json::Value::Null => false,
                serde_json::Value::Bool(b) => *b,
                serde_json::Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
                serde_json::Value::String(s) => !s.is_empty(),
                serde_json::Value::Array(_) | serde_json::Value::Object(_) => true,
            };
            if truthy {
                continue;
            }
        }
        let mut uris = Vec::new();
        if let Some(resources) = parsed
            .get("projectResources")
            .and_then(|pr| pr.get("resources"))
            .and_then(|r| r.as_array())
        {
            for res in resources {
                let uri_opt = res.get("folderUri").and_then(|u| u.as_str()).or_else(|| {
                    res.get("gitFolder")
                        .and_then(|gf| gf.get("folderUri"))
                        .and_then(|u| u.as_str())
                });
                if let Some(uri) = uri_opt {
                    if !uri.trim().is_empty() {
                        if let Some(norm) = normalize_workspace_uri(uri) {
                            uris.push(norm);
                        }
                    }
                }
            }
        }
        if !uris.is_empty() {
            map.insert(id.to_string(), uris);
        }
    }
    map
}

pub fn normalize_workspace_uri(uri_or_path: &str) -> Option<String> {
    let trimmed = uri_or_path.trim();
    if trimmed.is_empty() || trimmed == "outside-of-project" {
        return None;
    }

    if trimmed.contains('\0') {
        return None;
    }
    if !trimmed.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) {
        return normalize_workspace_path(trimmed);
    }
    let uri = trimmed[5..].split(['?', '#']).next()?;
    let (host, path) = if let Some(rest) = uri.strip_prefix("//") {
        rest.split_at(rest.find('/')?)
    } else {
        ("", uri)
    };
    let decoded = percent_decode_utf8(path)?;
    if !decoded.starts_with('/') || decoded.contains('\0') {
        return None;
    }
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        #[cfg(unix)]
        return None;
        #[cfg(windows)]
        return normalize_workspace_path(&format!("//{host}{decoded}"));
    }
    #[cfg(windows)]
    {
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
            && (bytes.len() == 3 || bytes[3] == b'/')
        {
            return normalize_workspace_path(&decoded[1..]);
        }
    }
    normalize_workspace_path(&decoded)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn resolve_fallback_conversation_ms(
    summary: Option<&SummaryInfo>,
    db_stamp: FileStamp,
) -> Option<i64> {
    if let Some(sum) = summary {
        if !sum.last_modified_time.is_empty() {
            let normalized = sum.last_modified_time.replacen(' ', "T", 1);
            if let Some(ms) = parse_iso_timestamp_ms(normalized.as_bytes()) {
                let (ly, _, _) = utc_ms_to_local_ymd(ms);
                if ly >= 2020 {
                    return Some(ms);
                }
            }
        }
    }
    if db_stamp.exists {
        mtime_unix_ms(db_stamp.mtime_100ns)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_gemini_cli_sessions<F>(
    tmp_dir: &Path,
    year: i32,
    models: &mut ModelInterner,
    events: &mut Vec<OrderedUsageEvent>,
    event_seq: &mut u32,
    daily_activity: &mut BTreeMap<String, u64>,
    projects: &mut FxHashSet<String>,
    record_ts: &mut F,
    total_messages: &mut u64,
    total_sessions: &mut u64,
    total_tool_calls: &mut u64,
) where
    F: FnMut(Option<i64>),
{
    let Ok(hash_dirs) = read_dir(tmp_dir) else {
        return;
    };
    let mut seen_sessions = FxHashSet::default();

    for hd_entry in hash_dirs.flatten() {
        if !hd_entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let Ok(hd_name) = hd_entry.file_name().into_string() else {
            continue;
        };
        let chats_dir = tmp_dir.join(&hd_name).join("chats");
        let Ok(chat_files) = read_dir(&chats_dir) else {
            continue;
        };

        for cf_entry in chat_files.flatten() {
            if !cf_entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let Ok(cf_name) = cf_entry.file_name().into_string() else {
                continue;
            };
            if !cf_name.ends_with(".json") {
                continue;
            }
            let Ok(raw) = read_shared_bytes(&chats_dir.join(&cf_name)) else {
                continue;
            };
            let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&raw) else {
                continue;
            };

            let session_id = parsed
                .get("sessionId")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("{}/{}", hd_name, cf_name));
            if !seen_sessions.insert(session_id) {
                continue;
            }

            if let Some(st) = parsed.get("startTime").and_then(|v| v.as_str()) {
                record_ts(parse_iso_timestamp_ms(st.as_bytes()));
            }

            let mut has_year_act = false;
            if let Some(msgs) = parsed.get("messages").and_then(|v| v.as_array()) {
                for msg in msgs {
                    let valid_ms = msg
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .and_then(|s| parse_iso_timestamp_ms(s.as_bytes()));
                    record_ts(valid_ms);
                    let Some(ms) = valid_ms else { continue };
                    let (my, mm, md) = utc_ms_to_local_ymd(ms);
                    if my != year {
                        continue;
                    }

                    match msg.get("type").and_then(|v| v.as_str()) {
                        Some("user") => {
                            has_year_act = true;
                            *total_messages += 1;
                            let key = format_date_key(my, mm, md);
                            *daily_activity.entry(key).or_insert(0) += 1;
                        }
                        Some("gemini") => {
                            let model = msg
                                .get("model")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .unwrap_or("gemini-2.5-pro");
                            if !is_supported_model(model) {
                                continue;
                            }
                            has_year_act = true;
                            let tcs = msg
                                .get("toolCalls")
                                .and_then(|v| v.as_array())
                                .map(|a| a.len() as u64)
                                .unwrap_or(0);
                            *total_tool_calls += tcs;

                            let tok_u64 = |field: &str| -> u64 {
                                msg.get("tokens")
                                    .and_then(|t| t.get(field))
                                    .and_then(|v| v.as_f64())
                                    .filter(|f| f.is_finite() && *f > 0.0)
                                    .map(|f| f.floor() as u64)
                                    .unwrap_or(0)
                            };
                            let raw_prompt = tok_u64("input");
                            let cached = tok_u64("cached").min(raw_prompt);
                            let uncached_input = raw_prompt.saturating_sub(cached);
                            let thoughts = tok_u64("thoughts");
                            let candidate_out = tok_u64("output");
                            let output_tokens = candidate_out + thoughts;

                            if uncached_input > 0 || cached > 0 || output_tokens > 0 || tcs > 0 {
                                let mid = models.intern(&canonicalize_model_id(model));
                                events.push(OrderedUsageEvent {
                                    timestamp_ms: ms,
                                    seq: *event_seq,
                                    model_id: mid,
                                    input_tokens: uncached_input,
                                    cache_read_tokens: cached,
                                    output_tokens,
                                    thinking_tokens: thoughts,
                                });
                                *event_seq = event_seq.wrapping_add(1);
                            }
                        }
                        _ => {}
                    }
                }
            }

            if has_year_act {
                *total_sessions += 1;
                let ph = parsed
                    .get("projectHash")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&hd_name);
                projects.insert(format!("gemini-cli:{}", ph));
            }
        }
    }
}

// ============================================================================
// Models, Pricing, and Stats Aggregation (`models.ts`, `pricing.ts`, `stats.ts`)
// ============================================================================

fn strip_provider_prefix(raw: &str) -> String {
    let clean = raw.trim().to_ascii_lowercase();
    for prefix in PROVIDER_PREFIXES {
        if let Some(rest) = clean.strip_prefix(prefix) {
            return rest.to_string();
        }
    }
    clean
}

pub fn is_supported_model(model_id: &str) -> bool {
    !model_id.is_empty() && !strip_provider_prefix(model_id).is_empty()
}

pub fn canonicalize_model_id(model_id: &str) -> String {
    let mut id = strip_provider_prefix(model_id);

    if id.ends_with(']') {
        if let Some(open_idx) = id.rfind('[') {
            if !id[open_idx + 1..id.len() - 1].contains(']') {
                id.truncate(open_idx);
            }
        }
    }

    if has_trailing_pattern(
        &id,
        &[b'-', b'd', b'd', b'd', b'd', b'-', b'd', b'd', b'-', b'd', b'd'],
    ) {
        id.truncate(id.len() - 11);
    }
    if has_trailing_pattern(&id, &[b'-', b'd', b'd', b'd', b'd', b'd', b'd', b'd', b'd']) {
        id.truncate(id.len() - 9);
    }
    if has_trailing_pattern(&id, &[b'-', b'd', b'd', b'-', b'd', b'd', b'd', b'd']) {
        id.truncate(id.len() - 8);
    }
    if has_trailing_pattern(&id, &[b'-', b'd', b'd', b'd']) {
        id.truncate(id.len() - 4);
    }

    let mut changed = true;
    while changed {
        changed = false;
        for suffix in STRIP_SUFFIXES {
            if id.len() > suffix.len() && id.ends_with(suffix) {
                id.truncate(id.len() - suffix.len());
                changed = true;
            }
        }
    }

    id
}

#[inline]
fn has_trailing_pattern(s: &str, pat: &[u8]) -> bool {
    let b = s.as_bytes();
    if b.len() < pat.len() {
        return false;
    }
    let tail = &b[b.len() - pat.len()..];
    for (&ch, &p) in tail.iter().zip(pat.iter()) {
        if p == b'd' {
            if !ch.is_ascii_digit() {
                return false;
            }
        } else if ch != p {
            return false;
        }
    }
    true
}

pub fn get_model_display_name(model_id: &str) -> String {
    let canonical = canonicalize_model_id(model_id);
    if let Some(named) = lookup_display_name(&canonical) {
        return named.to_string();
    }

    let normalized = canonical.replace("flash-lite", "Flash-Lite");
    let mut words: Vec<String> = Vec::new();
    for token in normalized.split(['-', '_']) {
        if token.is_empty() {
            continue;
        }
        if (token.len() == 1 || token.len() == 2) && token.bytes().all(|b| b.is_ascii_digit()) {
            if let Some(prev) = words.last_mut() {
                if is_numeric_dotted(prev) {
                    prev.push('.');
                    prev.push_str(token);
                    continue;
                }
            }
        }
        if token == "Flash-Lite" || token.as_bytes()[0].is_ascii_digit() {
            words.push(token.to_string());
        } else if token.eq_ignore_ascii_case("tts") {
            words.push("TTS".to_string());
        } else if token.eq_ignore_ascii_case("gpt") {
            words.push("GPT".to_string());
        } else {
            let mut chars = token.chars();
            if let Some(first) = chars.next() {
                let mut w = first.to_uppercase().collect::<String>();
                w.push_str(chars.as_str());
                words.push(w);
            }
        }
    }
    words.join(" ").replace("Flash Lite", "Flash-Lite")
}

fn is_numeric_dotted(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    s.split('.')
        .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
}

fn lookup_display_name(canonical: &str) -> Option<&'static str> {
    match canonical {
        "gemini-4-carbon" => Some("Gemini 4 Carbon"),
        "gemini-4-neon" => Some("Gemini 4 Neon"),
        "gemini-4-argon" => Some("Gemini 4 Argon"),
        "gemini-4-hydrogen" => Some("Gemini 4 Hydrogen"),
        "gemini-3.8-flash" => Some("Gemini 3.8 Flash"),
        "gemini-3.8-flash-tts" => Some("Gemini 3.8 Flash TTS"),
        "gemini-3.8-flash-lite-tts" => Some("Gemini 3.8 Flash-Lite TTS"),
        "gemini-3.8-live" => Some("Gemini 3.8 Live"),
        "gemini-3.7-flash" => Some("Gemini 3.7 Flash"),
        "gemini-3.6-flash" => Some("Gemini 3.6 Flash"),
        "gemini-3.5-flash-lite" => Some("Gemini 3.5 Flash-Lite"),
        "gemini-3.5-transcribe" => Some("Gemini 3.5 Transcribe"),
        "gemini-3.5-transcribe-live" => Some("Gemini 3.5 Transcribe Live"),
        "gemini-3.5-live-translate" => Some("Gemini 3.5 Live Translate"),
        "gemini-3.1-pro" => Some("Gemini 3.1 Pro"),
        "gemini-3.1-flash-lite" => Some("Gemini 3.1 Flash-Lite"),
        "gemini-3.1-flash-live" => Some("Gemini 3.1 Flash Live"),
        "gemini-3.1-flash-image" => Some("Gemini 3.1 Flash Image"),
        "gemini-3.1-flash-lite-image" => Some("Gemini 3.1 Flash-Lite Image"),
        "gemini-3.1-flash-tts" => Some("Gemini 3.1 Flash TTS"),
        "gemini-3-pro" => Some("Gemini 3 Pro"),
        "gemini-3-flash" => Some("Gemini 3 Flash"),
        "gemini-3-pro-image" => Some("Gemini 3 Pro Image"),
        "gemini-nano-banana-2.1" => Some("Gemini Nano Banana 2.1"),
        "gemini-omni-1.2-flash" => Some("Gemini Omni 1.2 Flash"),
        "gemini-omni-1.1-flash" => Some("Gemini Omni 1.1 Flash"),
        "gemini-2.5-pro" => Some("Gemini 2.5 Pro"),
        "gemini-2.5-flash" => Some("Gemini 2.5 Flash"),
        "gemini-2.5-flash-lite" => Some("Gemini 2.5 Flash-Lite"),
        "gemini-2.5-flash-image" => Some("Gemini 2.5 Flash Image"),
        "gemini-2.5-flash-native-audio" => Some("Gemini 2.5 Flash Live"),
        "gemini-2.5-flash-tts" => Some("Gemini 2.5 Flash TTS"),
        "gemini-2.5-pro-tts" => Some("Gemini 2.5 Pro TTS"),
        "gemini-2.0-flash" => Some("Gemini 2.0 Flash"),
        "gemini-2.0-flash-lite" => Some("Gemini 2.0 Flash-Lite"),
        "gemini-1.5-pro" => Some("Gemini 1.5 Pro"),
        "gemini-1.5-flash" => Some("Gemini 1.5 Flash"),
        "genie-4" => Some("Genie 4"),
        "claude-opus-5-5" => Some("Claude Opus 5.5"),
        "claude-opus-5" => Some("Claude Opus 5"),
        "claude-opus-4-8" => Some("Claude Opus 4.8"),
        "claude-opus-4-7" => Some("Claude Opus 4.7"),
        "claude-opus-4-6" => Some("Claude Opus 4.6"),
        "claude-sonnet-5-5" => Some("Claude Sonnet 5.5"),
        "claude-sonnet-5" => Some("Claude Sonnet 5"),
        "claude-sonnet-4-6" => Some("Claude Sonnet 4.6"),
        "claude-sonnet-4-5" => Some("Claude Sonnet 4.5"),
        "claude-haiku-5-5" => Some("Claude Haiku 5.5"),
        "claude-haiku-4-5" => Some("Claude Haiku 4.5"),
        "claude-fable-5-2" => Some("Claude Fable 5.2"),
        "claude-fable-5-1" => Some("Claude Fable 5.1"),
        "claude-fable-5" => Some("Claude Fable 5"),
        "claude-mythos-5-2" => Some("Claude Mythos 5.2"),
        "claude-mythos-5-1" => Some("Claude Mythos 5.1"),
        "claude-mythos-5" => Some("Claude Mythos 5"),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub struct PricingRate {
    pub input_per_m: f64,
    pub cached_per_m: f64,
    pub output_per_m: f64,
}

pub fn resolve_model_pricing(
    canonical_model: &str,
    event_ms: i64,
    total_prompt_tokens: u64,
) -> Option<PricingRate> {
    let dec_2026_utc_ms = ymd_to_day_number(2026, 12, 1) * 86_400_000;
    let jan_2027_utc_ms = ymd_to_day_number(2027, 1, 1) * 86_400_000;

    match canonical_model {
        "gemini-4-carbon" | "gemini-4-argon" => {
            if event_ms >= dec_2026_utc_ms {
                Some(PricingRate {
                    input_per_m: 4.0,
                    cached_per_m: 0.2,
                    output_per_m: 20.0,
                })
            } else {
                Some(PricingRate {
                    input_per_m: 2.0,
                    cached_per_m: 0.1,
                    output_per_m: 10.0,
                })
            }
        }
        "gemini-4-neon" => Some(PricingRate {
            input_per_m: 3.0,
            cached_per_m: 0.15,
            output_per_m: 15.0,
        }),
        "gemini-4-hydrogen" => Some(PricingRate {
            input_per_m: 1.5,
            cached_per_m: 0.075,
            output_per_m: 7.5,
        }),
        "gemini-3.8-flash" | "gemini-3.7-flash" | "gemini-3.6-flash" => {
            if event_ms >= jan_2027_utc_ms {
                Some(PricingRate {
                    input_per_m: 1.5,
                    cached_per_m: 0.15,
                    output_per_m: 7.5,
                })
            } else {
                Some(PricingRate {
                    input_per_m: 0.75,
                    cached_per_m: 0.075,
                    output_per_m: 3.75,
                })
            }
        }
        "gemini-3.5-flash-lite" => Some(PricingRate {
            input_per_m: 0.3,
            cached_per_m: 0.03,
            output_per_m: 2.5,
        }),
        "gemini-3.1-flash-lite" | "gemini-3.1-flash-lite-image" => Some(PricingRate {
            input_per_m: 0.25,
            cached_per_m: 0.025,
            output_per_m: 1.5,
        }),
        "gemini-3.1-pro" | "gemini-3-pro" => {
            if total_prompt_tokens > 200_000 {
                Some(PricingRate {
                    input_per_m: 4.0,
                    cached_per_m: 0.4,
                    output_per_m: 18.0,
                })
            } else {
                Some(PricingRate {
                    input_per_m: 2.0,
                    cached_per_m: 0.2,
                    output_per_m: 12.0,
                })
            }
        }
        "gemini-3-flash" | "gemini-3.1-flash-image" => Some(PricingRate {
            input_per_m: 0.5,
            cached_per_m: 0.05,
            output_per_m: 3.0,
        }),
        "gemini-nano-banana-2.1" => Some(PricingRate {
            input_per_m: 1.5,
            cached_per_m: 0.15,
            output_per_m: 7.5,
        }),
        "gemini-3-pro-image" => Some(PricingRate {
            input_per_m: 2.0,
            cached_per_m: 0.2,
            output_per_m: 12.0,
        }),
        "gemini-omni-1.2-flash" | "gemini-omni-1.1-flash" => Some(PricingRate {
            input_per_m: 1.5,
            cached_per_m: 0.15,
            output_per_m: 9.0,
        }),
        "gemini-2.5-pro" => {
            if total_prompt_tokens > 200_000 {
                Some(PricingRate {
                    input_per_m: 2.5,
                    cached_per_m: 0.25,
                    output_per_m: 15.0,
                })
            } else {
                Some(PricingRate {
                    input_per_m: 1.25,
                    cached_per_m: 0.125,
                    output_per_m: 10.0,
                })
            }
        }
        "gemini-2.5-flash" => Some(PricingRate {
            input_per_m: 0.3,
            cached_per_m: 0.03,
            output_per_m: 2.5,
        }),
        "gemini-2.5-flash-lite" => Some(PricingRate {
            input_per_m: 0.1,
            cached_per_m: 0.01,
            output_per_m: 0.4,
        }),
        "gemini-2.0-flash" => Some(PricingRate {
            input_per_m: 0.1,
            cached_per_m: 0.025,
            output_per_m: 0.4,
        }),
        "gemini-2.0-flash-lite" => Some(PricingRate {
            input_per_m: 0.075,
            cached_per_m: 0.01875,
            output_per_m: 0.3,
        }),
        "claude-opus-5-5" => Some(PricingRate {
            input_per_m: 4.0,
            cached_per_m: 0.2,
            output_per_m: 20.0,
        }),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" => {
            Some(PricingRate {
                input_per_m: 5.0,
                cached_per_m: 0.5,
                output_per_m: 25.0,
            })
        }
        "claude-sonnet-5-5" => Some(PricingRate {
            input_per_m: 2.0,
            cached_per_m: 0.1,
            output_per_m: 10.0,
        }),
        "claude-sonnet-5" => Some(PricingRate {
            input_per_m: 2.0,
            cached_per_m: 0.2,
            output_per_m: 10.0,
        }),
        "claude-sonnet-4-6" | "claude-sonnet-4-5" => Some(PricingRate {
            input_per_m: 3.0,
            cached_per_m: 0.3,
            output_per_m: 15.0,
        }),
        "claude-haiku-5-5" => {
            if total_prompt_tokens > 100_000 {
                Some(PricingRate {
                    input_per_m: 0.5,
                    cached_per_m: 0.05,
                    output_per_m: 2.5,
                })
            } else {
                Some(PricingRate {
                    input_per_m: 0.1,
                    cached_per_m: 0.01,
                    output_per_m: 0.5,
                })
            }
        }
        "claude-haiku-4-5" => Some(PricingRate {
            input_per_m: 1.0,
            cached_per_m: 0.1,
            output_per_m: 5.0,
        }),
        "claude-fable-5-2" | "claude-mythos-5-2" => Some(PricingRate {
            input_per_m: 8.0,
            cached_per_m: 0.2,
            output_per_m: 40.0,
        }),
        "claude-fable-5-1" | "claude-mythos-5-1" => Some(PricingRate {
            input_per_m: 10.0,
            cached_per_m: 0.25,
            output_per_m: 50.0,
        }),
        "claude-fable-5" | "claude-mythos-5" => Some(PricingRate {
            input_per_m: 10.0,
            cached_per_m: 1.0,
            output_per_m: 50.0,
        }),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_stats_from_events(
    year: i32,
    now_ms: i64,
    now_local_ymd: (i32, u32, u32),
    models: &ModelInterner,
    events: &[OrderedUsageEvent],
    daily_activity: BTreeMap<String, u64>,
    total_messages: u64,
    total_sessions: u64,
    total_tool_calls: u64,
    total_projects: u64,
    earliest_session_ms: Option<i64>,
) -> UnifiedCardStats {
    let mut weekday_counts = [0u64; 7];
    for (date_key, &cnt) in &daily_activity {
        if let Some((y, m, d)) = crate::dates::parse_date_key(date_key) {
            let dow = crate::dates::weekday_sun0(y, m, d);
            weekday_counts[dow] += cnt;
        }
    }

    let n_models = models.names.len();
    let mut model_totals: Vec<u64> = vec![0; n_models];
    let mut model_first_seen: Vec<Option<usize>> = vec![None; n_models];
    let mut seen_counter = 0usize;

    let mut total_input_tokens = 0u64;
    let mut total_cache_read_tokens = 0u64;
    let mut total_output_tokens = 0u64;
    let mut total_thinking_tokens = 0u64;
    let mut total_cost = 0.0f64;

    const MILLION: f64 = 1_000_000.0;

    for ev in events {
        let ev_total = ev.input_tokens + ev.cache_read_tokens + ev.output_tokens;
        total_input_tokens += ev.input_tokens;
        total_cache_read_tokens += ev.cache_read_tokens;
        total_output_tokens += ev.output_tokens;
        total_thinking_tokens += ev.thinking_tokens;

        let mid = ev.model_id as usize;
        if ev_total > 0 && mid < n_models {
            if model_first_seen[mid].is_none() {
                model_first_seen[mid] = Some(seen_counter);
                seen_counter += 1;
            }
            model_totals[mid] += ev_total;
        }

        let prompt_total = ev.input_tokens + ev.cache_read_tokens;
        let cname = models.get_str(ev.model_id);
        if let Some(rate) = resolve_model_pricing(cname, ev.timestamp_ms, prompt_total) {
            let in_c = (ev.input_tokens as f64 / MILLION) * rate.input_per_m;
            let ca_c = (ev.cache_read_tokens as f64 / MILLION) * rate.cached_per_m;
            let ou_c = (ev.output_tokens as f64 / MILLION) * rate.output_per_m;
            let c = in_c + ca_c + ou_c;
            if c.is_finite() {
                total_cost += c;
            }
        }
    }

    let total_tokens = total_input_tokens + total_cache_read_tokens + total_output_tokens;
    let total_prompt_tokens = total_input_tokens + total_cache_read_tokens;
    let cache_hit_rate = if total_prompt_tokens > 0 {
        (total_cache_read_tokens as f64 / total_prompt_tokens as f64) * 100.0
    } else {
        0.0
    };

    let mut model_stats: Vec<(usize, ModelStat)> = Vec::with_capacity(n_models);
    for mid in 0..n_models {
        let cnt = model_totals[mid];
        if cnt == 0 {
            continue;
        }
        let order_idx = model_first_seen[mid].unwrap_or(usize::MAX);
        let cid = &models.names[mid];
        model_stats.push((
            order_idx,
            ModelStat {
                name: get_model_display_name(cid),
                id: cid.clone(),
                provider_id: None,
                count: cnt,
                percentage: if total_tokens > 0 {
                    (cnt as f64 / total_tokens as f64) * 100.0
                } else {
                    0.0
                },
            },
        ));
    }
    model_stats.sort_by(|a, b| b.1.count.cmp(&a.1.count).then_with(|| a.0.cmp(&b.0)));
    let top_models: Vec<ModelStat> = model_stats.into_iter().take(3).map(|(_, m)| m).collect();

    let (max_streak, current_streak, max_streak_days) =
        calculate_streaks(&daily_activity, year, now_local_ymd, true);

    let mut max_date = "";
    let mut max_count = 0u64;
    for (date, &cnt) in &daily_activity {
        if cnt > max_count || (cnt == max_count && cnt > 0 && date.as_str() > max_date) {
            max_count = cnt;
            max_date = date.as_str();
        }
    }
    let most_active_day = make_most_active_day(max_date, max_count);
    let weekday_activity = build_weekday_activity(weekday_counts);

    let first_session_ms = earliest_session_ms.unwrap_or(now_ms);
    let first_ymd = utc_ms_to_local_ymd(first_session_ms);
    let first_session_formatted = format_date_long(first_ymd.0, first_ymd.1, first_ymd.2);
    let days_since_first_session =
        (ymd_to_day_number(now_local_ymd.0, now_local_ymd.1, now_local_ymd.2)
            - ymd_to_day_number(first_ymd.0, first_ymd.1, first_ymd.2))
        .max(0);

    let mut insights: Vec<InsightRow> = Vec::with_capacity(5);
    if total_input_tokens > 0 {
        insights.push(InsightRow {
            label: "Input".to_string(),
            value: format!("{} tok", format_number_full(total_input_tokens)),
        });
    }
    if total_cache_read_tokens > 0 {
        insights.push(InsightRow {
            label: "Cache Read".to_string(),
            value: format!("{} tok", format_number_full(total_cache_read_tokens)),
        });
    }
    if cache_hit_rate > 0.0 {
        insights.push(InsightRow {
            label: "Cache Hit".to_string(),
            value: format!("{:.1}%", cache_hit_rate),
        });
    }
    if total_output_tokens > 0 {
        insights.push(InsightRow {
            label: "Output".to_string(),
            value: format!("{} tok", format_number_full(total_output_tokens)),
        });
    }
    if total_thinking_tokens > 0 {
        insights.push(InsightRow {
            label: "Thinking".to_string(),
            value: format!("{} tok", format_number_full(total_thinking_tokens)),
        });
    }
    if insights.len() < 5 && total_tool_calls > 0 {
        insights.push(InsightRow {
            label: "Tool Calls".to_string(),
            value: format_number_full(total_tool_calls),
        });
    }

    UnifiedCardStats {
        kind: CardKind::Antigravity,
        year,
        first_session_ms,
        first_session_formatted,
        days_since_first_session,
        total_sessions,
        total_messages,
        total_projects,
        total_input_tokens,
        total_output_tokens,
        total_tokens,
        total_cache_read_tokens,
        total_cache_write_tokens: 0,
        total_reasoning_tokens: total_thinking_tokens,
        total_tool_calls,
        total_web_search_requests: 0,
        peak_context_window: 0,
        cache_hit_rate,
        total_cost,
        has_usage_cost: total_cost > 0.0,
        top_models,
        top_providers: Vec::new(),
        max_streak,
        current_streak,
        max_streak_days,
        daily_activity,
        most_active_day,
        weekday_activity,
        insights,
    }
}

// ============================================================================
// Fast Zero-String-Clone Binary Cache (`%LOCALAPPDATA%\wrapped\cache\antigravity-v1.bin`)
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
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn u32(&mut self, v: u32) {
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
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
    }
    #[inline]
    fn stamp(&mut self, st: FileStamp) {
        self.u8(u8::from(st.exists));
        self.u64(st.size);
        self.u64(st.mtime_100ns);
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
        let v = *self.buf.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }
    #[inline]
    fn u16(&mut self) -> Option<u16> {
        let end = self.pos.checked_add(2)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(u16::from_le_bytes([s[0], s[1]]))
    }
    #[inline]
    fn u32(&mut self) -> Option<u32> {
        let end = self.pos.checked_add(4)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    #[inline]
    fn u64(&mut self) -> Option<u64> {
        let end = self.pos.checked_add(8)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
    #[inline]
    fn i64(&mut self) -> Option<i64> {
        Some(self.u64()? as i64)
    }
    #[inline]
    fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        std::str::from_utf8(s).ok().map(String::from)
    }
    #[inline]
    fn stamp(&mut self) -> Option<FileStamp> {
        let exists = self.u8()? != 0;
        let size = self.u64()?;
        let mtime_100ns = self.u64()?;
        Some(FileStamp {
            exists,
            size,
            mtime_100ns,
        })
    }
}

fn load_cache_file(path: &Path, key: &str) -> Option<AntigravityCacheFile> {
    let raw = read_shared_bytes(path).ok()?;
    if raw.len() < 8 || &raw[..8] != CACHE_MAGIC {
        return None;
    }
    let mut r = BinReader::new(&raw[8..]);
    if r.str()? != key {
        return None;
    }

    let m_len = r.u32()? as usize;
    let mut models = ModelInterner {
        to_id: FxHashMap::with_capacity_and_hasher(m_len, Default::default()),
        names: Vec::with_capacity(m_len),
    };
    for idx in 0..m_len {
        let name = r.str()?;
        models.to_id.insert(name.clone(), idx as u16);
        models.names.push(name);
    }

    let sum_count = r.u32()? as usize;
    let mut summary_dbs = FxHashMap::with_capacity_and_hasher(sum_count, Default::default());
    for _ in 0..sum_count {
        let key = r.str()?;
        let db_stamp = r.stamp()?;
        let wal_stamp = r.stamp()?;
        let s_len = r.u32()? as usize;
        let mut summaries = Vec::with_capacity(s_len);
        for _ in 0..s_len {
            let conversation_id = r.str()?;
            let u_len = r.u32()? as usize;
            let mut normalized_workspaces = Vec::with_capacity(u_len);
            for _ in 0..u_len {
                normalized_workspaces.push(r.str()?);
            }
            let project_id = r.str()?;
            let parent_conversation_id = r.str()?;
            let nesting_depth = r.i64()?;
            let last_modified_time = r.str()?;
            summaries.push(SummaryInfo {
                conversation_id,
                normalized_workspaces,
                project_id,
                parent_conversation_id,
                nesting_depth,
                last_modified_time,
            });
        }
        let p_len = r.u32()? as usize;
        let mut parents = Vec::with_capacity(p_len);
        for _ in 0..p_len {
            parents.push((r.str()?, r.str()?));
        }
        summary_dbs.insert(
            key,
            CachedSummaryDb {
                db_stamp,
                wal_stamp,
                summaries,
                parents,
            },
        );
    }

    let conv_count = r.u32()? as usize;
    let mut conversations = FxHashMap::with_capacity_and_hasher(conv_count, Default::default());
    for _ in 0..conv_count {
        let cid = r.str()?;
        let sources = ConvSources {
            transcript: r.u8()?,
            db: r.u8()?,
        };
        let tf_stamp = r.stamp()?;
        let db_stamp = r.stamp()?;
        let wal_stamp = r.stamp()?;
        let tag = r.u8()?;
        let data = match tag {
            0 => CachedConvData::Empty,
            1 => {
                let earliest_ms = if r.u8()? != 0 { Some(r.i64()?) } else { None };
                let used_chunks = r.u8()? != 0;
                let chunks_dir_mtime_100ns = r.u64()?;
                let t_len = r.u32()? as usize;
                let mut turns = Vec::with_capacity(t_len);
                for _ in 0..t_len {
                    let timestamp_ms = r.i64()?;
                    let model_id = r.u16()?;
                    if (model_id as usize) >= models.names.len() {
                        return None;
                    }
                    let tool_calls = r.u32()?;
                    let input_tokens = r.u64()?;
                    let cache_read_tokens = r.u64()?;
                    let output_tokens = r.u64()?;
                    let thinking_tokens = r.u64()?;
                    turns.push(CompactTurn {
                        timestamp_ms,
                        model_id,
                        tool_calls,
                        input_tokens,
                        cache_read_tokens,
                        output_tokens,
                        thinking_tokens,
                    });
                }
                let u_len = r.u32()? as usize;
                let mut user_prompt_dates_ms = Vec::with_capacity(u_len);
                for _ in 0..u_len {
                    user_prompt_dates_ms.push(r.i64()?);
                }
                CachedConvData::Transcript {
                    earliest_ms,
                    turns,
                    user_prompt_dates_ms,
                    used_chunks,
                    chunks_dir_mtime_100ns,
                }
            }
            2 => {
                let step14_prompt_count = if r.u8()? != 0 { Some(r.u64()?) } else { None };
                let g_len = r.u32()? as usize;
                let mut gen_turns = Vec::with_capacity(g_len);
                for _ in 0..g_len {
                    let input_tokens = r.u64()?;
                    let cache_read_tokens = r.u64()?;
                    let output_tokens = r.u64()?;
                    let thinking_tokens = r.u64()?;
                    let has_bm = r.u8()? != 0;
                    let base_model_id = if has_bm { Some(r.str()?) } else { None };
                    let used_non_gemini_model = r.u8()? != 0;
                    gen_turns.push(GenMetaTurn {
                        input_tokens,
                        cache_read_tokens,
                        output_tokens,
                        thinking_tokens,
                        base_model_id,
                        used_non_gemini_model,
                    });
                }
                CachedConvData::DbOnly {
                    gen_turns,
                    step14_prompt_count,
                }
            }
            _ => return None,
        };
        conversations.insert(
            cid,
            CachedConvEntry {
                sources,
                tf_stamp,
                db_stamp,
                wal_stamp,
                data,
            },
        );
    }

    Some(AntigravityCacheFile {
        models,
        summary_dbs,
        conversations,
    })
}

fn save_cache_file(path: &Path, key: &str, cache: &AntigravityCacheFile) -> std::io::Result<()> {
    let mut w = BinWriter::with_capacity(1_572_864);
    w.buf.extend_from_slice(CACHE_MAGIC);
    w.str(key);

    w.u32(cache.models.names.len() as u32);
    for name in &cache.models.names {
        w.str(name);
    }

    w.u32(cache.summary_dbs.len() as u32);
    for (key, sdb) in &cache.summary_dbs {
        w.str(key);
        w.stamp(sdb.db_stamp);
        w.stamp(sdb.wal_stamp);
        w.u32(sdb.summaries.len() as u32);
        for s in &sdb.summaries {
            w.str(&s.conversation_id);
            w.u32(s.normalized_workspaces.len() as u32);
            for u in &s.normalized_workspaces {
                w.str(u);
            }
            w.str(&s.project_id);
            w.str(&s.parent_conversation_id);
            w.i64(s.nesting_depth);
            w.str(&s.last_modified_time);
        }
        w.u32(sdb.parents.len() as u32);
        for (k, v) in &sdb.parents {
            w.str(k);
            w.str(v);
        }
    }

    w.u32(cache.conversations.len() as u32);
    for (cid, entry) in &cache.conversations {
        w.str(cid);
        w.u8(entry.sources.transcript);
        w.u8(entry.sources.db);
        w.stamp(entry.tf_stamp);
        w.stamp(entry.db_stamp);
        w.stamp(entry.wal_stamp);
        match &entry.data {
            CachedConvData::Empty => w.u8(0),
            CachedConvData::Transcript {
                earliest_ms,
                turns,
                user_prompt_dates_ms,
                used_chunks,
                chunks_dir_mtime_100ns,
            } => {
                w.u8(1);
                if let Some(ms) = earliest_ms {
                    w.u8(1);
                    w.i64(*ms);
                } else {
                    w.u8(0);
                }
                w.u8(u8::from(*used_chunks));
                w.u64(*chunks_dir_mtime_100ns);
                w.u32(turns.len() as u32);
                for t in turns {
                    w.i64(t.timestamp_ms);
                    w.u16(t.model_id);
                    w.u32(t.tool_calls);
                    w.u64(t.input_tokens);
                    w.u64(t.cache_read_tokens);
                    w.u64(t.output_tokens);
                    w.u64(t.thinking_tokens);
                }
                w.u32(user_prompt_dates_ms.len() as u32);
                for &u_ms in user_prompt_dates_ms {
                    w.i64(u_ms);
                }
            }
            CachedConvData::DbOnly {
                gen_turns,
                step14_prompt_count,
            } => {
                w.u8(2);
                if let Some(c) = step14_prompt_count {
                    w.u8(1);
                    w.u64(*c);
                } else {
                    w.u8(0);
                }
                w.u32(gen_turns.len() as u32);
                for g in gen_turns {
                    w.u64(g.input_tokens);
                    w.u64(g.cache_read_tokens);
                    w.u64(g.output_tokens);
                    w.u64(g.thinking_tokens);
                    if let Some(ref bm) = g.base_model_id {
                        w.u8(1);
                        w.str(bm);
                    } else {
                        w.u8(0);
                    }
                    w.u8(u8::from(g.used_non_gemini_model));
                }
            }
        }
    }

    write_cache(path, |f| f.write_all(&w.buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_proto_varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while v >= 0x80 {
            out.push(((v & 0x7f) as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
        out
    }

    fn encode_len_field(field_no: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = encode_proto_varint(((field_no as u64) << 3) | 2);
        v.extend(encode_proto_varint(payload.len() as u64));
        v.extend_from_slice(payload);
        v
    }

    fn encode_varint_field(field_no: u32, val: u64) -> Vec<u8> {
        let mut v = encode_proto_varint(((field_no as u64) << 3) | 0);
        v.extend(encode_proto_varint(val));
        v
    }

    #[test]
    fn test_models_and_pricing_parity() {
        assert_eq!(
            canonicalize_model_id("gemini-4-carbon-high"),
            "gemini-4-carbon"
        );
        assert_eq!(
            get_model_display_name("gemini-4-carbon-high"),
            "Gemini 4 Carbon"
        );
        assert_eq!(
            canonicalize_model_id("gemini-4-hydrogen-tiered-high"),
            "gemini-4-hydrogen"
        );
        assert_eq!(
            canonicalize_model_id("gemini-4-hydrogen-sonar"),
            "gemini-4-hydrogen"
        );
        assert_eq!(
            canonicalize_model_id("anthropic/claude-opus-5-5-thinking"),
            "claude-opus-5-5"
        );
        assert_eq!(
            canonicalize_model_id("claude-sonnet-5-5[1m]"),
            "claude-sonnet-5-5"
        );
        assert_eq!(
            get_model_display_name("claude-sonnet-5-5-20261001"),
            "Claude Sonnet 5.5"
        );

        let nov_ms = parse_iso_timestamp_ms(b"2026-11-30T23:59:59Z").unwrap();
        let dec_ms = parse_iso_timestamp_ms(b"2026-12-01T00:00:00Z").unwrap();
        let r_nov = resolve_model_pricing("gemini-4-carbon", nov_ms, 2_500_000).unwrap();
        assert!((r_nov.input_per_m - 2.0).abs() < 1e-9);
        let r_dec = resolve_model_pricing("gemini-4-argon", dec_ms, 2_500_000).unwrap();
        assert!((r_dec.input_per_m - 4.0).abs() < 1e-9);
    }

    #[cfg(windows)]
    #[test]
    fn test_workspace_uri_normalization() {
        let a = normalize_workspace_uri("file:///c%3A/Sys%20M").unwrap();
        let b = normalize_workspace_uri("file:///C:/Sys%20M/").unwrap();
        assert_eq!(a, b);
        assert_eq!(a, "c:\\sys m");
    }

    #[test]
    fn workspace_uri_rejects_malformed_input() {
        for invalid in ["outside-of-project", "file://", "file:///x%zz", "file:///x%00y", "file:///%ff"] {
            assert_eq!(normalize_workspace_uri(invalid), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_workspace_paths_are_case_sensitive() {
        let uri = "file://localhost/Work/./discard/../A%20B/%23%3F/?q=1#fragment";
        assert_eq!(normalize_workspace_uri(uri).as_deref(), Some("/Work/A B/#?"));
        assert_eq!(normalize_workspace_uri("file:///").as_deref(), Some("/"));
        assert_eq!(normalize_workspace_uri("file:///c%3A/Repo/").as_deref(), Some("/c:/Repo"));
        assert_eq!(normalize_workspace_uri("/a\\b").as_deref(), Some("/a\\b"));
        assert_ne!(normalize_workspace_uri("/Dir"), normalize_workspace_uri("/dir"));
        assert_eq!(normalize_workspace_uri("file://remote/path"), None);
    }

    fn write_transcript(root: &Path, surface: &str, input: u64, timestamp: &str) -> FileStamp {
        let logs = root.join(surface).join(
            "brain/11111111-2222-4333-8444-555555555555/.system_generated/logs",
        );
        fs::create_dir_all(&logs).unwrap();
        let path = logs.join("transcript.jsonl");
        let mut file = File::create(&path).unwrap();
        writeln!(
            file,
            r#"{{"step_index":0,"type":"PLANNER_RESPONSE","created_at":"{timestamp}","model":"gemini-4-carbon","input_tokens":{input},"output_tokens":10}}"#
        )
        .unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000))
            .unwrap();
        drop(file);
        stamp_of_path(&path)
    }

    #[test]
    fn cache_distinguishes_roots_and_surfaces_with_identical_stamps() {
        let temp = PrivateDir::new().unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        let timestamp = "2026-06-01T12:00:00Z";
        let stamp = write_transcript(&a, "antigravity", 100, timestamp);
        assert_eq!(stamp, write_transcript(&b, "antigravity", 900, timestamp));
        let cache = temp.path().join("cache");
        let check = |root: &Path, expected| {
            let mut opts = CollectOptions {
                custom_root: Some(root.to_owned()),
                cache_dir: Some(cache.clone()),
                no_cache: true,
                reference_now_ms: parse_iso_timestamp_ms(b"2026-12-01T00:00:00Z"),
            };
            let full = collect_antigravity_stats(2026, &opts).unwrap();
            assert_eq!(full.total_tokens, expected);
            opts.no_cache = false;
            let cached = collect_antigravity_stats(2026, &opts).unwrap();
            assert_eq!(cached.total_tokens, full.total_tokens);
            assert_eq!(cached, full);
            assert!(cache.join(CACHE_FILE_NAME).is_file());
            assert_eq!(collect_antigravity_stats(2026, &opts).unwrap(), full);
        };
        check(&a, 110);
        check(&b, 910);
        check(&a, 110);
        // Both surfaces can contain the same UUID. The CLI transcript takes precedence.
        assert_eq!(stamp, write_transcript(&a, "antigravity-cli", 500, timestamp));
        check(&a, 510);
    }

    #[test]
    fn cache_requires_matching_version_and_scope() {
        let temp = PrivateDir::new().unwrap();
        let path = temp.path().join(CACHE_FILE_NAME);
        save_cache_file(&path, "zone-a:root", &AntigravityCacheFile::default()).unwrap();
        assert!(load_cache_file(&path, "zone-a:root").is_some());
        assert!(load_cache_file(&path, "zone-b:root").is_none());
        let mut bytes = fs::read(&path).unwrap();
        bytes[..8].copy_from_slice(b"AGYWCV03");
        fs::write(&path, bytes).unwrap();
        assert!(load_cache_file(&path, "zone-a:root").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn cache_reparses_local_timestamps_after_zone_change() {
        const CHILD: &str = "WRAPPED_TEST_ANTIGRAVITY_ZONE";
        let Ok(timestamp) = std::env::var(CHILD) else {
            // Each child gets its own libc and hourly time zone state.
            for (timestamp, zones) in [
                ("2026-01-01T00:30:00", ["America/New_York", "America/Los_Angeles"]),
                // These zones agree in 2026 but differed in summer 2021.
                ("2021-06-01T12:30:00", ["America/Phoenix", "America/Mazatlan"]),
            ] {
                let temp = PrivateDir::new().unwrap();
                write_transcript(temp.path(), "antigravity", 100, timestamp);
                for zone in zones {
                    let status = std::process::Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "antigravity::tests::cache_reparses_local_timestamps_after_zone_change",
                        ])
                        .current_dir(temp.path())
                        .env(CHILD, timestamp)
                        .env("TZ", zone)
                        .status()
                        .unwrap();
                    assert!(status.success(), "{zone}");
                    assert!(temp.path().join("cache").join(CACHE_FILE_NAME).is_file());
                }
            }
            return;
        };
        let mut opts = CollectOptions {
            custom_root: Some(PathBuf::from(".")),
            cache_dir: Some(PathBuf::from("cache")),
            no_cache: true,
            reference_now_ms: parse_iso_timestamp_ms(b"2026-12-01T00:00:00Z"),
        };
        let full = collect_antigravity_stats(2026, &opts).unwrap();
        assert_eq!(full.first_session_ms, parse_iso_timestamp_ms(timestamp.as_bytes()).unwrap());
        opts.no_cache = false;
        assert_eq!(collect_antigravity_stats(2026, &opts).unwrap(), full);
    }

    #[test]
    fn undated_db_uses_file_mtime_for_cold_and_warm_years() {
        use std::time::{Duration, UNIX_EPOCH};
        let temp = PrivateDir::new().unwrap();
        let dir = temp.path().join("antigravity/conversations");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("11111111-2222-4333-8444-555555555555.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB);
                          CREATE TABLE steps(step_type INTEGER);
                          INSERT INTO steps VALUES(14);").unwrap();
        let mut usage = encode_varint_field(2, 200);
        usage.extend(encode_varint_field(3, 50));
        let mut message = encode_len_field(4, &usage);
        message.extend(encode_len_field(19, b"gemini-4-carbon"));
        db.execute("INSERT INTO gen_metadata VALUES(1, ?1)", [encode_len_field(1, &message)]).unwrap();
        drop(db);
        let options = CollectOptions {
            custom_root: Some(temp.path().to_owned()),
            cache_dir: Some(temp.path().join("cache")),
            no_cache: false,
            reference_now_ms: parse_iso_timestamp_ms(b"2026-12-20T12:00:00Z"),
        };
        for year in [2025, 2026] {
            let stamp = parse_iso_timestamp_ms(format!("{year}-06-01T12:00:00Z").as_bytes()).unwrap();
            let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_millis(stamp as u64)).unwrap();
            drop(file);
            let cold = collect_antigravity_stats(year, &options).unwrap();
            assert_eq!(cold.total_sessions, 1);
            assert_eq!(cold.total_messages, 1);
            assert_eq!(cold.first_session_ms, stamp);
            assert_eq!(cold, collect_antigravity_stats(year, &options).unwrap());
        }
        assert_eq!(collect_antigravity_stats(2025, &options).unwrap().total_sessions, 0);
    }

    #[test]
    fn active_wal_snapshot_is_private_and_reads_only_commits() {
        let temp = PrivateDir::new().unwrap();
        let path = temp.path().join("live.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;
                          PRAGMA wal_autocheckpoint=0;
                          CREATE TABLE steps(step_type INTEGER);
                          INSERT INTO steps VALUES(14);
                          BEGIN IMMEDIATE;
                          INSERT INTO steps VALUES(14);").unwrap();
        let wal = sidecar(&path, "-wal");
        assert!(stamp_of_path(&wal).size > 0);
        let before = read_shared_bytes(&wal).unwrap();
        let copied = with_readonly_sqlite(&path, |conn| {
            let count: i64 = conn.query_row("SELECT count(*) FROM steps", [], |row| row.get(0))?;
            assert_eq!(count, 1);
            let copy = PathBuf::from(conn.path().unwrap());
            assert_ne!(copy, path);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(fs::metadata(copy.parent().unwrap()).unwrap().mode() & 0o777, 0o700);
                for file in [&copy, &sidecar(&copy, "-wal")] {
                    assert_eq!(fs::metadata(file).unwrap().mode() & 0o777, 0o600);
                }
            }
            Ok(copy)
        }).unwrap();
        assert!(!copied.parent().unwrap().exists());
        assert_eq!(read_shared_bytes(&wal).unwrap(), before);
        db.execute_batch("COMMIT").unwrap();
        assert_eq!(count_sqlite_user_prompts(&path), Some(2));
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_linked_wal() {
        let temp = PrivateDir::new().unwrap();
        let db = temp.path().join("source.db");
        fs::write(&db, b"synthetic").unwrap();
        std::os::unix::fs::symlink(&db, sidecar(&db, "-wal")).unwrap();
        assert!(copy_sqlite_snapshot(&db, &temp.path().join("copy.db")).is_err());
    }

    #[test]
    fn test_btree_overflow_reader_and_fixture_collection() {
        let temp = PrivateDir::new().unwrap();
        let tmp = temp.path();
        let agy_dir = tmp.join("antigravity");
        let cli_dir = tmp.join("antigravity-cli");
        fs::create_dir_all(agy_dir.join("conversations")).unwrap();
        fs::create_dir_all(&cli_dir).unwrap();

        let main_id = "11111111-1111-4111-8111-111111111111";
        let sub_id = "22222222-2222-4222-8222-222222222222";

        let sum_db = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
        sum_db
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id text PRIMARY KEY,
                    workspace_uris text,
                    project_id text,
                    parent_conversation_id text,
                    nesting_depth integer,
                    last_modified_time text
                );",
            )
            .unwrap();
        sum_db
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    main_id,
                    "[\"file:///c%3A/Sys%20M\"]",
                    "p1",
                    "",
                    0,
                    "2026-11-21 15:00:00+00:00"
                ],
            )
            .unwrap();
        sum_db
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    sub_id,
                    "[\"file:///c%3A/Sys%20M\"]",
                    "p1",
                    main_id,
                    1,
                    "2026-11-21 15:05:00+00:00"
                ],
            )
            .unwrap();
        drop(sum_db);

        let build_blob =
            |inp: u64, cache: u64, outp: u64, think: u64, model: &str, huge_pad: usize| -> Vec<u8> {
                let mut msg1 = Vec::new();
                if huge_pad > 0 {
                    let dummy = vec![b'X'; huge_pad];
                    msg1.extend(encode_len_field(2, &dummy));
                }
                let mut usage = Vec::new();
                usage.extend(encode_varint_field(2, inp));
                usage.extend(encode_varint_field(3, outp));
                usage.extend(encode_varint_field(5, cache));
                usage.extend(encode_varint_field(9, think));
                msg1.extend(encode_len_field(4, &usage));
                msg1.extend(encode_len_field(19, model.as_bytes()));
                encode_len_field(1, &msg1)
            };

        let conv_db_path = agy_dir.join("conversations").join(format!("{}.db", main_id));
        let conv_db = Connection::open(&conv_db_path).unwrap();
        conv_db
            .execute(
                "CREATE TABLE gen_metadata (idx integer PRIMARY KEY, data blob)",
                [],
            )
            .unwrap();
        conv_db
            .execute(
                "INSERT INTO gen_metadata VALUES (0, ?1)",
                [build_blob(
                    100_000,
                    400_000,
                    2_000,
                    1_200,
                    "gemini-4-carbon",
                    150_000,
                )],
            )
            .unwrap();
        conv_db
            .execute(
                "INSERT INTO gen_metadata VALUES (1, ?1)",
                [build_blob(100_000, 200_000, 5_000, 2_000, "claude-opus-5-5", 0)],
            )
            .unwrap();
        conv_db
            .execute(
                "INSERT INTO gen_metadata VALUES (2, ?1)",
                [build_blob(50_000, 450_000, 1_000, 600, "gemini-4-carbon", 0)],
            )
            .unwrap();
        drop(conv_db);

        let fast_turns = read_gen_metadata_btree_fast(&conv_db_path).unwrap();
        let sql_turns = read_gen_metadata_rusqlite(&conv_db_path).unwrap();
        assert_eq!(fast_turns, sql_turns);
        assert_eq!(fast_turns.len(), 3);

        let main_logs = agy_dir
            .join("brain")
            .join(main_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(main_logs.join("chunks").join("transcript")).unwrap();
        fs::write(
            main_logs.join("chunks").join("transcript").join("00000000.jsonl"),
            "{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-11-21T15:00:00Z\",\"content\":\"hello\"}\n",
        )
        .unwrap();
        fs::write(
            main_logs.join("transcript.jsonl"),
            concat!(
                "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-21T15:01:00Z\",\"model\":\"gemini-4-carbon-high\",\"input_tokens\":100000,\"cache_read_tokens\":400000,\"output_tokens\":2000,\"tool_calls\":[{\"name\":\"read_file\"},{\"name\":\"run_command\"}]}\n",
                "{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-21T15:02:00Z\",\"model\":\"claude-opus-5-5-thinking\",\"input_tokens\":100000,\"cache_read_tokens\":200000,\"output_tokens\":5000,\"tool_calls\":[{\"name\":\"edit_file\"}]}\n",
                "{\"step_index\":3,\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"created_at\":\"2026-11-22T14:58:00Z\",\"content\":\"draft\"}\n",
                "{\"step_index\":3,\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"created_at\":\"2026-11-22T14:59:00Z\",\"content\":\"edited\"}\n",
                "{\"step_index\":4,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-22T15:00:00Z\",\"model\":\"gemini-4-carbon-high\",\"input_tokens\":50000,\"cache_read_tokens\":450000,\"output_tokens\":1000,\"tool_calls\":[]}\n",
                "{\"step_index\":5,\"type\":\"CHECKPOINT\",\"created_at\":\"2026-11-22T15:01:00Z\",\"input_tokens\":5000,\"cache_read_tokens\":495000,\"output_tokens\":3000}\n"
            ),
        )
        .unwrap();

        let sub_logs = agy_dir
            .join("brain")
            .join(sub_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&sub_logs).unwrap();
        fs::write(
            sub_logs.join("transcript.jsonl"),
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-21T15:05:00Z\",\"model\":\"gemini-4-hydrogen-tiered-high\",\"input_tokens\":10000,\"cache_read_tokens\":20000,\"output_tokens\":500,\"tool_calls\":[{\"name\":\"generate_image\"}]}\n",
        )
        .unwrap();

        let cache_dir = tmp.join("cache");
        let opts_cold = CollectOptions {
            custom_root: Some(tmp.to_owned()),
            cache_dir: Some(cache_dir.clone()),
            no_cache: true,
            reference_now_ms: parse_iso_timestamp_ms(b"2026-12-06T12:00:00Z"),
        };
        let s_cold = collect_antigravity_stats(2026, &opts_cold).unwrap();
        assert_eq!(s_cold.total_sessions, 1);
        assert_eq!(s_cold.total_projects, 1);
        assert_eq!(s_cold.total_messages, 2);
        assert_eq!(s_cold.total_tool_calls, 4);
        assert_eq!(s_cold.total_input_tokens, 265_000);
        assert_eq!(s_cold.total_cache_read_tokens, 1_565_000);
        assert_eq!(s_cold.total_output_tokens, 11_500);
        assert_eq!(s_cold.total_reasoning_tokens, 3_800);
        assert_eq!(s_cold.total_tokens, 1_841_500);
        assert_eq!(s_cold.max_streak, 2);

        let opts_warm = CollectOptions {
            no_cache: false,
            ..opts_cold
        };
        let s_w1 = collect_antigravity_stats(2026, &opts_warm).unwrap();
        let s_w2 = collect_antigravity_stats(2026, &opts_warm).unwrap();
        assert_eq!(s_cold, s_w1);
        assert_eq!(s_cold, s_w2);
    }

    #[test]
    fn test_check_antigravity_data_exists_subdirs() {
        let temp = PrivateDir::new().unwrap();
        let tmp = temp.path().to_owned();

        let opts = CollectOptions {
            custom_root: Some(tmp.clone()),
            cache_dir: None,
            no_cache: true,
            reference_now_ms: None,
        };
        // Empty ~/.gemini without antigravity, antigravity-cli, or tmp should return false
        assert!(!check_antigravity_data_exists(&opts));

        fs::create_dir_all(tmp.join("tmp")).unwrap();
        assert!(check_antigravity_data_exists(&opts));
    }
}
