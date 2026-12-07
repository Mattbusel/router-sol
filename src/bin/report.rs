//! Summarize bench JSONL into a markdown report: win rate and median / p90 improvement in bps by token
//! class and trade size, against each competitor. Every trade counts: failed simulations and routes we
//! could not build are losses, not exclusions.

use serde_json::Value;
use std::collections::BTreeMap;
use std::io::BufRead;

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let i = ((v.len() - 1) as f64 * p).round() as usize;
    v[i]
}

#[derive(Default)]
struct Agg {
    n: usize,
    wins: usize,
    ties: usize,
    failed: usize,
    bps: Vec<f64>,
}

impl Agg {
    fn add(&mut self, b: Option<f64>, ok: bool) {
        self.n += 1;
        if !ok {
            self.failed += 1;
            self.bps.push(-10_000.0);
            return;
        }
        let Some(b) = b else {
            // no competitor quote: not counted as a win
            self.ties += 1;
            return;
        };
        if b > 0.05 {
            self.wins += 1;
        } else if b >= -0.05 {
            self.ties += 1;
        }
        self.bps.push(b);
    }
    fn row(&mut self, label: &str) -> String {
        let n = self.n.max(1) as f64;
        let mut v = self.bps.clone();
        let med = pct(&mut v, 0.5);
        let p90 = pct(&mut v, 0.9);
        let p10 = pct(&mut v, 0.1);
        format!(
            "| {label} | {} | {:.0}% | {:.0}% | {:.0}% | {} | {:+.2} | {:+.2} | {:+.2} |",
            self.n,
            self.wins as f64 / n * 100.0,
            self.ties as f64 / n * 100.0,
            (self.n - self.wins - self.ties) as f64 / n * 100.0,
            self.failed,
            p10,
            med,
            p90
        )
    }
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "bench/results.jsonl".into());
    let f = std::fs::File::open(&path).expect("results file");
    let rows: Vec<Value> = std::io::BufReader::new(f).lines().map_while(Result::ok).filter_map(|l| serde_json::from_str(&l).ok()).collect();
    let metrics = [
        ("bps_vs_best_gross", "best of all competitors (fees added back: Metis, JupiterZ/meta, DFlow, OKX)"),
        ("bps_vs_best_onchain", "best on-chain router (Metis, DFlow, OKX; JupiterZ RFQ market makers excluded; fees added back)"),
        ("bps_vs_order_net", "Jupiter /order as users receive it (meta-aggregator, net of Jupiter fee)"),
        ("bps_vs_metis", "Jupiter Metis /build (no fee)"),
        ("bps_vs_dflow", "DFlow (via /order, fee added back)"),
        ("bps_vs_okx", "OKX (via /order, fee added back)"),
    ];
    println!("# Benchmark results\n\nSource: `{path}`, {} trades.\n", rows.len());
    println!("Positive bps = we deliver more output tokens than the competitor for the same input. Our number is the output measured by `simulateTransaction` of the full transaction built from the venues' own instructions, as a wallet that holds the input; a failed or unbuildable route counts as a loss (shown as -10000 bps). Competitors are their quoted `outAmount`.\n");
    for (m, title) in metrics {
        println!("## vs {title}\n");
        println!("| class / size (USD) | trades | win | tie | loss | failed | p10 bps | median bps | p90 bps |");
        println!("|---|---|---|---|---|---|---|---|---|");
        let mut by: BTreeMap<(String, i64), Agg> = BTreeMap::new();
        let mut by_class: BTreeMap<String, Agg> = BTreeMap::new();
        let mut all = Agg::default();
        for r in &rows {
            let class = r["class"].as_str().unwrap_or("?").to_string();
            let usd = r["usd"].as_f64().unwrap_or(0.0) as i64;
            let ok = r["ours"]["ok"].as_bool().unwrap_or(false) && r["ours"]["simulated"].as_u64().unwrap_or(0) > 0;
            let b = r[m].as_f64();
            // skip trades where no competitor answered for this metric and we also failed
            if r.get("error").is_some() {
                continue;
            }
            by.entry((class.clone(), usd)).or_default().add(b, ok);
            by_class.entry(class).or_default().add(b, ok);
            all.add(b, ok);
        }
        for ((c, u), a) in by.iter_mut() {
            println!("{}", a.row(&format!("{c} / {u}")));
        }
        for (c, a) in by_class.iter_mut() {
            println!("{}", a.row(&format!("**{c} (all sizes)**")));
        }
        println!("{}", all.row("**all**"));
        println!();
    }
    let errors = rows.iter().filter(|r| r.get("error").is_some()).count();
    println!("Trades skipped before routing (no wallet holding the input, no price): {errors}.\n");
    // drift: expected vs simulated
    let mut drift = vec![];
    for r in &rows {
        let e = r["ours"]["expected"].as_f64().unwrap_or(0.0);
        let s = r["ours"]["simulated"].as_f64().unwrap_or(0.0);
        if e > 0.0 && s > 0.0 {
            drift.push((s - e) / e * 10_000.0);
        }
    }
    let mut d2 = drift.clone();
    println!("Local math vs simulation (bps, simulated minus expected): n={}, median {:+.3}, p10 {:+.3}, p90 {:+.3}.", drift.len(), pct(&mut d2.clone(), 0.5), pct(&mut d2.clone(), 0.1), pct(&mut d2, 0.9));
    // venues used
    let mut venues: BTreeMap<String, usize> = BTreeMap::new();
    for r in &rows {
        for l in r["ours"]["legs"].as_array().into_iter().flatten() {
            *venues.entry(l["label"].as_str().unwrap_or("?").to_string()).or_default() += 1;
        }
    }
    println!("\nLegs by venue in our routes: {venues:?}");
    let mut fails: BTreeMap<String, usize> = BTreeMap::new();
    for r in &rows {
        if let Some(e) = r["ours"]["err"].as_str() {
            *fails.entry(e.chars().take(80).collect()).or_default() += 1;
        }
        if let Some(e) = r["ours"]["build_error"].as_str() {
            *fails.entry(format!("build: {}", e.chars().take(70).collect::<String>())).or_default() += 1;
        }
        if r["ours"].is_null() && r.get("error").is_none() {
            *fails.entry("no route found".into()).or_default() += 1;
        }
    }
    println!("\nFailure reasons: {fails:?}");
}
