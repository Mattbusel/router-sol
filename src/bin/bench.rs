//! Benchmark: for each trade, route with our engine, build the transaction from the venues' own
//! instructions, simulate it against mainnet (sigVerify=false) as a fresh wallet funded by a wallet that
//! really holds the input, and compare the simulated output with Jupiter Metis (/build), the Jupiter
//! meta-aggregator (/order: Metis, JupiterZ RFQ, DFlow, OKX) and DFlow and OKX isolated through /order's
//! excludeRouters. One JSON line per trade goes to $OUT (default bench/results.jsonl).
//!
//! Env: RPC_URL, RPC_RPS, JUPITER_API_KEY, JUP_RPS, JUP_BURST, MAX_TRADES, SIZES (usd, comma list), CLASSES,
//! MIDS_OFF=1 (direct pools only), MAX_LEGS, ROUNDS, SEED, CHAIN=0 (no exact two-hop chaining),
//! MODE=newpools | venuecheck.

use anyhow::{anyhow, Result};
use router_sol::compete::Jupiter;
use router_sol::exec::{build, leg_step, verify, BuildOpts};
use router_sol::pubkey::{ids, Pubkey};
use router_sol::router::{Leg, Route, Router};
use router_sol::rpc::Rpc;
use router_sol::state::Store;
use router_sol::token::parse_token_account;
use router_sol::tx::LookupTable;
use router_sol::venues::jupexec::{self, JupStep};
use router_sol::venues::{Ctx, Venue};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::time::Instant;

struct Tok {
    mint: Pubkey,
    symbol: String,
    class: &'static str,
    decimals: u8,
}

fn env(k: &str, d: &str) -> String {
    std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| d.to_string())
}

const MAJORS: &[(&str, &str)] = &[
    ("JUP", "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN"),
    ("BONK", "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263"),
    ("WIF", "EKpQGSJtjMFqKZ9KQanSqYXRcF8fBopzLHYxdM65zcjm"),
    ("JTO", "jtojtomepa8beP8AuQc6eXt5FriJwfFMwQx2v2f9mCL"),
    ("PYTH", "HZ1JovNiVvGrGNiiYvEozEVgZ58xaU3RKwX8eACQBCt3"),
    ("RAY", "4k3Dyjzvzp8eMZWUXbBCjEvwSkkk59S5iCNLY3QrkX6R"),
    ("JitoSOL", "J1toso1uCk3RLmjorhTtrVwY9HJ7X8V9yYac6Y7kGCPn"),
    ("mSOL", "mSoLzYCxHdYgdzU16g5QSh3i5K3z3KZK7ytfqcJm7So"),
    ("TRUMP", "6p6xgHyF7AeE6TZkSmFsko444wqoP15icUSqi2jfGiPN"),
    ("PENGU", "2zMMhcVQEXDtdE6vsFS7S7D5oUodfJHE8vd1gnBouauv"),
    ("POPCAT", "7GCihgDB8fe6KNjn2MYtkzZcRjQy3t9GHdC8uHYmW2hr"),
    ("cbBTC", "cbbtcf3aa214zXHbiAZQwf4122FBYbraNdFqgw4iMij"),
];

#[derive(Clone, Copy)]
struct Wallet {
    owner: Pubkey,
    token_account: Pubkey,
    balance: u64,
}

/// Exchange wallets that hold large USDC/USDT/SOL balances in their ATAs (checked live, never assumed).
const KNOWN_HOLDERS: &[&str] = &[
    "A77HErqtfN1hLLpvZ9pCtu66FEtM8BveoaKbbMoZ4RiR",
    "AC5RDfQFmDS1deWZos921JfqscXdByf8BKHs5ACWjtW2",
    "5tzFkiKscXHK5ZXCGbXZxdw7gTjjD1mBwuoFbhUvuAi9",
    "GJRs4FwHtemZ5ZE9x3FNvJ8TMwitKTh21yxdRPqn7npE",
    "H8sMJSCQxfKiFTCfDR3DUMLPwcRbM61LGFJ8N4dK3WjS",
    "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",
];

async fn token_whale(rpc: &Rpc, mint: &Pubkey, need: u64) -> Option<Wallet> {
    // 1) known large wallets' ATAs (one call)
    let owners: Vec<Pubkey> = KNOWN_HOLDERS.iter().filter_map(|s| s.parse().ok()).collect();
    let atas: Vec<Pubkey> = owners.iter().flat_map(|o| [router_sol::pubkey::ata(o, mint, &ids::TOKEN), router_sol::pubkey::ata(o, mint, &ids::TOKEN_2022)]).collect();
    let mut found = vec![];
    if let Ok((_, accs)) = rpc.get_multiple_accounts(&atas).await {
        for (k, a) in atas.iter().zip(accs) {
            let frozen = a.as_ref().map(|a| a.data.get(108) == Some(&2)).unwrap_or(false);
            if let Some(t) = a.and_then(|a| parse_token_account(&a.data)) {
                if t.amount >= need && t.mint == *mint && !frozen {
                    found.push(Wallet { owner: t.owner, token_account: *k, balance: t.amount });
                }
            }
        }
    }
    // 2) the token's largest accounts
    if found.is_empty() {
        let largest = rpc.token_largest_accounts(mint).await.ok()?;
        let keys: Vec<Pubkey> = largest.iter().map(|x| x.0).collect();
        let (_, accs) = rpc.get_multiple_accounts(&keys).await.ok()?;
        for (k, a) in keys.iter().zip(accs) {
            let Some(a) = a else { continue };
            let Some(t) = parse_token_account(&a.data) else { continue };
            if t.amount >= need && t.mint == *mint && a.data.get(108) != Some(&2) {
                found.push(Wallet { owner: t.owner, token_account: *k, balance: t.amount });
            }
        }
    }
    // ordinary wallets only: a PDA owner is usually a pool or program vault, which the route itself may touch
    found.retain(|w| w.owner.is_on_curve());
    found.sort_by_key(|w| w.balance);
    found.into_iter().next()
}

