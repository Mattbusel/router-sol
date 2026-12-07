//! Build one transaction from the venues' own swap instructions and verify it with simulateTransaction.

use crate::pubkey::{ata, ids, Pubkey};
use crate::router::{Leg, Route};
use crate::rpc::Rpc;
use crate::token::{close_account, create_ata_idempotent, sync_native, system_transfer, token_amount};
use crate::tx::{compile_v0, pick_tables, set_compute_unit_limit, set_compute_unit_price, unsigned_tx, Instruction, LookupTable, MAX_TX_ACCOUNTS, PACKET_DATA_SIZE};
use crate::venues::{Ctx, Venue};
use anyhow::{bail, Result};

#[derive(Clone, Debug)]
pub struct BuildOpts {
    /// Owner of the input tokens; signs the swaps.
    pub user: Pubkey,
    /// Pays fees and rent (usually the user).
    pub fee_payer: Pubkey,
    /// User's input token account; defaults to the ATA (or a fresh wSOL ATA when wrapping SOL).
    pub src_account: Option<Pubkey>,
    /// Where the output lands; defaults to the user's ATA for the output mint.
    pub dst_owner: Option<Pubkey>,
    pub slippage_bps: u64,
    /// Second hops spend this much less than the first hop's expected output, so price moves between
    /// building and landing do not make the second hop overspend. The remainder stays in the user's account.
    pub hop_buffer_bps: u64,
    pub wrap_sol: bool,
    pub unwrap_sol: bool,
    pub cu_price_micro_lamports: u64,
    /// Extra instructions appended after the swaps (e.g. our fee transfer).
    pub extra: Vec<Instruction>,
    /// Override the compute-unit limit (simulation uses the maximum, then the real limit is set from it).
    pub cu_limit: Option<u32>,
    /// Second-hop amounts are already exact (measured): no automatic buffer.
    pub exact_hop2: bool,
    /// Instructions placed first (the benchmark funds a fresh wallet here).
    pub pre: Vec<Instruction>,
}

impl BuildOpts {
    pub fn new(user: Pubkey) -> Self {
        BuildOpts { user, fee_payer: user, src_account: None, dst_owner: None, slippage_bps: 50, hop_buffer_bps: 0, wrap_sol: true, unwrap_sol: false, cu_price_micro_lamports: 0, extra: vec![], cu_limit: None, exact_hop2: false, pre: vec![] }
    }
}

#[derive(Clone, Debug)]
pub struct Built {
    pub tx: Vec<u8>,
    pub out_account: Pubkey,
    pub mid_accounts: Vec<Pubkey>,
    pub min_out: u64,
    pub expected_out: u64,
    pub legs: Vec<Leg>,
    pub tables: Vec<Pubkey>,
    pub size: usize,
    pub accounts: usize,
    pub cu_limit: u32,
    /// (intermediate mint, amount the second hops spend in total)
    pub hop2_spend: Vec<(Pubkey, u64)>,
}

fn scale(x: u64, bps: u64) -> u64 {
    ((x as u128 * (10_000 - bps.min(10_000)) as u128) / 10_000) as u64
}

