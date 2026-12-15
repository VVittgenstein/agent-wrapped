use crate::common::files::{
    env_path, is_dir, mtime_100ns, open_shared_seq, path_key, read_dir, read_shared_bytes, write_cache,
};
use crate::common::{
    format_number_full, user_home_dir, CardKind, CollectOptions, InsightRow, ModelStat, ProviderStat,
    UnifiedCardStats,
};
use crate::dates::{
    build_weekday_activity, calculate_streaks, format_date_key, format_date_long,
    make_most_active_day, parse_date_key, parse_iso_timestamp_ms, utc_ms_to_local_ymd,
    weekday_sun0, ymd_to_day_number,
};
use memchr::memchr;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use zstd::stream::raw::{Decoder as RawZstdDecoder, Operation};

const ZSTD_SUFFIX: &str = ".zst";
const LEGACY_FALLBACK_MODEL: &str = "gpt-5";
const FORK_PREFIX_MIN_MATCH: usize = 3;
const LONG_CONTEXT_INPUT_THRESHOLD: u64 = 272_000;
const MILLION: f64 = 1_000_000.0;

// L2-resident streaming buffers (256 KiB + 128 KiB = 384 KiB < 1 MiB Zen 5 per-core L2)
const READ_BUF_SIZE: usize = 256 * 1024;
const ZSTD_OUT_BUF_SIZE: usize = 128 * 1024;
const PREFIX_CLASSIFY_LEN: usize = 256;
// 1 worker per physical core avoids SMT L2 window eviction & BMI2 port contention during zstd decode
const MAX_ZSTD_PHYSICAL_WORKERS: usize = 16;

const CACHE_MAGIC: &[u8; 8] = b"CDXWRAP5";
// v4 only checked the snapshot year. Also bump when snapshot pricing changes.
const CACHE_VERSION: u32 = 5;
const CACHE_FILENAME: &str = "codex-v1.bin";

pub fn resolve_codex_root(opts: &CollectOptions) -> Option<PathBuf> {
    if let Some(ref custom) = opts.custom_root {
        return Some(custom.clone());
    }
    env_path("CODEX_HOME").or_else(|| user_home_dir().map(|h| h.join(".codex")))
}

pub fn check_codex_data_exists(opts: &CollectOptions) -> bool {
    let Some(root) = resolve_codex_root(opts) else {
        return false;
    };
    is_dir(&root.join("sessions")) || is_dir(&root.join("archived_sessions"))
}

#[derive(Debug, Clone)]
struct DiscoveredFile {
    path: PathBuf,
    path_str: String,
    dedup_key: String,
    is_zst: bool,
    size: u64,
    mtime_100ns: u64,
}

#[inline]
fn is_rollout_name(name: &[u8]) -> bool {
    name.ends_with(b".jsonl") || name.ends_with(b".jsonl.zst")
}

fn discover_all_rollout_files(codex_root: &Path) -> Vec<DiscoveredFile> {
    let sessions_dir = codex_root.join("sessions");
    let archived_dir = codex_root.join("archived_sessions");

    let mut leaf_dirs: Vec<(usize, PathBuf)> = Vec::with_capacity(160);
    let mut seq = 0usize;

    if let Ok(year_entries) = read_dir(&sessions_dir) {
        let mut years: Vec<(String, PathBuf)> = year_entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .collect();
        years.sort_by(|a, b| a.0.cmp(&b.0));

        for (_, year_path) in years {
            let Ok(month_entries) = fs::read_dir(&year_path) else {
                continue;
            };
            let mut months: Vec<(String, PathBuf)> = month_entries
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                .collect();
            months.sort_by(|a, b| a.0.cmp(&b.0));

            for (_, month_path) in months {
                let Ok(day_entries) = fs::read_dir(&month_path) else {
                    continue;
                };
                let mut days: Vec<(String, PathBuf)> = day_entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                    .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                    .collect();
                days.sort_by(|a, b| a.0.cmp(&b.0));

                for (_, day_path) in days {
                    leaf_dirs.push((seq, day_path));
                    seq += 1;
                }
            }
        }
    }

    if is_dir(&archived_dir) {
        leaf_dirs.push((seq, archived_dir));
    }

    let read_one_dir = |(dir_ord, dir_path): (usize, PathBuf)| -> (usize, Vec<DiscoveredFile>) {
        let mut list = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir_path) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }
                let fname_os = entry.file_name();
                let fname = fname_os.as_encoded_bytes();
                if !is_rollout_name(fname) {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let is_zst = fname.ends_with(ZSTD_SUFFIX.as_bytes());
                let dedup_key = if is_zst {
                    path_key(&Path::new(&fname_os).with_extension("")).into_owned()
                } else {
                    path_key(Path::new(&fname_os)).into_owned()
                };
                let full_path = entry.path();
                let path_str = path_key(&full_path).into_owned();
                list.push(DiscoveredFile {
                    path: full_path,
                    path_str,
                    dedup_key,
                    is_zst,
                    size: meta.len(),
                    mtime_100ns: mtime_100ns(&meta),
                });
            }
        }
        list.sort_by(|a, b| a.path_str.cmp(&b.path_str));
        (dir_ord, list)
    };

    let mut per_dir: Vec<(usize, Vec<DiscoveredFile>)> = if leaf_dirs.len() > 8 {
        leaf_dirs.into_par_iter().map(read_one_dir).collect()
    } else {
        leaf_dirs.into_iter().map(read_one_dir).collect()
    };

    per_dir.sort_by_key(|(ord, _)| *ord);

    let total_raw: usize = per_dir.iter().map(|(_, v)| v.len()).sum();
    let mut by_rollout_idx: FxHashMap<String, usize> =
        FxHashMap::with_capacity_and_hasher(total_raw, Default::default());
    let mut deduped: Vec<DiscoveredFile> = Vec::with_capacity(total_raw);

    for (_, files) in per_dir {
        for file in files {
            if let Some(&existing_idx) = by_rollout_idx.get(&file.dedup_key) {
                if deduped[existing_idx].is_zst && !file.is_zst {
                    deduped[existing_idx] = file;
                }
            } else {
                let idx = deduped.len();
                by_rollout_idx.insert(file.dedup_key.clone(), idx);
                deduped.push(file);
            }
        }
    }

    deduped
}

#[derive(Debug, Clone)]
struct RawUserMessage {
    ts_ms: i64,
    id: Option<String>,
    signature: String,
}

#[derive(Debug, Clone, Copy)]
struct CompactFileEvent {
    ts_ms: i64,
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    reasoning_output_tokens: u64,
    total_tokens: u64,
    local_model_idx: u16,
    used_filepath_key: bool,
}

#[derive(Debug, Clone)]
struct FileRolloutSummary {
    path_str: String,
    size: u64,
    mtime_100ns: u64,
    cwd: Option<String>,
    session_id: Option<String>,
    forked_from_id: Option<String>,
    session_date_ms: Option<i64>,
    local_models: Vec<String>,
    user_messages: Vec<RawUserMessage>,
    events: Vec<CompactFileEvent>,
}

#[derive(Debug, Clone, Copy, Default)]
struct RawUsage {
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_input_tokens: u64,
    output_tokens: u64,
    reasoning_output_tokens: u64,
    total_tokens: u64,
}

struct FileParserState {
    previous_totals: Option<RawUsage>,
    current_model: Option<String>,
    current_model_is_fallback: bool,
    session_date_ms: Option<i64>,
    session_cwd: Option<String>,
    session_id: Option<String>,
    forked_from_id: Option<String>,
    local_models: Vec<String>,
    user_messages: Vec<RawUserMessage>,
    events: Vec<CompactFileEvent>,
}

impl FileParserState {
    fn new() -> Self {
        Self {
            previous_totals: None,
            current_model: None,
            current_model_is_fallback: false,
            session_date_ms: None,
            session_cwd: None,
            session_id: None,
            forked_from_id: None,
            local_models: Vec::with_capacity(4),
            user_messages: Vec::new(),
            events: Vec::new(),
        }
    }

    #[inline]
    fn intern_local_model(&mut self, model: &str) -> u16 {
        for (idx, existing) in self.local_models.iter().enumerate() {
            if existing == model {
                return idx as u16;
            }
        }
        let idx = self.local_models.len();
        self.local_models.push(model.to_string());
        idx as u16
    }

    fn process_line(&mut self, raw_line: &[u8]) {
        let line = trim_json_line(raw_line);
        if line.is_empty() {
            return;
        }
        if is_provably_irrelevant_line(line) {
            return;
        }

        match peek_canonical_entry_type(line) {
            Some(b"session_meta") => self.parse_session_meta_line(line),
            Some(b"turn_context") => self.parse_turn_context_line(line),
            Some(b"response_item") => self.parse_response_item_line(line),
            Some(b"event_msg") => self.parse_event_msg_line(line),
            Some(_) => {}
            None => self.parse_generic_fallback_line(line),
        }
    }