/// Lookup tables that already hold a pool's accounts, found in the pool's recent transactions (cached per pool).
async fn tables_for_pools(rpc: &Rpc, pools: &[Pubkey], seen: &mut HashSet<Pubkey>, tables: &mut Vec<LookupTable>) {
    let mut keys: Vec<Pubkey> = vec![];
    for p in pools {
        if seen.insert(*p) {
            if let Ok(ks) = rpc.recent_lookup_tables(p, 3).await {
                keys.extend(ks);
            }
        }
    }
    keys.sort();
    keys.dedup();
    keys.retain(|k| !tables.iter().any(|t| t.key == *k));
    if keys.is_empty() {
        return;
    }
    if let Ok((_, accs)) = rpc.get_multiple_accounts(&keys).await {
        for (k, a) in keys.iter().zip(accs) {
            if let Some(t) = a.and_then(|a| LookupTable::parse(*k, &a.data)) {
                tables.push(t);
            }
        }
    }
}

/// A fresh wallet for each simulation: the real holder funds it inside the same transaction, so every output
/// account it ends with starts at zero and the simulated balance is exactly what the route delivered (busy
/// exchange wallets change balance between a separate read and the simulation).
fn fresh_user() -> Pubkey {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let h: [u8; 32] = Sha256::digest(format!("router-sol fresh user {n} {t}").as_bytes()).into();
    Pubkey(h)
}

/// Move `amount` of `mint` from the real holder to the fresh wallet `u`.
fn fund_ixs(payer: &Pubkey, holder: &Pubkey, holder_src: Option<Pubkey>, u: &Pubkey, mint: &Pubkey, ctx: &Ctx, amount: u64) -> Vec<router_sol::tx::Instruction> {
    match holder_src {
        None => vec![router_sol::token::system_transfer(holder, u, amount + 10_000_000)],
        Some(src) => {
            let prog = ctx.token_program(mint);
            let dec = ctx.mint(mint).map(|m| m.decimals).unwrap_or(0);
            // a little extra covers Token-2022 transfer fees; the swap spends exactly `amount`
            let send = amount.saturating_add(amount / 50 + 1);
            vec![
                router_sol::token::create_ata_idempotent(payer, u, mint, &prog),
                router_sol::token::transfer_checked(&prog, &src, mint, &router_sol::pubkey::ata(u, mint, &prog), holder, send, dec),
            ]
        }
    }
}

const SOL_WHALES: &[&str] = &[
    "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM",
    "5tzFkiKscXHK5ZXCGbXZxdw7gTjjD1mBwuoFbhUvuAi9",
    "H8sMJSCQxfKiFTCfDR3DUMLPwcRbM61LGFJ8N4dK3WjS",
    "GJRs4FwHtemZ5ZE9x3FNvJ8TMwitKTh21yxdRPqn7npE",
    "AC5RDfQFmDS1deWZos921JfqscXdByf8BKHs5ACWjtW2",
    "2ojv9BAiHUrvsm9gxDe7fJSzbNZSJcxZvf8dqmWGHG8S",
];

async fn sol_whale(rpc: &Rpc) -> Result<(Pubkey, u64)> {
    let mut best = (Pubkey::default(), 0u64);
    for s in SOL_WHALES {
        let k: Pubkey = s.parse()?;
        let (_, a) = rpc.get_multiple_accounts(&[k]).await?;
        if let Some(a) = a.into_iter().next().flatten() {
            if a.owner == ids::SYSTEM && a.data.is_empty() && a.lamports > best.1 {
                best = (k, a.lamports);
            }
        }
    }
    if best.1 == 0 {
        return Err(anyhow!("no SOL wallet found"));
    }
    Ok(best)
}

fn bps(ours: u64, theirs: u64) -> Option<f64> {
    if theirs == 0 {
        return None;
    }
    Some((ours as f64 - theirs as f64) / theirs as f64 * 10_000.0)
}

