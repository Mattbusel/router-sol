//! Minimal Solana JSON-RPC client with polite rate limiting and retries.

use crate::pubkey::Pubkey;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

#[derive(Clone, Debug)]
pub struct Account {
    pub owner: Pubkey,
    pub lamports: u64,
    pub data: Vec<u8>,
    pub executable: bool,
}

pub type AccountMap = HashMap<Pubkey, Account>;

#[derive(Clone)]
pub struct Rpc {
    pub url: String,
    http: reqwest::Client,
    gate: Arc<Mutex<Instant>>,
    min_gap: Duration,
    pub calls: Arc<std::sync::atomic::AtomicU64>,
    heavy: Arc<tokio::sync::Semaphore>,
}

#[derive(Debug, Clone)]
pub struct SimResult {
    pub err: Option<Value>,
    pub logs: Vec<String>,
    pub units: u64,
    pub accounts: Vec<Option<Account>>,
    pub slot: u64,
}

impl Rpc {
    /// `rps` caps request rate across all clones of this client.
    pub fn new(url: &str, rps: f64) -> Rpc {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .gzip(true)
            .user_agent("router-sol/0.1")
            .build()
            .expect("http client");
        Rpc {
            url: url.to_string(),
            http,
            gate: Arc::new(Mutex::new(Instant::now())),
            min_gap: Duration::from_secs_f64(1.0 / rps.max(0.1)),
            calls: Arc::new(Default::default()),
            heavy: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }

    async fn pace(&self) {
        let mut next = self.gate.lock().await;
        let now = Instant::now();
        if *next > now {
            tokio::time::sleep(*next - now).await;
        }
        *next = Instant::now().max(*next) + self.min_gap;
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_n(method, params, 8).await
    }

    pub async fn call_n(&self, method: &str, params: Value, attempts: usize) -> Result<Value> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut delay = Duration::from_millis(500);
        let mut last_err = anyhow!("no attempt");
        for _ in 0..attempts.max(1) {
            self.pace().await;
            self.calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let r = self.http.post(&self.url).json(&body).send().await;
            match r {
                Ok(resp) => {
                    let status = resp.status();
                    if status.as_u16() == 429 || status.is_server_error() {
                        last_err = anyhow!("{method}: HTTP {status}");
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(20));
                        continue;
                    }
                    if status.as_u16() == 401 || status.as_u16() == 403 {
                        bail!("{method}: HTTP {status} (auth refused by RPC; not retrying with other credentials)");
                    }
                    let v: Value = resp.json().await.with_context(|| format!("{method}: bad json"))?;
                    if let Some(e) = v.get("error") {
                        let code = e.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
                        // -32429/-32005: rate limited; -32004/-32016: node behind / min context slot not reached
                        if [-32429, -32005, -32004, -32016, -32603].contains(&code) {
                            last_err = anyhow!("{method}: {e}");
                            tokio::time::sleep(delay).await;
                            delay = (delay * 2).min(Duration::from_secs(20));
                            continue;
                        }
                        bail!("{method}: {e}");
                    }
                    return v.get("result").cloned().ok_or_else(|| anyhow!("{method}: no result"));
                }
                Err(e) => {
                    last_err = anyhow!("{method}: {e}");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(20));
                }
            }
        }
        Err(last_err)
    }

    pub async fn get_multiple_accounts(&self, keys: &[Pubkey]) -> Result<(u64, Vec<Option<Account>>)> {
        let mut out = Vec::with_capacity(keys.len());
        let mut slot = 0;
        for chunk in keys.chunks(100) {
            let ks: Vec<String> = chunk.iter().map(|k| k.to_string()).collect();
            let v = self.call("getMultipleAccounts", json!([ks, {"encoding": "base64", "commitment": "confirmed"}])).await?;
            slot = slot.max(v["context"]["slot"].as_u64().unwrap_or(0));
            let arr = v["value"].as_array().ok_or_else(|| anyhow!("getMultipleAccounts: no value"))?;
            for a in arr {
                out.push(parse_account(a));
            }
        }
        Ok((slot, out))
    }

    /// Owner / lamports / executable only (no data), for classifying accounts cheaply.
    pub async fn get_multiple_meta(&self, keys: &[Pubkey]) -> Result<Vec<Option<Account>>> {
        let mut out = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(100) {
            let ks: Vec<String> = chunk.iter().map(|k| k.to_string()).collect();
            let v = self
                .call("getMultipleAccounts", json!([ks, {"encoding": "base64", "commitment": "confirmed", "dataSlice": {"offset": 0, "length": 0}}]))
                .await?;
            for a in v["value"].as_array().ok_or_else(|| anyhow!("getMultipleAccounts: no value"))? {
                out.push(parse_account(a));
            }
        }
        Ok(out)
    }

    pub async fn get_accounts_map(&self, keys: &[Pubkey]) -> Result<(u64, AccountMap)> {
        let mut uniq: Vec<Pubkey> = keys.to_vec();
        uniq.sort();
        uniq.dedup();
        let (slot, accs) = self.get_multiple_accounts(&uniq).await?;
        let mut m = AccountMap::new();
        for (k, a) in uniq.into_iter().zip(accs) {
            if let Some(a) = a {
                m.insert(k, a);
            }
        }
        Ok((slot, m))
    }

    /// getProgramAccounts with `dataSize` and `memcmp` filters. Returns full account data.
    pub async fn get_program_accounts(&self, program: &Pubkey, data_size: Option<usize>, memcmp: &[(usize, Pubkey)]) -> Result<Vec<(Pubkey, Account)>> {
        let mut filters = vec![];
        if let Some(n) = data_size {
            filters.push(json!({"dataSize": n}));
        }
        for (off, k) in memcmp {
            filters.push(json!({"memcmp": {"offset": off, "bytes": k.to_string()}}));
        }
        let _permit = self.heavy.acquire().await;
        let v = self
            .call("getProgramAccounts", json!([program.to_string(), {"encoding": "base64", "commitment": "confirmed", "filters": filters}]))
            .await?;
        let arr = v.as_array().ok_or_else(|| anyhow!("gPA: not an array"))?;
        let mut out = vec![];
        for e in arr {
            let k: Pubkey = e["pubkey"].as_str().unwrap_or_default().parse()?;
            if let Some(a) = parse_account(&e["account"]) {
                out.push((k, a));
            }
        }
        Ok(out)
    }

    pub async fn latest_blockhash(&self) -> Result<([u8; 32], u64)> {
        let v = self.call("getLatestBlockhash", json!([{"commitment": "confirmed"}])).await?;
        let bh: Pubkey = v["value"]["blockhash"].as_str().unwrap_or_default().parse()?;
        Ok((bh.0, v["value"]["lastValidBlockHeight"].as_u64().unwrap_or(0)))
    }

    pub async fn get_balance(&self, k: &Pubkey) -> Result<u64> {
        let v = self.call("getBalance", json!([k.to_string(), {"commitment": "confirmed"}])).await?;
        Ok(v["value"].as_u64().unwrap_or(0))
    }

    pub async fn token_largest_accounts(&self, mint: &Pubkey) -> Result<Vec<(Pubkey, u64)>> {
        let v = self.call_n("getTokenLargestAccounts", json!([mint.to_string(), {"commitment": "confirmed"}]), 2).await?;
        let mut out = vec![];
        for e in v["value"].as_array().cloned().unwrap_or_default() {
            let k: Pubkey = e["address"].as_str().unwrap_or_default().parse()?;
            let amt: u64 = e["amount"].as_str().unwrap_or("0").parse().unwrap_or(0);
            out.push((k, amt));
        }
        Ok(out)
    }

    /// simulateTransaction with sigVerify=false and the latest blockhash; returns post-state of `watch`.
    pub async fn simulate(&self, tx: &[u8], watch: &[Pubkey]) -> Result<SimResult> {
        let ws: Vec<String> = watch.iter().map(|k| k.to_string()).collect();
        let v = self
            .call(
                "simulateTransaction",
                json!([B64.encode(tx), {
                    "encoding": "base64", "sigVerify": false, "replaceRecentBlockhash": true,
                    "commitment": "confirmed",
                    "accounts": {"encoding": "base64", "addresses": ws}
                }]),
            )
            .await?;
        let val = &v["value"];
        let err = match &val["err"] {
            Value::Null => None,
            e => Some(e.clone()),
        };
        let logs = val["logs"].as_array().map(|a| a.iter().filter_map(|l| l.as_str().map(String::from)).collect()).unwrap_or_default();
        let units = val["unitsConsumed"].as_u64().unwrap_or(0);
        let accounts = val["accounts"].as_array().map(|a| a.iter().map(parse_account).collect()).unwrap_or_default();
        Ok(SimResult { err, logs, units, accounts, slot: v["context"]["slot"].as_u64().unwrap_or(0) })
    }

    /// Recent transactions touching `addr`, used to find lookup tables that already hold a pool's accounts.
    pub async fn recent_lookup_tables(&self, addr: &Pubkey, max_tx: usize) -> Result<Vec<Pubkey>> {
        let sigs = self.call("getSignaturesForAddress", json!([addr.to_string(), {"limit": max_tx, "commitment": "confirmed"}])).await?;
        let mut out = vec![];
        for s in sigs.as_array().cloned().unwrap_or_default().iter().take(max_tx) {
            if !s["err"].is_null() {
                continue;
            }
            let Some(sig) = s["signature"].as_str() else { continue };
            let tx = self
                .call("getTransaction", json!([sig, {"encoding": "json", "maxSupportedTransactionVersion": 0, "commitment": "confirmed"}]))
                .await;
            let Ok(tx) = tx else { continue };
            for l in tx["transaction"]["message"]["addressTableLookups"].as_array().cloned().unwrap_or_default() {
                if let Some(k) = l["accountKey"].as_str().and_then(|s| s.parse().ok()) {
                    out.push(k);
                }
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }
}

pub fn parse_account(a: &Value) -> Option<Account> {
    if a.is_null() {
        return None;
    }
    let owner: Pubkey = a["owner"].as_str()?.parse().ok()?;
    let lamports = a["lamports"].as_u64().unwrap_or(0);
    let data = a["data"].as_array().and_then(|d| d.first()).and_then(|s| s.as_str()).and_then(|s| B64.decode(s).ok()).unwrap_or_default();
    let executable = a["executable"].as_bool().unwrap_or(false);
    Some(Account { owner, lamports, data, executable })
}

/// Clock sysvar: (slot, unix_timestamp, epoch).
pub fn parse_clock(data: &[u8]) -> Option<(u64, i64, u64)> {
    if data.len() < 40 {
        return None;
    }
    let slot = u64::from_le_bytes(data[0..8].try_into().ok()?);
    let epoch = u64::from_le_bytes(data[16..24].try_into().ok()?);
    let ts = i64::from_le_bytes(data[32..40].try_into().ok()?);
    Some((slot, ts, epoch))
}
