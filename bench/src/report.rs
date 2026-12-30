//! What a test prints: progress on stderr, and on stdout a table to read and
//! one `RESULT` line of JSON to keep.

use std::time::Duration;

use serde_json::{Value, json};

/// A line of progress.
macro_rules! note {
    ($($arg:tt)*) => { eprintln!("· {}", format!($($arg)*)) };
}
pub(crate) use note;

/// Prints a Markdown table.
pub fn table(headers: &[&str], rows: &[Vec<String>]) {
    let width = |column: usize| {
        rows.iter().map(|row| row[column].chars().count()).chain([headers[column].chars().count()]).max().unwrap_or(0)
    };
    let widths: Vec<usize> = (0..headers.len()).map(width).collect();
    let line = |cells: Vec<String>| {
        let cells: Vec<String> = cells.iter().zip(&widths).map(|(cell, width)| format!("{cell:<width$}")).collect();
        println!("| {} |", cells.join(" | "));
    };
    println!();
    line(headers.iter().map(|header| header.to_string()).collect());
    line(widths.iter().map(|width| "-".repeat(*width)).collect());
    for row in rows {
        line(row.clone());
    }
    println!();
}

/// Prints the line that holds a test's numbers.
pub fn result(test: &str, settings: Value, rows: Value) {
    println!("RESULT {}", json!({"test": test, "settings": settings, "rows": rows}));
}

pub fn millis(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 100_000.0).round() / 100.0
}

/// The value below which `percent` of the samples lie. Sorts the samples.
pub fn percentile(samples: &mut [f64], percent: f64) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_by(f64::total_cmp);
    let rank = (percent / 100.0 * samples.len() as f64).ceil() as usize;
    Some(samples[rank.clamp(1, samples.len()) - 1])
}

pub fn or_dash(value: Option<f64>, digits: usize) -> String {
    value.map_or_else(|| "-".to_string(), |value| format!("{value:.digits$}"))
}

pub fn verdict(passed: bool) -> &'static str {
    if passed { "pass" } else { "FAIL" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_percentile_is_the_sample_at_that_rank() {
        let mut samples = vec![5.0, 1.0, 4.0, 2.0, 3.0];
        assert_eq!(percentile(&mut samples, 50.0), Some(3.0));
        assert_eq!(percentile(&mut samples, 99.0), Some(5.0));
        assert_eq!(percentile(&mut samples, 1.0), Some(1.0));
        assert_eq!(percentile(&mut [], 50.0), None);
    }
}
