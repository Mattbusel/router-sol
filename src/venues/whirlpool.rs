//! Orca Whirlpools. Quotes use Orca's own `orca_whirlpools_core` swap math (adaptive fees, Token-2022
//! transfer fees). Fixed and dynamic tick arrays are decoded here; swaps use `swap_v2` with up to three
//! supplemental tick arrays.

use super::{rd, Ctx, Venue};
use crate::pubkey::{anchor_disc, ids, Pubkey};
use crate::rpc::{AccountMap, Rpc};
use crate::token::token_amount;
use crate::tx::{AccountMeta, Instruction};
use anyhow::{anyhow, Result};
use orca_whirlpools_core as oc;
use std::collections::HashMap;

pub const PROGRAM: Pubkey = crate::pk!("whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc");
pub const SIZE: usize = 653;
const TA: i32 = 88;
const SPAN: i32 = 6; // tick arrays tracked on each side of the current one (a swap can cross six)

#[derive(Clone, Debug)]
pub struct Whirlpool {
    pub addr: Pubkey,
    pub facade: oc::WhirlpoolFacade,
    pub mint_a: Pubkey,
    pub mint_b: Pubkey,
    pub vault_a: Pubkey,
    pub vault_b: Pubkey,
    pub oracle: Pubkey,
    pub oracle_facade: Option<oc::OracleFacade>,
    pub arrays: HashMap<i32, oc::TickArrayFacade>,
    pub tracked_start: i32,
    pub amount_a: u64,
    pub amount_b: u64,
    pub loaded: bool,
}

fn start_index(tick: i32, spacing: u16) -> i32 {
    let span = TA * spacing as i32;
    tick.div_euclid(span) * span
}

pub fn tick_array_pda(pool: &Pubkey, start: i32) -> Pubkey {
    Pubkey::pda(&[b"tick_array", pool.as_ref(), start.to_string().as_bytes()], &PROGRAM)
}

fn empty_array(start: i32) -> oc::TickArrayFacade {
    oc::TickArrayFacade { start_tick_index: start, ticks: [oc::TickFacade::default(); 88] }
}

fn decode_tick(d: &[u8], o: usize) -> oc::TickFacade {
    oc::TickFacade {
        initialized: true,
        liquidity_net: rd::i128_(d, o),
        liquidity_gross: rd::u128_(d, o + 16),
        fee_growth_outside_a: rd::u128_(d, o + 32),
        fee_growth_outside_b: rd::u128_(d, o + 48),
        reward_growths_outside: [rd::u128_(d, o + 64), rd::u128_(d, o + 80), rd::u128_(d, o + 96)],
    }
}

/// Decode a fixed (9988-byte) or dynamic tick array.
pub fn decode_tick_array(d: &[u8]) -> Option<oc::TickArrayFacade> {
    if d.len() < 60 {
        return None;
    }
    let start = rd::i32_(d, 8);
    let mut arr = empty_array(start);
    if d.len() == 9988 {
        for i in 0..88usize {
            let o = 12 + i * 113;
            if d[o] != 0 {
                arr.ticks[i] = decode_tick(d, o + 1);
            }
        }
    } else {
        // dynamic: start(4) whirlpool(32) bitmap(16) then per tick: tag(1) [+ 112 bytes if initialized]
        let mut o = 60;
        for i in 0..88usize {
            let tag = *d.get(o)?;
            o += 1;
            if tag == 1 {
                if o + 112 > d.len() {
                    return None;
                }
                arr.ticks[i] = decode_tick(d, o);
                o += 112;
            }
        }
    }
    Some(arr)
}