/// Deterministic shuffle (xorshift), so a capped run still mixes sizes and directions.
fn shuffle<T>(v: &mut [T], seed: u64) {
    let mut x = seed | 1;
    for i in (1..v.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

/// Shared state across trades.
struct Bench {
    rpc: Rpc,
    jup: Jupiter,
    store: Store,
    tables: Vec<LookupTable>,
    alt_seen: HashSet<Pubkey>,
    steps: HashMap<(Pubkey, Pubkey, Pubkey), JupStep>,
    /// executor templates that failed sampling recently: key -> unix time
    failed: HashMap<(Pubkey, Pubkey, Pubkey), u64>,
    sol_wallet: Pubkey,
    sol_lamports: u64,
    mids: Vec<Pubkey>,
    max_legs: usize,
    use_jup_exec: bool,
    chain: bool,
}

fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

#[tokio::main]
async fn main() -> Result<()> {
    let rpc = Rpc::new(&env("RPC_URL", "https://api.mainnet-beta.solana.com"), env("RPC_RPS", "3").parse()?);
    let jup = Jupiter::with_burst(std::env::var("JUPITER_API_KEY").ok(), env("JUP_RPS", "0.9").parse()?, env("JUP_BURST", "4").parse()?);
    let out_path = env("OUT", "bench/results.jsonl");
    if let Some(dir) = std::path::Path::new(&out_path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut out = std::fs::OpenOptions::new().create(true).append(true).open(&out_path)?;
    let max_trades: usize = env("MAX_TRADES", "400").parse()?;
    let sizes: Vec<f64> = env("SIZES", "100,1000,10000,100000,1000000").split(',').filter_map(|s| s.parse().ok()).collect();
    let classes = env("CLASSES", "sol-stable,stable,major,trending,fresh");
    let max_legs: usize = env("MAX_LEGS", "4").parse()?;
    let mids: Vec<Pubkey> = if env("MIDS_OFF", "0") == "1" { vec![] } else { vec![ids::WSOL, ids::USDC, ids::USDT] };
    let seed: u64 = env("SEED", "7").parse()?;

    // ---- universe
    let mut toks: Vec<Tok> = vec![];
    if classes.contains("sol-stable") {
        toks.push(Tok { mint: ids::WSOL, symbol: "SOL".into(), class: "sol-stable", decimals: 9 });
    }
    if classes.split(',').any(|c| c == "stable") {
        toks.push(Tok { mint: ids::USDT, symbol: "USDT".into(), class: "stable", decimals: 6 });
    }
    if classes.contains("major") {
        for (s, m) in MAJORS {
            toks.push(Tok { mint: m.parse()?, symbol: s.to_string(), class: "major", decimals: 0 });
        }
    }
    let known: HashSet<String> = MAJORS.iter().map(|x| x.1.to_string()).collect();
    for (class, path, min_liq, take) in [("trending", "toptraded/24h?limit=40", 200_000.0, 14usize), ("fresh", "recent", 20_000.0, 10usize)] {
        if !classes.contains(class) {
            continue;
        }
        let list = jup.tokens(path).await.unwrap_or_default();
        let mut n = 0;
        for t in list {
            let id = t["id"].as_str().unwrap_or("");
            let liq = t["liquidity"].as_f64().unwrap_or(0.0);
            if id.is_empty() || known.contains(id) || liq < min_liq || id == ids::WSOL.to_string() || id == ids::USDC.to_string() || id == ids::USDT.to_string() {
                continue;
            }
            if t["audit"]["isSus"].as_bool() == Some(true) {
                continue;
            }
            toks.push(Tok { mint: id.parse()?, symbol: t["symbol"].as_str().unwrap_or("?").to_string(), class, decimals: t["decimals"].as_u64().unwrap_or(0) as u8 });
            n += 1;
            if n >= take {
                break;
            }
        }
    }
    let mut mints: Vec<Pubkey> = toks.iter().map(|t| t.mint).collect();
    mints.extend([ids::WSOL, ids::USDC, ids::USDT]);
    let prices = jup.prices(&mints).await?;
    let (sol_wallet, sol_lamports) = sol_whale(&rpc).await?;
    eprintln!("universe: {} tokens; SOL wallet {sol_wallet} holds {:.0} SOL", toks.len(), sol_lamports as f64 / 1e9);

    let mut store = Store::new(rpc.clone());
    store.max_pools_per_pair = env("MAX_POOLS", "12").parse()?;
    let mut b = Bench {
        rpc: rpc.clone(),
        jup: jup.clone(),
        store,
        tables: vec![],
        alt_seen: Default::default(),
        steps: HashMap::new(),
        failed: HashMap::new(),
        sol_wallet,
        sol_lamports,
        mids: mids.clone(),
        max_legs,
        use_jup_exec: env("JUP_EXEC", "1") == "1",
        chain: env("CHAIN", "1") == "1",
    };
    match env("MODE", "").as_str() {
        "newpools" => return newpools(&mut b, &mut out, prices.get(&ids::WSOL).copied().unwrap_or(0.0)).await,
        "venuecheck" => return venuecheck(&mut b, &mut out, &toks, &prices).await,
        _ => {}
    }
    let started = Instant::now();

    // the trade plan: every token x base x direction x size, shuffled per token so a capped run covers every
    // size, interleaved across tokens so it covers every class; ROUNDS repeats the plan (other market state)
    let rounds: usize = env("ROUNDS", "1").parse()?;
    let mut per_tok: Vec<Vec<(Pubkey, Pubkey, f64)>> = vec![];
    for (ti, t) in toks.iter().enumerate() {
        let bases: Vec<Pubkey> = match t.class {
            "sol-stable" => vec![ids::USDC, ids::USDT],
            "stable" => vec![ids::USDC],
            _ => vec![ids::WSOL, ids::USDC],
        };
        let mut v = vec![];
        for usd in &sizes {
            for base in &bases {
                v.push((*base, t.mint, *usd));
                v.push((t.mint, *base, *usd));
            }
        }
        shuffle(&mut v, seed.wrapping_mul(1_000_003).wrapping_add(ti as u64 * 7919 + 1));
        per_tok.push(v);
    }
    let longest = per_tok.iter().map(|v| v.len()).max().unwrap_or(0);
    let mut plan: Vec<(usize, Pubkey, Pubkey, f64)> = vec![];
    for _ in 0..rounds {
        for k in 0..longest {
            for (i, v) in per_tok.iter().enumerate() {
                if let Some((inp, outp, usd)) = v.get(k) {
                    plan.push((i, *inp, *outp, *usd));
                }
            }
        }
    }
    eprintln!("plan: {} trades ({} rounds)", plan.len().min(max_trades), rounds);
    let mut done = 0usize;
    for (i, input, output, usd) in plan.into_iter().take(max_trades) {
        let t = &toks[i];
        let Some(px) = prices.get(&input).copied() else { continue };
        let dec = if let Some(m) = b.store.mint(&input).await {
            m.decimals
        } else {
            let (_, a) = rpc.get_multiple_accounts(&[input]).await?;
            a.first().cloned().flatten().and_then(|a| router_sol::token::MintInfo::parse(&a.owner, &a.data)).map(|m| m.decimals).unwrap_or(t.decimals)
        };
        let amount = (usd / px * 10f64.powi(dec as i32)) as u64;
        if amount == 0 {
            continue;
        }
        let rec = run_trade(&mut b, t, input, output, amount, usd).await;
        let line = match rec {
            Ok(v) => v,
            Err(e) => json!({"symbol": t.symbol, "class": t.class, "input": input, "output": output, "usd": usd, "amount_in": amount, "error": format!("{e:#}")}),
        };
        writeln!(out, "{}", line)?;
        out.flush()?;
        done += 1;
        eprintln!("[{done}] {:.0}s {} {} ${usd} -> {}", started.elapsed().as_secs_f64(), t.class, t.symbol, line.get("summary").and_then(|s| s.as_str()).unwrap_or_else(|| line.get("error").and_then(|e| e.as_str()).unwrap_or("")));
    }
    eprintln!("done: {done} trades, {} RPC calls", rpc.calls.load(std::sync::atomic::Ordering::Relaxed));
    Ok(())
}

/// Brand-new pools: watch PumpSwap and Meteora DAMM v2 pool creations live (logsSubscribe) and quote each new
/// token within seconds, against Jupiter's answers for the same trade.
async fn newpools(b: &mut Bench, out: &mut std::fs::File, sol_usd: f64) -> Result<()> {
    use futures::StreamExt;
    let wss = env("WSS_URL", "wss://api.mainnet-beta.solana.com");
    let minutes: u64 = env("WATCH_MINUTES", "60").parse()?;
    let max_pools: usize = env("NEW_MAX", "40").parse()?;
    let deadline = Instant::now() + std::time::Duration::from_secs(minutes * 60);
    // (re)connect and subscribe to pool-creation logs; the public endpoint drops long-lived streams
    async fn connect(wss: &str) -> Option<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
        use futures::SinkExt;
        let (mut ws, _) = tokio_tungstenite::connect_async(wss).await.ok()?;
        for (i, prog) in [router_sol::venues::pumpswap::PROGRAM, router_sol::venues::damm::PROGRAM].iter().enumerate() {
            let sub = json!({"jsonrpc":"2.0","id":i + 1,"method":"logsSubscribe","params":[{"mentions":[prog.to_string()]},{"commitment":"confirmed"}]});
            ws.send(tokio_tungstenite::tungstenite::Message::Text(sub.to_string())).await.ok()?;
        }
        Some(ws)
    }
    let mut ws = connect(&wss).await.ok_or_else(|| anyhow!("websocket connect failed"))?;
    let mut reconnects = 0u32;
    let mut seen: HashSet<Pubkey> = Default::default();
    let mut done = 0usize;
    while Instant::now() < deadline && seen.len() < max_pools {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(90), ws.next()).await;
        let t = match msg {
            Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t)))) => t,
            Ok(Some(Ok(_))) => continue,
            // closed, errored or silent for 90 s: reconnect
            _ => {
                reconnects += 1;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                if let Some(w) = connect(&wss).await {
                    ws = w;
                }
                continue;
            }
        };
        let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
        let val = &v["params"]["result"]["value"];
        if !val["err"].is_null() {
            continue;
        }
        let logs: Vec<&str> = val["logs"].as_array().map(|a| a.iter().filter_map(|l| l.as_str()).collect()).unwrap_or_default();
        // PumpSwap graduations and Meteora DAMM v2 pool creations
        if !logs.iter().any(|l| l.contains("Instruction: CreatePool") || l.contains("Instruction: InitializePool") || l.contains("Instruction: InitializeCustomizablePool")) {
            continue;
        }
        let Some(sig) = val["signature"].as_str() else { continue };
        let created = Instant::now();
        let tx = b.rpc.call("getTransaction", json!([sig, {"encoding": "json", "maxSupportedTransactionVersion": 0, "commitment": "confirmed"}])).await;
        let Ok(tx) = tx else { continue };
        let mut mints: Vec<Pubkey> = tx["meta"]["postTokenBalances"].as_array().map(|a| a.iter().filter_map(|b| b["mint"].as_str().and_then(|m| m.parse().ok())).collect()).unwrap_or_default();
        mints.sort();
        mints.dedup();
        mints.retain(|m| *m != ids::WSOL && *m != ids::USDC && *m != ids::USDT);
        let Some(token) = mints.first().copied() else { continue };
        if !seen.insert(token) {
            continue;
        }
        let tok = Tok { mint: token, symbol: format!("new:{}", &token.to_string()[..6]), class: "brand-new", decimals: 0 };
        for usd in [100.0, 1000.0] {
            let amount = (usd / sol_usd.max(1.0) * 1e9) as u64;
            let rec = run_trade(b, &tok, ids::WSOL, token, amount, usd).await;
            let mut line = match rec {
                Ok(v) => v,
                Err(e) => json!({"symbol": tok.symbol, "class": tok.class, "input": ids::WSOL, "output": token, "usd": usd, "amount_in": amount, "error": format!("{e:#}")}),
            };
            line["secs_after_pool_creation"] = json!(created.elapsed().as_secs_f64());
            line["create_signature"] = json!(sig);
            writeln!(out, "{}", line)?;
            out.flush()?;
            done += 1;
            eprintln!("[new {done}] {} ${usd} -> {}", tok.symbol, line.get("summary").and_then(|s| s.as_str()).unwrap_or_else(|| line.get("error").and_then(|e| e.as_str()).unwrap_or("")));
        }
    }
    eprintln!("newpools done: {} pools, {done} trades, {reconnects} reconnects", seen.len());
    Ok(())
}

