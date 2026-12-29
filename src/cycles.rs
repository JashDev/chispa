//! Every cycle (launch, reload, restart, generation) is appended to `cycles.jsonl`: continuous
//! measurement instead of guesses.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn record(cache: &Path, kind: &str, secs: f64, detail: &str) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = json!({ "ts": ts, "kind": kind, "secs": (secs * 100.0).round() / 100.0, "detail": detail });
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(cache.join("cycles.jsonl"))
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Per kind: count, median and total.
pub fn summary(cache: &Path) {
    let Ok(f) = std::fs::File::open(cache.join("cycles.jsonl")) else {
        println!("No cycles recorded yet.");
        return;
    };
    let mut by: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for l in BufReader::new(f).lines().map_while(Result::ok) {
        if let Ok(v) = serde_json::from_str::<Value>(&l) {
            let kind = v["kind"].as_str().unwrap_or("?").to_string();
            by.entry(kind)
                .or_default()
                .push(v["secs"].as_f64().unwrap_or(0.0));
        }
    }
    println!("{:<24} {:>5} {:>9} {:>9}", "kind", "n", "median", "total");
    for (kind, mut v) in by {
        v.sort_by(|a, b| a.total_cmp(b));
        let total: f64 = v.iter().sum();
        println!(
            "{:<24} {:>5} {:>8.1}s {:>8.0}s",
            kind,
            v.len(),
            v[v.len() / 2],
            total
        );
    }
}
