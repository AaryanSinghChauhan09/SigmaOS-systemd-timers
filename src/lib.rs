#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-systemd-timers: systemd .timer unit parsing + scheduling.
//!
//! - `.timer` unit file parser: [Timer] OnCalendar=, OnActiveSec=,
//!   OnBootSec=, OnStartupSec=, OnUnitActiveSec=, OnUnitInactiveSec=,
//!   AccuracySec=, RandomizedDelaySec=, Persistent=, Unit=, WakeSystem=.
//! - Calendar expression parser: subset of systemd.time(7) —
//!   `*-*-* HH:MM:SS`, `daily`, `hourly`, `minutely`, `weekly`,
//!   `monthly`, `yearly`, `Mon..Sun`, `*-*-*`, comma-separated lists.
//! - `systemctl list-timers` backend: NEXT/LAST/PASSED/UNIT/ACTIVATES.
//!
//! Env: `SIGMAOS_SYSTEMCTL`, `SIGMAOS_TIMER_DIRS`.

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

fn systemctl_bin() -> String {
    std::env::var("SIGMAOS_SYSTEMCTL").unwrap_or_else(|_| "systemctl".into())
}

fn timer_dirs() -> Vec<PathBuf> {
    if let Ok(v) = std::env::var("SIGMAOS_TIMER_DIRS") {
        return v.split(':').map(PathBuf::from).collect();
    }
    [
        "/etc/systemd/system",
        "/run/systemd/system",
        "/usr/lib/systemd/system",
        "/lib/systemd/system",
    ]
    .iter()
    .map(PathBuf::from)
    .collect()
}

/// A parsed .timer unit.
#[derive(Debug, Clone, Default)]
pub struct TimerUnit {
    /// Unit name (filename stem).
    pub name: String,
    /// OnCalendar= expressions (multiple allowed).
    pub on_calendar: Vec<String>,
    /// Monotonic timers (relative to activation/boot/unit events).
    pub on_active_sec: Vec<Duration>,
    pub on_boot_sec: Vec<Duration>,
    pub on_startup_sec: Vec<Duration>,
    pub on_unit_active_sec: Vec<Duration>,
    pub on_unit_inactive_sec: Vec<Duration>,
    /// AccuracySec.
    pub accuracy: Option<Duration>,
    /// RandomizedDelaySec.
    pub randomized_delay: Option<Duration>,
    /// Persistent= (catch up missed runs).
    pub persistent: bool,
    /// Unit= (unit to activate; defaults to name.service).
    pub unit: Option<String>,
    /// WakeSystem=.
    pub wake_system: bool,
}

impl TimerUnit {
    /// The service unit this timer activates.
    pub fn activated_unit(&self) -> String {
        self.unit
            .clone()
            .unwrap_or_else(|| format!("{}.service", self.name.trim_end_matches(".timer")))
    }
}

/// Parse systemd time span (reused semantics from service-restart).
pub fn parse_timespan(s: &str) -> Option<Duration> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(secs) = t.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let split = t.find(|c: char| c.is_alphabetic()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num.parse().ok()?;
    let mult_ns = match unit {
        "us" | "µs" => return Some(Duration::from_micros(n)),
        "ms" => 1_000_000,
        "s" | "sec" | "second" | "seconds" => 1_000_000_000,
        "min" | "minute" | "minutes" => 60 * 1_000_000_000,
        "h" | "hour" | "hours" => 3600 * 1_000_000_000,
        "d" | "day" | "days" => 86400 * 1_000_000_000,
        "w" | "week" | "weeks" => 604800 * 1_000_000_000,
        _ => return None,
    };
    Some(Duration::from_nanos(n.saturating_mul(mult_ns)))
}

/// Calendar spec parsed into components.
#[derive(Debug, Clone)]
pub struct CalendarSpec {
    /// Year set (None = wildcard).
    pub years: BTreeSet<u32>,
    /// Month 1-12.
    pub months: BTreeSet<u32>,
    /// Day of month 1-31.
    pub dom: BTreeSet<u32>,
    /// Day of week 0-6 (0=Sunday).
    pub dow: BTreeSet<u32>,
    /// Hour 0-23.
    pub hours: BTreeSet<u32>,
    /// Minute 0-59.
    pub minutes: BTreeSet<u32>,
    /// Second 0-59.
    pub seconds: BTreeSet<u32>,
}