/// Metis's route, step by step, for diagnosis (which pools it used that we did not).
fn metis_route(raw: &Value) -> Value {
    json!(raw["routePlan"]
        .as_array()
        .map(|a| a
            .iter()
            .map(|p| json!({
                "label": p["swapInfo"]["label"], "pool": p["swapInfo"]["ammKey"], "in": p["swapInfo"]["inputMint"], "out": p["swapInfo"]["outputMint"],
                "in_amount": p["swapInfo"]["inAmount"], "out_amount": p["swapInfo"]["outAmount"],
            }))
            .collect::<Vec<_>>())
        .unwrap_or_default())
}

/// For harvested steps on pools we also hold natively: does our own `route_v2` step encoding match Jupiter's?
fn step_checks(harvested: &[JupStep], venues: &[Box<dyn Venue>], ctx: &Ctx) -> Vec<Value> {
    let mut out = vec![];
    for h in harvested {
        let Some(v) = venues.iter().find(|v| v.address() == h.pool && v.as_jup().is_none()) else { continue };
        let leg = Leg { venue: 0, label: v.label().into(), pool: h.pool, input: h.input, output: h.output, amount_in: 1_000_000, expected_out: 0, hop: 1 };
        let Some(ours) = leg_step(v.as_ref(), &leg, ctx) else {
            out.push(json!({"label": v.label(), "pool": h.pool, "theirs": jupexec::swap_name(&h.swap), "ours": null}));
            continue;
        };
        let first_diff = ours.slice.iter().zip(&h.slice).position(|(a, b)| a.pubkey != b.pubkey || a.is_writable != b.is_writable);
        out.push(json!({
            "label": v.label(), "pool": h.pool, "theirs": jupexec::swap_name(&h.swap), "ours": jupexec::swap_name(&ours.swap),
            "same_variant": h.swap.first() == ours.swap.first(), "len_theirs": h.slice.len(), "len_ours": ours.slice.len(),
            "first_diff": first_diff,
            "diff": first_diff.map(|i| json!([h.slice[i].pubkey, ours.slice[i].pubkey])),
        }));
    }
    out
}