    fn parse_session_meta_line(&mut self, line: &[u8]) {
        #[derive(Deserialize)]
        struct MetaEntry<'a> {
            #[serde(borrow)]
            timestamp: Option<Cow<'a, str>>,
            #[serde(borrow)]
            payload: Option<MetaPayload<'a>>,
        }
        #[derive(Deserialize)]
        struct MetaPayload<'a> {
            #[serde(borrow)]
            timestamp: Option<Cow<'a, str>>,
            #[serde(borrow)]
            cwd: Option<Cow<'a, str>>,
            #[serde(borrow)]
            id: Option<Cow<'a, str>>,
            #[serde(borrow)]
            forked_from_id: Option<Cow<'a, str>>,
        }

        let Ok(entry) = serde_json::from_slice::<MetaEntry<'_>>(line) else {
            return;
        };
        let session_ts = entry
            .payload
            .as_ref()
            .and_then(|p| p.timestamp.as_deref())
            .or(entry.timestamp.as_deref());
        if let Some(ts_str) = session_ts {
            if !ts_str.is_empty() {
                if let Some(ms) = parse_js_date_ms(ts_str) {
                    self.session_date_ms = Some(match self.session_date_ms {
                        Some(prev) => prev.min(ms),
                        None => ms,
                    });
                }
            }
        }
        if let Some(c) = entry.payload.as_ref().and_then(|p| p.cwd.as_deref()) {
            if !c.is_empty() {
                self.session_cwd = Some(c.to_string());
            }
        }
        if self.session_id.is_none() {
            if let Some(sid) =
                as_non_empty_str(entry.payload.as_ref().and_then(|p| p.id.as_deref()))
            {
                self.session_id = Some(sid.to_string());
            }
        }
        if self.forked_from_id.is_none() {
            if let Some(fid) = as_non_empty_str(
                entry
                    .payload
                    .as_ref()
                    .and_then(|p| p.forked_from_id.as_deref()),
            ) {
                self.forked_from_id = Some(fid.to_string());
            }
        }
    }

    fn parse_turn_context_line(&mut self, line: &[u8]) {
        #[derive(Deserialize)]
        struct TurnEntry<'a> {
            #[serde(borrow)]
            payload: Option<ModelBearer<'a>>,
        }
        let Ok(entry) = serde_json::from_slice::<TurnEntry<'_>>(line) else {
            return;
        };
        if let Some(ref p) = entry.payload {
            if let Some(m) = p.extract_model() {
                self.current_model = Some(m);
                self.current_model_is_fallback = false;
            }
        }
    }

    fn parse_response_item_line(&mut self, line: &[u8]) {
        // Fast O(1) tail-peek for large (>4 KB) user messages carrying base64 image attachments
        if line.len() > 4096 {
            if let Some(fast_res) = try_fast_large_user_message(line) {
                if let Some(msg) = fast_res {
                    self.user_messages.push(msg);
                }
                return;
            }
        }

        #[derive(Deserialize)]
        struct RespEntry<'a> {
            #[serde(borrow)]
            timestamp: Option<Cow<'a, str>>,
            #[serde(borrow)]
            payload: Option<RespPayload<'a>>,
        }
        #[derive(Deserialize)]
        struct RespPayload<'a> {
            #[serde(rename = "type", borrow)]
            item_type: Option<Cow<'a, str>>,
            #[serde(borrow)]
            role: Option<Cow<'a, str>>,
            #[serde(borrow)]
            id: Option<Cow<'a, str>>,
            internal_chat_message_metadata_passthrough: Option<PassthroughMeta>,
            #[serde(borrow)]
            content: Option<Vec<ContentItemFast<'a>>>,
        }
        #[derive(Deserialize)]
        struct ContentItemFast<'a> {
            #[serde(rename = "type", borrow)]
            kind: Option<Cow<'a, str>>,
            #[serde(borrow)]
            text: Option<Cow<'a, str>>,
        }

        let Ok(entry) = serde_json::from_slice::<RespEntry<'_>>(line) else {
            return;
        };
        let Some(ref payload) = entry.payload else {
            return;
        };
        if payload.item_type.as_deref() != Some("message")
            || payload.role.as_deref() != Some("user")
        {
            return;
        }

        let mut decided_by_kinds = None;
        if let Some(ref meta) = payload.internal_chat_message_metadata_passthrough {
            if let Some(ref kinds) = meta.content_item_kinds {
                if !kinds.is_empty() {
                    let has_user = kinds
                        .iter()
                        .any(|v| v.as_str().map(|s| s.starts_with("user.")).unwrap_or(false));
                    decided_by_kinds = Some(has_user);
                }
            }
        }

        let is_user_msg = match decided_by_kinds {
            Some(b) => b,
            None => {
                let Some(ref content) = payload.content else {
                    return;
                };
                let mut joined = String::new();
                let mut first = true;
                for item in content {
                    if item.kind.as_deref() == Some("input_text") {
                        if !first {
                            joined.push('\n');
                        }
                        first = false;
                        if let Some(t) = as_non_empty_str(item.text.as_deref()) {
                            joined.push_str(t);
                        }
                    }
                }
                let trimmed_start = joined.trim_start();
                if trimmed_start.starts_with("# AGENTS.md instructions")
                    || trimmed_start.starts_with("<environment_context>")
                    || trimmed_start.starts_with("<INSTRUCTIONS>")
                {
                    false
                } else {
                    content.iter().any(|item| match item.kind.as_deref() {
                        Some("input_text") => as_non_empty_str(item.text.as_deref()).is_some(),
                        Some("input_image") | Some("input_file") | Some("input_audio") => true,
                        _ => false,
                    })
                }
            }
        };

        if !is_user_msg {
            return;
        }

        let create_time_f64 = payload
            .internal_chat_message_metadata_passthrough
            .as_ref()
            .and_then(|m| m.create_time.as_ref())
            .and_then(|v| v.as_f64());

        let msg_id = as_non_empty_str(payload.id.as_deref()).map(|s| s.to_string());
        let Some(ts_ms) = resolve_response_message_ts_ms(
            entry.timestamp.as_deref(),
            create_time_f64,
            msg_id.as_deref(),
        ) else {
            return;
        };

        let signature = match msg_id {
            Some(ref id_str) => id_str.clone(),
            None => compute_legacy_content_sha256_from_line(line),
        };

        self.user_messages.push(RawUserMessage {
            ts_ms,
            id: msg_id,
            signature,
        });
    }

    fn parse_event_msg_line(&mut self, line: &[u8]) {
        #[derive(Deserialize)]
        struct EventEntry<'a> {
            #[serde(borrow)]
            timestamp: Option<Cow<'a, str>>,
            #[serde(borrow)]
            payload: Option<EventPayload<'a>>,
        }
        #[derive(Deserialize)]
        struct EventPayload<'a> {
            #[serde(rename = "type", borrow)]
            event_type: Option<Cow<'a, str>>,
            #[serde(borrow)]
            message: Option<Cow<'a, str>>,
            text_elements: Option<Vec<serde_json::Value>>,
            images: Option<Vec<serde::de::IgnoredAny>>,
            local_images: Option<Vec<serde::de::IgnoredAny>>,
            info: Option<TokenInfo<'a>>,
            #[serde(borrow)]
            model: Option<Cow<'a, str>>,
            metadata: Option<ModelMetaOnly<'a>>,
        }
        #[derive(Deserialize)]
        struct TokenInfo<'a> {
            last_token_usage: Option<RawUsageWire>,
            total_token_usage: Option<RawUsageWire>,
            #[serde(borrow)]
            model: Option<Cow<'a, str>>,
            #[serde(borrow)]
            model_name: Option<Cow<'a, str>>,
            metadata: Option<ModelMetaOnly<'a>>,
        }

        let Ok(entry) = serde_json::from_slice::<EventEntry<'_>>(line) else {
            return;
        };
        let Some(ref payload) = entry.payload else {
            return;
        };

        match payload.event_type.as_deref() {
            Some("user_message") => {
                let Some(ts_str) = entry.timestamp.as_deref() else {
                    return;
                };
                if ts_str.is_empty() {
                    return;
                }
                let Some(ts_ms) = parse_js_date_ms(ts_str) else {
                    return;
                };
                let sig = build_user_message_signature(
                    payload.message.as_deref(),
                    payload.text_elements.as_deref(),
                    payload.images.as_ref().map(|v| v.len()).unwrap_or(0),
                    payload.local_images.as_ref().map(|v| v.len()).unwrap_or(0),
                );
                self.user_messages.push(RawUserMessage {
                    ts_ms,
                    id: None,
                    signature: sig,
                });
            }
            Some("token_count") => {
                let Some(ts_str) = entry.timestamp.as_deref() else {
                    return;
                };
                if ts_str.is_empty() {
                    return;
                }
                let valid_ts_ms = parse_js_date_ms(ts_str);

                let last_usage = payload
                    .info
                    .as_ref()
                    .and_then(|i| i.last_token_usage.as_ref())
                    .map(normalize_wire_usage);
                let total_usage = payload
                    .info
                    .as_ref()
                    .and_then(|i| i.total_token_usage.as_ref())
                    .map(normalize_wire_usage);

                let mut raw = last_usage;
                if raw.is_none() {
                    if let Some(tot) = total_usage {
                        raw = Some(subtract_raw_usage(tot, self.previous_totals));
                    }
                }
                if let Some(tot) = total_usage {
                    self.previous_totals = Some(tot);
                }
                let Some(raw) = raw else {
                    return;
                };

                let total = if raw.total_tokens > 0 {
                    raw.total_tokens
                } else {
                    raw.input_tokens + raw.output_tokens
                };
                let cached = raw.cached_input_tokens.min(raw.input_tokens);
                let cache_write = raw
                    .cache_write_input_tokens
                    .min(raw.input_tokens.saturating_sub(cached));
                let input = raw.input_tokens;
                let output = raw.output_tokens;
                let reasoning = raw.reasoning_output_tokens;

                if input == 0 && cached == 0 && cache_write == 0 && output == 0 && reasoning == 0 {
                    return;
                }

                let extracted_model = extract_model_from_token_payload(
                    payload.info.as_ref().and_then(|i| i.model.as_deref()),
                    payload.info.as_ref().and_then(|i| i.model_name.as_deref()),
                    payload
                        .info
                        .as_ref()
                        .and_then(|i| i.metadata.as_ref())
                        .and_then(|m| m.model.as_deref()),
                    payload.model.as_deref(),
                    payload
                        .metadata
                        .as_ref()
                        .and_then(|m| m.model.as_deref()),
                );

                if let Some(ref m) = extracted_model {
                    self.current_model = Some(m.clone());
                    self.current_model_is_fallback = false;
                }

                let model = match extracted_model.or_else(|| self.current_model.clone()) {
                    Some(m) => m,
                    None => {
                        let fb = LEGACY_FALLBACK_MODEL.to_string();
                        self.current_model = Some(fb.clone());
                        self.current_model_is_fallback = true;
                        fb
                    }
                };

                let Some(ts_ms) = valid_ts_ms else {
                    return;
                };

                let local_model_idx = self.intern_local_model(&model);
                let used_filepath_key = self.session_id.is_none();

                self.events.push(CompactFileEvent {
                    ts_ms,
                    input_tokens: input,
                    cached_input_tokens: cached,
                    cache_write_tokens: cache_write,
                    output_tokens: output,
                    reasoning_output_tokens: reasoning,
                    total_tokens: total,
                    local_model_idx,
                    used_filepath_key,
                });
            }
            _ => {}
        }
    }

    fn parse_generic_fallback_line(&mut self, line: &[u8]) {
        #[derive(Deserialize)]
        struct AnyTypeOnly<'a> {
            #[serde(rename = "type", borrow)]
            entry_type: Option<Cow<'a, str>>,
        }
        let Ok(probe) = serde_json::from_slice::<AnyTypeOnly<'_>>(line) else {
            return;
        };
        match probe.entry_type.as_deref() {
            Some("session_meta") => self.parse_session_meta_line(line),
            Some("turn_context") => self.parse_turn_context_line(line),
            Some("response_item") => self.parse_response_item_line(line),
            Some("event_msg") => self.parse_event_msg_line(line),
            _ => {}
        }
    }
}

#[derive(Deserialize)]
struct PassthroughMeta {
    create_time: Option<serde_json::Value>,
    content_item_kinds: Option<Vec<serde_json::Value>>,
}

/// Sound O(1) fast-path for >4 KB canonical `response_item:message:user` lines (e.g. multi-MB base64 images):
/// extracts `entry.timestamp` + `payload.id` from the first 256 bytes and parses ONLY the trailing
/// `internal_chat_message_metadata_passthrough` object (<512 bytes) without scanning the multi-MB `content` array.
/// Returns `None` if anything is non-canonical, falling back to full `serde_json`.
fn try_fast_large_user_message(line: &[u8]) -> Option<Option<RawUserMessage>> {
    let head = &line[..line.len().min(320)];
    const TS_PREFIX: &[u8] = b"{\"timestamp\":\"";
    if !head.starts_with(TS_PREFIX) {
        return None;
    }
    let (entry_ts_bytes, mut pos) = scan_simple_json_string(head, TS_PREFIX.len())?;

    const ORD_PREFIX: &[u8] = b",\"ordinal\":";
    if head[pos..].starts_with(ORD_PREFIX) {
        pos += ORD_PREFIX.len();
        let d_start = pos;
        while pos < head.len() && head[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == d_start {
            return None;
        }
    }

    const RESP_MSG_PREFIX: &[u8] = b",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"id\":\"";
    if !head[pos..].starts_with(RESP_MSG_PREFIX) {
        return None;
    }
    pos += RESP_MSG_PREFIX.len();
    let (id_bytes, after_id) = scan_simple_json_string(head, pos)?;
    const ROLE_CONTENT_PREFIX: &[u8] = b",\"role\":\"user\",\"content\":[";
    if !head[after_id..].starts_with(ROLE_CONTENT_PREFIX) {
        return None;
    }

    let id_str = std::str::from_utf8(id_bytes).ok()?.trim();
    if id_str.is_empty() {
        return None;
    }
    let entry_ts_str = std::str::from_utf8(entry_ts_bytes).ok()?;

    // Must end with `}}}` (closing `passthrough`, `payload`, `entry`)
    if !line.ends_with(b"}}}") {
        return None;
    }
    let tail_start = line.len().saturating_sub(640);
    let tail = &line[tail_start..];
    const PASS_MARKER: &[u8] = b"],\"internal_chat_message_metadata_passthrough\":";
    let marker_rel = find_subslice(tail, PASS_MARKER)?;
    let pass_json = &tail[marker_rel + PASS_MARKER.len()..tail.len() - 2];
    if !pass_json.starts_with(b"{") {
        return None;
    }

    let meta: PassthroughMeta = serde_json::from_slice(pass_json).ok()?;
    let kinds = meta.content_item_kinds.as_ref()?;
    if kinds.is_empty() {
        return None;
    }
    let has_user = kinds
        .iter()
        .any(|v| v.as_str().map(|s| s.starts_with("user.")).unwrap_or(false));
    if !has_user {
        return Some(None);
    }

    let create_time_f64 = meta.create_time.as_ref().and_then(|v| v.as_f64());
    let Some(ts_ms) = resolve_response_message_ts_ms(Some(entry_ts_str), create_time_f64, Some(id_str)) else {
        return Some(None);
    };
    let id_owned = id_str.to_string();
    Some(Some(RawUserMessage {
        ts_ms,
        id: Some(id_owned.clone()),
        signature: id_owned,
    }))
}

#[inline]
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let max_pos = haystack.len() - needle.len();
    let mut pos = 0usize;
    while pos <= max_pos {
        let off = memchr(first, &haystack[pos..=max_pos])?;
        let idx = pos + off;
        if &haystack[idx..idx + needle.len()] == needle {
            return Some(idx);
        }
        pos = idx + 1;
    }
    None
}

#[derive(Deserialize)]
struct ModelMetaOnly<'a> {
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct ModelInfoOnly<'a> {
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(borrow)]
    model_name: Option<Cow<'a, str>>,
    metadata: Option<ModelMetaOnly<'a>>,
}

#[derive(Deserialize)]
struct ModelBearer<'a> {
    info: Option<ModelInfoOnly<'a>>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    metadata: Option<ModelMetaOnly<'a>>,
}

impl<'a> ModelBearer<'a> {
    fn extract_model(&self) -> Option<String> {
        extract_model_from_token_payload(
            self.info.as_ref().and_then(|i| i.model.as_deref()),
            self.info.as_ref().and_then(|i| i.model_name.as_deref()),
            self.info
                .as_ref()
                .and_then(|i| i.metadata.as_ref())
                .and_then(|m| m.model.as_deref()),
            self.model.as_deref(),
            self.metadata.as_ref().and_then(|m| m.model.as_deref()),
        )
    }
}

fn extract_model_from_token_payload(
    info_model: Option<&str>,
    info_model_name: Option<&str>,
    info_meta_model: Option<&str>,
    payload_model: Option<&str>,
    payload_meta_model: Option<&str>,
) -> Option<String> {
    for cand in [
        info_model,
        info_model_name,
        info_meta_model,
        payload_model,
        payload_meta_model,
    ] {
        if let Some(s) = as_non_empty_str(cand) {
            return Some(s.to_string());
        }
    }
    None
}

#[inline]
fn as_non_empty_str(v: Option<&str>) -> Option<&str> {
    let s = v?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[inline]
fn number_to_u64(n: Option<&serde_json::Number>) -> u64 {
    let Some(num) = n else {
        return 0;
    };
    if let Some(u) = num.as_u64() {
        return u;
    }
    if let Some(i) = num.as_i64() {
        return i.max(0) as u64;
    }
    if let Some(f) = num.as_f64() {
        if f.is_finite() && f > 0.0 {
            return f as u64;
        }
    }
    0
}

#[derive(Deserialize)]
struct RawUsageWire {
    input_tokens: Option<serde_json::Number>,
    cached_input_tokens: Option<serde_json::Number>,
    cache_read_input_tokens: Option<serde_json::Number>,
    cache_write_input_tokens: Option<serde_json::Number>,
    cache_write_tokens: Option<serde_json::Number>,
    output_tokens: Option<serde_json::Number>,
    reasoning_output_tokens: Option<serde_json::Number>,
    total_tokens: Option<serde_json::Number>,
}

fn normalize_wire_usage(wire: &RawUsageWire) -> RawUsage {
    let input = number_to_u64(wire.input_tokens.as_ref());
    let cached = number_to_u64(
        wire.cached_input_tokens
            .as_ref()
            .or(wire.cache_read_input_tokens.as_ref()),
    );
    let cache_write = number_to_u64(
        wire.cache_write_input_tokens
            .as_ref()
            .or(wire.cache_write_tokens.as_ref()),
    );
    let output = number_to_u64(wire.output_tokens.as_ref());
    let reasoning = number_to_u64(wire.reasoning_output_tokens.as_ref());
    let total = number_to_u64(wire.total_tokens.as_ref());
    RawUsage {
        input_tokens: input,
        cached_input_tokens: cached,
        cache_write_input_tokens: cache_write,
        output_tokens: output,
        reasoning_output_tokens: reasoning,
        total_tokens: if total > 0 { total } else { input + output },
    }
}

#[inline]
fn subtract_raw_usage(current: RawUsage, prev: Option<RawUsage>) -> RawUsage {
    let p = prev.unwrap_or_default();
    RawUsage {
        input_tokens: current.input_tokens.saturating_sub(p.input_tokens),
        cached_input_tokens: current
            .cached_input_tokens
            .saturating_sub(p.cached_input_tokens),
        cache_write_input_tokens: current
            .cache_write_input_tokens
            .saturating_sub(p.cache_write_input_tokens),
        output_tokens: current.output_tokens.saturating_sub(p.output_tokens),
        reasoning_output_tokens: current
            .reasoning_output_tokens
            .saturating_sub(p.reasoning_output_tokens),
        total_tokens: current.total_tokens.saturating_sub(p.total_tokens),
    }
}

fn build_user_message_signature(
    message: Option<&str>,
    text_elements: Option<&[serde_json::Value]>,
    image_count: usize,
    local_image_count: usize,
) -> String {
    let msg = as_non_empty_str(message).unwrap_or("");
    let elems = text_elements.unwrap_or(&[]);
    serde_json::json!({
        "message": msg,
        "textElements": elems,
        "imageCount": image_count,
        "localImageCount": local_image_count,
    })
    .to_string()
}

fn compute_legacy_content_sha256_from_line(line: &[u8]) -> String {
    let content_json = serde_json::from_slice::<serde_json::Value>(line)
        .ok()
        .and_then(|v| v.get("payload").and_then(|p| p.get("content")).cloned())
        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
    let serialized = serde_json::to_string(&content_json).unwrap_or_else(|_| "[]".to_string());
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{:02x}", b);
    }
    hex
}

