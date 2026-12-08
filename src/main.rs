#![forbid(unsafe_code)]
//! SigmaOS-systemd-timers — timer CLI.
//!
//! Commands:
//!   list                  all timer units + next trigger
//!   show <timer>          parsed .timer unit details
//!   next <timer>          next calendar trigger (unix ts)
//!   parse <file>          parse a .timer file
//!   live                  systemctl list-timers
//!
//! Env: SIGMAOS_SYSTEMCTL, SIGMAOS_TIMER_DIRS.

use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use systemd_timers::{
    all_timers, list_timers_live, load_timer, next_calendar_trigger, parse_calendar,
    parse_timer_unit,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-systemd-timers: {msg}");
    ExitCode::from(1)
}

fn usage() -> ExitCode {
    eprintln!("usage: sigmaos-systemd-timers <list|show|next|parse|live> ...");
    ExitCode::from(2)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return usage();
    };
    match cmd.as_str() {
        "list" => {
            let timers = all_timers();
            if timers.is_empty() {
                println!("no timer units found");
            }
            for (name, t) in timers {
                let next = next_calendar_trigger(&t, now())
                    .map(|ts| {
                        let dt = ts as i64 - now() as i64;
                        format!("in {}s", dt.max(0))
                    })
                    .unwrap_or_else(|| "monotonic-only".into());
                println!(
                    "{:<40} → {:<20} persistent={} {}",
                    name,
                    next,
                    t.persistent,
                    t.on_calendar.join(",")
                );
            }
            ExitCode::SUCCESS
        }
        "show" => {
            let Some(n) = args.get(1) else { return usage() };
            match load_timer(n) {
                Ok(t) => {
                    println!("name: {}", t.name);
                    println!("activates: {}", t.activated_unit());
                    println!("on_calendar: {:?}", t.on_calendar);
                    println!(
                        "on_boot_sec: {:?}",
                        t.on_boot_sec
                            .iter()
                            .map(|d| d.as_secs())
                            .collect::<Vec<_>>()
                    );
                    println!(
                        "on_active_sec: {:?}",
                        t.on_active_sec
                            .iter()
                            .map(|d| d.as_secs())
                            .collect::<Vec<_>>()
                    );
                    println!("accuracy: {:?}", t.accuracy.map(|d| d.as_secs()));
                    println!("persistent: {}", t.persistent);
                    println!("wake_system: {}", t.wake_system);
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "next" => {
            let Some(n) = args.get(1) else { return usage() };
            match load_timer(n) {
                Ok(t) => match next_calendar_trigger(&t, now()) {
                    Some(ts) => {
                        println!("{ts}");
                        ExitCode::SUCCESS
                    }
                    None => {
                        println!("no calendar trigger (monotonic timers can't be predicted)");
                        ExitCode::from(1)
                    }
                },
                Err(e) => fail(e),
            }
        }
        "parse" => {
            let Some(f) = args.get(1) else { return usage() };
            match std::fs::read_to_string(f) {
                Ok(text) => {
                    let name = std::path::Path::new(f)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("timer");
                    let t = parse_timer_unit(name, &text);
                    println!("on_calendar: {:?}", t.on_calendar);
                    println!(
                        "on_boot_sec: {:?}",
                        t.on_boot_sec
                            .iter()
                            .map(|d| d.as_secs())
                            .collect::<Vec<_>>()
                    );
                    println!("activates: {}", t.activated_unit());
                    println!("persistent: {}", t.persistent);
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "cal" => {
            let Some(expr) = args.get(1) else {
                return usage();
            };
            let specs = parse_calendar(expr);
            println!("{} spec(s)", specs.len());
            for s in specs {
                println!(
                    "  years={} months={:?} dom={:?} dow={:?} {}:{}:{}",
                    s.years.len(),
                    s.months.iter().take(5).collect::<Vec<_>>(),
                    s.dom.iter().take(5).collect::<Vec<_>>(),
                    s.dow.iter().collect::<Vec<_>>(),
                    s.hours.iter().take(3).collect::<Vec<_>>().len(),
                    s.minutes.len(),
                    s.seconds.len()
                );
            }
            ExitCode::SUCCESS
        }
        "live" => match list_timers_live() {
            Ok(rows) => {
                println!("{} timer rows", rows.len());
                for r in rows.iter().take(20) {
                    println!("{} → {}", r.unit, r.activates);
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        _ => usage(),
    }
}
