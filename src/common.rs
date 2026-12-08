use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CardKind {
    Cc,
    Codex,
    Antigravity,
}

impl CardKind {
    pub fn key(self) -> &'static str {
        match self {
            CardKind::Cc => "cc",
            CardKind::Codex => "codex",
            CardKind::Antigravity => "antigravity",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            CardKind::Cc => "Claude Code",
            CardKind::Codex => "Codex",
            CardKind::Antigravity => "Antigravity",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CollectOptions {
    pub custom_root: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub no_cache: bool,
    pub reference_now_ms: Option<i64>,
}

impl Default for CollectOptions {
    fn default() -> Self {
        let reference_now_ms = std::env::var("WRAPPED_NOW_MS")
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok());
        Self {
            custom_root: None,
            cache_dir: None,
            no_cache: false,
            reference_now_ms,
        }
    }
}

impl CollectOptions {
    pub fn effective_now_ms(&self) -> i64 {
        self.reference_now_ms.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        })
    }

    pub fn effective_cache_dir(&self) -> Option<PathBuf> {
        if self.no_cache {
            return None;
        }
        if let Some(ref dir) = self.cache_dir {
            return Some(dir.clone());
        }
        if let Ok(env_dir) = std::env::var("WRAPPED_CACHE_DIR") {
            let trimmed = env_dir.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|base| base.join("wrapped").join("cache"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeekdayActivity {
    pub counts: [u64; 7],
    pub most_active_day: usize,
    pub most_active_day_name: String,
    pub max_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MostActiveDay {
    pub date: String,
    pub count: u64,
    pub formatted_date: String,
    pub weekday_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelStat {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub count: u64,
    pub percentage: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStat {
    pub id: String,
    pub name: String,
    pub count: u64,
    pub percentage: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InsightRow {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedCardStats {
    pub kind: CardKind,
    pub year: i32,
    pub first_session_ms: i64,
    pub first_session_formatted: String,
    pub days_since_first_session: i64,
    pub total_sessions: u64,
    pub total_messages: u64,
    pub total_projects: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_cache_write_tokens: u64,
    pub total_reasoning_tokens: u64,
    pub total_tool_calls: u64,
    pub total_web_search_requests: u64,
    pub peak_context_window: u64,
    pub cache_hit_rate: f64,
    pub total_cost: f64,
    pub has_usage_cost: bool,
    pub top_models: Vec<ModelStat>,
    pub top_providers: Vec<ProviderStat>,
    pub max_streak: u64,
    pub current_streak: u64,
    pub max_streak_days: BTreeSet<String>,
    pub daily_activity: BTreeMap<String, u64>,
    pub most_active_day: Option<MostActiveDay>,
    pub weekday_activity: WeekdayActivity,
    pub insights: Vec<InsightRow>,
}

impl UnifiedCardStats {
    pub fn is_empty_for_cli(&self) -> bool {
        match self.kind {
            CardKind::Cc | CardKind::Codex => self.total_sessions == 0,
            CardKind::Antigravity => {
                self.total_sessions == 0 && self.total_tokens == 0 && self.total_messages == 0
            }
        }
    }
}

pub fn format_number_full(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn format_u128_commas(n: u128) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Matches `Intl.NumberFormat("en-US", { notation: "compact", maximumFractionDigits: 1 })`.
pub fn format_number_compact(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    let tiers: &[(f64, &str)] = &[
        (1_000_000_000_000.0, "T"),
        (1_000_000_000.0, "B"),
        (1_000_000.0, "M"),
        (1_000.0, "K"),
    ];
    for (idx, &(div, suffix)) in tiers.iter().enumerate() {
        if (n as f64) >= div {
            let scaled = (n as f64) / div;
            let rounded_tenths = (scaled * 10.0).round() / 10.0;
            if rounded_tenths >= 1000.0 && idx > 0 {
                let (next_div, next_suffix) = tiers[idx - 1];
                let next_scaled = ((n as f64) / next_div * 10.0).round() / 10.0;
                return format_compact_val(next_scaled, next_suffix);
            }
            return format_compact_val(rounded_tenths, suffix);
        }
    }
    n.to_string()
}

fn format_compact_val(val: f64, suffix: &str) -> String {
    let tenths = (val * 10.0).round() as u64;
    if tenths % 10 == 0 {
        format!("{}{}", tenths / 10, suffix)
    } else {
        format!("{}.{}{}", tenths / 10, tenths % 10, suffix)
    }
}

/// Matches `Intl.NumberFormat("en-US", { style: "currency", currency: "USD", minimumFractionDigits: 2, maximumFractionDigits: 2 })`.
pub fn format_cost_full(cost: f64) -> String {
    if !cost.is_finite() || cost <= 0.0 {
        return "$0.00".to_string();
    }
    // Round half-to-even or standard half-up to cents matching IEEE-754 toFixed(2)/Intl
    let cents = (cost * 100.0 + 1e-9).round() as u128;
    let dollars = cents / 100;
    let rem = cents % 100;
    format!("${}.{:02}", format_u128_commas(dollars), rem)
}
