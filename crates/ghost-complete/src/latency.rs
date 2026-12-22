//! `ghost-complete status --latency`.

use std::io::Write;

use anyhow::Result;
use gc_suggest::latency::{Distribution, GeneratorStats, Snapshot};
use serde::Serialize;

use crate::sanitize::sanitize_for_terminal;

#[derive(Serialize)]
struct Report {
    /// How many saved sessions the numbers cover.
    sessions: usize,
    keystroke_to_trigger: Timing,
    sync_suggest: Timing,
    first_paint: Timing,
    bytes_per_render: Sizes,
    /// Slowest first, by p95.
    generators: Vec<Generator>,
}

/// Percentiles are absent (`null`) while `count` is 0.
#[derive(Serialize)]
struct Timing {
    count: u64,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    p99_ms: Option<f64>,
}

#[derive(Serialize)]
struct Sizes {
    count: u64,
    p50: Option<u64>,
    p95: Option<u64>,
    p99: Option<u64>,
}

#[derive(Serialize)]
struct Generator {
    name: String,
    #[serde(flatten)]
    timing: Timing,
    timeouts: u64,
    failures: u64,
}

impl From<&Distribution> for Timing {
    fn from(us: &Distribution) -> Self {
        let ms = |percent| us.percentile(percent).map(|us| us as f64 / 1000.0);
        Self {
            count: us.count(),
            p50_ms: ms(50),
            p95_ms: ms(95),
            p99_ms: ms(99),
        }
    }
}

impl From<&Distribution> for Sizes {
    fn from(bytes: &Distribution) -> Self {
        Self {
            count: bytes.count(),
            p50: bytes.percentile(50),
            p95: bytes.percentile(95),
            p99: bytes.percentile(99),
        }
    }
}

impl Report {
    fn new(stats: &Snapshot, sessions: usize) -> Self {
        let mut generators: Vec<(&String, &GeneratorStats)> = stats.generators.iter().collect();
        generators.sort_by_key(|(_, g)| std::cmp::Reverse(g.durations_us.percentile(95)));
        Self {
            sessions,
            keystroke_to_trigger: (&stats.keystroke_to_trigger_us).into(),
            sync_suggest: (&stats.sync_suggest_us).into(),
            first_paint: (&stats.first_paint_us).into(),
            bytes_per_render: (&stats.bytes_per_render).into(),
            generators: generators
                .into_iter()
                .map(|(name, g)| Generator {
                    name: name.clone(),
                    timing: (&g.durations_us).into(),
                    timeouts: g.timeouts,
                    failures: g.failures,
                })
                .collect(),
        }
    }
}

pub fn run(json: bool) -> Result<()> {
    let (stats, sessions) = gc_suggest::latency::load_sessions();
    let report = Report::new(&stats, sessions);
    let mut out = std::io::stdout().lock();
    if json {
        serde_json::to_writer_pretty(&mut out, &report)?;
        writeln!(out)?;
        Ok(())
    } else {
        write_text(&mut out, &report)
    }
}

fn write_text(out: &mut dyn Write, report: &Report) -> Result<()> {
    if report.sessions == 0 {
        writeln!(
            out,
            "No latency statistics yet. A session saves them every 5 minutes and when it ends."
        )?;
        return Ok(());
    }
    writeln!(out, "Latency over the last {} session(s)", report.sessions)?;
    writeln!(out)?;
    writeln!(
        out,
        "{:<24}{:>8}{:>10}{:>10}{:>10}",
        "", "count", "p50", "p95", "p99"
    )?;
    for (label, timing) in [
        ("Keystroke to trigger", &report.keystroke_to_trigger),
        ("Suggest (sync)", &report.sync_suggest),
        ("Keystroke to popup", &report.first_paint),
    ] {
        writeln!(out, "{label:<24}{}", timing_columns(timing))?;
    }
    let sizes = &report.bytes_per_render;
    let kb = |bytes: Option<u64>| bytes.map_or("-".into(), |b| format!("{:.1} KB", b as f64 / 1e3));
    writeln!(
        out,
        "{:<24}{:>8}{:>10}{:>10}{:>10}",
        "Written per render",
        sizes.count,
        kb(sizes.p50),
        kb(sizes.p95),
        kb(sizes.p99)
    )?;

    if !report.generators.is_empty() {
        writeln!(out)?;
        writeln!(
            out,
            "{:<24}{:>8}{:>10}{:>10}{:>10}{:>10}{:>10}",
            "Generators (slowest)", "runs", "p50", "p95", "p99", "timeouts", "failures"
        )?;
        for generator in &report.generators {
            writeln!(
                out,
                "{:<24}{}{:>10}{:>10}",
                sanitize_for_terminal(&generator.name),
                timing_columns(&generator.timing),
                generator.timeouts,
                generator.failures
            )?;
        }
    }
    Ok(())
}

fn timing_columns(timing: &Timing) -> String {
    let ms = |value: Option<f64>| value.map_or("-".into(), |ms| format!("{ms:.1} ms"));
    format!(
        "{:>8}{:>10}{:>10}{:>10}",
        timing.count,
        ms(timing.p50_ms),
        ms(timing.p95_ms),
        ms(timing.p99_ms)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> Report {
        let stats: Snapshot = serde_json::from_value(serde_json::json!({
            "version": 1,
            "keystroke_to_trigger_us": { "3": 2 },
            "sync_suggest_us": {},
            // Bucket 72 starts at 2048.
            "first_paint_us": { "72": 1 },
            "bytes_per_render": { "72": 1 },
            "generators": {
                "fast": { "durations_us": { "3": 9 }, "timeouts": 0, "failures": 1 },
                "slow\u{1b}[31m": { "durations_us": { "72": 1 }, "timeouts": 4, "failures": 0 },
            },
        }))
        .unwrap();
        Report::new(&stats, 2)
    }

    #[test]
    fn text_lists_stages_and_the_slowest_generator_first() {
        let mut out = Vec::new();
        write_text(&mut out, &report()).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains('\u{1b}'), "{out}");
        let row = |label: &str| -> Vec<&str> {
            let line = out.lines().find(|l| l.starts_with(label));
            line.unwrap()[24..].split_whitespace().collect()
        };
        assert_eq!(row("Keystroke to popup")[..3], ["1", "2.2", "ms"]);
        assert_eq!(row("Suggest (sync)"), ["0", "-", "-", "-"]);
        assert_eq!(row("Written per render")[..3], ["1", "2.2", "KB"]);
        assert_eq!(row("slow").last(), Some(&"0"));
        assert!(out.find("slow").unwrap() < out.find("fast").unwrap());
    }

    #[test]
    fn json_has_the_same_numbers() {
        let json = serde_json::to_value(report()).unwrap();
        assert_eq!(json["sessions"], 2);
        assert_eq!(json["keystroke_to_trigger"]["count"], 2);
        assert_eq!(json["keystroke_to_trigger"]["p99_ms"], 0.003);
        assert!(json["sync_suggest"]["p50_ms"].is_null());
        assert_eq!(json["generators"][0]["timeouts"], 4);
        assert_eq!(json["generators"][1]["failures"], 1);
        assert_eq!(json["generators"][1]["p50_ms"], 0.003);
    }
}