impl Whirlpool {
    pub fn from_data(addr: Pubkey, d: &[u8]) -> Option<Self> {
        if d.len() != SIZE {
            return None;
        }
        let mut p = Whirlpool {
            addr,
            facade: Default::default(),
            mint_a: Default::default(),
            mint_b: Default::default(),
            vault_a: Default::default(),
            vault_b: Default::default(),
            oracle: Pubkey::pda(&[b"oracle", addr.as_ref()], &PROGRAM),
            oracle_facade: None,
            arrays: HashMap::new(),
            tracked_start: i32::MIN,
            amount_a: 0,
            amount_b: 0,
            loaded: false,
        };
        p.decode(d);
        Some(p)
    }

    fn decode(&mut self, d: &[u8]) {
        let f = &mut self.facade;
        f.tick_spacing = rd::u16_(d, 41);
        f.fee_tier_index_seed = [d[43], d[44]];
        f.fee_rate = rd::u16_(d, 45);
        f.protocol_fee_rate = rd::u16_(d, 47);
        f.liquidity = rd::u128_(d, 49);
        f.sqrt_price = rd::u128_(d, 65);
        f.tick_current_index = rd::i32_(d, 81);
        f.fee_growth_global_a = rd::u128_(d, 165);
        f.fee_growth_global_b = rd::u128_(d, 245);
        f.reward_last_updated_timestamp = rd::u64_(d, 261);
        self.mint_a = rd::pk(d, 101);
        self.vault_a = rd::pk(d, 133);
        self.mint_b = rd::pk(d, 181);
        self.vault_b = rd::pk(d, 213);
    }

    fn span(&self) -> i32 {
        TA * self.facade.tick_spacing as i32
    }

    fn array_starts(&self) -> Vec<i32> {
        let c = start_index(self.facade.tick_current_index, self.facade.tick_spacing);
        (-SPAN..=SPAN).map(|k| c + k * self.span()).collect()
    }

    fn decode_oracle(d: &[u8]) -> Option<oc::OracleFacade> {
        if d.len() < 126 {
            return None;
        }
        Some(oc::OracleFacade {
            trade_enable_timestamp: rd::u64_(d, 40),
            adaptive_fee_constants: oc::AdaptiveFeeConstantsFacade {
                filter_period: rd::u16_(d, 48),
                decay_period: rd::u16_(d, 50),
                reduction_factor: rd::u16_(d, 52),
                adaptive_fee_control_factor: rd::u32_(d, 54),
                max_volatility_accumulator: rd::u32_(d, 58),
                tick_group_size: rd::u16_(d, 62),
                major_swap_threshold_ticks: rd::u16_(d, 64),
            },
            adaptive_fee_variables: oc::AdaptiveFeeVariablesFacade {
                last_reference_update_timestamp: rd::u64_(d, 82),
                last_major_swap_timestamp: rd::u64_(d, 90),
                volatility_reference: rd::u32_(d, 98),
                tick_group_index_reference: rd::i32_(d, 102),
                volatility_accumulator: rd::u32_(d, 106),
            },
        })
    }

    /// Six consecutive arrays in the swap direction starting at the one holding the current price.
    fn path_starts(&self, a_to_b: bool) -> Vec<i32> {
        let shift = if a_to_b { 0 } else { self.facade.tick_spacing as i32 };
        let c = start_index(self.facade.tick_current_index + shift, self.facade.tick_spacing);
        (0..6).map(|k| if a_to_b { c - k * self.span() } else { c + k * self.span() }).collect()
    }

    fn tick_arrays(&self, a_to_b: bool) -> oc::TickArrays {
        let s = self.path_starts(a_to_b);
        let g = |st: i32| self.arrays.get(&st).copied().unwrap_or_else(|| empty_array(st));
        oc::TickArrays::Six(g(s[0]), g(s[1]), g(s[2]), g(s[3]), g(s[4]), g(s[5]))
    }

    fn fee_of(ctx: &Ctx, m: &Pubkey) -> Option<oc::TransferFee> {
        let info = ctx.mint(m)?;
        let f = info.fee_at(ctx.epoch)?;
        Some(oc::TransferFee { fee_bps: f.bps, max_fee: f.max_fee })
    }
}