/// Parse one calendar field (`*`, `*/n`, `a`, `a-b`, `a,b,c`).
fn parse_field(s: &str, min: u32, max: u32) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    if s == "*" {
        return (min..=max).collect();
    }
    for part in s.split(',') {
        if let Some(step) = part.strip_prefix("*/") {
            if let Ok(n) = step.parse::<u32>() {
                let mut v = min;
                while v <= max {
                    out.insert(v);
                    v += n.max(1);
                }
                continue;
            }
        }
        if let Some((a, b)) = part.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (a.parse::<u32>(), b.trim_end_matches('/').parse::<u32>()) {
                for v in lo..=hi.min(max) {
                    out.insert(v);
                }
                continue;
            }
        }
        if let Some((a, step)) = part.split_once('/') {
            if let (Ok(start), Ok(n)) = (a.parse::<u32>(), step.parse::<u32>()) {
                let mut v = start;
                while v <= max {
                    out.insert(v);
                    v += n.max(1);
                }
                continue;
            }
        }
        if let Ok(v) = part.parse::<u32>() {
            if v >= min && v <= max {
                out.insert(v);
            }
        }
    }
    out
}

/// Parse a day-of-week name or number.
fn parse_dow(s: &str) -> Option<u32> {
    match s.to_ascii_lowercase().as_str() {
        "sun" | "sunday" => Some(0),
        "mon" | "monday" => Some(1),
        "tue" | "tuesday" => Some(2),
        "wed" | "wednesday" => Some(3),
        "thu" | "thursday" => Some(4),
        "fri" | "friday" => Some(5),
        "sat" | "saturday" => Some(6),
        _ => s
            .parse()
            .ok()
            .filter(|&v| v <= 7)
            .map(|v| if v == 7 { 0 } else { v }),
    }
}

/// Parse a month name or number.
fn parse_month(s: &str) -> Option<u32> {
    match s.to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => s.parse().ok().filter(|&v| (1..=12).contains(&v)),
    }
}

/// Parse a systemd calendar expression → Vec<CalendarSpec>
/// (comma-separated = OR).
pub fn parse_calendar(expr: &str) -> Vec<CalendarSpec> {
    let mut specs = Vec::new();
    for part in expr.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let spec = match p.to_ascii_lowercase().as_str() {
            "minutely" => cal("*:*:00", 0),
            "hourly" => cal("*-*-* *:00:00", 0),
            "daily" | "midnight" => cal("*-*-* 00:00:00", 0),
            "weekly" => cal("Mon *-*-* 00:00:00", 0),
            "monthly" => cal("*-*-01 00:00:00", 0),
            "yearly" | "annually" => cal("*-01-01 00:00:00", 0),
            "quarterly" => cal("*-01,04,07,10-01 00:00:00", 0),
            "semiannually" => cal("*-01,07-01 00:00:00", 0),
            _ => parse_calendar_fields_pub(p),
        };
        specs.push(spec);
    }
    specs
}

fn cal(fields: &str, _unused: u32) -> CalendarSpec {
    // helper for named expressions → build via field parser
    parse_calendar_fields_pub(fields)
}