/// Build with up to `max_legs` legs; when the transaction does not fit, route again with fewer.
fn build_fitting(venues: &[Box<dyn Venue>], ctx: &Ctx, route: &Route, opts: &BuildOpts, tables: &[LookupTable], bh: &[u8; 32], max_legs: usize, mids: &[Pubkey]) -> (Route, Result<router_sol::exec::Built>) {
    let mut built = build(route, venues, ctx, opts, tables, bh);
    let mut r2 = route.clone();
    if built.is_ok() {
        return (r2, built);
    }
    let mut tries: Vec<(usize, bool)> = (2..max_legs).rev().map(|l| (l, true)).collect();
    tries.extend([(2, false), (1, false)]);
    for (legs, use_mids) in tries {
        let mut rr = Router::new(venues, ctx);
        rr.max_legs = legs;
        rr.max_side = 1;
        if let Some(r) = rr.route(&route.input, &route.output, route.amount_in, if use_mids { mids } else { &[] }) {
            let b = build(&r, venues, ctx, opts, tables, bh);
            if b.is_ok() {
                return (r, b);
            }
            r2 = r;
            built = b;
        }
    }
    (r2, built)
}

async fn run_trade(b: &mut Bench, t: &Tok, input: Pubkey, output: Pubkey, amount: u64, usd: f64) -> Result<Value> {
    let rpc = b.rpc.clone();
    let jup = b.jup.clone();
    let mids = b.mids.clone();
    // the wallet that really holds the input; the route itself runs as a fresh wallet it funds
    let (holder, holder_src) = if input == ids::WSOL {
        if amount + 50_000_000 > b.sol_lamports {
            return Err(anyhow!("no SOL wallet large enough"));
        }
        (b.sol_wallet, None)
    } else {
        let w = token_whale(&rpc, &input, amount.saturating_add(amount / 20)).await.ok_or_else(|| anyhow!("no holder with enough {}", input))?;
        (w.owner, Some(w.token_account))
    };
    let user = fresh_user();

    // Metis first: its answer carries the lookup tables and the prop-AMM pools (our executor templates)
    let jb = jup.build(&input, &output, amount, &b.sol_wallet).await;
    let mut harvest_err: Option<String> = None;
    let mut fresh: Vec<(Pubkey, Pubkey, Pubkey)> = vec![];
    let mut harvested: Vec<JupStep> = vec![];
    if let Ok(jbv) = &jb {
        for lt in &jbv.tables {
            if !b.tables.iter().any(|x| x.key == lt.key) {
                b.tables.push(lt.clone());
            }
        }
        if b.tables.len() > 400 {
            let n = b.tables.len() - 400;
            b.tables.drain(0..n);
        }
        match jupexec::harvest(&rpc, &jbv.raw, &b.sol_wallet).await {
            Ok(hs) => {
                for h in hs {
                    fresh.push(h.key());
                    harvested.push(h.clone());
                    b.steps.insert(h.key(), h);
                }
            }
            Err(e) => harvest_err = Some(format!("{e:#}")),
        }
    }

    let t0 = Instant::now();
    let (native, ctx) = b.store.snapshot(&input, &output, &mids).await?;
    let fetch_ms = t0.elapsed().as_millis() as u64;
    let native_pools: HashSet<Pubkey> = native.iter().map(|v| v.address()).collect();
    let checks = step_checks(&harvested, &native, &ctx);
    let src: Option<Pubkey> = holder_src.map(|_| router_sol::pubkey::ata(&user, &input, &ctx.token_program(&input)));
    let mut venues: Vec<Box<dyn Venue>> = native;
    let mut sampled = vec![];
    if b.use_jup_exec {
        // executor venues for this trade's pairs: this trade's Metis pools first, then earlier harvests;
        // skip templates that failed sampling in the last 10 minutes
        let mut pairs = vec![(input, output)];
        for m in &mids {
            if *m != input && *m != output {
                pairs.push((input, *m));
                pairs.push((*m, output));
            }
        }
        let now = now_s();
        b.failed.retain(|_, t| now.saturating_sub(*t) < 600);
        let mut cand: Vec<(Pubkey, Pubkey, Pubkey)> = b.steps.keys().filter(|k| pairs.contains(&(k.1, k.2)) && !native_pools.contains(&k.0) && !b.failed.contains_key(k)).cloned().collect();
        cand.sort_by_key(|k| (!fresh.contains(k), k.1 != input, k.0));
        cand.truncate(env("JUP_EXEC_MAX", "8").parse().unwrap_or(8));
        let (bh, _) = rpc.latest_blockhash().await?;
        let est_mid: HashMap<Pubkey, u64> = {
            let nr = Router::new(&venues, &ctx);
            mids.iter().filter(|m| **m != input).filter_map(|m| nr.route(&input, m, amount, &[]).map(|r| (*m, r.expected_out))).collect()
        };
        for k in cand {
            let mut st = b.steps[&k].clone();
            let (h, h_src, base) = if st.input == input {
                (holder, holder_src, amount)
            } else {
                // second hop: size around what the first hop yields
                let est = est_mid.get(&st.input).copied().unwrap_or(0);
                if est == 0 {
                    continue;
                }
                if st.input == ids::WSOL {
                    (b.sol_wallet, None, est)
                } else {
                    match token_whale(&rpc, &st.input, est * 3 / 2 + est / 20).await {
                        Some(w) => (w.owner, Some(w.token_account), est),
                        None => continue,
                    }
                }
            };
            let fracs: &[f64] = if st.input == input { &[0.1, 0.3, 0.6, 1.0] } else { &[0.25, 0.6, 1.0, 1.4] };
            let sizes: Vec<u64> = fracs.iter().map(|f| ((base as f64) * f) as u64).filter(|x| *x > 0).collect();
            let u = fresh_user();
            let pre = fund_ixs(&b.sol_wallet, &h, h_src, &u, &st.input, &ctx, sizes.last().copied().unwrap_or(0));
            let u_src = h_src.map(|_| router_sol::pubkey::ata(&u, &st.input, &ctx.token_program(&st.input)));
            match jupexec::sample(&rpc, &mut st, &sizes, &u, u_src, &b.sol_wallet, &ctx, &b.tables, &bh, &pre).await {
                Ok(()) if !st.samples.is_empty() => {
                    sampled.push(json!({"label": st.label, "pool": st.pool, "variant": jupexec::swap_name(&st.swap), "input": st.input, "output": st.output, "samples": st.samples.len(), "cu": st.cu, "partial": st.sample_error}));
                    venues.push(Box::new(st));
                }
                Ok(()) => {
                    if st.samples.is_empty() {
                        b.failed.insert(k, now_s());
                    }
                    sampled.push(json!({"label": st.label, "pool": st.pool, "variant": jupexec::swap_name(&st.swap), "samples": 0, "error": st.sample_error}))
                }
                Err(e) => {
                    b.failed.insert(k, now_s());
                    sampled.push(json!({"label": st.label, "pool": st.pool, "error": format!("{e:#}")}))
                }
            }
        }
    }
    let t1 = Instant::now();
    let mut router = Router::new(&venues, &ctx);
    router.max_legs = b.max_legs;
    let mut route = router.route(&input, &output, amount, &mids);
    let route_ms = t1.elapsed().as_millis() as u64;
    // executor curves are interpolated between samples: measure the first-hop executor legs at the amounts
    // the router chose, then route once more with those points
    let mut points: Vec<(usize, (u64, u64))> = vec![];
    if let Some(r) = &route {
        let legs: Vec<(usize, u64)> = r.legs.iter().filter(|l| l.hop == 1).map(|l| (l.venue, l.amount_in)).collect();
        for (vi, a) in legs {
            let Some(st) = venues[vi].as_jup() else { continue };
            if st.samples.iter().any(|s| s.0 == a) {
                continue;
            }
            let mut one = st.clone();
            let (bh, _) = rpc.latest_blockhash().await?;
            let u = fresh_user();
            let pre = fund_ixs(&b.sol_wallet, &holder, holder_src, &u, &input, &ctx, a);
            let u_src = holder_src.map(|_| router_sol::pubkey::ata(&u, &input, &ctx.token_program(&input)));
            if jupexec::sample(&rpc, &mut one, &[a], &u, u_src, &b.sol_wallet, &ctx, &b.tables, &bh, &pre).await.is_ok() {
                if let Some(p) = one.samples.first() {
                    points.push((vi, *p));
                }
            }
        }
    }
    if !points.is_empty() {
        for (vi, (x, y)) in points {
            venues[vi].add_sample(x, y);
        }
        let mut router = Router::new(&venues, &ctx);
        router.max_legs = b.max_legs;
        if let Some(r2) = router.route(&input, &output, amount, &mids) {
            route = Some(r2);
        }
    }

    let mut jo_early: Option<Result<router_sol::compete::Quote>> = None;
    let mut ours = json!(null);
    let mut ours_out: u64 = 0;
    if let Some(route) = &route {
        let native_legs: Vec<Pubkey> = route.legs.iter().filter(|l| venues[l.venue].as_jup().is_none()).map(|l| l.pool).collect();
        tables_for_pools(&rpc, &native_legs, &mut b.alt_seen, &mut b.tables).await;
        let (bh, _) = rpc.latest_blockhash().await?;
        let mut opts = BuildOpts::new(user);
        opts.fee_payer = b.sol_wallet;
        opts.src_account = src;
        opts.pre = fund_ixs(&b.sol_wallet, &holder, holder_src, &user, &input, &ctx, amount);
        opts.cu_limit = Some(1_400_000);
        opts.chain = b.chain;
        opts.templates = b.steps.values().filter(|s| native_pools.contains(&s.pool)).cloned().collect();
        let (r2, built) = build_fitting(&venues, &ctx, route, &opts, &b.tables, &bh, b.max_legs, &mids);
        match built {
            Ok(bt) => {
                // our simulation and Jupiter's meta-aggregator quote are taken together
                let (v, o) = tokio::join!(verify(&rpc, &bt), jup.order(&input, &output, amount, &[]));
                let mut v = v?;
                jo_early = Some(o);
                // fixed second hops (routes that could not be chained): re-size them to what the first hops
                // actually delivered (minus 5 bps), re-simulate
                let mut bt = bt;
                let mut resized = false;
                if v.ok && !bt.chained && !bt.hop2_spend.is_empty() && v.leftover.iter().any(|x| x.1 > 0) {
                    let mut r3 = r2.clone();
                    for (mid, spent) in &bt.hop2_spend {
                        let left = v.leftover.iter().zip(&bt.mid_accounts).find(|(_, acc)| **acc == router_sol::pubkey::ata(&user, mid, &ctx.token_program(mid))).map(|(x, _)| x.1).unwrap_or(0);
                        let target = ((*spent + left) as u128 * 9_995 / 10_000) as u64;
                        let planned: u64 = r3.legs.iter().filter(|l| l.hop == 2 && l.input == *mid).map(|l| l.amount_in).sum();
                        if planned == 0 || target <= *spent {
                            continue;
                        }
                        let f = target as f64 / planned as f64;
                        for l in r3.legs.iter_mut().filter(|l| l.hop == 2 && l.input == *mid) {
                            l.amount_in = (l.amount_in as f64 * f) as u64;
                            l.expected_out = (l.expected_out as f64 * f) as u64;
                        }
                    }
                    let mut o2 = opts.clone();
                    o2.exact_hop2 = true;
                    o2.chain = false;
                    if let Ok(b2) = build(&r3, &venues, &ctx, &o2, &b.tables, &bh) {
                        if let Ok(v2) = verify(&rpc, &b2).await {
                            if v2.ok && v2.out > v.out {
                                v = v2;
                                bt = b2;
                                resized = true;
                            }
                        }
                    }
                }
                ours_out = v.out;
                let legs: Vec<Value> = bt
                    .legs
                    .iter()
                    .map(|l| {
                        let mut j = json!(l);
                        j["exec"] = json!(venues[l.venue].as_jup().is_some());
                        j
                    })
                    .collect();
                ours = json!({
                    "expected": bt.expected_out, "simulated": v.out, "ok": v.ok, "err": v.err, "cu": v.cu, "slot": v.slot, "hop2_resized": resized,
                    "chained": bt.chained, "tx_bytes": bt.size, "accounts": bt.accounts, "tables": bt.tables.len(), "leftover": v.leftover,
                    "legs": legs, "logs_tail": if v.ok { json!([]) } else { json!(v.logs_tail) },
                    "fetch_ms": fetch_ms, "route_ms": route_ms,
                });
            }
            Err(e) => {
                ours = json!({"expected": r2.expected_out, "build_error": format!("{e:#}"), "legs": r2.legs, "route_ms": route_ms});
            }
        }
    }

    // the other competitor quotes, together, right after our simulation
    let t_after = Instant::now();
    let jo_fut = async {
        match jo_early {
            Some(o) => o,
            None => jup.order(&input, &output, amount, &[]).await,
        }
    };
    let (jo, jb2, jd, jx) = tokio::join!(
        jo_fut,
        jup.build(&input, &output, amount, &b.sol_wallet),
        jup.order(&input, &output, amount, &["metis", "jupiterz", "okx"]),
        jup.order(&input, &output, amount, &["metis", "jupiterz", "dflow"]),
    );
    let comp_secs = t_after.elapsed().as_secs_f64();
    let metis_raw = jb2.as_ref().ok().map(|b| metis_route(&b.raw)).or_else(|| jb.as_ref().ok().map(|b| metis_route(&b.raw)));
    // Metis comparison uses the re-quote taken right after our simulation
    let jb = match jb2 {
        Ok(b) => Ok(b),
        Err(_) => jb,
    };
    let q = |r: &Result<router_sol::compete::Quote>| match r {
        Ok(q) => json!(q),
        Err(e) => json!({"error": format!("{e:#}")}),
    };
    let metis = jb.as_ref().map(|b| b.quote.gross_out).unwrap_or(0);
    let order_net = jo.as_ref().map(|q| q.out_amount).unwrap_or(0);
    let order_gross = jo.as_ref().map(|q| q.gross_out).unwrap_or(0);
    let dflow_gross = jd.as_ref().ok().filter(|q| q.router == "dflow").map(|q| q.gross_out).unwrap_or(0);
    let okx_gross = jx.as_ref().ok().filter(|q| q.router == "okx").map(|q| q.gross_out).unwrap_or(0);
    let best_gross = metis.max(order_gross).max(dflow_gross).max(okx_gross);
    let best_net = metis.max(order_net);
    // on-chain routers only (JupiterZ RFQ market makers excluded)
    let best_onchain = metis.max(dflow_gross).max(okx_gross).max(if jo.as_ref().map(|q| q.router != "jupiterz").unwrap_or(false) { order_gross } else { 0 });
    let summary = format!(
        "ours {} vs best {} ({}) | vs best-gross {:+.1} bps, vs on-chain {:+.1}, vs /order net {:+.1} bps",
        ours_out,
        best_gross,
        jo.as_ref().map(|q| q.router.as_str()).unwrap_or("?"),
        bps(ours_out, best_gross).unwrap_or(f64::NAN),
        bps(ours_out, best_onchain).unwrap_or(f64::NAN),
        bps(ours_out, order_net).unwrap_or(f64::NAN)
    );
    Ok(json!({
        "ts": now_s(),
        "slot": ctx.slot, "class": t.class, "symbol": t.symbol, "input": input, "output": output, "usd": usd, "amount_in": amount,
        "user": user, "holder": holder, "pools_considered": venues.len(), "executor_venues": sampled,
        "harvest_error": harvest_err, "step_checks": checks, "metis_route": metis_raw,
        "ours": ours,
        "jupiter_build": q(&jb.map(|b| b.quote)), "jupiter_order": q(&jo), "dflow": q(&jd), "okx": q(&jx),
        "best_gross": best_gross, "best_net": best_net, "competitor_quote_secs_after_sim": comp_secs,
        "bps_vs_best_gross": bps(ours_out, best_gross), "bps_vs_best_net": bps(ours_out, best_net),
        "best_onchain": best_onchain, "bps_vs_best_onchain": bps(ours_out, best_onchain),
        "bps_vs_metis": bps(ours_out, metis), "bps_vs_order_net": bps(ours_out, order_net),
        "bps_vs_dflow": bps(ours_out, dflow_gross), "bps_vs_okx": bps(ours_out, okx_gross),
        "summary": summary,
    }))
}

