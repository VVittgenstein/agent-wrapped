use crate::common::{MostActiveDay, WeekdayActivity};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

pub const WEEKDAY_NAMES_FULL: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

pub const WEEKDAY_NAMES_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

pub const MONTH_NAMES_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub const MONTH_NAMES_LONG: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Civil date (year, month 1..=12, day 1..=31) -> days since 1970-01-01 UTC.
#[inline]
pub fn ymd_to_day_number(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = m as i64 + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe as i64 * 365 + yoe as i64 / 4 - yoe as i64 / 100 + doy;
    era * 146097 + doe - 719468
}

/// Days since 1970-01-01 -> civil date (year, month 1..=12, day 1..=31).
#[inline]
pub fn day_number_to_ymd(z: i64) -> (i32, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// Day of week: 0 = Sunday .. 6 = Saturday.
#[inline]
pub fn weekday_sun0_from_day_number(day_num: i64) -> usize {
    (day_num + 4).rem_euclid(7) as usize
}

#[inline]
pub fn weekday_sun0(y: i32, m: u32, d: u32) -> usize {
    weekday_sun0_from_day_number(ymd_to_day_number(y, m, d))
}

#[inline]
pub fn format_date_key(y: i32, m: u32, d: u32) -> String {
    format!("{:04}-{:02}-{:02}", y, m, d)
}

#[inline]
pub fn parse_date_key(key: &str) -> Option<(i32, u32, u32)> {
    let b = key.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y = parse_digits_u32(&b[0..4])? as i32;
    let m = parse_digits_u32(&b[5..7])?;
    let d = parse_digits_u32(&b[8..10])?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

#[inline]
pub fn date_key_to_day_number(key: &str) -> Option<i64> {
    let (y, m, d) = parse_date_key(key)?;
    Some(ymd_to_day_number(y, m, d))
}

pub fn format_date_long(y: i32, m: u32, d: u32) -> String {
    let m_idx = m.saturating_sub(1).min(11) as usize;
    format!("{} {}, {}", MONTH_NAMES_LONG[m_idx], d, y)
}

pub fn format_date_short(m: u32, d: u32) -> String {
    let m_idx = m.saturating_sub(1).min(11) as usize;
    format!("{} {}", MONTH_NAMES_SHORT[m_idx], d)
}

#[inline]
fn parse_digits_u32(bytes: &[u8]) -> Option<u32> {
    let mut acc = 0u32;
    for &c in bytes {
        if !c.is_ascii_digit() {
            return None;
        }
        acc = acc * 10 + (c - b'0') as u32;
    }
    Some(acc)
}

/// Fast O(1) hourly UTC->local offset cache (in minutes) for 2020-01-01..2032-01-01
/// backed by Win32 `SystemTimeToTzSpecificLocalTime`, matching JS `new Date(ms)` across DST.
struct HourlyTzTable {
    start_hour: i64,
    offsets_min: Vec<i16>,
}

static TZ_TABLE: OnceLock<HourlyTzTable> = OnceLock::new();

fn get_tz_table() -> &'static HourlyTzTable {
    TZ_TABLE.get_or_init(|| {
        let start_day = ymd_to_day_number(2020, 1, 1);
        let end_day = ymd_to_day_number(2032, 1, 1);
        let start_hour = start_day * 24;
        let total_hours = ((end_day - start_day) * 24) as usize;
        let mut offsets_min = vec![0i16; total_hours];

        let off_at = |h_idx: usize| -> i16 {
            let utc_hour = start_hour + h_idx as i64;
            let day_num = utc_hour.div_euclid(24);
            let hour_of_day = utc_hour.rem_euclid(24) as u16;
            let (y, m, d) = day_number_to_ymd(day_num);
            win32_offset_minutes_at(y, m, d, hour_of_day, 30)
        };

        // Step in 168-hour (7-day) blocks; DST transitions never occur twice within 7 days.
        const STEP: usize = 168;
        let mut blk_start = 0usize;
        let mut prev_off = off_at(0);

        while blk_start < total_hours {
            let blk_end = (blk_start + STEP).min(total_hours);
            let end_probe = if blk_end < total_hours {
                off_at(blk_end)
            } else {
                off_at(total_hours - 1)
            };

            if prev_off == end_probe {
                offsets_min[blk_start..blk_end].fill(prev_off);
            } else {
                // Binary search exact transition hour within [blk_start, blk_end)
                let mut lo = blk_start;
                let mut hi = blk_end;
                while lo + 1 < hi {
                    let mid = lo + (hi - lo) / 2;
                    if off_at(mid) == prev_off {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                offsets_min[blk_start..=lo].fill(prev_off);
                if hi < blk_end {
                    // Verify remaining tail of block in case end_probe was at blk_end
                    let after_off = off_at(hi);
                    if after_off == end_probe {
                        offsets_min[hi..blk_end].fill(after_off);
                    } else {
                        for idx in hi..blk_end {
                            offsets_min[idx] = off_at(idx);
                        }
                    }
                }
            }

            prev_off = end_probe;
            blk_start = blk_end;
        }

        HourlyTzTable {
            start_hour,
            offsets_min,
        }
    })
}

fn win32_offset_minutes_at(y: i32, m: u32, d: u32, hh: u16, mm: u16) -> i16 {
    let utc_st = SYSTEMTIME {
        wYear: y as u16,
        wMonth: m as u16,
        wDayOfWeek: 0,
        wDay: d as u16,
        wHour: hh,
        wMinute: mm,
        wSecond: 0,
        wMilliseconds: 0,
    };
    let mut loc_st = SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc_st, &mut loc_st) };
    if ok == 0 {
        return 0;
    }
    let utc_mins =
        ymd_to_day_number(y, m, d) * 1440 + (hh as i64) * 60 + (mm as i64);
    let loc_mins = ymd_to_day_number(loc_st.wYear as i32, loc_st.wMonth as u32, loc_st.wDay as u32)
        * 1440
        + (loc_st.wHour as i64) * 60
        + (loc_st.wMinute as i64);
    (loc_mins - utc_mins) as i16
}

/// Convert UTC epoch milliseconds to local civil date `(year, month, day)`.
#[inline]
pub fn utc_ms_to_local_ymd(utc_ms: i64) -> (i32, u32, u32) {
    day_number_to_ymd(local_ms(utc_ms).div_euclid(86_400_000))
}

#[inline]
pub(crate) fn local_ms(utc_ms: i64) -> i64 {
    let tbl = get_tz_table();
    let utc_hour = utc_ms.div_euclid(3_600_000);
    let idx = utc_hour - tbl.start_hour;
    let offset_ms = if idx >= 0 && (idx as usize) < tbl.offsets_min.len() {
        (tbl.offsets_min[idx as usize] as i64) * 60_000
    } else {
        let day_num = utc_ms.div_euclid(86_400_000);
        let rem_ms = utc_ms.rem_euclid(86_400_000);
        let hh = (rem_ms / 3_600_000) as u16;
        let mm = ((rem_ms % 3_600_000) / 60_000) as u16;
        let (y, m, d) = day_number_to_ymd(day_num);
        (win32_offset_minutes_at(y, m, d, hh, mm) as i64) * 60_000
    };
    utc_ms + offset_ms
}

/// Fast parser for ISO-8601 timestamps (e.g. `2026-11-20T18:53:10.123Z` or `+00:00` or `-05:00`) -> UTC epoch ms.
#[inline]
pub fn parse_iso_timestamp_ms(s: &[u8]) -> Option<i64> {
    if s.len() < 19 || s[4] != b'-' || s[7] != b'-' || (s[10] != b'T' && s[10] != b' ' && s[10] != b't')
        || s[13] != b':' || s[16] != b':'
    {
        return None;
    }
    let y = parse_digits_u32(&s[0..4])? as i32;
    let m = parse_digits_u32(&s[5..7])?;
    let d = parse_digits_u32(&s[8..10])?;
    let hh = parse_digits_u32(&s[11..13])?;
    let mm = parse_digits_u32(&s[14..16])?;
    let ss = parse_digits_u32(&s[17..19])?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }

    let mut pos = 19;
    let mut millis = 0i64;
    if pos < s.len() && s[pos] == b'.' {
        pos += 1;
        let frac_start = pos;
        while pos < s.len() && s[pos].is_ascii_digit() {
            pos += 1;
        }
        let frac = &s[frac_start..pos];
        millis = match frac.len() {
            0 => 0,
            1 => ((frac[0] - b'0') as i64) * 100,
            2 => (((frac[0] - b'0') as i64) * 10 + (frac[1] - b'0') as i64) * 10,
            _ => {
                ((frac[0] - b'0') as i64) * 100
                    + ((frac[1] - b'0') as i64) * 10
                    + ((frac[2] - b'0') as i64)
            }
        };
    }

    let day_num = ymd_to_day_number(y, m, d);
    let base_ms = day_num * 86_400_000
        + (hh as i64) * 3_600_000
        + (mm as i64) * 60_000
        + (ss as i64) * 1_000
        + millis;

    if pos >= s.len() {
        // Local ISO without Z/offset: convert using local offset
        let off_min = win32_offset_minutes_at(y, m, d, hh as u16, mm as u16) as i64;
        return Some(base_ms - off_min * 60_000);
    }

    match s[pos] {
        b'Z' | b'z' => {
            if pos + 1 == s.len() {
                Some(base_ms)
            } else {
                None
            }
        }
        b'+' | b'-' => {
            let sign = if s[pos] == b'+' { 1i64 } else { -1i64 };
            let rem = &s[pos + 1..];
            let (oh, om) = if rem.len() == 5 && rem[2] == b':' {
                (parse_digits_u32(&rem[0..2])?, parse_digits_u32(&rem[3..5])?)
            } else if rem.len() == 4 {
                (parse_digits_u32(&rem[0..2])?, parse_digits_u32(&rem[2..4])?)
            } else if rem.len() == 2 {
                (parse_digits_u32(&rem[0..2])?, 0)
            } else {
                return None;
            };
            let tz_ms = sign * (((oh as i64) * 60 + (om as i64)) * 60_000);
            Some(base_ms - tz_ms)
        }
        _ => None,
    }
}