fn resolve_response_message_ts_ms(
    entry_ts: Option<&str>,
    create_time_sec: Option<f64>,
    msg_id: Option<&str>,
) -> Option<i64> {
    if let Some(ct) = create_time_sec {
        if ct.is_finite() {
            let ms = (ct * 1000.0).trunc();
            if ms.is_finite() && ms.abs() <= 8.64e15 {
                return Some(ms as i64);
            }
        }
    }
    if let Some(id) = msg_id {
        if let Some(ms) = parse_uuidv7_msg_id_ms(id.as_bytes()) {
            return Some(ms);
        }
    }
    let ts_str = as_non_empty_str(entry_ts)?;
    parse_js_date_ms(ts_str)
}

#[inline]
fn parse_uuidv7_msg_id_ms(b: &[u8]) -> Option<i64> {
    if b.len() < 23 || !b[0..4].eq_ignore_ascii_case(b"msg_") {
        return None;
    }
    if b[12] != b'-' || b[17] != b'-' || b[18] != b'7' || b[22] != b'-' {
        return None;
    }
    for &c in &b[19..22] {
        if !c.is_ascii_hexdigit() {
            return None;
        }
    }
    let mut acc = 0u64;
    for &c in b[4..12].iter().chain(b[13..17].iter()) {
        let digit = match c {
            b'0'..=b'9' => (c - b'0') as u64,
            b'a'..=b'f' => (c - b'a' + 10) as u64,
            b'A'..=b'F' => (c - b'A' + 10) as u64,
            _ => return None,
        };
        acc = (acc << 4) | digit;
    }
    Some(acc as i64)
}

#[inline]
fn parse_js_date_ms(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    if let Some(ms) = parse_iso_timestamp_ms(trimmed.as_bytes()) {
        return Some(ms);
    }
    if let Some((y, m, d)) = parse_date_key(trimmed) {
        return Some(ymd_to_day_number(y, m, d) * 86_400_000);
    }
    None
}