/// Venue check: for every native pool of each pair, both directions and three sizes, compare our quote with
/// the simulated output of (a) the venue's own swap instruction and (b) the same swap as a one-step
/// Jupiter `route_v2` built from our step encoding. Exact local math shows as 0 difference.
async fn venuecheck(b: &mut Bench, out: &mut std::fs::File, toks: &[Tok], prices: &HashMap<Pubkey, f64>) -> Result<()> {
    let mut pairs: Vec<(Pubkey, Pubkey)> = vec![(ids::WSOL, ids::USDC), (ids::WSOL, ids::USDT), (ids::USDC, ids::USDT)];
    for t in toks.iter().filter(|t| t.class == "major" || t.class == "trending") {
        pairs.push((ids::WSOL, t.mint));
        pairs.push((ids::USDC, t.mint));
    }
    let sizes: Vec<f64> = env("CHECK_SIZES", "100,10000,1000000").split(',').filter_map(|s| s.parse().ok()).collect();
    let mut summary: HashMap<String, (usize, usize, usize, usize)> = HashMap::new();
    let started = Instant::now();
    let minutes: u64 = env("CHECK_MINUTES", "40").parse()?;
    'pairs: for (a, c) in pairs {
        let (venues, ctx) = match b.store.snapshot(&a, &c, &[]).await {
            Ok(x) => x,
            Err(e) => {
                eprintln!("snapshot {a}/{c}: {e:#}");
                continue;
            }
        };
        for vi in 0..venues.len() {
            for (input, output) in [(a, c), (c, a)] {
                for usd in &sizes {
                    if started.elapsed().as_secs() > minutes * 60 {
                        break 'pairs;
                    }
                    let Some(px) = prices.get(&input) else { continue };
                    let dec = ctx.mint(&input).map(|m| m.decimals).unwrap_or(6);
                    let amount = (usd / px * 10f64.powi(dec as i32)) as u64;
                    let v = &venues[vi];
                    let Some(q) = v.quote(&input, amount, &ctx) else { continue };
                    let (holder, holder_src) = if input == ids::WSOL {
                        if amount + 50_000_000 > b.sol_lamports {
                            continue;
                        }
                        (b.sol_wallet, None)
                    } else {
                        match token_whale(&b.rpc, &input, amount.saturating_add(amount / 20)).await {
                            Some(w) => (w.owner, Some(w.token_account)),
                            None => continue,
                        }
                    };
                    let route = Route { input, output, amount_in: amount, expected_out: q, legs: vec![Leg { venue: vi, label: v.label().into(), pool: v.address(), input, output, amount_in: amount, expected_out: q, hop: 1 }] };
                    tables_for_pools(&b.rpc, &[v.address()], &mut b.alt_seen, &mut b.tables).await;
                    let mut rec = json!({"mode": "venuecheck", "label": v.label(), "pool": v.address(), "input": input, "output": output, "usd": usd, "amount_in": amount, "quote": q});
                    for (name, force) in [("native", false), ("route_v2", true)] {
                        let user = fresh_user();
                        let (bh, _) = b.rpc.latest_blockhash().await?;
                        let mut opts = BuildOpts::new(user);
                        opts.fee_payer = b.sol_wallet;
                        opts.src_account = holder_src.map(|_| router_sol::pubkey::ata(&user, &input, &ctx.token_program(&input)));
                        opts.pre = fund_ixs(&b.sol_wallet, &holder, holder_src, &user, &input, &ctx, amount);
                        opts.cu_limit = Some(1_400_000);
                        opts.route_v2_always = force;
                        let r = match build(&route, &venues, &ctx, &opts, &b.tables, &bh) {
                            Ok(bt) if force && !bt.chained => json!({"skipped": "no route_v2 encoding"}),
                            Ok(bt) => match verify(&b.rpc, &bt).await {
                                Ok(vr) => json!({"ok": vr.ok, "out": vr.out, "err": vr.err, "cu": vr.cu, "diff_bps": bps(vr.out, q), "logs": if vr.ok { json!([]) } else { json!(vr.logs_tail) }}),
                                Err(e) => json!({"error": format!("{e:#}")}),
                            },
                            Err(e) => json!({"build_error": format!("{e:#}")}),
                        };
                        let e = summary.entry(format!("{} {name}", v.label())).or_default();
                        e.0 += 1;
                        if r["ok"].as_bool() == Some(true) {
                            e.1 += 1;
                            if r["out"].as_u64() == Some(q) {
                                e.2 += 1;
                            }
                        } else if r.get("skipped").is_none() {
                            e.3 += 1;
                        }
                        rec[name] = r;
                    }
                    writeln!(out, "{}", rec)?;
                    out.flush()?;
                    eprintln!("check {} {} {}->{} ${usd}: quote {q} native {} route_v2 {}", v.label(), v.address(), &input.to_string()[..4], &output.to_string()[..4], rec["native"]["out"], rec["route_v2"]["out"]);
                }
            }
        }
    }
    let mut keys: Vec<&String> = summary.keys().collect();
    keys.sort();
    eprintln!("venue check summary (checks, simulated ok, exact, failed):");
    for k in keys {
        eprintln!("  {k}: {:?}", summary[k]);
    }
    Ok(())
}