pub fn get_intensity_level(count: u64, max_count: u64) -> usize {
    if count == 0 || max_count == 0 {
        return 0;
    }
    let ratio = (count as f64) / (max_count as f64);
    if ratio <= 0.1 {
        1
    } else if ratio <= 0.25 {
        2
    } else if ratio <= 0.4 {
        3
    } else if ratio <= 0.6 {
        4
    } else if ratio <= 0.8 {
        5
    } else {
        6
    }
}

/// Generates weeks for `year`, padding leading days of previous year with `None`
/// so Jan 1 lands on its true Sunday..Saturday row.
pub fn generate_weeks_for_year(
    year: i32,
    now_local_ymd: (i32, u32, u32),
) -> Vec<Vec<Option<String>>> {
    let start_day_num = ymd_to_day_number(year, 1, 1);
    let start_dow = weekday_sun0_from_day_number(start_day_num) as i64;
    let adjusted_start = start_day_num - start_dow;

    let end_day_num = if year == now_local_ymd.0 {
        ymd_to_day_number(now_local_ymd.0, now_local_ymd.1, now_local_ymd.2)
    } else {
        ymd_to_day_number(year, 12, 31)
    };

    let mut weeks: Vec<Vec<Option<String>>> = Vec::with_capacity(53);
    let mut current_week: Vec<Option<String>> = Vec::with_capacity(7);
    let mut cur = adjusted_start;

    while cur <= end_day_num || !current_week.is_empty() {
        let dow = weekday_sun0_from_day_number(cur);
        let (cy, cm, cd) = day_number_to_ymd(cur);

        if cy == year && cur <= end_day_num {
            current_week.push(Some(format_date_key(cy, cm, cd)));
        } else if cy <= year {
            current_week.push(None);
        }

        if dow == 6 {
            if current_week.iter().any(|d| d.is_some()) {
                weeks.push(std::mem::replace(&mut current_week, Vec::with_capacity(7)));
            } else {
                current_week.clear();
            }
        }

        cur += 1;
        if cy > year + 1 {
            break;
        }
    }

    if current_week.iter().any(|d| d.is_some()) {
        weeks.push(current_week);
    }

    weeks
}

