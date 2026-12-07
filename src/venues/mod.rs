//! Venue adapters. Each one decodes on-chain pool state, quotes with the program's own integer math,
//! and builds the program's own swap instruction (no router program in between).

pub mod clmm_math;
pub mod damm;
pub mod dlmm;
pub mod jupexec;
pub mod pumpswap;
pub mod raydium_amm;
pub mod raydium_clmm;
pub mod raydium_cpmm;
pub mod whirlpool;

use crate::pubkey::Pubkey;
use crate::rpc::{AccountMap, Rpc};
use crate::token::MintInfo;
use crate::tx::Instruction;
use anyhow::Result;
use std::collections::HashMap;

/// Chain context a quote depends on.
#[derive(Clone, Debug, Default)]
pub struct Ctx {
    pub slot: u64,
    pub ts: i64,
    pub epoch: u64,
    pub mints: HashMap<Pubkey, MintInfo>,
}

impl Ctx {
    pub fn mint(&self, m: &Pubkey) -> Option<&MintInfo> {
        self.mints.get(m)
    }
    pub fn token_program(&self, m: &Pubkey) -> Pubkey {
        self.mints.get(m).map(|i| i.program).unwrap_or(crate::pubkey::ids::TOKEN)
    }
    pub fn fee_in(&self, m: &Pubkey, amount: u64) -> u64 {
        self.mints.get(m).map(|i| i.transfer_fee(amount, self.epoch)).unwrap_or(0)
    }
}

pub trait Venue: Send + Sync {
    fn label(&self) -> &'static str;
    fn address(&self) -> Pubkey;
    fn mints(&self) -> [Pubkey; 2];
    /// Accounts the quote needs now (pool, vaults, tick or bin arrays, configs).
    fn deps(&self) -> Vec<Pubkey>;
    /// Load state from fetched accounts. Returns true when `deps()` changed (price moved to new arrays).
    fn apply(&mut self, accs: &AccountMap) -> Result<bool>;
    /// Output for `amount_in` of `input`, net of Token-2022 transfer fees on both legs. None = cannot fill.
    fn quote(&self, input: &Pubkey, amount_in: u64, ctx: &Ctx) -> Option<u64>;
    /// The venue's own swap instruction(s). `src`/`dst` are the user's token accounts.
    #[allow(clippy::too_many_arguments)]
    fn swap_ixs(&self, input: &Pubkey, amount_in: u64, min_out: u64, user: &Pubkey, src: &Pubkey, dst: &Pubkey, ctx: &Ctx) -> Result<Vec<Instruction>>;
    /// Compute units one swap leg typically uses.
    fn cu_estimate(&self) -> u32;
    /// Rough liquidity in output-token units, used to drop dust pools before routing.
    fn depth_hint(&self, input: &Pubkey) -> u128;
    fn clone_box(&self) -> Box<dyn Venue>;
    /// Executor-template venues expose themselves so a route of only such venues can be one `route_v2`.
    fn as_jup(&self) -> Option<&jupexec::JupStep> {
        None
    }
    /// Add a simulated (amount_in, amount_out) point (executor venues only).
    fn add_sample(&mut self, _x: u64, _y: u64) {}
    /// This venue's swap as a step of Jupiter's `route_v2` (used to chain hops exactly): the `Swap` enum
    /// bytes, and whether the step's accounts end with a JUP6 terminator. The accounts are the venue's own
    /// swap instruction's, in order, after its program id.
    fn jup_swap(&self, _input: &Pubkey) -> Option<(Vec<u8>, bool)> {
        None
    }
}

impl Clone for Box<dyn Venue> {
    fn clone(&self) -> Self {
        self.clone_box()
    }
}

pub fn other(mints: [Pubkey; 2], input: &Pubkey) -> Option<Pubkey> {
    if mints[0] == *input {
        Some(mints[1])
    } else if mints[1] == *input {
        Some(mints[0])
    } else {
        None
    }
}