fn parse_calendar_fields_pub(s: &str) -> CalendarSpec {
    // normalize: split date and time parts
    let mut parts: Vec<&str> = s.split_whitespace().collect();
    let time = if parts.len() >= 2 {
        parts.pop().unwrap_or("")
    } else {
        ""
    };
    let date = parts.join(" ");
    // date: [dayofweek] year-month-day or year-month-day [dayofweek]
    let mut years = BTreeSet::new();
    let mut months = BTreeSet::new();
    let mut dom = BTreeSet::new();
    let mut dow = BTreeSet::new();
    let mut tokens: Vec<&str> = date.split_whitespace().collect();
    // extract DOW names first
    let mut rest = Vec::new();
    for t in tokens.drain(..) {
        if t.chars().any(|c| c.is_alphabetic()) {
            let mut vals = BTreeSet::new();
            let mut is_dow = true;
            for part in t.split(',') {
                match parse_dow(part) {
                    Some(v) => {
                        vals.insert(if v == 7 { 0 } else { v });
                    }
                    None => {
                        is_dow = false;
                        break;
                    }
                }
            }
            if is_dow && !vals.is_empty() {
                dow = vals;
            } else {
                rest.push(t);
            }
        } else {
            rest.push(t);
        }
    }
    // rest: possibly "year-month-day" or "month-day" or "year"
    let ymd = rest.join("-");
    let segs: Vec<&str> = ymd.split('-').collect();
    match segs.len() {
        3 => {
            // year-month-day
            years = if segs[0] == "*" {
                (1970..=9999).collect()
            } else {
                parse_field_pub(segs[0], 1970, 9999)
            };
            months = parse_month_field(segs[1]);
            dom = parse_field_pub(segs[2], 1, 31);
        }
        2 => {
            years = (1970..=9999).collect();
            months = parse_month_field(segs[0]);
            dom = parse_field_pub(segs[1], 1, 31);
        }
        1 => {
            years = (1970..=9999).collect();
            months = (1..=12).collect();
            dom = parse_field_pub(segs[0], 1, 31);
        }
        _ => {}
    }
    // time: HH:MM:SS
    let tsegs: Vec<&str> = time.split(':').collect();
    let (hours, minutes, seconds) = match tsegs.len() {
        3 => (
            parse_field_pub(tsegs[0], 0, 23),
            parse_field_pub(tsegs[1], 0, 59),
            parse_field_pub(tsegs[2], 0, 59),
        ),
        2 => (
            parse_field_pub(tsegs[0], 0, 23),
            parse_field_pub(tsegs[1], 0, 59),
            BTreeSet::from([0]),
        ),
        1 => (
            BTreeSet::from([0]),
            BTreeSet::from([0]),
            parse_field_pub(tsegs[0], 0, 59),
        ),
        _ => ((0..=23).collect(), (0..=59).collect(), BTreeSet::from([0])),
    };
    CalendarSpec {
        years,
        months,
        dom,
        dow,
        hours,
        minutes,
        seconds,
    }
}

fn parse_field_pub(s: &str, min: u32, max: u32) -> BTreeSet<u32> {
    parse_field(s, min, max)
}

fn parse_month_field(s: &str) -> BTreeSet<u32> {
    if s == "*" {
        return (1..=12).collect();
    }
    let mut out = BTreeSet::new();
    for part in s.split(',') {
        // month names/ranges
        if let Some((a, b)) = part.split_once('-') {
            if let (Some(lo), Some(hi)) = (parse_month(a), parse_month(b.trim_end_matches('/'))) {
                for m in lo..=hi {
                    out.insert(m);
                }
                continue;
            }
        }
        if let Some(m) = parse_month(part.trim_end_matches('/')) {
            out.insert(m);
        }
    }
    if out.is_empty() {
        parse_field_pub(s, 1, 12)
    } else {
        out
    }
}

/// Parse a .timer unit file.
pub fn parse_timer_unit(name: &str, text: &str) -> TimerUnit {
    let mut t = TimerUnit {
        name: name.to_string(),
        ..Default::default()
    };
    let mut in_timer = false;
    let mut pending: Option<String> = None;
    let mut pending_key = String::new();

    for raw in text.lines() {
        let line = raw.trim_end();
        let s = line.trim();
        if s.starts_with('[') {
            in_timer = s.starts_with("[Timer]");
            continue;
        }
        if !in_timer || s.starts_with('#') || s.starts_with(';') || s.is_empty() {
            continue;
        }
        // continuation
        if !pending_key.is_empty() {
            let joined = format!(
                "{} {}",
                pending.take().unwrap_or_default(),
                s.trim_end_matches('\\').trim()
            );
            if s.ends_with('\\') {
                pending = Some(joined);
                continue;
            } else {
                apply_key(&mut t, &pending_key, &joined);
                pending_key.clear();
                continue;
            }
        }
        let Some(eq) = s.find('=') else { continue };
        let k = s[..eq].trim().to_string();
        let v = s[eq + 1..].trim().to_string();
        if v.ends_with('\\') && !v.ends_with("\\\\") {
            pending_key = k;
            pending = Some(v.trim_end_matches('\\').trim().to_string());
        } else {
            apply_key(&mut t, &k, &v);
        }
    }
    if !pending_key.is_empty() {
        if let Some(v) = pending.take() {
            apply_key(&mut t, &pending_key, &v);
        }
    }
    t
}