pub fn calculate_streaks(
    daily_activity: &BTreeMap<String, u64>,
    year: i32,
    now_local_ymd: (i32, u32, u32),
    tie_prefer_latest: bool,
) -> (u64, u64, BTreeSet<String>) {
    let year_prefix = format!("{:04}-", year);
    let active_dates: Vec<&String> = daily_activity
        .iter()
        .filter(|(d, &cnt)| {
            if tie_prefer_latest {
                cnt > 0 && d.starts_with(&year_prefix)
            } else {
                d.starts_with(&year_prefix)
            }
        })
        .map(|(d, _)| d)
        .collect();

    if active_dates.is_empty() {
        return (0, 0, BTreeSet::new());
    }

    let day_nums: Vec<i64> = active_dates
        .iter()
        .map(|d| date_key_to_day_number(d).unwrap_or(0))
        .collect();

    let mut max_streak = 1u64;
    let mut temp_streak = 1u64;
    let mut temp_start = 0usize;
    let mut max_start = 0usize;
    let mut max_end = 0usize;

    for i in 1..active_dates.len() {
        let diff = day_nums[i] - day_nums[i - 1];
        if diff == 1 {
            temp_streak += 1;
            let beats = if tie_prefer_latest {
                temp_streak >= max_streak
            } else {
                temp_streak > max_streak
            };
            if beats {
                max_streak = temp_streak;
                max_start = temp_start;
                max_end = i;
            }
        } else if !tie_prefer_latest || diff > 1 {
            temp_streak = 1;
            temp_start = i;
        }
    }

    let mut max_streak_days = BTreeSet::new();
    for d in &active_dates[max_start..=max_end] {
        max_streak_days.insert((*d).clone());
    }

    let today_num = ymd_to_day_number(now_local_ymd.0, now_local_ymd.1, now_local_ymd.2);
    let yesterday_num = today_num - 1;
    let (ty, tm, td) = now_local_ymd;
    let (yy, ym, yd) = day_number_to_ymd(yesterday_num);
    let today_key = format_date_key(ty, tm, td);
    let yesterday_key = format_date_key(yy, ym, yd);

    let has_day = |key: &str| -> bool {
        if tie_prefer_latest {
            daily_activity.get(key).copied().unwrap_or(0) > 0
        } else {
            daily_activity.contains_key(key)
        }
    };

    let current_streak = if has_day(&today_key) {
        count_streak_backwards(daily_activity, today_num, tie_prefer_latest)
    } else if has_day(&yesterday_key) {
        count_streak_backwards(daily_activity, yesterday_num, tie_prefer_latest)
    } else {
        0
    };

    (max_streak, current_streak, max_streak_days)
}