#[inline]
fn trim_json_line(mut b: &[u8]) -> &[u8] {
    while let Some(&first) = b.first() {
        if first.is_ascii_whitespace() {
            b = &b[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = b.last() {
        if last.is_ascii_whitespace() {
            b = &b[..b.len() - 1];
        } else {
            break;
        }
    }
    b
}

#[inline]
fn scan_simple_json_string(buf: &[u8], start: usize) -> Option<(&[u8], usize)> {
    let mut i = start;
    while i < buf.len() {
        let c = buf[i];
        if c == b'"' {
            return Some((&buf[start..i], i + 1));
        }
        if c == b'\\' || c < 0x20 {
            return None;
        }
        i += 1;
    }
    None
}

#[inline]
fn parse_canonical_header(buf: &[u8]) -> Option<(&[u8], usize)> {
    const TS_PREFIX: &[u8] = b"{\"timestamp\":\"";
    if !buf.starts_with(TS_PREFIX) {
        return None;
    }
    let (_, mut pos) = scan_simple_json_string(buf, TS_PREFIX.len())?;

    const ORD_PREFIX: &[u8] = b",\"ordinal\":";
    if buf[pos..].starts_with(ORD_PREFIX) {
        pos += ORD_PREFIX.len();
        let d_start = pos;
        while pos < buf.len() && buf[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == d_start {
            return None;
        }
    }

    const TYPE_PREFIX: &[u8] = b",\"type\":\"";
    if !buf[pos..].starts_with(TYPE_PREFIX) {
        return None;
    }
    pos += TYPE_PREFIX.len();
    scan_simple_json_string(buf, pos)
}

#[inline]
fn peek_canonical_entry_type(line: &[u8]) -> Option<&[u8]> {
    let check_len = line.len().min(PREFIX_CLASSIFY_LEN);
    parse_canonical_header(&line[..check_len]).map(|(t, _)| t)
}

#[inline]
fn is_provably_irrelevant_line(prefix: &[u8]) -> bool {
    let check = &prefix[..prefix.len().min(PREFIX_CLASSIFY_LEN)];
    let Some((entry_type, pos)) = parse_canonical_header(check) else {
        return false;
    };

    match entry_type {
        b"session_meta" | b"turn_context" => false,
        b"event_msg" => {
            const PAYLOAD_TYPE: &[u8] = b",\"payload\":{\"type\":\"";
            if !check[pos..].starts_with(PAYLOAD_TYPE) {
                return false;
            }
            let Some((pt, _)) = scan_simple_json_string(check, pos + PAYLOAD_TYPE.len()) else {
                return false;
            };
            pt != b"token_count" && pt != b"user_message"
        }
        b"response_item" => {
            const PAYLOAD_TYPE: &[u8] = b",\"payload\":{\"type\":\"";
            if !check[pos..].starts_with(PAYLOAD_TYPE) {
                return false;
            }
            let Some((pt, mut p2)) = scan_simple_json_string(check, pos + PAYLOAD_TYPE.len())
            else {
                return false;
            };
            if pt != b"message" {
                return true;
            }
            loop {
                if p2 >= check.len() || check[p2] != b',' {
                    return false;
                }
                p2 += 1;
                if p2 >= check.len() || check[p2] != b'"' {
                    return false;
                }
                let Some((key, after_key)) = scan_simple_json_string(check, p2 + 1) else {
                    return false;
                };
                if after_key >= check.len() || check[after_key] != b':' {
                    return false;
                }
                let val_pos = after_key + 1;
                if key == b"role" {
                    if val_pos >= check.len() || check[val_pos] != b'"' {
                        return false;
                    }
                    let Some((role_val, _)) = scan_simple_json_string(check, val_pos + 1) else {
                        return false;
                    };
                    return role_val != b"user";
                }
                if key == b"id" || key == b"status" || key == b"phase" {
                    if val_pos >= check.len() || check[val_pos] != b'"' {
                        return false;
                    }
                    let Some((_, next_p)) = scan_simple_json_string(check, val_pos + 1) else {
                        return false;
                    };
                    p2 = next_p;
                } else {
                    return false;
                }
            }
        }
        _ => true,
    }
}

struct ChunkLineScanner {
    line_buf: Vec<u8>,
    skipping_line: bool,
}

impl ChunkLineScanner {
    fn new() -> Self {
        Self {
            line_buf: Vec::with_capacity(32 * 1024),
            skipping_line: false,
        }
    }

    fn reset(&mut self) {
        self.line_buf.clear();
        self.skipping_line = false;
    }

    fn feed_chunk(&mut self, mut chunk: &[u8], parser: &mut FileParserState) {
        while !chunk.is_empty() {
            if self.skipping_line {
                if let Some(nl) = memchr(b'\n', chunk) {
                    self.skipping_line = false;
                    chunk = &chunk[nl + 1..];
                } else {
                    return;
                }
                continue;
            }

            if !self.line_buf.is_empty() {
                if let Some(nl) = memchr(b'\n', chunk) {
                    self.line_buf.extend_from_slice(&chunk[..nl]);
                    parser.process_line(&self.line_buf);
                    self.line_buf.clear();
                    chunk = &chunk[nl + 1..];
                    continue;
                } else {
                    if self.line_buf.len() < PREFIX_CLASSIFY_LEN {
                        let need = (PREFIX_CLASSIFY_LEN - self.line_buf.len()).min(chunk.len());
                        self.line_buf.extend_from_slice(&chunk[..need]);
                        let trimmed = trim_json_line(&self.line_buf);
                        if trimmed.len() >= PREFIX_CLASSIFY_LEN
                            && is_provably_irrelevant_line(trimmed)
                        {
                            self.line_buf.clear();
                            self.skipping_line = true;
                            return;
                        }
                        if need < chunk.len() {
                            self.line_buf.extend_from_slice(&chunk[need..]);
                        }
                    } else {
                        self.line_buf.extend_from_slice(chunk);
                    }
                    return;
                }
            }

            if let Some(nl) = memchr(b'\n', chunk) {
                parser.process_line(&chunk[..nl]);
                chunk = &chunk[nl + 1..];
            } else {
                let trimmed = trim_json_line(chunk);
                if trimmed.len() >= PREFIX_CLASSIFY_LEN && is_provably_irrelevant_line(trimmed) {
                    self.skipping_line = true;
                } else {
                    self.line_buf.extend_from_slice(chunk);
                }
                return;
            }
        }
    }

    fn finish(&mut self, parser: &mut FileParserState) {
        if !self.skipping_line && !self.line_buf.is_empty() {
            parser.process_line(&self.line_buf);
        }
        self.line_buf.clear();
        self.skipping_line = false;
    }
}

struct WorkerReusableScratch {
    in_buf: Vec<u8>,
    out_buf: Vec<u8>,
    scanner: ChunkLineScanner,
    zstd_dec: RawZstdDecoder<'static>,
}

impl WorkerReusableScratch {
    fn new() -> Result<Self, String> {
        let zstd_dec = RawZstdDecoder::new().map_err(|e| format!("zstd init failed: {}", e))?;
        Ok(Self {
            in_buf: vec![0u8; READ_BUF_SIZE],
            out_buf: vec![0u8; ZSTD_OUT_BUF_SIZE],
            scanner: ChunkLineScanner::new(),
            zstd_dec,
        })
    }

    fn parse_rollout(&mut self, item: &DiscoveredFile) -> Option<FileRolloutSummary> {
        let (mut file, actual_is_zst, actual_size, actual_mtime) =
            open_with_sibling_fallback(item)?;
        let mut parser = FileParserState::new();
        self.scanner.reset();

        if actual_is_zst {
            if self.zstd_dec.reinit().is_err() {
                if let Ok(fresh) = RawZstdDecoder::new() {
                    self.zstd_dec = fresh;
                } else {
                    return None;
                }
            }

            if actual_size >= 400 * 1024 * 1024 {
                // Overlap 512 KiB disk reads on a helper thread ONLY for the single >=400 MiB tail-bound .zst file
                // so the critical-path decoder never stalls on ReadFile without adding thread contention across cores
                if !self.decode_zst_overlapped(file, &mut parser) {
                    return None;
                }
            } else {
                let mut in_valid = 0usize;
                let mut in_pos = 0usize;
                let mut eof = false;
                let mut may_have_buffered_output = false;
                let mut frame_complete = false;

                loop {
                    if in_pos == in_valid && !eof {
                        in_pos = 0;
                        match file.read(&mut self.in_buf) {
                            Ok(0) => {
                                eof = true;
                                in_valid = 0;
                            }
                            Ok(n) => {
                                in_valid = n;
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) => return None,
                        }
                    }

                    if eof && in_pos == in_valid && !may_have_buffered_output {
                        break;
                    }

                    let status = match self
                        .zstd_dec
                        .run_on_buffers(&self.in_buf[in_pos..in_valid], &mut self.out_buf)
                    {
                        Ok(s) => s,
                        Err(_) => return None,
                    };
                    in_pos += status.bytes_read;
                    frame_complete = status.remaining == 0;
                    if status.bytes_written > 0 {
                        self.scanner
                            .feed_chunk(&self.out_buf[..status.bytes_written], &mut parser);
                    }
                    may_have_buffered_output =
                        status.remaining > 0 && status.bytes_written == self.out_buf.len();
                    if status.bytes_read == 0 && status.bytes_written == 0 {
                        return None;
                    }
                }
                if !frame_complete {
                    return None;
                }
            }
            self.scanner.finish(&mut parser);
        } else {
            let mut bytes_read = 0u64;
            loop {
                match file.read(&mut self.in_buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        bytes_read += n as u64;
                        self.scanner.feed_chunk(&self.in_buf[..n], &mut parser);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return None,
                }
            }
            if bytes_read < actual_size {
                return None;
            }
            self.scanner.finish(&mut parser);
        }

        Some(FileRolloutSummary {
            path_str: item.path_str.clone(),
            size: actual_size,
            mtime_100ns: actual_mtime,
            cwd: parser.session_cwd,
            session_id: parser.session_id,
            forked_from_id: parser.forked_from_id,
            session_date_ms: parser.session_date_ms,
            local_models: parser.local_models,
            user_messages: parser.user_messages,
            events: parser.events,
        })
    }

    fn decode_zst_overlapped(&mut self, mut file: File, parser: &mut FileParserState) -> bool {
        const CHUNK: usize = 512 * 1024;
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Vec<u8>, ()>>(3);
        let (ret_tx, ret_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(3);
        for _ in 0..3 {
            let _ = ret_tx.send(vec![0u8; CHUNK]);
        }
        let reader = std::thread::spawn(move || {
            while let Ok(mut buf) = ret_rx.recv() {
                buf.resize(CHUNK, 0);
                let result = loop {
                    match file.read(&mut buf) {
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        other => break other,
                    }
                };
                match result {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        if tx.send(Ok(buf)).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(Err(()));
                        break;
                    }
                }
            }
        });

        let mut ok = true;
        let mut frame_complete = false;
        let mut may_have_buffered_output = false;
        while let Ok(res) = rx.recv() {
            let Ok(in_chunk) = res else {
                ok = false;
                break;
            };
            let mut in_pos = 0usize;
            while in_pos < in_chunk.len() {
                let status = match self
                    .zstd_dec
                    .run_on_buffers(&in_chunk[in_pos..], &mut self.out_buf)
                {
                    Ok(s) => s,
                    Err(_) => {
                        ok = false;
                        break;
                    }
                };
                in_pos += status.bytes_read;
                frame_complete = status.remaining == 0;
                if status.bytes_written > 0 {
                    self.scanner
                        .feed_chunk(&self.out_buf[..status.bytes_written], parser);
                }
                may_have_buffered_output =
                    status.remaining > 0 && status.bytes_written == self.out_buf.len();
                if status.bytes_read == 0 && status.bytes_written == 0 {
                    ok = false;
                    break;
                }
            }
            let _ = ret_tx.send(in_chunk);
            if !ok {
                break;
            }
        }
        if ok {
            while may_have_buffered_output {
                let status = match self.zstd_dec.run_on_buffers(&[], &mut self.out_buf) {
                    Ok(s) => s,
                    Err(_) => {
                        ok = false;
                        break;
                    }
                };
                frame_complete = status.remaining == 0;
                if status.bytes_written > 0 {
                    self.scanner
                        .feed_chunk(&self.out_buf[..status.bytes_written], parser);
                }
                may_have_buffered_output =
                    status.remaining > 0 && status.bytes_written == self.out_buf.len();
                if status.bytes_written == 0 {
                    break;
                }
            }
        }
        // A failed decoder must also release a producer waiting for its next buffer.
        drop(ret_tx);
        drop(rx);
        reader.join().is_ok() && ok && frame_complete
    }
}

fn open_with_sibling_fallback(item: &DiscoveredFile) -> Option<(File, bool, u64, u64)> {
    match open_shared_seq(&item.path) {
        Ok(f) => {
            if let Ok(m) = f.metadata() {
                Some((f, item.is_zst, m.len(), mtime_100ns(&m)))
            } else {
                Some((f, item.is_zst, item.size, item.mtime_100ns))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let sibling_path = if item.is_zst {
                item.path.with_extension("")
            } else {
                let mut path = item.path.clone();
                path.as_mut_os_string().push(ZSTD_SUFFIX);
                path
            };
            let f = open_shared_seq(&sibling_path).ok()?;
            let (sz, mt) = f
                .metadata()
                .map(|m| (m.len(), mtime_100ns(&m)))
                .unwrap_or((0, 0));
            Some((f, !item.is_zst, sz, mt))
        }
        Err(_) => None,
    }
}

// ============================================================================
// Zero-Copy Binary Cache (`CDXWRAP2`) + Borrowed `SessionView<'a>` Pass 2
// ============================================================================

#[derive(Clone, Copy)]
struct BorrowedUserMsg<'a> {
    ts_ms: i64,
    id: Option<&'a str>,
    signature: &'a str,
}

struct SessionView<'a> {
    path_str: &'a str,
    cwd: Option<&'a str>,
    session_id: Option<&'a str>,
    forked_from_id: Option<&'a str>,
    session_date_ms: Option<i64>,
    user_messages: Vec<BorrowedUserMsg<'a>>,
    events: Vec<(i64, &'a str, bool, u64, u64, u64, u64, u64, u64)>,
}

/// Fast zero-allocation cache reader when `discovered` matches the exact cached file sequence `(path, size, mtime_100ns)`.
fn try_borrow_exact_cache<'a>(
    mut r: BinReader<'a>,
    discovered: &[DiscoveredFile],
) -> Option<Vec<SessionView<'a>>> {
    let model_count = r.read_u32()? as usize;
    let mut models: Vec<&'a str> = Vec::with_capacity(model_count.min(4096));
    for _ in 0..model_count {
        models.push(r.read_str()?);
    }
    let file_count = r.read_u32()? as usize;
    if file_count != discovered.len() {
        return None;
    }

    let mut views = Vec::with_capacity(file_count);
    for item in discovered {
        let _rec_body_len = r.read_u32()?;
        let path_str = r.read_str()?;
        let size = r.read_u64()?;
        let mtime = r.read_u64()?;
        if path_str != item.path_str || size != item.size || mtime != item.mtime_100ns {
            return None;
        }
        let cwd = r.read_opt_str()?;
        let session_id = r.read_opt_str()?;
        let forked_from_id = r.read_opt_str()?;
        let has_sdate = r.read_u8()?;
        let session_date_ms = if has_sdate != 0 {
            Some(r.read_i64()?)
        } else {
            None
        };

        let msg_len = r.read_u32()? as usize;
        let mut user_messages = Vec::with_capacity(msg_len.min(65536));
        for _ in 0..msg_len {
            let ts_ms = r.read_i64()?;
            let has_id = r.read_u8()?;
            let sig = r.read_str()?;
            let id = match has_id {
                1 => Some(sig),
                2 => Some(r.read_str()?),
                _ => None,
            };
            user_messages.push(BorrowedUserMsg {
                ts_ms,
                id,
                signature: sig,
            });
        }

        let ev_len = r.read_u32()? as usize;
        let mut events = Vec::with_capacity(ev_len.min(262_144));
        for _ in 0..ev_len {
            let ts_ms = r.read_i64()?;
            let midx = r.read_u16()? as usize;
            let used_fp = r.read_u8()? != 0;
            let model = *models.get(midx)?;
            let inp = r.read_var_u64()?;
            let cached = r.read_var_u64()?;
            let cw = r.read_var_u64()?;
            let out = r.read_var_u64()?;
            let reas = r.read_var_u64()?;
            let tot = r.read_var_u64()?;
            events.push((ts_ms, model, used_fp, inp, cached, cw, out, reas, tot));
        }

        views.push(SessionView {
            path_str,
            cwd,
            session_id,
            forked_from_id,
            session_date_ms,
            user_messages,
            events,
        });
    }
    Some(views)
}

#[derive(Serialize, Deserialize)]
struct CachedYearSnapshot {
    #[serde(default)]
    rates: Option<crate::rates::Usage>,
    zone_keys: BTreeMap<i32, u128>,
    year: i32,
    tz_probe: (i32, u32, u32, i32, u32, u32),
    earliest_session_date_ms: Option<i64>,
    base_stats: UnifiedCardStats,
}

#[inline]
fn current_tz_probe(year: i32) -> (i32, u32, u32, i32, u32, u32) {
    let jan_ms = ymd_to_day_number(year, 1, 15) * 86_400_000 + 3_600_000;
    let jul_ms = ymd_to_day_number(year, 7, 15) * 86_400_000 + 3_600_000;
    let (y1, m1, d1) = utc_ms_to_local_ymd(jan_ms);
    let (y2, m2, d2) = utc_ms_to_local_ymd(jul_ms);
    (y1, m1, d1, y2, m2, d2)
}

// The local offset table in dates.rs also uses one time zone per process.
fn annual_zone_key(year: i32) -> u128 {
    static KEYS: LazyLock<Mutex<FxHashMap<i32, u128>>> = LazyLock::new(Mutex::default);
    *KEYS
        .lock()
        .unwrap()
        .entry(year)
        .or_insert_with(|| crate::rates::zone_key(year))
}

// Offset-free timestamps in file summaries may belong to other years.
// Validate their interpretation before any snapshot or record reuse.
fn read_zoned_cache(cache_bytes: &[u8]) -> Option<(BinReader<'_>, CachedYearSnapshot)> {
    let mut r = BinReader {
        buf: cache_bytes,
        pos: 0,
    };
    if r.read_exact(8)? != CACHE_MAGIC || r.read_u32()? != CACHE_VERSION {
        return None;
    }
    let snap_offset = usize::try_from(r.read_u64()?).ok()?;
    let records = cache_bytes.get(r.pos..snap_offset)?;
    r.pos = snap_offset;
    let snap: CachedYearSnapshot = serde_json::from_str(r.read_str()?).ok()?;
    if !(0..=9999).contains(&snap.year)
        || snap.tz_probe != current_tz_probe(snap.year)
        || !snap.zone_keys.contains_key(&snap.year)
        || snap.zone_keys.iter().any(|(&year, &key)| {
            !(0..=9999).contains(&year) || key != annual_zone_key(year)
        })
    {
        return None;
    }
    Some((
        BinReader {
            buf: records,
            pos: 0,
        },
        snap,
    ))
}

/// Verify every file's `(path, size, mtime_100ns)` without allocating per-event Vecs,
/// then refresh dynamic fields from `history.jsonl` and `now_ms`.
fn try_fast_verified_snapshot(
    mut r: BinReader<'_>,
    snap: CachedYearSnapshot,
    discovered: &[DiscoveredFile],
    year: i32,
    now_ms: i64,
    codex_root: &Path,
    rates: Option<&mut crate::rates::Usage>,
) -> Option<UnifiedCardStats> {
    if snap.year != year {
        return None;
    }
    let model_count = r.read_u32()? as usize;
    for _ in 0..model_count {
        let _ = r.read_str()?;
    }
    let file_count = r.read_u32()? as usize;
    if file_count != discovered.len() {
        return None;
    }

    // Verify `(path, size, mtime_100ns)` of every single file using O(1) per-file `record_skip_len`!
    for item in discovered {
        let rec_body_len = r.read_u32()? as usize;
        let rec_end = r.pos.checked_add(rec_body_len)?;
        if rec_end > r.buf.len() {
            return None;
        }
        let path_str = r.read_str()?;
        let size = r.read_u64()?;
        let mtime = r.read_u64()?;
        if path_str != item.path_str || size != item.size || mtime != item.mtime_100ns {
            return None;
        }
        r.pos = rec_end;
    }

    if let Some(output) = rates {
        let daily = snap.rates?;
        if !daily.valid_at(now_ms) {
            return None;
        }
        *output = daily;
    }
    let mut stats = snap.base_stats;
    let now_local_ymd = utc_ms_to_local_ymd(now_ms);
    let history_first_ms = read_history_first_prompt_ms(codex_root);
    let first_session_ms = match (snap.earliest_session_date_ms, history_first_ms) {
        (Some(e), Some(h)) => {
            if h < e {
                h
            } else {
                e
            }
        }
        (Some(e), None) => e,
        (None, Some(h)) => h,
        (None, None) => now_ms,
    };
    let (fy, fm, fd) = utc_ms_to_local_ymd(first_session_ms);
    stats.first_session_ms = first_session_ms;
    stats.first_session_formatted = format_date_long(fy, fm, fd);
    stats.days_since_first_session = (ymd_to_day_number(
        now_local_ymd.0,
        now_local_ymd.1,
        now_local_ymd.2,
    ) - ymd_to_day_number(fy, fm, fd))
    .max(0);
    let (max_streak, current_streak, max_streak_days) =
        calculate_streaks(&stats.daily_activity, year, now_local_ymd, false);
    stats.max_streak = max_streak;
    stats.current_streak = current_streak;
    stats.max_streak_days = max_streak_days;
    Some(stats)
}

fn load_binary_cache_map(mut r: BinReader<'_>) -> FxHashMap<String, FileRolloutSummary> {
    let mut map = FxHashMap::default();
    let Some(model_count) = r.read_u32() else {
        return map;
    };
    let mut global_models: Vec<&str> = Vec::with_capacity(model_count.min(4096) as usize);
    for _ in 0..model_count {
        let Some(s) = r.read_str() else {
            return FxHashMap::default();
        };
        global_models.push(s);
    }
    let Some(file_count) = r.read_u32() else {
        return FxHashMap::default();
    };
    map.reserve(file_count.min(100_000) as usize);

    for _ in 0..file_count {
        let Some(_rec_body_len) = r.read_u32() else {
            return FxHashMap::default();
        };
        let Some(path_str) = r.read_str().map(str::to_string) else {
            return FxHashMap::default();
        };
        let Some(size) = r.read_u64() else {
            return FxHashMap::default();
        };
        let Some(mtime_100ns) = r.read_u64() else {
            return FxHashMap::default();
        };
        let Some(cwd) = r.read_opt_str().map(|o| o.map(str::to_string)) else {
            return FxHashMap::default();
        };
        let Some(session_id) = r.read_opt_str().map(|o| o.map(str::to_string)) else {
            return FxHashMap::default();
        };
        let Some(forked_from_id) = r.read_opt_str().map(|o| o.map(str::to_string)) else {
            return FxHashMap::default();
        };
        let Some(has_sdate) = r.read_u8() else {
            return FxHashMap::default();
        };
        let session_date_ms = if has_sdate != 0 {
            Some(match r.read_i64() {
                Some(v) => v,
                None => return FxHashMap::default(),
            })
        } else {
            None
        };

        let Some(msg_len) = r.read_u32() else {
            return FxHashMap::default();
        };
        let mut user_messages = Vec::with_capacity(msg_len.min(65536) as usize);
        for _ in 0..msg_len {
            let Some(ts_ms) = r.read_i64() else {
                return FxHashMap::default();
            };
            let Some(has_id) = r.read_u8() else {
                return FxHashMap::default();
            };
            let Some(sig) = r.read_str().map(str::to_string) else {
                return FxHashMap::default();
            };
            let id = match has_id {
                1 => Some(sig.clone()),
                2 => match r.read_str() {
                    Some(s) => Some(s.to_string()),
                    None => return FxHashMap::default(),
                },
                _ => None,
            };
            user_messages.push(RawUserMessage {
                ts_ms,
                id,
                signature: sig,
            });
        }

        let Some(ev_len) = r.read_u32() else {
            return FxHashMap::default();
        };
        let mut local_models: Vec<String> = Vec::with_capacity(4);
        let mut events = Vec::with_capacity(ev_len.min(262_144) as usize);
        for _ in 0..ev_len {
            let Some(ts_ms) = r.read_i64() else {
                return FxHashMap::default();
            };
            let Some(g_idx) = r.read_u16() else {
                return FxHashMap::default();
            };
            let Some(used_fp_b) = r.read_u8() else {
                return FxHashMap::default();
            };
            let Some(&m_str) = global_models.get(g_idx as usize) else {
                return FxHashMap::default();
            };
            let l_idx = match local_models.iter().position(|x| x == m_str) {
                Some(i) => i as u16,
                None => {
                    let i = local_models.len();
                    local_models.push(m_str.to_string());
                    i as u16
                }
            };
            let Some(input_tokens) = r.read_var_u64() else {
                return FxHashMap::default();
            };
            let Some(cached_input_tokens) = r.read_var_u64() else {
                return FxHashMap::default();
            };
            let Some(cache_write_tokens) = r.read_var_u64() else {
                return FxHashMap::default();
            };
            let Some(output_tokens) = r.read_var_u64() else {
                return FxHashMap::default();
            };
            let Some(reasoning_output_tokens) = r.read_var_u64() else {
                return FxHashMap::default();
            };
            let Some(total_tokens) = r.read_var_u64() else {
                return FxHashMap::default();
            };
            events.push(CompactFileEvent {
                ts_ms,
                input_tokens,
                cached_input_tokens,
                cache_write_tokens,
                output_tokens,
                reasoning_output_tokens,
                total_tokens,
                local_model_idx: l_idx,
                used_filepath_key: used_fp_b != 0,
            });
        }

        map.insert(
            path_str.clone(),
            FileRolloutSummary {
                path_str,
                size,
                mtime_100ns,
                cwd,
                session_id,
                forked_from_id,
                session_date_ms,
                local_models,
                user_messages,
                events,
            },
        );
    }
    map
}

fn save_binary_cache(
    cache_dir: &Path,
    summaries: &[FileRolloutSummary],
    snap: &mut CachedYearSnapshot,
) {
    let mut model_map: FxHashMap<&str, u16> = FxHashMap::default();
    let mut models: Vec<&str> = Vec::new();
    for s in summaries {
        for m in &s.local_models {
            if !model_map.contains_key(m.as_str()) {
                let idx = models.len() as u16;
                models.push(m.as_str());
                model_map.insert(m.as_str(), idx);
            }
        }
    }

    let mut out = Vec::with_capacity(4 * 1024 * 1024);
    out.extend_from_slice(CACHE_MAGIC);
    out.extend_from_slice(&CACHE_VERSION.to_le_bytes());
    let snap_offset_pos = out.len();
    out.extend_from_slice(&0u64.to_le_bytes()); // placeholder for snap_offset
    out.extend_from_slice(&(models.len() as u32).to_le_bytes());
    for m in &models {
        write_bin_str(&mut out, m);
    }
    out.extend_from_slice(&(summaries.len() as u32).to_le_bytes());

    let mut last_day = i64::MIN;
    let mut write_timestamp = |out: &mut Vec<u8>, ms: i64| {
        out.extend_from_slice(&ms.to_le_bytes());
        let day = ms.div_euclid(86_400_000);
        if day == last_day {
            return;
        }
        last_day = day;
        let (year, month, date) = crate::dates::day_number_to_ymd(day);
        let mut include = |y| {
            if (0..=9999).contains(&y) {
                snap.zone_keys.entry(y).or_insert_with(|| annual_zone_key(y));
            }
        };
        include(year);
        // UTC and wall time can straddle New Year. Local parsing also probes the prior day.
        match (month, date) {
            (1, 1..=2) => include(year - 1),
            (12, 30..=31) => include(year + 1),
            _ => {}
        }
    };

    for s in summaries {
        let len_pos = out.len();
        out.extend_from_slice(&0u32.to_le_bytes()); // placeholder for rec_body_len
        let body_start = out.len();

        write_bin_str(&mut out, &s.path_str);
        out.extend_from_slice(&s.size.to_le_bytes());
        out.extend_from_slice(&s.mtime_100ns.to_le_bytes());
        write_bin_opt_str(&mut out, s.cwd.as_deref());
        write_bin_opt_str(&mut out, s.session_id.as_deref());
        write_bin_opt_str(&mut out, s.forked_from_id.as_deref());
        if let Some(sd) = s.session_date_ms {
            out.push(1);
            write_timestamp(&mut out, sd);
        } else {
            out.push(0);
        }

        out.extend_from_slice(&(s.user_messages.len() as u32).to_le_bytes());
        for m in &s.user_messages {
            write_timestamp(&mut out, m.ts_ms);
            match m.id.as_deref() {
                Some(id_s) if id_s == m.signature => {
                    out.push(1);
                    write_bin_str(&mut out, &m.signature);
                }
                Some(id_s) => {
                    out.push(2);
                    write_bin_str(&mut out, &m.signature);
                    write_bin_str(&mut out, id_s);
                }
                None => {
                    out.push(0);
                    write_bin_str(&mut out, &m.signature);
                }
            }
        }

        out.extend_from_slice(&(s.events.len() as u32).to_le_bytes());
        for ev in &s.events {
            write_timestamp(&mut out, ev.ts_ms);
            let m_name = s.local_models[ev.local_model_idx as usize].as_str();
            let g_idx = model_map[m_name];
            out.extend_from_slice(&g_idx.to_le_bytes());
            out.push(if ev.used_filepath_key { 1 } else { 0 });
            write_var_u64(&mut out, ev.input_tokens);
            write_var_u64(&mut out, ev.cached_input_tokens);
            write_var_u64(&mut out, ev.cache_write_tokens);
            write_var_u64(&mut out, ev.output_tokens);
            write_var_u64(&mut out, ev.reasoning_output_tokens);
            write_var_u64(&mut out, ev.total_tokens);
        }

        let body_len = (out.len() - body_start) as u32;
        out[len_pos..len_pos + 4].copy_from_slice(&body_len.to_le_bytes());
    }

    if let Ok(snap_json) = serde_json::to_string(snap) {
        let snap_offset = out.len() as u64;
        out[snap_offset_pos..snap_offset_pos + 8].copy_from_slice(&snap_offset.to_le_bytes());
        write_bin_str(&mut out, &snap_json);
    }

    let _ = write_cache(&cache_dir.join(CACHE_FILENAME), |f| f.write_all(&out));
}

#[inline]
fn write_bin_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

#[inline]
fn write_bin_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(val) => {
            out.push(1);
            write_bin_str(out, val);
        }
        None => out.push(0),
    }
}