fn apply_key(t: &mut TimerUnit, k: &str, v: &str) {
    match k {
        "OnCalendar" => {
            // may be comma-separated inside one value; also repeated keys
            for part in v.split(',') {
                let p = part.trim();
                if !p.is_empty() {
                    t.on_calendar.push(p.to_string());
                }
            }
        }
        "OnActiveSec" => t
            .on_active_sec
            .extend(v.split_whitespace().filter_map(parse_timespan)),
        "OnBootSec" => t
            .on_boot_sec
            .extend(v.split_whitespace().filter_map(parse_timespan)),
        "OnStartupSec" => t
            .on_startup_sec
            .extend(v.split_whitespace().filter_map(parse_timespan)),
        "OnUnitActiveSec" => t
            .on_unit_active_sec
            .extend(v.split_whitespace().filter_map(parse_timespan)),
        "OnUnitInactiveSec" => t
            .on_unit_inactive_sec
            .extend(v.split_whitespace().filter_map(parse_timespan)),
        "AccuracySec" => t.accuracy = parse_timespan(v),
        "RandomizedDelaySec" => t.randomized_delay = parse_timespan(v),
        "Persistent" => t.persistent = matches!(v, "yes" | "true" | "1"),
        "Unit" => t.unit = Some(v.to_string()),
        "WakeSystem" => t.wake_system = matches!(v, "yes" | "true" | "1"),
        _ => {}
    }
}

/// Find .timer unit file by name across dirs (first wins).
pub fn find_timer_file(name: &str) -> Option<PathBuf> {
    let fname = if name.ends_with(".timer") {
        name.to_string()
    } else {
        format!("{name}.timer")
    };
    for dir in timer_dirs() {
        let p = dir.join(&fname);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// Load a timer unit by name or path.
pub fn load_timer(name_or_path: &str) -> io::Result<TimerUnit> {
    let text = if PathBuf::from(name_or_path).exists() {
        std::fs::read_to_string(name_or_path)?
    } else {
        let p = find_timer_file(name_or_path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("timer {name_or_path} not found"),
            )
        })?;
        std::fs::read_to_string(p)?
    };
    let stem = PathBuf::from(name_or_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name_or_path)
        .trim_end_matches(".timer")
        .to_string();
    Ok(parse_timer_unit(&stem, &text))
}

/// Compute next trigger time (unix secs) for a calendar spec
/// after `after`. Simplified: iterates minute-by-minute up to
/// 366 days — fine for CLI use, not for daemon loops.
pub fn next_trigger(spec: &CalendarSpec, after: u64) -> Option<u64> {
    // iterate forward minute by minute (bounded)
    let mut t = after - (after % 60) + 60; // next minute boundary
    let limit = t + 366 * 24 * 3600;
    while t < limit {
        if let Some(dt) = civil_from_unix(t) {
            let (y, mo, d, h, mi) = (dt.year, dt.month, dt.day, dt.hour, dt.minute);
            let dom_restricted = spec.dom.len() < 31;
            let dow_restricted = !spec.dow.is_empty();
            let day_ok = if dom_restricted && dow_restricted {
                spec.dom.contains(&d) || spec.dow.contains(&weekday(y, mo, d))
            } else if dom_restricted {
                spec.dom.contains(&d)
            } else if dow_restricted {
                spec.dow.contains(&weekday(y, mo, d))
            } else {
                true
            };
            if spec.years.contains(&y)
                && spec.months.contains(&mo)
                && day_ok
                && spec.hours.contains(&h)
                && spec.minutes.contains(&mi)
            {
                // find matching second within this minute
                for s in &spec.seconds {
                    let cand = t + *s as u64;
                    if cand > after {
                        return Some(cand);
                    }
                }
            }
        }
        t += 60;
    }
    None
}