impl Venue for Whirlpool {
    fn label(&self) -> &'static str {
        "Orca Whirlpool"
    }
    fn address(&self) -> Pubkey {
        self.addr
    }
    fn mints(&self) -> [Pubkey; 2] {
        [self.mint_a, self.mint_b]
    }
    fn deps(&self) -> Vec<Pubkey> {
        let mut v = vec![self.addr, self.vault_a, self.vault_b, self.oracle];
        v.extend(self.array_starts().into_iter().map(|s| tick_array_pda(&self.addr, s)));
        v
    }
    fn apply(&mut self, accs: &AccountMap) -> Result<bool> {
        let a = accs.get(&self.addr).ok_or_else(|| anyhow!("pool missing"))?;
        // deps() were computed from the tick we knew before this fetch
        let fetched_for = start_index(self.facade.tick_current_index, self.facade.tick_spacing);
        self.decode(&a.data);
        self.amount_a = accs.get(&self.vault_a).and_then(|a| token_amount(&a.data)).unwrap_or(0);
        self.amount_b = accs.get(&self.vault_b).and_then(|a| token_amount(&a.data)).unwrap_or(0);
        self.oracle_facade = accs.get(&self.oracle).filter(|a| a.owner == PROGRAM).and_then(|a| Self::decode_oracle(&a.data));
        let starts = self.array_starts();
        let cur = starts[SPAN as usize];
        self.arrays.clear();
        for s in &starts {
            let k = tick_array_pda(&self.addr, *s);
            if let Some(acc) = accs.get(&k).filter(|a| a.owner == PROGRAM) {
                if let Some(t) = decode_tick_array(&acc.data) {
                    self.arrays.insert(*s, t);
                }
            }
            // a missing account is an uninitialized array: empty, which is what the program assumes too
        }
        self.tracked_start = cur;
        self.loaded = true;
        Ok(cur != fetched_for)
    }
    fn quote(&self, input: &Pubkey, amount_in: u64, ctx: &Ctx) -> Option<u64> {
        if !self.loaded || self.facade.liquidity == 0 && self.arrays.is_empty() {
            return None;
        }
        let a_to_b = if *input == self.mint_a {
            true
        } else if *input == self.mint_b {
            false
        } else {
            return None;
        };
        if ctx.mint(&self.mint_a).and_then(|m| m.transfer_hook).is_some() || ctx.mint(&self.mint_b).and_then(|m| m.transfer_hook).is_some() {
            return None;
        }
        let oracle = if self.facade.is_initialized_with_adaptive_fee() { self.oracle_facade } else { None };
        if let Some(o) = &oracle {
            if (ctx.ts as u64) < o.trade_enable_timestamp {
                return None;
            }
        }
        let q = oc::swap_quote_by_input_token(
            amount_in,
            a_to_b,
            0,
            self.facade,
            oracle,
            self.tick_arrays(a_to_b),
            ctx.ts as u64,
            Self::fee_of(ctx, &self.mint_a),
            Self::fee_of(ctx, &self.mint_b),
        )
        .ok()?;
        // a partial fill (ran out of tracked arrays) is not a quote for the full amount
        if q.token_in != amount_in || q.token_est_out == 0 {
            return None;
        }
        Some(q.token_est_out)
    }
    fn swap_ixs(&self, input: &Pubkey, amount_in: u64, min_out: u64, user: &Pubkey, src: &Pubkey, dst: &Pubkey, ctx: &Ctx) -> Result<Vec<Instruction>> {
        let a_to_b = *input == self.mint_a;
        let (own_a, own_b) = if a_to_b { (*src, *dst) } else { (*dst, *src) };
        let starts = self.path_starts(a_to_b);
        let tas: Vec<Pubkey> = starts.iter().map(|s| tick_array_pda(&self.addr, *s)).collect();
        let limit: u128 = if a_to_b { oc::MIN_SQRT_PRICE } else { oc::MAX_SQRT_PRICE };
        let mut data = anchor_disc("swap_v2").to_vec();
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_out.to_le_bytes());
        data.extend_from_slice(&limit.to_le_bytes());
        data.push(1); // amount_specified_is_input
        data.push(a_to_b as u8);
        // Option<RemainingAccountsInfo>: Some, one slice of 3 SupplementalTickArrays (enum index 6)
        data.push(1);
        data.extend_from_slice(&1u32.to_le_bytes());
        data.push(6);
        data.push(3);
        let mut accounts = vec![
            AccountMeta::r(ctx.token_program(&self.mint_a)),
            AccountMeta::r(ctx.token_program(&self.mint_b)),
            AccountMeta::r(ids::MEMO),
            AccountMeta::rs(*user),
            AccountMeta::w(self.addr),
            AccountMeta::r(self.mint_a),
            AccountMeta::r(self.mint_b),
            AccountMeta::w(own_a),
            AccountMeta::w(self.vault_a),
            AccountMeta::w(own_b),
            AccountMeta::w(self.vault_b),
            AccountMeta::w(tas[0]),
            AccountMeta::w(tas[1]),
            AccountMeta::w(tas[2]),
            AccountMeta::w(self.oracle),
        ];
        for t in &tas[3..6] {
            accounts.push(AccountMeta::w(*t));
        }
        Ok(vec![Instruction { program_id: PROGRAM, accounts, data }])
    }
    fn cu_estimate(&self) -> u32 {
        90_000
    }
    fn depth_hint(&self, input: &Pubkey) -> u128 {
        if *input == self.mint_a {
            self.amount_b as u128
        } else {
            self.amount_a as u128
        }
    }
    fn clone_box(&self) -> Box<dyn Venue> {
        Box::new(self.clone())
    }
    fn jup_swap(&self, input: &Pubkey) -> Option<(Vec<u8>, bool)> {
        // WhirlpoolSwapV2 { a_to_b, Some(RemainingAccountsInfo { slices: [SupplementalTickArrays x 3] }) }
        Some((vec![47, (*input == self.mint_a) as u8, 1, 1, 0, 0, 0, 6, 3], false))
    }
}