fn count_streak_backwards(
    daily_activity: &BTreeMap<String, u64>,
    start_day_num: i64,
    require_positive: bool,
) -> u64 {
    let mut streak = 1u64;
    let mut cur = start_day_num - 1;
    loop {
        let (y, m, d) = day_number_to_ymd(cur);
        let key = format_date_key(y, m, d);
        let present = if require_positive {
            daily_activity.get(&key).copied().unwrap_or(0) > 0
        } else {
            daily_activity.contains_key(&key)
        };
        if present {
            streak += 1;
            cur -= 1;
        } else {
            break;
        }
    }
    streak
}

pub fn build_weekday_activity(counts: [u64; 7]) -> WeekdayActivity {
    let mut most_active_day = 0usize;
    let mut max_count = 0u64;
    for (i, &c) in counts.iter().enumerate() {
        if c > max_count {
            max_count = c;
            most_active_day = i;
        }
    }
    WeekdayActivity {
        counts,
        most_active_day,
        most_active_day_name: WEEKDAY_NAMES_FULL[most_active_day].to_string(),
        max_count,
    }
}

pub fn make_most_active_day(date_key: &str, count: u64) -> Option<MostActiveDay> {
    if count == 0 || date_key.is_empty() {
        return None;
    }
    let (y, m, d) = parse_date_key(date_key)?;
    let dow = weekday_sun0(y, m, d);
    Some(MostActiveDay {
        date: date_key.to_string(),
        count,
        formatted_date: format_date_short(m, d),
        weekday_name: WEEKDAY_NAMES_FULL[dow].to_string(),
    })
}
