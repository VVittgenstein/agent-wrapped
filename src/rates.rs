use crate::dates::{day_number_to_ymd, format_date_key, local_ms, ymd_to_day_number};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

const DAY: i64 = 86_400_000;
const MAX_CHART_DAYS: i64 = 360;
pub(crate) const LABELS: [&str; 4] = ["GPT", "Claude", "Gemini", "Total"];

pub(crate) fn zone_key(year: i32) -> u128 {
    let mut hash = 0u128;
    for day in ymd_to_day_number(year, 1, 1)..=ymd_to_day_number(year + 1, 1, 1) {
        let noon = day * DAY + DAY / 2;
        hash = hash.wrapping_mul(16777619) ^ (local_ms(noon) - noon) as u128;
    }
    hash
}

fn family(model: &str) -> Option<usize> {
    let id = model.rsplit(['/', ':']).next()?.as_bytes();
    LABELS[..3].iter().position(|prefix| {
        let n = prefix.len();
        id.get(..n)
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix.as_bytes()))
            && id
                .get(n)
                .is_none_or(|b| b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
    })
}

// Snapshots contain counts only. Elapsed seconds and smoothing change with every invocation.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Usage {
    pub days: BTreeMap<i64, [u64; 3]>,
    latest: i64,
    limited_to: Option<i64>,
}

impl Usage {
    pub fn record(&mut self, ts: i64, model: &str, tokens: u64, now: i64) {
        let Some(group) = family(model) else { return };
        if ts > now {
            self.limited_to = Some(now);
            return;
        }
        self.latest = self.latest.max(ts);
        let totals = self.days.entry(local_ms(ts).div_euclid(DAY)).or_default();
        totals[group] += tokens;
    }

