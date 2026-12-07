//! Live pool state. Pools are found per mint pair with getProgramAccounts filters, then kept current by
//! `accountSubscribe` websockets (processed commitment) on every account a quote depends on, with a
//! getMultipleAccounts refresh as the fallback. Quotes read the in-memory copy.

use crate::pubkey::{ids, Pubkey};
use crate::rpc::{parse_account, Account, AccountMap, Rpc};
use crate::token::MintInfo;
use crate::venues::{discover_pair, Ctx, Venue};
use anyhow::Result;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};

pub type PairKey = (Pubkey, Pubkey);

pub fn pair_key(a: &Pubkey, b: &Pubkey) -> PairKey {
    if a < b {
        (*a, *b)
    } else {
        (*b, *a)
    }
}

#[derive(Clone)]
pub struct Store {
    pub rpc: Rpc,
    pub pairs: Arc<RwLock<HashMap<PairKey, Vec<Box<dyn Venue>>>>>,
    pub cache: Arc<RwLock<AccountMap>>,
    pub ctx: Arc<RwLock<Ctx>>,
    subscribe: Option<mpsc::UnboundedSender<Vec<Pubkey>>>,
    pub max_pools_per_pair: usize,
}

impl Store {
    pub fn new(rpc: Rpc) -> Self {
        Store { rpc, pairs: Default::default(), cache: Default::default(), ctx: Default::default(), subscribe: None, max_pools_per_pair: 8 }
    }

    /// Start the websocket feed (`wss_url`), keeping at most `max_subs` accounts subscribed.
    pub fn with_websocket(mut self, wss_url: String, max_subs: usize) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subscribe = Some(tx);
        let cache = self.cache.clone();
        tokio::spawn(ws_loop(wss_url, rx, cache, max_subs));
        self
    }

    /// Discover the pools of a pair once (cached) and subscribe to their accounts.
    pub async fn ensure_pair(&self, a: &Pubkey, b: &Pubkey) -> Result<()> {
        let k = pair_key(a, b);
        if self.pairs.read().await.contains_key(&k) {
            return Ok(());
        }
        let mut v = discover_pair(&self.rpc, a, b).await;
        let mut ctx = self.ctx.read().await.clone();
        crate::venues::refresh(&self.rpc, &mut v, &mut ctx).await?;
        // keep the deepest pools: dust pools cost a refresh each time and never win a split
        v.retain(|p| p.depth_hint(a) > 0 || p.depth_hint(b) > 0);
        let depth = |p: &Box<dyn Venue>| p.depth_hint(a).max(1) as f64 * p.depth_hint(b).max(1) as f64;
        v.sort_by(|x, y| depth(y).partial_cmp(&depth(x)).unwrap_or(std::cmp::Ordering::Equal));
        if let Some(top) = v.first().map(|p| depth(p)) {
            v.retain(|p| depth(p) >= top * 1e-6);
        }
        v.truncate(self.max_pools_per_pair);
        *self.ctx.write().await = ctx;
        if let Some(tx) = &self.subscribe {
            let keys: Vec<Pubkey> = v.iter().flat_map(|p| p.deps()).collect();
            let _ = tx.send(keys);
        }
        self.pairs.write().await.insert(k, v);
        Ok(())
    }

    /// Venues for every pair needed to route input->output through `mids`, refreshed to the latest slot.
    pub async fn snapshot(&self, input: &Pubkey, output: &Pubkey, mids: &[Pubkey]) -> Result<(Vec<Box<dyn Venue>>, Ctx)> {
        let mut pairs = vec![pair_key(input, output)];
        for m in mids {
            if m != input && m != output {
                pairs.push(pair_key(input, m));
                pairs.push(pair_key(m, output));
            }
        }
        let jobs = pairs.iter().map(|(a, b)| self.ensure_pair(a, b));
        for r in futures::future::join_all(jobs).await {
            r?;
        }
        let mut venues: Vec<Box<dyn Venue>> = vec![];
        {
            let g = self.pairs.read().await;
            let mut seen = HashSet::new();
            for p in &pairs {
                for v in g.get(p).into_iter().flatten() {
                    if seen.insert(v.address()) {
                        venues.push(v.clone());
                    }
                }
            }
        }
        let mut ctx = self.ctx.read().await.clone();
        crate::venues::refresh(&self.rpc, &mut venues, &mut ctx).await?;
        *self.ctx.write().await = ctx.clone();
        Ok((venues, ctx))
    }

    /// Quote from the websocket cache only (no RPC round trip). Accounts missing from the cache fall back
    /// to the last refresh.
    pub async fn cached(&self, input: &Pubkey, output: &Pubkey, mids: &[Pubkey]) -> Option<(Vec<Box<dyn Venue>>, Ctx)> {
        let cache = self.cache.read().await;
        let g = self.pairs.read().await;
        let mut venues: Vec<Box<dyn Venue>> = vec![];
        let mut keys = vec![pair_key(input, output)];
        for m in mids {
            keys.push(pair_key(input, m));
            keys.push(pair_key(m, output));
        }
        let mut seen = HashSet::new();
        for k in keys {
            for v in g.get(&k)?.iter() {
                if seen.insert(v.address()) {
                    let mut v = v.clone();
                    if v.deps().iter().all(|d| cache.contains_key(d)) {
                        let _ = v.apply(&cache);
                    }
                    venues.push(v);
                }
            }
        }
        let mut ctx = self.ctx.read().await.clone();
        if let Some(c) = cache.get(&ids::CLOCK).and_then(|a| crate::rpc::parse_clock(&a.data)) {
            ctx.slot = c.0;
            ctx.ts = c.1;
            ctx.epoch = c.2;
        }
        Some((venues, ctx))
    }

    pub async fn mint(&self, m: &Pubkey) -> Option<MintInfo> {
        self.ctx.read().await.mints.get(m).cloned()
    }
}