pub fn build(route: &Route, venues: &[Box<dyn Venue>], ctx: &Ctx, o: &BuildOpts, tables: &[LookupTable], blockhash: &[u8; 32]) -> Result<Built> {
    let user = o.user;
    let pin = ctx.token_program(&route.input);
    let pout = ctx.token_program(&route.output);
    let mut setup: Vec<Instruction> = o.pre.clone();
    let mut swaps: Vec<Instruction> = vec![];
    let mut tail: Vec<Instruction> = vec![];
    let sol_in = route.input == ids::WSOL && o.wrap_sol;
    let src = match o.src_account {
        Some(s) if !sol_in => s,
        _ => ata(&user, &route.input, &pin),
    };
    if sol_in {
        setup.push(create_ata_idempotent(&o.fee_payer, &user, &ids::WSOL, &ids::TOKEN));
        setup.push(system_transfer(&user, &src, route.amount_in));
        setup.push(sync_native(&src));
    }
    let dst_owner = o.dst_owner.unwrap_or(user);
    let dst = ata(&dst_owner, &route.output, &pout);
    setup.push(create_ata_idempotent(&o.fee_payer, &dst_owner, &route.output, &pout));
    // intermediate accounts
    let mut mids: Vec<Pubkey> = route.legs.iter().filter(|l| l.hop == 1 && l.output != route.output).map(|l| l.output).collect();
    mids.sort();
    mids.dedup();
    let mut mid_accounts = vec![];
    for m in &mids {
        let p = ctx.token_program(m);
        setup.push(create_ata_idempotent(&o.fee_payer, &user, m, &p));
        mid_accounts.push(ata(&user, m, &p));
    }
    let mut cu: u32 = 30_000 + 25_000 * (setup.len() as u32);
    let mut min_total: u64 = 0;
    let mut hop2_spend: Vec<(Pubkey, u64)> = vec![];
    let all_exec = route.legs.iter().all(|l| venues[l.venue].as_jup().is_some());
    let multi_hop = route.legs.iter().any(|l| l.hop == 2);
    if all_exec && (multi_hop || route.legs.len() > 1) {
        // one route_v2: exact intermediate amounts, one minimum for the whole route
        let legs: Vec<(&crate::venues::jupexec::JupStep, u64, u8)> = route.legs.iter().map(|l| (venues[l.venue].as_jup().unwrap(), l.amount_in, l.hop)).collect();
        min_total = scale(route.expected_out, o.slippage_bps);
        swaps.push(crate::venues::jupexec::route_instruction(&legs, &route.input, &route.output, route.amount_in, min_total, &user, &src, &dst, ctx));
        cu += route.legs.iter().map(|l| venues[l.venue].cu_estimate()).sum::<u32>();
    } else {
        // second hops spend a fixed amount: when a first hop into that token is priced from samples (not
        // exact math), leave a buffer so the second hop never asks for more than arrived
        let buffer = |mid: &Pubkey| -> u64 {
            let inexact = route.legs.iter().any(|l| l.hop == 1 && l.output == *mid && venues[l.venue].as_jup().is_some());
            if inexact && !o.exact_hop2 { o.hop_buffer_bps.max(50) } else { o.hop_buffer_bps }
        };
        for hop in [1u8, 2u8] {
            for l in route.legs.iter().filter(|l| l.hop == hop) {
                let v = &venues[l.venue];
                let b = if hop == 2 { buffer(&l.input) } else { 0 };
                let (s, amount) = if hop == 1 { (src, l.amount_in) } else { (ata(&user, &l.input, &ctx.token_program(&l.input)), scale(l.amount_in, b)) };
                if hop == 2 {
                    match hop2_spend.iter_mut().find(|x| x.0 == l.input) {
                        Some(x) => x.1 += amount,
                        None => hop2_spend.push((l.input, amount)),
                    }
                }
                let d = if l.output == route.output { dst } else { ata(&user, &l.output, &ctx.token_program(&l.output)) };
                // the second hop's own minimum keeps its proportional share of the buffer
                let expected = if hop == 2 { scale(l.expected_out, b) } else { l.expected_out };
                let min = scale(expected, o.slippage_bps);
                if l.output == route.output {
                    min_total += min;
                }
                swaps.extend(v.swap_ixs(&l.input, amount, min, &user, &s, &d, ctx)?);
                cu += v.cu_estimate();
            }
        }
    }
    // extra instructions (our fee transfer) run while the output is still wrapped
    tail.extend(o.extra.iter().cloned());
    if route.output == ids::WSOL && o.unwrap_sol {
        tail.push(close_account(&dst, &dst_owner, &dst_owner));
    }
    if sol_in {
        // return wrapped dust (none in an exact-in route, but closing also refunds the rent)
        tail.push(close_account(&src, &user, &user));
    }
    let cu_limit = o.cu_limit.unwrap_or(cu).min(1_400_000);
    let mut ixs = vec![set_compute_unit_limit(cu_limit)];
    if o.cu_price_micro_lamports > 0 {
        ixs.push(set_compute_unit_price(o.cu_price_micro_lamports));
    }
    ixs.extend(setup);
    ixs.extend(swaps);
    ixs.extend(tail);
    let chosen = pick_tables(&o.fee_payer, &ixs, tables, 4);
    let c = compile_v0(&o.fee_payer, &ixs, &chosen, blockhash)?;
    let tx = unsigned_tx(&c);
    if c.num_accounts > MAX_TX_ACCOUNTS * 2 {
        bail!("route touches {} accounts", c.num_accounts);
    }
    if tx.len() > PACKET_DATA_SIZE {
        bail!("transaction is {} bytes (limit {PACKET_DATA_SIZE}); {} accounts, {} static", tx.len(), c.num_accounts, c.static_keys.len());
    }
    let expected_out: u64 = route.legs.iter().filter(|l| l.output == route.output).map(|l| if l.hop == 2 { scale(l.expected_out, o.hop_buffer_bps) } else { l.expected_out }).sum();
    Ok(Built { size: tx.len(), tx, out_account: dst, mid_accounts, min_out: min_total, expected_out, legs: route.legs.clone(), tables: c.tables_used, accounts: c.num_accounts, cu_limit, hop2_spend })
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Verified {
    pub ok: bool,
    pub out: u64,
    pub cu: u64,
    pub slot: u64,
    pub err: Option<String>,
    /// intermediate tokens left in the user's accounts (second-hop buffer)
    pub leftover: Vec<(Pubkey, u64)>,
    pub logs_tail: Vec<String>,
}

/// Simulate `b` (sigVerify=false) and measure the output account's balance change.
pub async fn verify(rpc: &Rpc, b: &Built) -> Result<Verified> {
    let mut watch = vec![b.out_account];
    watch.extend(&b.mid_accounts);
    let (_, pre) = rpc.get_multiple_accounts(&watch).await?;
    let pre_amt: Vec<u64> = pre.iter().map(|a| a.as_ref().and_then(|a| token_amount(&a.data)).unwrap_or(0)).collect();
    let sim = rpc.simulate(&b.tx, &watch).await?;
    let post_amt: Vec<u64> = sim.accounts.iter().map(|a| a.as_ref().and_then(|a| token_amount(&a.data)).unwrap_or(0)).collect();
    let out = post_amt.first().copied().unwrap_or(0).saturating_sub(pre_amt[0]);
    let leftover = b.mid_accounts.iter().enumerate().map(|(i, k)| (*k, post_amt.get(i + 1).copied().unwrap_or(0).saturating_sub(pre_amt[i + 1]))).collect();
    let n = sim.logs.len();
    Ok(Verified {
        ok: sim.err.is_none(),
        out: if sim.err.is_none() { out } else { 0 },
        cu: sim.units,
        slot: sim.slot,
        err: sim.err.map(|e| e.to_string()),
        leftover,
        logs_tail: sim.logs[n.saturating_sub(6)..].to_vec(),
    })
}