#[inline]
fn write_var_u64(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[derive(Clone, Copy)]
struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    #[inline]
    fn read_exact(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return None;
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Some(s)
    }

    #[inline]
    fn read_u8(&mut self) -> Option<u8> {
        Some(self.read_exact(1)?[0])
    }

    #[inline]
    fn read_u16(&mut self) -> Option<u16> {
        let b = self.read_exact(2)?;
        Some(u16::from_le_bytes([b[0], b[1]]))
    }

    #[inline]
    fn read_u32(&mut self) -> Option<u32> {
        let b = self.read_exact(4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    fn read_u64(&mut self) -> Option<u64> {
        let b = self.read_exact(8)?;
        Some(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    fn read_i64(&mut self) -> Option<i64> {
        let b = self.read_exact(8)?;
        Some(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    fn read_str(&mut self) -> Option<&'a str> {
        let len = self.read_u32()? as usize;
        let b = self.read_exact(len)?;
        std::str::from_utf8(b).ok()
    }

    #[inline]
    fn read_opt_str(&mut self) -> Option<Option<&'a str>> {
        let tag = self.read_u8()?;
        if tag == 0 {
            Some(None)
        } else {
            Some(Some(self.read_str()?))
        }
    }

    #[inline]
    fn read_var_u64(&mut self) -> Option<u64> {
        let mut acc = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            acc |= ((b & 0x7F) as u64) << shift;
            if (b & 0x80) == 0 {
                return Some(acc);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
    }
}

// ============================================================================
// Pricing & Model Display Formatting
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BillingScope {
    Session,
    Request,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PricingTier {
    input: f64,
    cached: f64,
    output: f64,
}

#[derive(Debug, Clone, Copy)]
struct LocalPricingEntry {
    base: PricingTier,
    long_context: Option<PricingTier>,
    scope: BillingScope,
}

fn lookup_exact_local_pricing(key: &str) -> Option<LocalPricingEntry> {
    use BillingScope::{Request, Session};
    let p = match key {
        "gpt-5" | "gpt-5.1-codex-max" | "gpt-5.1" | "gpt-5.1-codex" | "gpt-5-codex" => {
            LocalPricingEntry {
                base: PricingTier { input: 1.25, cached: 0.125, output: 10.0 },
                long_context: None,
                scope: Request,
            }
        }
        "gpt-5.2" | "gpt-5.2-codex" | "gpt-5.3-codex" => LocalPricingEntry {
            base: PricingTier { input: 1.75, cached: 0.175, output: 14.0 },
            long_context: None,
            scope: Request,
        },
        "gpt-5.1-codex-mini" => LocalPricingEntry {
            base: PricingTier { input: 0.25, cached: 0.025, output: 2.0 },
            long_context: None,
            scope: Request,
        },
        "gpt-5.4" => LocalPricingEntry {
            base: PricingTier { input: 2.5, cached: 0.25, output: 15.0 },
            long_context: Some(PricingTier { input: 5.0, cached: 0.5, output: 22.5 }),
            scope: Session,
        },
        "gpt-5.4-mini" => LocalPricingEntry {
            base: PricingTier { input: 0.75, cached: 0.075, output: 4.5 },
            long_context: None,
            scope: Request,
        },
        "gpt-5.5" => LocalPricingEntry {
            base: PricingTier { input: 5.0, cached: 0.5, output: 30.0 },
            long_context: None,
            scope: Request,
        },
        "gpt-6.2-astra" | "gpt-6.3-astra" => LocalPricingEntry {
            base: PricingTier { input: 8.0, cached: 0.4, output: 40.0 },
            long_context: Some(PricingTier { input: 16.0, cached: 0.8, output: 60.0 }),
            scope: Request,
        },
        "gpt-6.2-sol" => LocalPricingEntry {
            base: PricingTier { input: 2.0, cached: 0.1, output: 10.0 },
            long_context: Some(PricingTier { input: 4.0, cached: 0.2, output: 15.0 }),
            scope: Request,
        },
        "gpt-5.6-sol" => LocalPricingEntry {
            base: PricingTier { input: 4.0, cached: 0.4, output: 20.0 },
            long_context: Some(PricingTier { input: 8.0, cached: 0.8, output: 30.0 }),
            scope: Request,
        },
        "gpt-5.6-terra" => LocalPricingEntry {
            base: PricingTier { input: 2.0, cached: 0.2, output: 12.0 },
            long_context: Some(PricingTier { input: 4.0, cached: 0.4, output: 18.0 }),
            scope: Request,
        },
        "gpt-5.6-luna" => LocalPricingEntry {
            base: PricingTier { input: 0.2, cached: 0.02, output: 1.2 },
            long_context: Some(PricingTier { input: 0.4, cached: 0.04, output: 1.8 }),
            scope: Request,
        },
        "gpt-6-astra" => LocalPricingEntry {
            base: PricingTier { input: 10.0, cached: 1.0, output: 50.0 },
            long_context: Some(PricingTier { input: 20.0, cached: 2.0, output: 75.0 }),
            scope: Request,
        },
        "gpt-6-sol" => LocalPricingEntry {
            base: PricingTier { input: 2.0, cached: 0.2, output: 10.0 },
            long_context: Some(PricingTier { input: 4.0, cached: 0.4, output: 15.0 }),
            scope: Request,
        },
        "gpt-6.1-sol" => LocalPricingEntry {
            base: PricingTier { input: 2.0, cached: 0.1, output: 10.0 },
            long_context: Some(PricingTier { input: 4.0, cached: 0.2, output: 15.0 }),
            scope: Request,
        },
        "gpt-6.1-terra" => LocalPricingEntry {
            base: PricingTier { input: 1.0, cached: 0.05, output: 5.0 },
            long_context: Some(PricingTier { input: 2.0, cached: 0.1, output: 7.5 }),
            scope: Request,
        },
        "gpt-6-luna" => LocalPricingEntry {
            base: PricingTier { input: 0.1, cached: 0.01, output: 0.5 },
            long_context: Some(PricingTier { input: 0.2, cached: 0.02, output: 0.75 }),
            scope: Request,
        },
        _ => return None,
    };
    Some(p)
}

fn model_alias(variant: &str) -> Option<&'static str> {
    match variant {
        "gpt-5-codex" => Some("gpt-5"),
        "gpt-5.6" | "gpt-daybreak-blue-latest" => Some("gpt-5.6-sol"),
        _ => None,
    }
}

fn strip_provider_prefix(model: &str) -> &str {
    for prefix in ["openai/", "azure/", "openrouter/openai/"] {
        if let Some(rest) = model.strip_prefix(prefix) {
            return rest;
        }
    }
    model
}

fn strip_snapshot_suffix(model: &str) -> &str {
    let b = model.as_bytes();
    if b.len() > 11 {
        let s = &b[b.len() - 11..];
        if s[0] == b'-'
            && s[1..5].iter().all(|c| c.is_ascii_digit())
            && s[5] == b'-'
            && s[6..8].iter().all(|c| c.is_ascii_digit())
            && s[8] == b'-'
            && s[9..11].iter().all(|c| c.is_ascii_digit())
        {
            return &model[..b.len() - 11];
        }
    }
    model
}

fn find_local_pricing(model: &str) -> Option<LocalPricingEntry> {
    let normalized = strip_provider_prefix(model);
    let snapshot_base = strip_snapshot_suffix(normalized);

    for variant in [model, normalized, snapshot_base] {
        if variant.is_empty() {
            continue;
        }
        if let Some(rec) = lookup_exact_local_pricing(variant) {
            return Some(rec);
        }
        if let Some(alias) = model_alias(variant) {
            if let Some(rec) = lookup_exact_local_pricing(alias) {
                return Some(rec);
            }
        }
    }
    None
}

fn get_model_pricing(model: &str, long_context: bool) -> Option<PricingTier> {
    let rec = find_local_pricing(model)?;
    if long_context {
        if let Some(lc) = rec.long_context {
            return Some(lc);
        }
    }
    Some(rec.base)
}

fn get_long_context_billing_scope(model: &str) -> BillingScope {
    find_local_pricing(model)
        .map(|r| r.scope)
        .unwrap_or(BillingScope::Request)
}

#[inline]
fn calculate_cost_usd(
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    pricing: PricingTier,
) -> f64 {
    let cached_input = cached_input_tokens.min(input_tokens);
    let remaining_input = input_tokens.saturating_sub(cached_input);
    let cache_write = cache_write_tokens.min(remaining_input);
    let non_cached_input = remaining_input - cache_write;

    let input_cost = (non_cached_input as f64 / MILLION) * pricing.input;
    let cached_cost = (cached_input as f64 / MILLION) * pricing.cached;
    let output_cost = (output_tokens as f64 / MILLION) * pricing.output;
    input_cost + cached_cost + output_cost
}

pub fn get_codex_model_display_name(model_id: &str) -> String {
    let formatted: String = model_id
        .split(['-', '_'])
        .map(|part| {
            if part.bytes().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                part.to_string()
            } else if part.eq_ignore_ascii_case("gpt") {
                "GPT".to_string()
            } else {
                let mut chars = part.chars();
                match chars.next() {
                    Some(first) => {
                        let mut s = first.to_uppercase().to_string();
                        s.push_str(chars.as_str());
                        s
                    }
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    normalize_gpt_casing(&formatted)
}

fn normalize_gpt_casing(name: &str) -> String {
    let bytes = name.as_bytes();
    let mut out = String::with_capacity(name.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let prev_is_word = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if !prev_is_word && i + 3 <= bytes.len() && bytes[i..i + 3].eq_ignore_ascii_case(b"gpt") {
            let next_ok = if i + 3 == bytes.len() {
                true
            } else {
                let nc = bytes[i + 3];
                !(nc.is_ascii_alphanumeric() || nc == b'_') || nc == b'-' || nc.is_ascii_digit()
            };
            if next_ok {
                out.push_str("GPT");
                i += 3;
                continue;
            }
        }
        let ch = name[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// ============================================================================
// Zero-Allocation Pass 2 over Borrowed `SessionView<'a>`
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TokenSig {
    model_sym: u16,
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
    total: u64,
}

#[derive(Debug, Clone, Copy)]
struct YearEvent {
    session_key_sym: u32,
    model_sym: u16,
    ts_ms: i64,
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    reasoning_output_tokens: u64,
    total_tokens: u64,
}

struct YearSession<'a> {
    file_path: &'a str,
    cwd: Option<&'a str>,
    session_id: Option<&'a str>,
    forked_from_id: Option<&'a str>,
    session_date_ms: Option<i64>,
    has_year_activity: bool,
    user_messages: Vec<BorrowedUserMsg<'a>>,
    msg_sigs: Vec<&'a str>,
    events: Vec<YearEvent>,
    tok_sigs: Vec<TokenSig>,
}

struct CwdDedupIndex<'a> {
    msg_by_prefix: FxHashMap<(u64, u64, u64), Vec<Vec<&'a str>>>,
    tok_by_prefix: FxHashMap<[TokenSig; 3], Vec<Vec<TokenSig>>>,
}

#[inline]
fn hash_str_fast(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    s.hash(&mut h);
    h.finish()
}

#[inline]
fn msg_prefix_key(sigs: &[&str]) -> Option<(u64, u64, u64)> {
    if sigs.len() < FORK_PREFIX_MIN_MATCH {
        return None;
    }
    Some((
        hash_str_fast(sigs[0]),
        hash_str_fast(sigs[1]),
        hash_str_fast(sigs[2]),
    ))
}

#[inline]
fn tok_prefix_key(sigs: &[TokenSig]) -> Option<[TokenSig; 3]> {
    if sigs.len() < FORK_PREFIX_MIN_MATCH {
        return None;
    }
    Some([sigs[0], sigs[1], sigs[2]])
}

#[inline]
fn common_prefix_len<T: PartialEq>(a: &[T], b: &[T]) -> usize {
    let lim = a.len().min(b.len());
    let mut i = 0;
    while i < lim && a[i] == b[i] {
        i += 1;
    }
    i
}

#[inline]
fn find_largest_prefix_overlap<T: PartialEq>(seq: &[T], cands: &[Vec<T>]) -> usize {
    let mut best = 0usize;
    for cand in cands {
        if cand.is_empty() {
            continue;
        }
        let ov = common_prefix_len(seq, cand);
        if ov > best {
            best = ov;
            if best == seq.len() {
                return best;
            }
        }
    }
    best
}

#[inline]
fn should_apply_fork_dedup(overlap: usize, seq_len: usize) -> bool {
    if overlap < FORK_PREFIX_MIN_MATCH {
        return false;
    }
    if seq_len <= 4 {
        return overlap == seq_len;
    }
    true
}

fn read_history_first_prompt_ms(codex_root: &Path) -> Option<i64> {
    #[derive(Deserialize)]
    struct HistLine {
        ts: Option<f64>,
    }
    let path = codex_root.join("history.jsonl");
    let mut f = open_shared_seq(&path).ok()?;
    let mut raw = String::new();
    f.read_to_string(&mut raw).ok()?;
    let mut min_ts: Option<f64> = None;
    for line in raw.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<HistLine>(trimmed) else {
            continue;
        };
        let Some(ts) = entry.ts else {
            continue;
        };
        if !ts.is_finite() || ts == 0.0 {
            continue;
        }
        min_ts = Some(match min_ts {
            Some(prev) if prev <= ts => prev,
            _ => ts,
        });
    }
    min_ts.map(|ts| (ts * 1000.0).trunc() as i64)
}

fn compare_filepath_locale_like(a: &str, b: &str) -> std::cmp::Ordering {
    for (ca, cb) in a.bytes().zip(b.bytes()) {
        let la = ca.to_ascii_lowercase();
        let lb = cb.to_ascii_lowercase();
        if la != lb {
            return la.cmp(&lb);
        }
    }
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn compute_stats_from_views<'a>(
    year: i32,
    now_ms: i64,
    codex_root: &Path,
    views: Vec<SessionView<'a>>,
    rates: &mut crate::rates::Usage,
) -> (UnifiedCardStats, Option<i64>) {
    let now_local_ymd = utc_ms_to_local_ymd(now_ms);

    let mut model_intern: FxHashMap<&'a str, u16> = FxHashMap::default();
    let mut models_by_sym: Vec<&'a str> = Vec::with_capacity(16);

    let mut session_key_intern: FxHashMap<&'a str, u32> =
        FxHashMap::with_capacity_and_hasher(views.len() + 16, Default::default());
    let mut next_skey_sym = 0u32;

    let mut sessions: Vec<YearSession<'a>> = Vec::with_capacity(views.len());

    for v in views {
        let default_key = v.session_id.unwrap_or(v.path_str);
        let default_skey_sym = match session_key_intern.get(default_key) {
            Some(&id) => id,
            None => {
                let id = next_skey_sym;
                next_skey_sym += 1;
                session_key_intern.insert(default_key, id);
                id
            }
        };
        let mut filepath_skey_sym: Option<u32> = None;

        let mut year_msgs = Vec::new();
        let mut msg_sigs = Vec::new();
        for m in v.user_messages {
            if utc_ms_to_local_ymd(m.ts_ms).0 == year {
                msg_sigs.push(m.signature);
                year_msgs.push(m);
            }
        }

        let mut year_events = Vec::new();
        let mut tok_sigs = Vec::new();
        for (ts_ms, m_str, used_fp, inp, cached, cw, out, reas, tot) in v.events {
            if utc_ms_to_local_ymd(ts_ms).0 == year {
                let msym = match model_intern.get(m_str) {
                    Some(&id) => id,
                    None => {
                        let id = models_by_sym.len() as u16;
                        models_by_sym.push(m_str);
                        model_intern.insert(m_str, id);
                        id
                    }
                };
                tok_sigs.push(TokenSig {
                    model_sym: msym,
                    input: inp,
                    cached,
                    cache_write: cw,
                    output: out,
                    reasoning: reas,
                    total: tot,
                });
                let skey_sym = if used_fp {
                    match filepath_skey_sym {
                        Some(id) => id,
                        None => {
                            let id = match session_key_intern.get(v.path_str) {
                                Some(&existing) => existing,
                                None => {
                                    let fresh = next_skey_sym;
                                    next_skey_sym += 1;
                                    session_key_intern.insert(v.path_str, fresh);
                                    fresh
                                }
                            };
                            filepath_skey_sym = Some(id);
                            id
                        }
                    }
                } else {
                    default_skey_sym
                };

                year_events.push(YearEvent {
                    session_key_sym: skey_sym,
                    model_sym: msym,
                    ts_ms,
                    input_tokens: inp,
                    cached_input_tokens: cached,
                    cache_write_tokens: cw,
                    output_tokens: out,
                    reasoning_output_tokens: reas,
                    total_tokens: tot,
                });
            }
        }

        let has_year_activity = !year_msgs.is_empty() || !year_events.is_empty();
        sessions.push(YearSession {
            file_path: v.path_str,
            cwd: v.cwd,
            session_id: v.session_id,
            forked_from_id: v.forked_from_id,
            session_date_ms: v.session_date_ms,
            has_year_activity,
            user_messages: year_msgs,
            msg_sigs,
            events: year_events,
            tok_sigs,
        });
    }

    sessions.sort_by(|a, b| match (a.session_date_ms, b.session_date_ms) {
        (Some(ta), Some(tb)) if ta != tb => ta.cmp(&tb),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        _ => compare_filepath_locale_like(a.file_path, b.file_path),
    });

    let mut kept_events: Vec<YearEvent> = Vec::with_capacity(sessions.len() * 32);
    let mut daily_activity: BTreeMap<String, u64> = BTreeMap::new();
    let mut daily_insertion_order: Vec<String> = Vec::with_capacity(366);
    let mut projects: FxHashSet<&'a str> = FxHashSet::default();
    let mut seen_message_ids: FxHashSet<&'a str> = FxHashSet::default();
    let mut total_messages = 0u64;
    let mut total_sessions = 0u64;
    let mut earliest_session_date_ms: Option<i64> = None;

    let mut sessions_by_id: FxHashMap<&'a str, (Vec<&'a str>, Vec<TokenSig>)> =
        FxHashMap::with_capacity_and_hasher(sessions.len(), Default::default());
    let mut prior_by_cwd: FxHashMap<&'a str, CwdDedupIndex<'a>> = FxHashMap::default();

    for sess in sessions {
        if let Some(sd) = sess.session_date_ms {
            earliest_session_date_ms = Some(match earliest_session_date_ms {
                Some(prev) => prev.min(sd),
                None => sd,
            });
        }

        if sess.has_year_activity {
            total_sessions += 1;
            if let Some(c) = sess.cwd {
                if !c.is_empty() {
                    projects.insert(c);
                }
            }
        }

        let mut msg_start = 0usize;
        let mut tok_start = 0usize;

        let parent = sess
            .forked_from_id
            .and_then(|fid| sessions_by_id.get(fid));

        if let Some((parent_msgs, parent_toks)) = parent {
            msg_start = common_prefix_len(&sess.msg_sigs, parent_msgs);
            tok_start = common_prefix_len(&sess.tok_sigs, parent_toks);
        } else if let Some(cwd) = sess.cwd {
            if !cwd.is_empty() {
                let entry = prior_by_cwd.entry(cwd).or_insert_with(|| CwdDedupIndex {
                    msg_by_prefix: FxHashMap::default(),
                    tok_by_prefix: FxHashMap::default(),
                });

                if let Some(mpk) = msg_prefix_key(&sess.msg_sigs) {
                    if let Some(cands) = entry.msg_by_prefix.get(&mpk) {
                        let ov = find_largest_prefix_overlap(&sess.msg_sigs, cands);
                        if should_apply_fork_dedup(ov, sess.msg_sigs.len()) {
                            msg_start = ov;
                        }
                    }
                }
                if let Some(tpk) = tok_prefix_key(&sess.tok_sigs) {
                    if let Some(cands) = entry.tok_by_prefix.get(&tpk) {
                        let ov = find_largest_prefix_overlap(&sess.tok_sigs, cands);
                        if should_apply_fork_dedup(ov, sess.tok_sigs.len()) {
                            tok_start = ov;
                        }
                    }
                }

                if let Some(mpk) = msg_prefix_key(&sess.msg_sigs) {
                    entry
                        .msg_by_prefix
                        .entry(mpk)
                        .or_default()
                        .push(sess.msg_sigs.clone());
                }
                if let Some(tpk) = tok_prefix_key(&sess.tok_sigs) {
                    entry
                        .tok_by_prefix
                        .entry(tpk)
                        .or_default()
                        .push(sess.tok_sigs.clone());
                }
            }
        }

        for msg in sess.user_messages.into_iter().skip(msg_start) {
            if let Some(id_s) = msg.id {
                if !seen_message_ids.insert(id_s) {
                    continue;
                }
            }
            total_messages += 1;
            let (ly, lm, ld) = utc_ms_to_local_ymd(msg.ts_ms);
            let dkey = format_date_key(ly, lm, ld);
            match daily_activity.get_mut(&dkey) {
                Some(cnt) => *cnt += 1,
                None => {
                    daily_insertion_order.push(dkey.clone());
                    daily_activity.insert(dkey, 1);
                }
            }
        }

        kept_events.extend(sess.events.into_iter().skip(tok_start));

        if let Some(sid) = sess.session_id {
            sessions_by_id.insert(sid, (sess.msg_sigs, sess.tok_sigs));
        }
    }

    kept_events.sort_by_key(|e| e.ts_ms);

    let model_count = models_by_sym.len();
    let scopes_by_sym: Vec<BillingScope> = models_by_sym
        .iter()
        .map(|m| get_long_context_billing_scope(m))
        .collect();

    struct ModelAcc {
        model_sym: u16,
        input_tokens: u64,
        cached_input_tokens: u64,
        output_tokens: u64,
        reasoning_tokens: u64,
        total_tokens: u64,
    }
    let mut model_slot: Vec<u32> = vec![u32::MAX; model_count];
    let mut model_accs: Vec<ModelAcc> = Vec::with_capacity(model_count);

    let mut total_input_tokens = 0u64;
    let mut total_cached_input_tokens = 0u64;
    let mut total_output_tokens = 0u64;
    let mut total_reasoning_tokens = 0u64;
    let mut total_tokens = 0u64;

    struct BillingGroupAcc {
        model_sym: u16,
        input_tokens: u64,
        cached_input_tokens: u64,
        cache_write_tokens: u64,
        output_tokens: u64,
        reasoning_tokens: u64,
        has_long_context: bool,
    }
    let mut billing_index: FxHashMap<u64, usize> =
        FxHashMap::with_capacity_and_hasher(4096, Default::default());
    let mut billing_groups: Vec<BillingGroupAcc> = Vec::with_capacity(4096);

    for ev in &kept_events {
        let ev_total = ev.total_tokens.max(ev.input_tokens + ev.output_tokens);
        rates.record(ev.ts_ms, models_by_sym[ev.model_sym as usize], ev_total, now_ms);

        total_input_tokens += ev.input_tokens;
        total_cached_input_tokens += ev.cached_input_tokens;
        total_output_tokens += ev.output_tokens;
        total_reasoning_tokens += ev.reasoning_output_tokens;
        total_tokens += ev_total;

        let msym_usize = ev.model_sym as usize;
        let midx = if model_slot[msym_usize] != u32::MAX {
            model_slot[msym_usize] as usize
        } else {
            let idx = model_accs.len();
            model_slot[msym_usize] = idx as u32;
            model_accs.push(ModelAcc {
                model_sym: ev.model_sym,
                input_tokens: 0,
                cached_input_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
                total_tokens: 0,
            });
            idx
        };
        let macc = &mut model_accs[midx];
        macc.input_tokens += ev.input_tokens;
        macc.cached_input_tokens += ev.cached_input_tokens;
        macc.output_tokens += ev.output_tokens;
        macc.reasoning_tokens += ev.reasoning_output_tokens;
        macc.total_tokens += ev_total;

        let has_long = ev.input_tokens > LONG_CONTEXT_INPUT_THRESHOLD;
        let bucket_kind: u64 = match scopes_by_sym[msym_usize] {
            BillingScope::Session => 0,
            BillingScope::Request => {
                if has_long {
                    2
                } else {
                    1
                }
            }
        };
        let bkey: u64 =
            ((ev.session_key_sym as u64) << 20) | ((ev.model_sym as u64) << 4) | bucket_kind;
        let bidx = match billing_index.get(&bkey) {
            Some(&i) => i,
            None => {
                let i = billing_groups.len();
                billing_groups.push(BillingGroupAcc {
                    model_sym: ev.model_sym,
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    cache_write_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    has_long_context: false,
                });
                billing_index.insert(bkey, i);
                i
            }
        };
        let bgrp = &mut billing_groups[bidx];
        bgrp.input_tokens += ev.input_tokens;
        bgrp.cached_input_tokens += ev.cached_input_tokens;
        bgrp.cache_write_tokens += ev.cache_write_tokens;
        bgrp.output_tokens += ev.output_tokens;
        bgrp.reasoning_tokens += ev.reasoning_output_tokens;
        if has_long {
            bgrp.has_long_context = true;
        }
    }

    let short_pricing: Vec<Option<PricingTier>> = models_by_sym
        .iter()
        .map(|m| get_model_pricing(m, false))
        .collect();
    let long_pricing: Vec<Option<PricingTier>> = models_by_sym
        .iter()
        .map(|m| get_model_pricing(m, true))
        .collect();

    let mut total_cost = 0.0f64;
    for grp in &billing_groups {
        if grp.input_tokens == 0
            && grp.cached_input_tokens == 0
            && grp.cache_write_tokens == 0
            && grp.output_tokens == 0
            && grp.reasoning_tokens == 0
        {
            continue;
        }
        let pricing_opt = if grp.has_long_context {
            long_pricing[grp.model_sym as usize]
        } else {
            short_pricing[grp.model_sym as usize]
        };
        let Some(pricing) = pricing_opt else {
            continue;
        };
        let cost = calculate_cost_usd(
            grp.input_tokens,
            grp.cached_input_tokens,
            grp.cache_write_tokens,
            grp.output_tokens,
            pricing,
        );
        if cost.is_finite() {
            total_cost += cost;
        }
    }

    let mut model_stats: Vec<ModelStat> = Vec::with_capacity(model_accs.len());
    let mut openai_provider_tokens = 0u64;
    let mut has_openai_provider = false;

    for macc in &model_accs {
        let tok_total = if macc.total_tokens > 0 {
            macc.total_tokens
        } else {
            macc.input_tokens + macc.output_tokens + macc.reasoning_tokens
        };
        if tok_total == 0 {
            continue;
        }
        has_openai_provider = true;
        openai_provider_tokens += tok_total;
        let mid_str = models_by_sym[macc.model_sym as usize];
        model_stats.push(ModelStat {
            id: mid_str.to_string(),
            name: get_codex_model_display_name(mid_str),
            provider_id: Some("openai".to_string()),
            count: tok_total,
            percentage: 0.0,
        });
    }

    let total_model_tokens: u64 = model_stats.iter().map(|m| m.count).sum();
    let pct_denom = if total_tokens > 0 {
        total_tokens
    } else {
        total_model_tokens
    };

    model_stats.sort_by(|a, b| b.count.cmp(&a.count));
    let top_models: Vec<ModelStat> = model_stats
        .into_iter()
        .take(3)
        .map(|mut m| {
            m.percentage = if pct_denom > 0 {
                (m.count as f64 / pct_denom as f64) * 100.0
            } else {
                0.0
            };
            m
        })
        .collect();

    let top_providers: Vec<ProviderStat> = if has_openai_provider {
        vec![ProviderStat {
            id: "openai".to_string(),
            name: "Openai".to_string(),
            count: openai_provider_tokens,
            percentage: if pct_denom > 0 {
                (openai_provider_tokens as f64 / pct_denom as f64) * 100.0
            } else {
                0.0
            },
        }]
    } else {
        Vec::new()
    };

    let mut weekday_counts = [0u64; 7];
    let mut max_day_key = String::new();
    let mut max_day_count = 0u64;
    for dkey in &daily_insertion_order {
        let cnt = daily_activity[dkey];
        if let Some((dy, dm, dd)) = parse_date_key(dkey) {
            weekday_counts[weekday_sun0(dy, dm, dd)] += cnt;
        }
        if cnt > max_day_count {
            max_day_count = cnt;
            max_day_key = dkey.clone();
        }
    }
    let most_active_day = make_most_active_day(&max_day_key, max_day_count);
    let weekday_activity = build_weekday_activity(weekday_counts);
    let (max_streak, current_streak, max_streak_days) =
        calculate_streaks(&daily_activity, year, now_local_ymd, false);

    let history_first_ms = read_history_first_prompt_ms(codex_root);
    let first_session_ms = match (earliest_session_date_ms, history_first_ms) {
        (Some(e), Some(h)) => {
            if h < e {
                h
            } else {
                e
            }
        }
        (Some(e), None) => e,
        (None, Some(h)) => h,
        (None, None) => now_ms,
    };
    let (fy, fm, fd) = utc_ms_to_local_ymd(first_session_ms);
    let first_session_formatted = format_date_long(fy, fm, fd);
    let days_since_first_session = (ymd_to_day_number(
        now_local_ymd.0,
        now_local_ymd.1,
        now_local_ymd.2,
    ) - ymd_to_day_number(fy, fm, fd))
    .max(0);

    let mut insights = Vec::with_capacity(4);
    if total_input_tokens > 0 {
        insights.push(InsightRow {
            label: "Input".to_string(),
            value: format!("{} tok", format_number_full(total_input_tokens)),
        });
    }
    if total_cached_input_tokens > 0 {
        insights.push(InsightRow {
            label: "Cache Read".to_string(),
            value: format!("{} tok", format_number_full(total_cached_input_tokens)),
        });
    }
    if total_output_tokens > 0 {
        insights.push(InsightRow {
            label: "Output".to_string(),
            value: format!("{} tok", format_number_full(total_output_tokens)),
        });
    }
    if total_reasoning_tokens > 0 {
        insights.push(InsightRow {
            label: "Reasoning".to_string(),
            value: format!("{} tok", format_number_full(total_reasoning_tokens)),
        });
    }

    (
        UnifiedCardStats {
            kind: CardKind::Codex,
            year,
            first_session_ms,
            first_session_formatted,
            days_since_first_session,
            total_sessions,
            total_messages,
            total_projects: projects.len() as u64,
            total_input_tokens,
            total_output_tokens,
            total_tokens,
            total_cache_read_tokens: total_cached_input_tokens,
            total_cache_write_tokens: 0,
            total_reasoning_tokens,
            total_tool_calls: 0,
            total_web_search_requests: 0,
            peak_context_window: 0,
            cache_hit_rate: 0.0,
            total_cost,
            has_usage_cost: total_cost > 0.0,
            top_models,
            top_providers,
            max_streak,
            current_streak,
            max_streak_days,
            daily_activity,
            most_active_day,
            weekday_activity,
            insights,
        },
        earliest_session_date_ms,
    )
}

pub fn collect_codex_stats(year: i32, opts: &CollectOptions) -> Result<UnifiedCardStats, String> {
    collect_with_rates(year, opts, None)
}

pub(crate) fn collect_with_rates(
    year: i32,
    opts: &CollectOptions,
    mut output: Option<&mut crate::rates::Usage>,
) -> Result<UnifiedCardStats, String> {
    let mut codex_root = resolve_codex_root(opts)
        .ok_or_else(|| "Unable to resolve Codex home directory".to_string())?;
    let now_ms = opts.effective_now_ms();
    let mut cache_dir = opts.effective_cache_dir();

    // Resolve once so every DirEntry path is scoped to the caller's working directory.
    if codex_root.is_relative() {
        match std::path::absolute(&codex_root) {
            Ok(root) => codex_root = root,
            Err(_) => cache_dir = None,
        }
    }
    let discovered = discover_all_rollout_files(&codex_root);

    let raw_cache_bytes = cache_dir
        .as_ref()
        .and_then(|dir| read_shared_bytes(&dir.join(CACHE_FILENAME)).ok());

    let cache = raw_cache_bytes.as_deref().and_then(read_zoned_cache);
    let mut cached_map = if let Some((records, snap)) = cache {
        // Stat-verified snapshot fast path with no event deserialization.
        if let Some(fast_stats) = try_fast_verified_snapshot(
            records,
            snap,
            &discovered,
            year,
            now_ms,
            &codex_root,
            output.as_deref_mut(),
        ) {
            return Ok(fast_stats);
        }
        // Same files on disk, different requested year or rates window.
        if let Some(borrowed_views) = try_borrow_exact_cache(records, &discovered) {
            let mut rates = crate::rates::Usage::default();
            let (stats, _) =
                compute_stats_from_views(year, now_ms, &codex_root, borrowed_views, &mut rates);
            if let Some(out) = output {
                *out = rates;
            }
            return Ok(stats);
        }
        load_binary_cache_map(records)
    } else {
        FxHashMap::default()
    };

    let mut summaries: Vec<Option<FileRolloutSummary>> = vec![None; discovered.len()];
    let mut uncached_indices: Vec<usize> = Vec::new();
    let prev_cached_count = cached_map.len();

    for (idx, item) in discovered.iter().enumerate() {
        if let Some(hit) = cached_map.remove(&item.path_str) {
            if hit.size == item.size && hit.mtime_100ns == item.mtime_100ns {
                summaries[idx] = Some(hit);
                continue;
            }
        }
        uncached_indices.push(idx);
    }

    let cache_dirty =
        !uncached_indices.is_empty() || !cached_map.is_empty() || prev_cached_count != discovered.len();

    if !uncached_indices.is_empty() {
        // LPT ordering: largest compressed/disk files start at t=0 on physical cores
        uncached_indices.sort_by(|&a, &b| discovered[b].size.cmp(&discovered[a].size));

        let next_pos = AtomicUsize::new(0);
        let worker_count = rayon::current_num_threads()
            .clamp(1, MAX_ZSTD_PHYSICAL_WORKERS)
            .min(uncached_indices.len());
        let parsed_slots: Mutex<Vec<(usize, FileRolloutSummary)>> =
            Mutex::new(Vec::with_capacity(uncached_indices.len()));
        let init_err: Mutex<Option<String>> = Mutex::new(None);

        (0..worker_count).into_par_iter().for_each(|_| {
            let mut scratch = match WorkerReusableScratch::new() {
                Ok(s) => s,
                Err(e) => {
                    *init_err.lock().unwrap() = Some(e);
                    return;
                }
            };
            let mut local_done = Vec::new();
            loop {
                let q = next_pos.fetch_add(1, Ordering::Relaxed);
                if q >= uncached_indices.len() {
                    break;
                }
                let orig_idx = uncached_indices[q];
                if let Some(summary) = scratch.parse_rollout(&discovered[orig_idx]) {
                    local_done.push((orig_idx, summary));
                }
            }
            if !local_done.is_empty() {
                parsed_slots.lock().unwrap().extend(local_done);
            }
        });

        if let Some(err) = init_err.into_inner().unwrap() {
            return Err(err);
        }

        for (orig_idx, summary) in parsed_slots.into_inner().unwrap() {
            summaries[orig_idx] = Some(summary);
        }
    }

    let final_summaries: Vec<FileRolloutSummary> = summaries.into_iter().flatten().collect();

    let views: Vec<SessionView<'_>> = final_summaries
        .iter()
        .map(|s| SessionView {
            path_str: s.path_str.as_str(),
            cwd: s.cwd.as_deref(),
            session_id: s.session_id.as_deref(),
            forked_from_id: s.forked_from_id.as_deref(),
            session_date_ms: s.session_date_ms,
            user_messages: s
                .user_messages
                .iter()
                .map(|m| BorrowedUserMsg {
                    ts_ms: m.ts_ms,
                    id: m.id.as_deref(),
                    signature: m.signature.as_str(),
                })
                .collect(),
            events: s
                .events
                .iter()
                .map(|ev| {
                    (
                        ev.ts_ms,
                        s.local_models[ev.local_model_idx as usize].as_str(),
                        ev.used_filepath_key,
                        ev.input_tokens,
                        ev.cached_input_tokens,
                        ev.cache_write_tokens,
                        ev.output_tokens,
                        ev.reasoning_output_tokens,
                        ev.total_tokens,
                    )
                })
                .collect(),
        })
        .collect();

    let mut rates = crate::rates::Usage::default();
    let (stats, earliest_session_date_ms) =
        compute_stats_from_views(year, now_ms, &codex_root, views, &mut rates);
    if let Some(out) = output { *out = rates.clone(); }

    if let Some(ref dir) = cache_dir {
        if cache_dirty {
            let mut snap = CachedYearSnapshot {
                rates: Some(rates),
                zone_keys: BTreeMap::from([(year, annual_zone_key(year))]),
                year,
                tz_probe: current_tz_probe(year),
                earliest_session_date_ms,
                base_stats: stats.clone(),
            };
            save_binary_cache(dir, &final_summaries, &mut snap);
        }
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_codex_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "codex-native-test-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(p.join("sessions/2026/09/20")).unwrap();
        p
    }

    fn jsonl_line(ts: &str, typ: &str, payload: serde_json::Value) -> String {
        serde_json::json!({
            "timestamp": ts,
            "type": typ,
            "payload": payload,
        })
        .to_string()
    }

    fn write_token_rollout(root: &Path, ts: &str, tokens: u64) {
        let archive = root.join("archived_sessions");
        fs::create_dir_all(&archive).unwrap();
        let line = jsonl_line(
            ts,
            "event_msg",
            serde_json::json!({
                "type": "token_count",
                "info": {"last_token_usage": {"input_tokens": tokens, "total_tokens": tokens}}
            }),
        );
        let mut file = File::create(archive.join("same.jsonl")).unwrap();
        writeln!(file, "{line}").unwrap();
        file.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();
    }

    #[test]
    fn cache_tracks_relative_roots_and_time_zones() {
        // Isolate both the working directory and libc's time zone from concurrent tests.
        const EXPECTED: &str = "AGENT_WRAPPED_TEST_CODEX_TOKENS";
        if let Ok(expected) = std::env::var(EXPECTED) {
            let year = std::env::var("AGENT_WRAPPED_TEST_CODEX_YEAR")
                .unwrap()
                .parse()
                .unwrap();
            let mut opts = CollectOptions {
                custom_root: Some("home".into()),
                cache_dir: Some("../cache".into()),
                no_cache: false,
                reference_now_ms: Some(1_790_251_200_000),
            };
            let cached = collect_codex_stats(year, &opts).unwrap();
            opts.no_cache = true;
            let fresh = collect_codex_stats(year, &opts).unwrap();
            assert_eq!(fresh.total_tokens, expected.parse::<u64>().unwrap());
            assert_eq!(cached, fresh);

            let root = std::path::absolute("home").unwrap();
            let files = discover_all_rollout_files(&root);
            let bytes = fs::read(Path::new("../cache").join(CACHE_FILENAME)).unwrap();
            let (records, snap) = read_zoned_cache(&bytes).unwrap();
            let warm = try_fast_verified_snapshot(
                records, snap, &files, year, opts.effective_now_ms(), &root, None,
            );
            assert_eq!(warm.unwrap(), fresh);
            return;
        }

        let temp = crate::common::files::PrivateDir::new().unwrap();
        let run = |dir: &str, zone: &str, year: i32, tokens: u64| {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "codex::tests::cache_tracks_relative_roots_and_time_zones",
                ])
                .current_dir(temp.path().join(dir))
                .env(EXPECTED, tokens.to_string())
                .env("AGENT_WRAPPED_TEST_CODEX_YEAR", year.to_string())
                .env("TZ", zone)
                .status()
                .unwrap();
            assert!(status.success(), "dir={dir}, TZ={zone}");
            assert!(temp.path().join("cache").join(CACHE_FILENAME).is_file());
        };
        // New York and Los Angeles agree on both date probes but not the year of this event.
        let ts = if cfg!(unix) {
            "2026-01-01T06:30:00Z"
        } else {
            "2026-06-01T12:00:00Z"
        };
        for (dir, tokens) in [("first", 100), ("second", 900)] {
            write_token_rollout(&temp.path().join(dir).join("home"), ts, tokens);
            run(dir, "America/New_York", 2026, tokens);
        }
        #[cfg(unix)]
        {
            run("second", "America/Los_Angeles", 2026, 0);
            // The 2026 offsets match, but Amman was one hour behind Riyadh in January 2021.
            let root = temp.path().join("older/home");
            write_token_rollout(&root, "2021-01-01T00:30:00", 100);
            run("older", "Asia/Riyadh", 2026, 0);
            run("older", "Asia/Amman", 2021, 100);
        }
    }

    #[test]
    fn cache_rejects_another_years_stale_local_timestamps() {
        let temp = crate::common::files::PrivateDir::new().unwrap();
        let root = temp.path();
        let cache = root.join("cache");
        let opts = CollectOptions {
            custom_root: Some(root.to_owned()),
            cache_dir: Some(cache.clone()),
            no_cache: false,
            reference_now_ms: Some(1_790_251_200_000),
        };
        write_token_rollout(root, "2021-01-01T00:30:00", 100);
        assert_eq!(collect_codex_stats(2026, &opts).unwrap().total_tokens, 0);
        let bytes = fs::read(cache.join(CACHE_FILENAME)).unwrap();
        let (records, mut snap) = read_zoned_cache(&bytes).unwrap();
        let mut summary = load_binary_cache_map(records).into_values().next().unwrap();
        assert_eq!(snap.zone_keys[&2026], annual_zone_key(2026));
        assert!(snap.zone_keys.contains_key(&2020));
        *snap.zone_keys.get_mut(&2021).unwrap() ^= 1;
        summary.events[0].ts_ms -= 3_600_000;
        let full = collect_codex_stats(2021, &CollectOptions { no_cache: true, ..opts.clone() })
            .unwrap();
        assert_eq!(full.total_tokens, 100);
        let mut totals = Vec::new();
        for partial in [false, true] {
            save_binary_cache(&cache, std::slice::from_ref(&summary), &mut snap);
            if partial {
                fs::write(root.join("archived_sessions/extra.jsonl"), b"{}\n").unwrap();
            }
            totals.push(collect_codex_stats(2021, &opts).unwrap().total_tokens);
        }
        assert_eq!(totals, [full.total_tokens; 2]);
    }

    #[test]
    fn cache_rejects_stale_zone_with_matching_date_probes() {
        let temp = crate::common::files::PrivateDir::new().unwrap();
        let root = temp.path();
        let cache = root.join("cache");
        let opts = CollectOptions {
            custom_root: Some(root.to_owned()),
            cache_dir: Some(cache.clone()),
            no_cache: false,
            reference_now_ms: Some(1_790_251_200_000),
        };
        write_token_rollout(root, "2026-01-01T00:30:00", 100);
        let fresh = collect_codex_stats(2026, &opts).unwrap();
        assert_eq!(fresh.total_tokens, 100);
        let bytes = fs::read(cache.join(CACHE_FILENAME)).unwrap();
        let (records, mut snap) = read_zoned_cache(&bytes).unwrap();
        let mut summary = load_binary_cache_map(records).into_values().next().unwrap();
        // An offset-free timestamp parsed in a different zone can fall in the previous year.
        summary.events[0].ts_ms = parse_js_date_ms("2025-12-31T21:30:00").unwrap();
        *snap.zone_keys.get_mut(&2026).unwrap() ^= 1;
        snap.base_stats.total_tokens = 0;
        let mut seed = || save_binary_cache(&cache, std::slice::from_ref(&summary), &mut snap);
        seed();
        assert!(read_zoned_cache(&fs::read(cache.join(CACHE_FILENAME)).unwrap()).is_none());
        assert_eq!(collect_codex_stats(2026, &opts).unwrap(), fresh);
        seed();
        let mut rates = crate::rates::Usage::default();
        let stats = collect_with_rates(2026, &opts, Some(&mut rates)).unwrap();
        assert_eq!(stats, fresh);
        seed();
        fs::write(root.join("archived_sessions/extra.jsonl"), b"{}\n").unwrap();
        assert_eq!(collect_codex_stats(2026, &opts).unwrap().total_tokens, 100);
    }

    #[test]
    fn test_fork_dedup_zstd_uuidv7_large_img_and_cache() {
        let root = make_temp_codex_dir("fork");
        let cache_dir = root.join("_cache");
        let day_dir = root.join("sessions/2026/09/20");
        let arch_dir = root.join("archived_sessions");
        fs::create_dir_all(&arch_dir).unwrap();

        let orig = "2026-09-20T12:00:00.000Z";
        let forked = "2026-09-22T12:00:00.000Z";

        // Include a >4 KB user message with a large simulated base64 image to exercise try_fast_large_user_message
        let fake_b64 = "A".repeat(8192);
        let parent_lines = [
            jsonl_line(orig, "session_meta", serde_json::json!({"id": "parent", "cwd": "/proj", "timestamp": orig})),
            jsonl_line(orig, "turn_context", serde_json::json!({"model": "gpt-6.2-astra"})),
            jsonl_line(orig, "response_item", serde_json::json!({
                "type": "message",
                "id": "msg_ctx",
                "role": "user",
                "content": [{"type": "input_text", "text": fake_b64}],
                "internal_chat_message_metadata_passthrough": {
                    "create_time": 1789905600.0,
                    "content_item_kinds": ["environments.environment_context"]
                }
            })),
            jsonl_line(orig, "response_item", serde_json::json!({
                "type": "message",
                "id": "msg_p1",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Actual prompt"},
                    {"type": "input_image", "image_url": format!("data:image/png;base64,{}", fake_b64)}
                ],
                "internal_chat_message_metadata_passthrough": {
                    "create_time": 1789905600.0,
                    "content_item_kinds": ["user.text", "user.image"]
                }
            })),
            jsonl_line(orig, "event_msg", serde_json::json!({
                "type": "token_count",
                "info": {"last_token_usage": {"input_tokens": 200_000, "cached_input_tokens": 100_000, "output_tokens": 20_000, "reasoning_output_tokens": 5_000, "total_tokens": 220_000}}
            })),
            jsonl_line(orig, "response_item", serde_json::json!({
                "type": "custom_tool_call_output",
                "id": "out1",
                "call_id": "c1",
                "output": "x".repeat(4096)
            })),
        ].join("\n");

        fs::write(day_dir.join("rollout-parent.jsonl"), &parent_lines).unwrap();
        let compressed_dup = zstd::encode_all(b"{}\n".as_slice(), 1).unwrap();
        fs::write(day_dir.join("rollout-parent.jsonl.zst"), compressed_dup).unwrap();

        let uuid_ms: u64 = 1790078400000; // 2026-09-22T12:00:00.000Z
        let hex_t = format!("{:012x}", uuid_ms);
        let uuidv7_id = format!("msg_{}-{}-7000-8000-000000000000", &hex_t[0..8], &hex_t[8..12]);

        let fork_lines = [
            jsonl_line(forked, "session_meta", serde_json::json!({"id": "child", "forked_from_id": "parent", "cwd": "/proj", "timestamp": forked})),
            jsonl_line(forked, "turn_context", serde_json::json!({"model": "gpt-6.2-astra"})),
            jsonl_line(forked, "response_item", serde_json::json!({
                "type": "message",
                "id": "msg_p1",
                "role": "user",
                "content": [{"type": "input_text", "text": "Actual prompt"}],
                "internal_chat_message_metadata_passthrough": {
                    "create_time": 1789905600.0,
                    "content_item_kinds": ["user.text", "user.image"]
                }
            })),
            jsonl_line(forked, "event_msg", serde_json::json!({
                "type": "token_count",
                "info": {"last_token_usage": {"input_tokens": 200_000, "cached_input_tokens": 100_000, "output_tokens": 20_000, "reasoning_output_tokens": 5_000, "total_tokens": 220_000}}
            })),
            jsonl_line(forked, "response_item", serde_json::json!({
                "type": "message",
                "id": uuidv7_id,
                "role": "user",
                "content": [{"type": "input_text", "text": "Follow-up"}]
            })),
            jsonl_line(forked, "event_msg", serde_json::json!({
                "type": "token_count",
                "info": {"last_token_usage": {"input_tokens": 300_000, "cached_input_tokens": 0, "output_tokens": 50_000, "reasoning_output_tokens": 0, "total_tokens": 350_000}}
            })),
        ].join("\n");

        let zst_bytes = zstd::encode_all(fork_lines.as_bytes(), 1).unwrap();
        fs::write(arch_dir.join("rollout-fork.jsonl.zst"), zst_bytes).unwrap();

        let opts = CollectOptions {
            custom_root: Some(root.clone()),
            cache_dir: Some(cache_dir.clone()),
            no_cache: false,
            reference_now_ms: Some(1790251200000),
        };

        let s1 = collect_codex_stats(2026, &opts).unwrap();
        assert_eq!(s1.total_sessions, 2);
        assert_eq!(s1.total_messages, 2);
        assert_eq!(s1.total_projects, 1);
        assert_eq!(s1.total_input_tokens, 500_000);
        assert_eq!(s1.total_cache_read_tokens, 100_000);
        assert_eq!(s1.total_output_tokens, 70_000);
        assert_eq!(s1.total_reasoning_tokens, 5_000);
        assert_eq!(s1.total_tokens, 570_000);
        assert!((s1.total_cost - 9.44).abs() < 1e-9);
        assert_eq!(s1.days_since_first_session, 4);

        // Warm 100%-exact-match borrowed cache path
        let s2 = collect_codex_stats(2026, &opts).unwrap();
        assert_eq!(s1, s2);

        // Partial cache hit after mutating 1 file
        let extra = format!(
            "\n{}",
            jsonl_line("2026-09-23T12:00:00.000Z", "response_item", serde_json::json!({
                "type": "message",
                "id": "msg_p3",
                "role": "user",
                "content": [{"type": "input_text", "text": "Third"}],
                "internal_chat_message_metadata_passthrough": {
                    "create_time": 1790164800.0,
                    "content_item_kinds": ["user.text"]
                }
            }))
        );
        fs::write(day_dir.join("rollout-parent.jsonl"), format!("{}{}", parent_lines, extra)).unwrap();
        let s3 = collect_codex_stats(2026, &opts).unwrap();
        assert_eq!(s3.total_messages, 3);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_pricing_tiers_and_scopes() {
        assert_eq!(get_long_context_billing_scope("gpt-5.4"), BillingScope::Session);
        assert_eq!(get_long_context_billing_scope("gpt-6.2-sol"), BillingScope::Request);
        assert_eq!(
            get_model_pricing("openai/gpt-6.2-astra-2026-11-01", true),
            Some(PricingTier { input: 16.0, cached: 0.8, output: 60.0 })
        );
        assert_eq!(get_model_pricing("gpt-6.1", false), None);
        assert_eq!(get_codex_model_display_name("gpt-6.2-astra"), "GPT 6.2 Astra");
    }

    #[test]
    fn test_gpt_6_3_astra_request_pricing() {
        let root = make_temp_codex_dir("astra");
        let ts = "2026-09-20T12:00:00.000Z";
        let model = "gpt-6.3-astra";
        let mut lines = vec![jsonl_line(ts, "turn_context", serde_json::json!({"model": model}))];
        for input in [272_000, 272_001] {
            lines.push(jsonl_line(ts, "event_msg", serde_json::json!({
                "type": "token_count",
                "info": {"last_token_usage": {
                    "input_tokens": input,
                    "cached_input_tokens": 200_000,
                    "output_tokens": 1_000,
                    "total_tokens": input + 1_000
                }}
            })));
        }
        fs::write(root.join("sessions/2026/09/20/astra.jsonl"), lines.join("\n")).unwrap();
        let opts = CollectOptions {
            custom_root: Some(root.clone()),
            no_cache: true,
            ..Default::default()
        };
        let stats = collect_codex_stats(2026, &opts).unwrap();
        let _ = fs::remove_dir_all(&root);

        assert_eq!(stats.top_models[0].name, "GPT 6.3 Astra");
        assert!((stats.total_cost - (0.696 + 1.372016)).abs() < 1e-9);
        assert_eq!(
            get_model_pricing("openai/gpt-6.3-astra-2026-12-10", true),
            Some(PricingTier { input: 16.0, cached: 0.8, output: 60.0 })
        );
    }

    #[test]
    fn truncated_zstd_requires_a_complete_frame_before_caching() {
        let temp = crate::common::files::PrivateDir::new().unwrap();
        let archive = temp.path().join("archived_sessions");
        fs::create_dir(&archive).unwrap();
        let path = archive.join("data.jsonl.zst");
        let encoded = zstd::stream::encode_all(b"{}\n".as_slice(), 1).unwrap();
        let mut worker = WorkerReusableScratch::new().unwrap();
        fs::write(&path, &encoded[..encoded.len() - 1]).unwrap();
        let item = discover_all_rollout_files(temp.path()).pop().unwrap();
        assert!(worker.parse_rollout(&item).is_none());
        fs::write(&path, &encoded).unwrap();
        assert!(worker.parse_rollout(&item).is_some());
    }

    #[test]
    fn sibling_rotation_and_symlink_filtering() {
        let temp = crate::common::files::PrivateDir::new().unwrap();
        let archive = temp.path().join("archived_sessions");
        fs::create_dir(&archive).unwrap();
        let plain = archive.join("plain.jsonl");
        let compressed = archive.join("plain.jsonl.zst");
        fs::write(&plain, b"{}\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&plain, archive.join("link.jsonl")).unwrap();
            symlink(&archive, temp.path().join("sessions")).unwrap();
        }
        let files = discover_all_rollout_files(temp.path());
        assert_eq!(files.len(), 1);
        fs::rename(&plain, &compressed).unwrap();
        let (_, zst, size, _) = open_with_sibling_fallback(&files[0]).unwrap();
        assert!(zst);
        assert_eq!(size, 3);
        let files = discover_all_rollout_files(temp.path());
        fs::rename(&compressed, &plain).unwrap();
        assert!(!open_with_sibling_fallback(&files[0]).unwrap().1);
    }

    #[test]
    fn test_check_codex_data_exists_archived_only() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "codex-archived-only-{}-{}",
            std::process::id(),
            nanos
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let opts = CollectOptions {
            custom_root: Some(root.clone()),
            cache_dir: None,
            no_cache: true,
            reference_now_ms: None,
        };
        assert!(!check_codex_data_exists(&opts));

        fs::create_dir_all(root.join("archived_sessions")).unwrap();
        assert!(check_codex_data_exists(&opts));

        let _ = fs::remove_dir_all(&root);
    }
}