async fn ws_loop(url: String, mut rx: mpsc::UnboundedReceiver<Vec<Pubkey>>, cache: Arc<RwLock<AccountMap>>, max_subs: usize) {
    let mut wanted: Vec<Pubkey> = vec![ids::CLOCK];
    loop {
        let conn = tokio_tungstenite::connect_async(url.as_str()).await;
        let Ok((mut ws, _)) = conn else {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            continue;
        };
        let mut id: u64 = 0;
        let mut by_req: HashMap<u64, Pubkey> = HashMap::new();
        let mut by_sub: HashMap<u64, Pubkey> = HashMap::new();
        let mut subscribed: HashSet<Pubkey> = HashSet::new();
        let send_subs = |ws_keys: Vec<Pubkey>, id: &mut u64, by_req: &mut HashMap<u64, Pubkey>, subscribed: &mut HashSet<Pubkey>| {
            let mut msgs = vec![];
            for k in ws_keys {
                if subscribed.len() >= max_subs || !subscribed.insert(k) {
                    continue;
                }
                *id += 1;
                by_req.insert(*id, k);
                msgs.push(json!({"jsonrpc":"2.0","id":*id,"method":"accountSubscribe","params":[k.to_string(),{"encoding":"base64","commitment":"processed"}]}).to_string());
            }
            msgs
        };
        for m in send_subs(wanted.clone(), &mut id, &mut by_req, &mut subscribed) {
            if ws.send(tokio_tungstenite::tungstenite::Message::Text(m)).await.is_err() {
                break;
            }
            // polite: at most ~20 subscription requests per second
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        loop {
            tokio::select! {
                keys = rx.recv() => {
                    let Some(keys) = keys else { return };
                    wanted.extend(keys.iter().copied());
                    for m in send_subs(keys, &mut id, &mut by_req, &mut subscribed) {
                        if ws.send(tokio_tungstenite::tungstenite::Message::Text(m)).await.is_err() { break; }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
                msg = ws.next() => {
                    let Some(Ok(msg)) = msg else { break };
                    let tokio_tungstenite::tungstenite::Message::Text(t) = msg else { continue };
                    let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                    if let (Some(req), Some(sub)) = (v["id"].as_u64(), v["result"].as_u64()) {
                        if let Some(k) = by_req.remove(&req) { by_sub.insert(sub, k); }
                        continue;
                    }
                    if v["method"] == "accountNotification" {
                        let sub = v["params"]["subscription"].as_u64().unwrap_or(0);
                        if let Some(k) = by_sub.get(&sub) {
                            let acc: Option<Account> = parse_account(&v["params"]["result"]["value"]);
                            let mut c = cache.write().await;
                            match acc { Some(a) => { c.insert(*k, a); } None => { c.remove(k); } }
                        }
                    }
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}