pub async fn discover(rpc: &Rpc, a: &Pubkey, b: &Pubkey) -> Result<Vec<Box<dyn Venue>>> {
    let mut out: Vec<Box<dyn Venue>> = vec![];
    // the program stores the pair with the smaller mint first
    let (x, y) = if a < b { (a, b) } else { (b, a) };
    {
        for (k, acc) in rpc.get_program_accounts(&PROGRAM, Some(SIZE), &[(101, *x), (181, *y)]).await? {
            if let Some(p) = Whirlpool::from_data(k, &acc.data) {
                if p.facade.liquidity > 0 {
                    out.push(Box::new(p));
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_index_negative() {
        assert_eq!(start_index(-1, 64), -5632);
        assert_eq!(start_index(0, 64), 0);
        assert_eq!(start_index(5631, 64), 0);
        assert_eq!(start_index(5632, 64), 5632);
    }

    #[test]
    fn dynamic_array_decode() {
        let mut d = vec![0u8; 60];
        d[8..12].copy_from_slice(&(-5632i32).to_le_bytes());
        for i in 0..88 {
            if i == 3 {
                d.push(1);
                let mut t = vec![0u8; 112];
                t[0..16].copy_from_slice(&(-7i128).to_le_bytes());
                d.extend(t);
            } else {
                d.push(0);
            }
        }
        let a = decode_tick_array(&d).unwrap();
        assert_eq!(a.start_tick_index, -5632);
        assert!(a.ticks[3].initialized);
        assert_eq!(a.ticks[3].liquidity_net, -7);
        assert!(!a.ticks[4].initialized);
    }
}
