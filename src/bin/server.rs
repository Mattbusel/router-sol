//! HTTP service.
//!
//! GET /quote?inputMint=&outputMint=&amount=&taker=[&slippageBps=50][&competitorOut=][&feeShareBps=5000][&feeAccount=]
//!   -> route, simulated output, and (with `taker`) a ready-to-sign base64 v0 transaction composed from the
//!      venues' own swap instructions. When `competitorOut` is given, the fee rule applies: the user is
//!      guaranteed at least `competitorOut`, and our fee is a share of the improvement only.
//! GET /health
//!
//! Env: RPC_URL, WSS_URL (optional live feed), RPC_RPS, PORT, MIDS (comma mints), MAX_LEGS.

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router as Http};
use router_sol::exec::{build, verify, BuildOpts};
use router_sol::fees;
use router_sol::pubkey::{ata, ids, Pubkey};
use router_sol::router::Router;
use router_sol::rpc::{Rpc, B64};
use router_sol::state::Store;
use router_sol::token::transfer_checked;
use router_sol::compete::Jupiter;
use router_sol::tx::LookupTable;
use router_sol::venues::jupexec::{self, JupStep};
use router_sol::venues::Venue;
use std::collections::HashMap;
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

#[derive(Clone)]
struct App {
    store: Store,
    rpc: Rpc,
    tables: Arc<RwLock<Vec<LookupTable>>>,
    mids: Vec<Pubkey>,
    max_legs: usize,
    jup: Option<Jupiter>,
    steps: Arc<RwLock<HashMap<(Pubkey, Pubkey, Pubkey), JupStep>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Q {
    input_mint: String,
    output_mint: String,
    amount: u64,
    taker: Option<String>,
    slippage_bps: Option<u64>,
    competitor_out: Option<u64>,
    fee_share_bps: Option<u64>,
    fee_account_owner: Option<String>,
}

async fn quote(State(app): State<App>, Query(q): Query<Q>) -> Json<Value> {
    match quote_inner(&app, q).await {
        Ok(v) => Json(v),
        Err(e) => Json(json!({"error": format!("{e:#}")})),
    }
}

async fn quote_inner(app: &App, q: Q) -> anyhow::Result<Value> {
    let input: Pubkey = q.input_mint.parse()?;
    let output: Pubkey = q.output_mint.parse()?;
    let taker: Option<Pubkey> = q.taker.as_ref().map(|t| t.parse()).transpose()?;
    // competitor reference and executor templates from Jupiter (when a key is configured)
    let mut competitor = q.competitor_out;
    let mut competitor_source = "caller";
    if let (Some(jup), Some(t)) = (&app.jup, taker) {
        if let Ok(b) = jup.build(&input, &output, q.amount, &t).await {
            {
                let mut tg = app.tables.write().await;
                for lt in &b.tables {
                    if !tg.iter().any(|x| x.key == lt.key) {
                        tg.push(lt.clone());
                    }
                }
                let n = tg.len();
                if n > 400 {
                    tg.drain(0..n - 400);
                }
            }
            if let Ok(hs) = jupexec::harvest(&app.rpc, &b.raw, &t).await {
                let mut g = app.steps.write().await;
                for h in hs {
                    g.insert(h.key(), h);
                }
            }
            if competitor.is_none() {
                competitor = Some(b.quote.out_amount);
                competitor_source = "jupiter-metis";
            }
        }
        if q.competitor_out.is_none() {
            if let Ok(o) = jup.order(&input, &output, q.amount, &[]).await {
                if competitor.map(|c| o.out_amount > c).unwrap_or(true) {
                    competitor = Some(o.out_amount);
                    competitor_source = "jupiter-order";
                }
            }
        }
    }
    let t0 = Instant::now();
    let (native, ctx) = app.store.snapshot(&input, &output, &app.mids).await?;
    let state_ms = t0.elapsed().as_millis();
    let mut venues: Vec<Box<dyn Venue>> = native;
    if let Some(t) = taker {
        let have: std::collections::HashSet<Pubkey> = venues.iter().map(|v| v.address()).collect();
        let mids: Vec<Pubkey> = app.mids.clone();
        let cand: Vec<JupStep> = app
            .steps
            .read()
            .await
            .values()
            .filter(|s| s.input == input && (s.output == output || mids.contains(&s.output)) && !have.contains(&s.pool))
            .take(6)
            .cloned()
            .collect();
        let (bh, _) = app.rpc.latest_blockhash().await?;
        let tables = app.tables.read().await.clone();
        for mut st in cand {
            let sizes: Vec<u64> = [0.1, 0.3, 0.6, 1.0].iter().map(|f| ((q.amount as f64) * f) as u64).filter(|x| *x > 0).collect();
            let src = if input == ids::WSOL { None } else { Some(ata(&t, &input, &ctx.token_program(&input))) };
            if jupexec::sample(&app.rpc, &mut st, &sizes, &t, src, &t, &ctx, &tables, &bh, &[]).await.is_ok() && !st.samples.is_empty() {
                venues.push(Box::new(st));
            }
        }
    }
    let t1 = Instant::now();
    let mut r = Router::new(&venues, &ctx);
    r.max_legs = app.max_legs;
    let mut route = r.route(&input, &output, q.amount, &app.mids).ok_or_else(|| anyhow::anyhow!("no route"))?;
    let route_us = t1.elapsed().as_micros();
    // keep the route inside one transaction (1232 bytes): fewer legs, then direct pools only
    if let Some(t) = taker {
        let tables = app.tables.read().await.clone();
        let probe = BuildOpts::new(t);
        for (legs, use_mids) in [(3usize, true), (2, true), (2, false), (1, false)] {
            if build(&route, &venues, &ctx, &probe, &tables, &[0u8; 32]).is_ok() {
                break;
            }
            let mut rr = Router::new(&venues, &ctx);
            rr.max_legs = legs;
            rr.max_side = 1;
            if let Some(r2) = rr.route(&input, &output, q.amount, if use_mids { &app.mids } else { &[] }) {
                route = r2;
            }
        }
    }
    let mut resp = json!({
        "inputMint": input, "outputMint": output, "inAmount": q.amount.to_string(),
        "expectedOut": route.expected_out.to_string(), "legs": route.legs, "slot": ctx.slot,
        "stateMs": state_ms, "routeUs": route_us,
    });
    let Some(taker) = taker else { return Ok(resp) };
    let mut opts = BuildOpts::new(taker);
    opts.slippage_bps = q.slippage_bps.unwrap_or(50);
    // the first pass keeps SOL output wrapped so the simulation can measure it
    opts.unwrap_sol = false;
    let (bh, last_valid) = app.rpc.latest_blockhash().await?;
    let tables = app.tables.read().await.clone();
    // first pass: simulate without our fee to learn the true output
    opts.cu_limit = Some(1_400_000);
    let b0 = build(&route, &venues, &ctx, &opts, &tables, &bh)?;
    let v0 = verify(&app.rpc, &b0).await?;
    if !v0.ok {
        return Ok(json!({"error": "simulation failed", "detail": v0.err, "logs": v0.logs_tail}));
    }
    let mut split = fees::FeeSplit { user_out: v0.out, fee: 0 };
    resp["competitorOut"] = json!(competitor.map(|c| c.to_string()));
    resp["competitorSource"] = json!(competitor_source);
    if let (Some(comp), Some(owner)) = (competitor, q.fee_account_owner.as_ref()) {
        split = fees::split(v0.out, comp, q.fee_share_bps.unwrap_or(5_000));
        if split.fee > 0 {
            let owner: Pubkey = owner.parse()?;
            let prog = ctx.token_program(&output);
            let dec = ctx.mint(&output).map(|m| m.decimals).unwrap_or(0);
            let user_out = ata(&taker, &output, &prog);
            opts.extra.push(router_sol::token::create_ata_idempotent(&taker, &owner, &output, &prog));
            opts.extra.push(transfer_checked(&prog, &user_out, &output, &ata(&owner, &output, &prog), &taker, split.fee, dec));
        }
    }
    // the signed transaction delivers native SOL; the fee transfer runs before the unwrap
    opts.unwrap_sol = output == ids::WSOL;
    // real compute limit: what the simulation used, plus room for the fee transfer and state drift
    opts.cu_limit = Some(((v0.cu as f64) * 1.15) as u32 + 20_000);
    let b = build(&route, &venues, &ctx, &opts, &tables, &bh)?;
    let v = verify(&app.rpc, &b).await?;
    resp["beatsCompetitor"] = json!(competitor.map(|c| v0.out > c));
    // measured on the first pass (before our fee, output still wrapped)
    resp["simulatedOut"] = json!(v0.out.to_string());
    resp["userOut"] = json!(split.user_out.to_string());
    resp["fee"] = json!(split.fee.to_string());
    resp["minOut"] = json!(b.min_out.to_string());
    resp["computeUnits"] = json!(v.cu);
    resp["transaction"] = json!(B64.encode(&b.tx));
    resp["lastValidBlockHeight"] = json!(last_valid);
    resp["txBytes"] = json!(b.size);
    resp["simulationOk"] = json!(v.ok);
    Ok(resp)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| "https://api.mainnet-beta.solana.com".into());
    let rps: f64 = std::env::var("RPC_RPS").ok().and_then(|s| s.parse().ok()).unwrap_or(3.0);
    let rpc = Rpc::new(&rpc_url, rps);
    let mut store = Store::new(rpc.clone());
    if let Ok(w) = std::env::var("WSS_URL") {
        store = store.with_websocket(w, 400);
    }
    let mids = std::env::var("MIDS")
        .ok()
        .map(|s| s.split(',').filter_map(|m| m.parse().ok()).collect())
        .unwrap_or_else(|| vec![ids::WSOL, ids::USDC, ids::USDT]);
    let jup = std::env::var("JUPITER_API_KEY").ok().filter(|k| !k.is_empty()).map(|k| Jupiter::new(Some(k), 0.9));
    let app = App {
        store,
        rpc,
        tables: Default::default(),
        mids,
        max_legs: std::env::var("MAX_LEGS").ok().and_then(|s| s.parse().ok()).unwrap_or(4),
        jup,
        steps: Default::default(),
    };
    let http = Http::new().route("/health", get(|| async { "ok" })).route("/quote", get(quote)).with_state(app);
    let port = std::env::var("PORT").unwrap_or_else(|_| "8787".into());
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await?;
    eprintln!("router-sol listening on :{port}");
    axum::serve(listener, http).await?;
    Ok(())
}