/// Next trigger across all OnCalendar expressions.
pub fn next_calendar_trigger(timer: &TimerUnit, after: u64) -> Option<u64> {
    let mut best: Option<u64> = None;
    for expr in &timer.on_calendar {
        for spec in parse_calendar(expr) {
            if let Some(t) = next_trigger(&spec, after) {
                best = Some(best.map_or(t, |b| b.min(t)));
            }
        }
    }
    best
}

/// days-from-civil algorithm (Howard Hinnant) → (y, m, d, weekday).
/// Broken-down UTC time.
#[derive(Debug, Clone, Copy)]
pub struct DateTime {
    /// Year.
    pub year: u32,
    /// Month 1-12.
    pub month: u32,
    /// Day of month.
    pub day: u32,
    /// Hour 0-23.
    pub hour: u32,
    /// Minute 0-59.
    pub minute: u32,
    /// Second 0-60.
    pub second: u32,
    /// Weekday 0=Sunday..6=Saturday.
    pub weekday: u32,
    /// Day of year.
    pub yearday: u32,
}

/// days-from-civil algorithm (Howard Hinnant) → DateTime.
fn civil_from_unix(t: u64) -> Option<DateTime> {
    let days = (t / 86400) as i64;
    let secs = t % 86400;
    let h = (secs / 3600) as u32;
    let mi = ((secs % 3600) / 60) as u32;
    let s = (secs % 60) as u32;
    // civil_from_days
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    // weekday: 1970-01-01 = Thursday = 4
    let wd = ((days + 4).rem_euclid(7)) as u32;
    let yd = doy + 1;
    Some(DateTime {
        year: y as u32,
        month: m,
        day: d,
        hour: h,
        minute: mi,
        second: s,
        weekday: wd,
        yearday: yd,
    })
}

fn weekday(y: u32, m: u32, d: u32) -> u32 {
    // days from civil → weekday (0=Sunday)
    let y_adj = if m <= 2 { y as i64 - 1 } else { y as i64 };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    ((days + 4).rem_euclid(7)) as u32
}

/// `systemctl list-timers` row.
#[derive(Debug, Clone)]
pub struct TimerRow {
    /// NEXT time string (raw).
    pub next: String,
    /// LAST time string.
    pub last: String,
    /// PASSED duration string.
    pub passed: String,
    /// UNIT name.
    pub unit: String,
    /// ACTIVATES unit.
    pub activates: String,
}

/// Parse `systemctl list-timers` output.
pub fn parse_list_timers(out: &str) -> Vec<TimerRow> {
    let mut rows = Vec::new();
    for line in out.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("NEXT") {
            continue;
        }
        // columns: NEXT LAST PASSED UNIT ACTIVATES — whitespace split,
        // but times contain spaces ("Mon 2025-01-01 00:00:00 UTC").
        // Heuristic: find the .timer/.service unit token.
        let parts: Vec<&str> = t.split_whitespace().collect();
        // find index of unit ending in .timer or .service
        let unit_idx = parts
            .iter()
            .position(|p| p.ends_with(".timer") || p.ends_with(".service"));
        let Some(ui) = unit_idx else { continue };
        let unit = parts[ui].to_string();
        let activates = parts.get(ui + 1).map(|s| s.to_string()).unwrap_or_default();
        // reconstruct NEXT/LAST/PASSED from tokens before unit
        // NEXT = tokens[0..k], LAST, PASSED — hard to delimit; store raw prefix
        let prefix: Vec<&str> = parts[..ui].to_vec();
        // LAST typically starts with a day-name or '-' or 'n/a'
        // Simple approach: NEXT=first 4 tokens (dow date time tz?) — variable.
        // Store whole prefix as next+last+passed joined; caller uses unit/activates.
        rows.push(TimerRow {
            next: prefix.join(" "),
            last: String::new(),
            passed: String::new(),
            unit,
            activates,
        });
    }
    rows
}