    pub fn valid_at(&self, now: i64) -> bool {
        self.latest <= now && self.limited_to.is_none_or(|end| end == now)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Day {
    inferred_gap: bool,
    pub number: i64,
    pub seconds: f64,
    pub tokens: [Option<u64>; 4],
    pub raw: [Option<f64>; 4],
    pub smooth: [Option<f64>; 4],
    pub weights: [u8; 3],
}

impl Day {
    pub fn partial(&self) -> bool {
        self.tokens[3].is_some() && self.tokens[..3].contains(&None)
    }
}

pub(crate) struct Chart {
    pub days: Vec<Day>,
    pub first_usage: [usize; 3],
    pub year: i32,
    pub end_ms: i64,
}

// Find the first UTC instant of a local date. Consecutive midnights can be 23 or 25 hours apart.
fn midnight(day: i64) -> i64 {
    let target = day * DAY;
    let mut left = target - DAY;
    let mut right = target + DAY;
    while left < right {
        let mid = left + (right - left) / 2;
        if local_ms(mid) < target {
            left = mid + 1;
        } else {
            right = mid;
        }
    }
    right
}

pub(crate) fn collect(
    year: i32,
    now: i64,
    opts: [&crate::common::CollectOptions; 3],
) -> Result<Option<Chart>, String> {
    let ((cc, hints), (codex, agy)) = rayon::join(
        || crate::cc::collect_rates(year, opts[0], now),
        || {
            rayon::join(
                || crate::codex::collect_rates(year, opts[1], now),
                || crate::antigravity::collect_rates(year, opts[2], now),
            )
        },
    );
    Ok(Chart::build(year, now, [cc, codex?, agy?], hints))
}

impl Chart {
    fn build(year: i32, now: i64, sources: [Usage; 3], hints: BTreeSet<i64>) -> Option<Self> {
        let last = local_ms(now)
            .div_euclid(DAY)
            .min(ymd_to_day_number(year, 12, 31));
        let first = sources
            .iter()
            .filter_map(|s| s.days.keys().next().copied())
            .chain(hints.first().copied())
            .min()?
            .max(ymd_to_day_number(year, 1, 1))
            .max(last - (MAX_CHART_DAYS - 1));
        let mut days = Vec::new();
        let mut start = midnight(first);
        for number in first..=last {
            let end = midnight(number + 1).min(now);
            let seconds = (end - start) as f64 / 1000.0;
            start = end;
            let mut totals = [0u64; 3];
            let mut observed = false;
            for source in &sources {
                if let Some(row) = source.days.get(&number) {
                    observed = true;
                    for i in 0..3 {
                        totals[i] += row[i];
                    }
                }
            }
            let mut tokens = [None; 4];
            // Only bridge one unrecorded date between two evidenced missing Claude days.
            let gap = |d: i64| hints.contains(&d) && !sources[0].days.contains_key(&d);
            let inferred_gap = number > first
                && number < last
                && !hints.contains(&number)
                && gap(number - 1)
                && gap(number + 1)
                && !sources[0].days.contains_key(&number);
            if observed && seconds > 0.0 {
                tokens = [
                    Some(totals[0]),
                    Some(totals[1]),
                    Some(totals[2]),
                    Some(totals.iter().sum()),
                ];
                if totals[1] == 0 && (gap(number) || inferred_gap) {
                    tokens[1] = None;
                }
            }
            let raw = tokens.map(|n| n.map(|v| v as f64 / seconds));
            days.push(Day {
                inferred_gap,
                number,
                seconds,
                tokens,
                raw,
                smooth: [None; 4],
                weights: [0; 3],
            });
        }
        if !days.iter().any(|d| d.raw[3].is_some()) {
            return None;
        }
        let first_usage = std::array::from_fn(|k| {
            days.iter()
                .position(|d| d.tokens[k].unwrap_or(0) > 0)
                .unwrap_or(days.len())
        });
        for i in 0..days.len() {
            if days[i].raw[3].is_none() {
                continue;
            }
            let coverage = days[i].raw.map(|v| v.is_some());
            let mut weights = [0u8, 2, 0];
            let positions = [i.saturating_sub(1), i, (i + 1).min(days.len() - 1)];
            for side in [0, 2] {
                let j = positions[side];
                if j != i
                    && days[j].raw.map(|v| v.is_some()) == coverage
                    && !first_usage.contains(&i.max(j))
                {
                    weights[side] = 1;
                }
            }
            days[i].weights = weights;
            let denom = weights.iter().sum::<u8>() as f64;
            days[i].smooth = std::array::from_fn(|k| {
                days[i].raw[k]?;
                Some(
                    (0..3)
                        .map(|p| days[positions[p]].raw[k].unwrap_or_default() * weights[p] as f64)
                        .sum::<f64>()
                        / denom,
                )
            });
        }
        Some(Self {
            days,
            first_usage,
            year,
            end_ms: start,
        })
    }

    pub fn csv(&self) -> String {
        let mut text = String::from("local_date,seconds");
        for suffix in ["tokens", "tokens_per_s", "smooth_tokens_per_s"] {
            for name in LABELS {
                let _ = write!(text, ",{}_{}", name.to_ascii_lowercase(), suffix);
            }
        }
        text.push_str(",previous_weight,center_weight,next_weight,coverage\n");
        for day in &self.days {
            let (y, m, d) = day_number_to_ymd(day.number);
            let _ = write!(text, "{},{}", format_date_key(y, m, d), day.seconds);
            for count in day.tokens {
                text.push(',');
                if let Some(n) = count {
                    let _ = write!(text, "{n}");
                }
            }
            let denom = day.weights.iter().sum::<u8>();
            let weights = day
                .weights
                .map(|w| (denom > 0).then(|| w as f64 / denom as f64));
            for v in day.raw.into_iter().chain(day.smooth).chain(weights) {
                text.push(',');
                if let Some(n) = v {
                    let _ = write!(text, "{n:.8}");
                }
            }
            text.push_str(if day.tokens[3].is_none() {
                ",no_details\n"
            } else if day.partial() && day.inferred_gap {
                ",inferred_claude_gap\n"
            } else if day.partial() {
                ",missing_claude_details\n"
            } else {
                ",observed\n"
            });
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_families_and_cutoff() {
        let mut usage = Usage::default();
        for (id, count) in [
            ("openai/gpt-6.3", 1),
            ("claude-opus-5", 2),
            ("Gemini-4", 3),
            ("codex-auto-review", 7),
            ("gptish", 9),
        ] {
            usage.record(500, id, count, 1000);
        }
        usage.record(1500, "gpt-6", 10, 1000);
        assert_eq!(usage.days.values().next(), Some(&[1, 2, 3]));
        assert!(usage.valid_at(1000));
        assert!(!usage.valid_at(499));
        assert!(!usage.valid_at(1600));
    }

    #[test]
    fn gaps_weights_and_partial_day() {
        let first = ymd_to_day_number(2026, 8, 18);
        let mut usage = Usage::default();
        for i in [1, 2, 3, 4, 5, 7] {
            usage.days.insert(first + i, [86400 * i as u64, 0, 0]);
        }
        let now = midnight(first + 7) + 3_600_000;
        let chart = Chart::build(
            2026,
            now,
            [Usage::default(), usage, Usage::default()],
            BTreeSet::from([first, first + 4]),
        )
        .unwrap();
        let days = &chart.days;
        assert_eq!(days.len(), 8);
        assert_eq!(days[0].smooth, [None; 4]);
        assert_eq!(days[1].weights, [0, 2, 1]);
        assert_eq!(days[2].smooth[3], Some(2.0));
        assert_eq!(days[3].weights, [1, 2, 0]);
        assert!(days[4].partial());
        assert_eq!(days[4].smooth[1], None);
        assert_eq!(days[4].smooth[3], Some(4.0));
        assert_eq!(days[5].weights, [0, 2, 0]);
        assert_eq!(days[6].tokens, [None; 4]);
        assert_eq!(days[7].raw[0], Some(168.0));
        assert_eq!(chart.csv().lines().count(), 9);
    }

    #[test]
    fn a_new_model_starts_a_window_but_a_zero_day_does_not() {
        let first = ymd_to_day_number(2026, 2, 1);
        let mut usage = Usage::default();
        for i in 0..4 {
            usage
                .days
                .insert(first + i, [86400, 0, if i == 2 { 86400 } else { 0 }]);
        }
        let chart = Chart::build(
            2026,
            midnight(first + 4),
            [Usage::default(), usage, Usage::default()],
            BTreeSet::default(),
        )
        .unwrap();
        assert_eq!(chart.first_usage[2], 2);
        assert_eq!(chart.days[1].weights, [1, 2, 0]);
        assert_eq!(chart.days[1].smooth[2], Some(0.0));
        assert_eq!(chart.days[2].weights, [0, 2, 1]);
        assert_eq!(chart.days[3].smooth[2], Some(1.0 / 3.0));
    }

    #[test]
    fn gap_inference_keeps_known_usage_from_other_clients() {
        let start = ymd_to_day_number(2026, 8, 1);
        let mut primary = Usage::default();
        for offset in 0..5 {
            primary.days.insert(start + offset, [100, 0, 0]);
        }
        let mut other = Usage::default();
        other.days.insert(start + 3, [0, 5, 7]);
        let chart = Chart::build(
            2026,
            midnight(start + 4) + 1000,
            [Usage::default(), primary, other],
            BTreeSet::from([start, start + 2, start + 4]),
        )
        .unwrap();
        assert!(chart.days[1].partial());
        assert!(chart.days[1].inferred_gap);
        assert_eq!(chart.days[3].tokens[1], Some(5));
        assert_eq!(chart.days[3].tokens[3], Some(112));
        assert!(!chart.days[3].partial());
    }

    #[test]
    fn trailing_window_excludes_older_counts_and_smoothing_neighbors() {
        for (year, first_day) in [(2024, 7), (2025, 6)] {
            let jan = ymd_to_day_number(year, 1, 1);
            let dec = ymd_to_day_number(year, 12, 31);
            let mut source = Usage::default();
            for day in jan..=dec {
                source.days.insert(day, [1, 0, 0]);
            }
            source.days.insert(dec - 360, [9_000_000, 0, 0]);
            let chart = Chart::build(
                year,
                midnight(dec + 10),
                [Usage::default(), source, Usage::default()],
                BTreeSet::from([dec - 360, dec - 358]),
            )
            .unwrap();
            assert_eq!(chart.days.len(), 360);
            assert_eq!(chart.days[0].number, ymd_to_day_number(year, 1, first_day));
            assert_eq!(chart.days.last().unwrap().number, dec);
            assert!(!chart.days[0].partial());
            assert_eq!(chart.days[0].weights[0], 0);
            assert_eq!(chart.days[0].smooth[3], Some(1.0 / chart.days[0].seconds));
            assert_eq!(
                chart.days.iter().filter_map(|d| d.tokens[3]).sum::<u64>(),
                360
            );
            assert_eq!(chart.csv().lines().count(), 361);
        }
    }

    #[test]
    fn current_day_counts_toward_the_limit_without_padding_short_histories() {
        let jan = ymd_to_day_number(2026, 1, 1);
        let mut source = Usage::default();
        source.days.insert(jan, [100, 0, 0]);
        source.days.insert(jan + 359, [200, 0, 0]);
        source.days.insert(jan + 360, [300, 0, 0]);
        for (offset, len, first) in [(1, 2, jan), (359, 360, jan), (360, 360, jan + 1)] {
            let chart = Chart::build(
                2026,
                midnight(jan + offset) + 3_600_000,
                [Usage::default(), source.clone(), Usage::default()],
                BTreeSet::new(),
            )
            .unwrap();
            assert_eq!(chart.days.len(), len);
            assert_eq!(chart.days[0].number, first);
            assert_eq!(chart.days.last().unwrap().seconds, 3600.0);
        }
        source.days.retain(|&day, _| day == jan);
        assert!(Chart::build(
            2026,
            midnight(jan + 360) + 3_600_000,
            [Usage::default(), source, Usage::default()],
            BTreeSet::new(),
        )
        .is_none());
    }

    #[test]
    fn local_days_use_actual_seconds() {
        let first = ymd_to_day_number(2026, 1, 1);
        for day in first..first + 365 {
            let start = midnight(day);
            assert_eq!(local_ms(start).div_euclid(DAY), day);
            assert_eq!(local_ms(start - 1).div_euclid(DAY), day - 1);
        }
    }
}