/// Find every supported pool for an unordered mint pair.
pub async fn discover_pair(rpc: &Rpc, a: &Pubkey, b: &Pubkey) -> Vec<Box<dyn Venue>> {
    let mut out: Vec<Box<dyn Venue>> = vec![];
    async fn timed<F: std::future::Future<Output = Result<Vec<Box<dyn Venue>>>>>(name: &str, f: F) -> Result<Vec<Box<dyn Venue>>> {
        let t = std::time::Instant::now();
        let r = f.await;
        let ms = t.elapsed().as_millis();
        if ms > 4_000 {
            eprintln!("discover {name}: {ms} ms");
        }
        r
    }
    let (r1, r2, r3, r4, r5, r6, r7) = tokio::join!(
        timed("raydium_amm", raydium_amm::discover(rpc, a, b)),
        timed("raydium_cpmm", raydium_cpmm::discover(rpc, a, b)),
        timed("whirlpool", whirlpool::discover(rpc, a, b)),
        timed("dlmm", dlmm::discover(rpc, a, b)),
        timed("pumpswap", pumpswap::discover(rpc, a, b)),
        timed("raydium_clmm", raydium_clmm::discover(rpc, a, b)),
        timed("damm_v2", damm::discover(rpc, a, b)),
    );
    for r in [r1, r2, r3, r4, r5, r6, r7] {
        match r {
            Ok(v) => out.extend(v),
            Err(e) => eprintln!("discover {a}/{b}: {e:#}"),
        }
    }
    out
}

/// Refresh venues (and the clock + mints) in as few getMultipleAccounts calls as possible.
pub async fn refresh(rpc: &Rpc, venues: &mut [Box<dyn Venue>], ctx: &mut Ctx) -> Result<()> {
    let mut mint_keys: Vec<Pubkey> = venues.iter().flat_map(|v| v.mints()).collect();
    mint_keys.sort();
    mint_keys.dedup();
    for round in 0..3 {
        let mut keys: Vec<Pubkey> = venues.iter().flat_map(|v| v.deps()).collect();
        keys.push(crate::pubkey::ids::CLOCK);
        if round == 0 {
            keys.extend(&mint_keys);
        }
        let (_slot, accs) = rpc.get_accounts_map(&keys).await?;
        if let Some(c) = accs.get(&crate::pubkey::ids::CLOCK).and_then(|a| crate::rpc::parse_clock(&a.data)) {
            ctx.slot = c.0;
            ctx.ts = c.1;
            ctx.epoch = c.2;
        }
        if round == 0 {
            for m in &mint_keys {
                if let Some(a) = accs.get(m) {
                    if let Some(info) = MintInfo::parse(&a.owner, &a.data) {
                        ctx.mints.insert(*m, info);
                    }
                }
            }
        }
        let mut again = false;
        for v in venues.iter_mut() {
            match v.apply(&accs) {
                Ok(changed) => again |= changed,
                Err(e) => eprintln!("apply {} {}: {e:#}", v.label(), v.address()),
            }
        }
        if !again {
            break;
        }
    }
    Ok(())
}

pub(crate) mod rd {
    use crate::pubkey::Pubkey;
    pub fn u8_(d: &[u8], o: usize) -> u8 {
        d[o]
    }
    pub fn u16_(d: &[u8], o: usize) -> u16 {
        u16::from_le_bytes(d[o..o + 2].try_into().unwrap())
    }
    pub fn u32_(d: &[u8], o: usize) -> u32 {
        u32::from_le_bytes(d[o..o + 4].try_into().unwrap())
    }
    pub fn i32_(d: &[u8], o: usize) -> i32 {
        i32::from_le_bytes(d[o..o + 4].try_into().unwrap())
    }
    pub fn u64_(d: &[u8], o: usize) -> u64 {
        u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
    }
    pub fn i64_(d: &[u8], o: usize) -> i64 {
        i64::from_le_bytes(d[o..o + 8].try_into().unwrap())
    }
    pub fn u128_(d: &[u8], o: usize) -> u128 {
        u128::from_le_bytes(d[o..o + 16].try_into().unwrap())
    }
    pub fn i128_(d: &[u8], o: usize) -> i128 {
        i128::from_le_bytes(d[o..o + 16].try_into().unwrap())
    }
    pub fn pk(d: &[u8], o: usize) -> Pubkey {
        Pubkey::from_slice(&d[o..o + 32])
    }
}