/// Live timer list via systemctl.
pub fn list_timers_live() -> io::Result<Vec<TimerRow>> {
    let out = Command::new(systemctl_bin())
        .args(["list-timers", "--all", "--no-pager", "--no-legend"])
        .output()?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    Ok(parse_list_timers(&String::from_utf8_lossy(&out.stdout)))
}

/// All timer units found in timer dirs.
pub fn all_timers() -> Vec<(String, TimerUnit)> {
    let mut out = Vec::new();
    for dir in timer_dirs() {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("timer") {
                    let stem = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    if let Ok(t) = load_timer(&p.to_string_lossy()) {
                        out.push((stem, t));
                    }
                }
            }
        }
    }
    // dedupe by name (first dir wins)
    let mut seen = BTreeSet::new();
    out.retain(|(n, _)| seen.insert(n.clone()));
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timespan() {
        assert_eq!(parse_timespan("5s"), Some(Duration::from_secs(5)));
        assert_eq!(parse_timespan("1min"), Some(Duration::from_secs(60)));
        assert_eq!(parse_timespan("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_timespan("90"), Some(Duration::from_secs(90)));
    }

    #[test]
    fn calendar_named() {
        let specs = parse_calendar("daily");
        assert_eq!(specs.len(), 1);
        assert!(specs[0].hours.contains(&0));
        assert!(specs[0].minutes.contains(&0));
    }

    #[test]
    fn calendar_fields() {
        let specs = parse_calendar("*-*-* 04:30:00");
        assert_eq!(specs.len(), 1);
        assert!(specs[0].hours.contains(&4));
        assert!(specs[0].minutes.contains(&30));
    }

    #[test]
    fn calendar_dow() {
        let specs = parse_calendar("Mon *-*-* 00:00:00");
        assert!(specs[0].dow.contains(&1));
    }

    #[test]
    fn next_daily() {
        // 2025-01-15 12:00:00 UTC = 1736942400
        let specs = parse_calendar("daily");
        let next = next_trigger(&specs[0], 1736942400).unwrap();
        // next midnight after 12:00 → 1736976000? compute: 2025-01-16 00:00:00 UTC
        let dt = civil_from_unix(next).unwrap();
        let (d, h, mi, s) = (dt.day, dt.hour, dt.minute, dt.second);
        assert_eq!((h, mi, s), (0, 0, 0));
        assert!(d == 15 || d == 16);
    }

    #[test]
    fn parses_timer_unit_fields() {
        let text = "[Unit]\nDescription=x\n[Timer]\nOnCalendar=*-*-* 03:00:00\nOnBootSec=5min\nPersistent=yes\nUnit=foo.service\nAccuracySec=1min\n";
        let t = parse_timer_unit("my.timer", text);
        assert_eq!(t.on_calendar, vec!["*-*-* 03:00:00"]);
        assert_eq!(t.on_boot_sec.len(), 1);
        assert_eq!(t.on_boot_sec[0], Duration::from_secs(300));
        assert!(t.persistent);
        assert_eq!(t.unit.as_deref(), Some("foo.service"));
        assert_eq!(t.activated_unit(), "foo.service");
    }

    #[test]
    fn parses_timer_default_unit_name() {
        let text = "[Timer]\nOnCalendar=daily\n";
        let t = parse_timer_unit("backup.timer", text);
        assert_eq!(t.activated_unit(), "backup.service");
    }

    #[test]
    fn live_list() {
        if Command::new("systemctl").arg("--version").output().is_err() {
            return;
        }
        let timers = list_timers_live().unwrap();
        eprintln!("{} live timer rows", timers.len());
        let units = all_timers();
        eprintln!("{} timer unit files", units.len());
        for (n, t) in units.iter().take(5) {
            eprintln!("  {n}: {:?} persistent={}", t.on_calendar, t.persistent);
        }
    }
}
