//! Competitor quotes through Jupiter's Swap API v2.
//! - `/build` is Metis (Jupiter's on-chain router) with no Jupiter fee.
//! - `/order` is the meta-aggregator where Metis, JupiterZ (RFQ), DFlow and OKX compete; it charges
//!   Jupiter's platform fee. `excludeRouters` isolates DFlow and OKX.

use crate::pubkey::Pubkey;
use crate::tx::LookupTable;
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Jupiter's key is limited per 10-second window (x-ratelimit headers: 10 requests). A token bucket keeps
/// the average at `rps` but lets a few requests go out together, so the competitor quotes for one trade
/// are taken within a second of each other.
#[derive(Clone)]
pub struct Jupiter {
    http: reqwest::Client,
    key: Option<String>,
    gate: Arc<Mutex<(f64, Instant)>>,
    rps: f64,
    burst: f64,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Quote {
    pub source: String,
    pub router: String,
    pub out_amount: u64,
    /// output with Jupiter's platform fee added back (what the router itself produced)
    pub gross_out: u64,
    pub fee_bps: u64,
    pub labels: Vec<String>,
    pub ms: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Build {
    pub quote: Quote,
    pub tables: Vec<LookupTable>,
    pub raw: Value,
}

impl Jupiter {
    pub fn new(key: Option<String>, rps: f64) -> Self {
        Self::with_burst(key, rps, 1.0)
    }

    pub fn with_burst(key: Option<String>, rps: f64, burst: f64) -> Self {
        Jupiter {
            http: reqwest::Client::builder().timeout(Duration::from_secs(30)).gzip(true).user_agent("router-sol/0.1").build().unwrap(),
            key: key.filter(|k| !k.is_empty()),
            gate: Arc::new(Mutex::new((1.0, Instant::now()))),
            rps: rps.max(0.05),
            burst: burst.max(1.0),
        }
    }

    async fn pace(&self) {
        loop {
            let mut g = self.gate.lock().await;
            let now = Instant::now();
            g.0 = (g.0 + (now - g.1).as_secs_f64() * self.rps).min(self.burst);
            g.1 = now;
            if g.0 >= 1.0 {
                g.0 -= 1.0;
                return;
            }
            let wait = Duration::from_secs_f64((1.0 - g.0) / self.rps);
            drop(g);
            tokio::time::sleep(wait).await;
        }
    }

    /// After a 429: spend the bucket so this process backs off with the others sharing the key.
    async fn drain(&self) {
        let mut g = self.gate.lock().await;
        g.0 = 0.0;
        g.1 = Instant::now();
    }

    pub async fn get(&self, url: &str) -> Result<Value> {
        for attempt in 0..6 {
            self.pace().await;
            let mut rq = self.http.get(url);
            if let Some(k) = &self.key {
                rq = rq.header("x-api-key", k);
            }
            let r = rq.send().await;
            let r = match r {
                Ok(r) => r,
                Err(e) => {
                    if attempt == 5 {
                        bail!("jupiter: {e}");
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            let status = r.status();
            if status.as_u16() == 401 || status.as_u16() == 403 {
                bail!("jupiter: HTTP {status} (API key refused; stopping, no other credentials tried)");
            }
            if status.as_u16() == 429 {
                self.drain().await;
            }
            if status.as_u16() == 429 || status.is_server_error() {
                let reset = r.headers().get("x-ratelimit-reset").and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok());
                let wait = reset
                    .map(|t| t.saturating_sub(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()))
                    .unwrap_or(2)
                    .clamp(1, 30);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            let v: Value = r.json().await?;
            return Ok(v);
        }
        bail!("jupiter: retries exhausted for {}", url.split('?').next().unwrap_or(""))
    }

    fn labels(v: &Value) -> Vec<String> {
        v["routePlan"].as_array().map(|a| a.iter().filter_map(|p| p["swapInfo"]["label"].as_str().map(String::from)).collect()).unwrap_or_default()
    }

    /// `/order` without a taker (quote only). `exclude` e.g. ["metis","jupiterz","okx"] to isolate DFlow.
    pub async fn order(&self, input: &Pubkey, output: &Pubkey, amount: u64, exclude: &[&str]) -> Result<Quote> {
        let mut url = format!("https://api.jup.ag/swap/v2/order?inputMint={input}&outputMint={output}&amount={amount}");
        if !exclude.is_empty() {
            url.push_str(&format!("&excludeRouters={}", exclude.join(",")));
        }
        let t = Instant::now();
        let v = self.get(&url).await?;
        let out: u64 = v["outAmount"].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("order: {}", v.get("error").or(v.get("errorMessage")).cloned().unwrap_or(Value::Null)))?;
        let fee_bps = v["feeBps"].as_u64().unwrap_or(0);
        let fee_mint = v["platformFee"]["feeMint"].as_str().unwrap_or("");
        let fee_amt: Option<u64> = v["platformFee"]["amount"].as_str().and_then(|s| s.parse().ok());
        let gross = if fee_mint == output.to_string() {
            out + fee_amt.unwrap_or(((out as u128 * fee_bps as u128) / (10_000 - fee_bps.min(9_999)) as u128) as u64)
        } else {
            ((out as u128 * 10_000) / (10_000 - fee_bps.min(9_999)) as u128) as u64
        };
        Ok(Quote {
            source: if exclude.is_empty() { "jupiter-order".into() } else { format!("order-excl-{}", exclude.join("+")) },
            router: v["router"].as_str().unwrap_or("").into(),
            out_amount: out,
            gross_out: gross,
            fee_bps,
            labels: Self::labels(&v),
            ms: t.elapsed().as_millis() as u64,
        })
    }

    /// `/build` (Metis, no Jupiter fee). Lookup tables in the answer are kept for our own transactions.
    pub async fn build(&self, input: &Pubkey, output: &Pubkey, amount: u64, taker: &Pubkey) -> Result<Build> {
        let url = format!("https://api.jup.ag/swap/v2/build?inputMint={input}&outputMint={output}&amount={amount}&taker={taker}&slippageBps=50");
        let t = Instant::now();
        let v = self.get(&url).await?;
        let out: u64 = v["outAmount"].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("build: {}", v.get("error").cloned().unwrap_or(Value::Null)))?;
        let mut tables = vec![];
        if let Some(m) = v["addressesByLookupTableAddress"].as_object() {
            for (k, addrs) in m {
                let Ok(key) = k.parse::<Pubkey>() else { continue };
                let addresses = addrs.as_array().map(|a| a.iter().filter_map(|x| x.as_str().and_then(|s| s.parse().ok())).collect()).unwrap_or_default();
                tables.push(LookupTable { key, addresses });
            }
        }
        Ok(Build {
            quote: Quote { source: "jupiter-build".into(), router: "metis".into(), out_amount: out, gross_out: out, fee_bps: 0, labels: Self::labels(&v), ms: t.elapsed().as_millis() as u64 },
            tables,
            raw: v,
        })
    }

    pub async fn prices(&self, mints: &[Pubkey]) -> Result<std::collections::HashMap<Pubkey, f64>> {
        let mut out = std::collections::HashMap::new();
        for chunk in mints.chunks(50) {
            let ids: Vec<String> = chunk.iter().map(|m| m.to_string()).collect();
            let v = self.get(&format!("https://api.jup.ag/price/v3?ids={}", ids.join(","))).await?;
            if let Some(o) = v.as_object() {
                for (k, e) in o {
                    if let (Ok(m), Some(p)) = (k.parse::<Pubkey>(), e["usdPrice"].as_f64()) {
                        out.insert(m, p);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Token lists for the benchmark universe: category e.g. "toptraded/24h", or "recent".
    pub async fn tokens(&self, path: &str) -> Result<Vec<Value>> {
        let v = self.get(&format!("https://api.jup.ag/tokens/v2/{path}")).await?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }
}
