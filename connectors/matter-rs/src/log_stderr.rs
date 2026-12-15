//! A small `log` logger to stderr (umfula reads it), in place of tracing-subscriber's env-filter
//! (regex and all). `RUST_LOG` as before, without the regex parts: a level (`error`, `warn`, `info`, `debug`,
//! `trace`, `off`) and `target=level` items for target prefixes, e.g. `info,str0m=warn,rs_matter::dm=debug`.
//! str0m logs through `tracing`, whose `log` feature passes it on here.

use std::io::Write;

use log::{LevelFilter, Log, Metadata, Record};

struct Logger {
    level: LevelFilter,
    /// (target prefix, level), the longest prefix first.
    targets: Vec<(String, LevelFilter)>,
}

impl Logger {
    fn level_for(&self, target: &str) -> LevelFilter {
        self.targets
            .iter()
            .find(|(t, _)| target.starts_with(t.as_str()) && matches!(target.as_bytes().get(t.len()), None | Some(b':')))
            .map_or(self.level, |(_, l)| *l)
    }
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        m.level() <= self.level_for(m.target())
    }

    fn log(&self, r: &Record<'_>) {
        if self.enabled(r.metadata()) {
            let _ = writeln!(std::io::stderr().lock(), "{:5} {}: {}", r.level(), r.target(), r.args());
        }
    }

    fn flush(&self) {}
}

fn parse(spec: &str) -> Logger {
    let mut l = Logger { level: LevelFilter::Info, targets: Vec::new() };
    for item in spec.split(',').map(str::trim).filter(|i| !i.is_empty()) {
        match item.split_once('=') {
            Some((t, v)) => {
                if let Ok(v) = v.trim().parse() {
                    l.targets.push((t.trim().replace('-', "_"), v));
                }
            }
            None => {
                if let Ok(v) = item.parse() {
                    l.level = v;
                }
            }
        }
    }
    l.targets.sort_by_key(|(t, _)| std::cmp::Reverse(t.len()));
    l
}

/// Logs as `RUST_LOG` says, else as `default` says.
pub fn init(default: &str) {
    let l = parse(&std::env::var("RUST_LOG").unwrap_or_else(|_| default.to_string()));
    let max = l.targets.iter().map(|(_, v)| *v).fold(l.level, |a, b| a.max(b));
    if log::set_boxed_logger(Box::new(l)).is_ok() {
        log::set_max_level(max);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_per_target() {
        let l = parse("info,str0m=warn,rs_matter::dm=debug");
        assert_eq!(l.level_for("rmtd"), LevelFilter::Info);
        assert_eq!(l.level_for("str0m::rtp"), LevelFilter::Warn);
        assert_eq!(l.level_for("str0mx"), LevelFilter::Info);
        assert_eq!(l.level_for("rs_matter::dm::clusters"), LevelFilter::Debug);
        assert_eq!(l.level_for("rs_matter::sc"), LevelFilter::Info);
        assert_eq!(parse("warn").level, LevelFilter::Warn);
    }
}
