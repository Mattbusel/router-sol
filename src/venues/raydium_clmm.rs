//! Raydium CLMM (CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK) and its layout-compatible fork PancakeSwap
//! (HpNfyc2Saw7RKkQd8nEL4khUcuPhQ7WwY1B2qjx8jxFq). Quotes replay the program's `swap_internal` (November
//! 2026 master): dynamic fee per tick-spacing group, limit orders matched on the boundary tick, fee on
//! input or output (`fee_on`), Token-2022 transfer fees. Tick arrays are the ones the pool's bitmap (and
//! bitmap extension) marks initialized, walked in swap order; swaps use `swap_v2` with exactly that list.

use super::clmm_math::{self as m, ArrayIndex, DynFee, Ext, Tick};
use super::{rd, Ctx, Venue};
use crate::pubkey::{anchor_disc, ids, Pubkey};
use crate::rpc::{AccountMap, Rpc};
use crate::token::token_amount;
use crate::tx::{AccountMeta, Instruction};
use anyhow::{anyhow, Result};
use std::collections::HashMap;

pub const PROGRAM: Pubkey = crate::pk!("CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK");
pub const PANCAKE: Pubkey = crate::pk!("HpNfyc2Saw7RKkQd8nEL4khUcuPhQ7WwY1B2qjx8jxFq");
pub const SIZE: usize = 1544;
const ARRAY_LEN: usize = 10240;
const TICK_LEN: usize = 168;
/// Tick arrays tracked (and at most passed to a swap) in each direction.
pub const PATH: usize = 6;

#[derive(Clone, Debug)]
pub struct Clmm {
    pub program: Pubkey,
    pub addr: Pubkey,
    pub amm_config: Pubkey,
    pub mint0: Pubkey,
    pub mint1: Pubkey,
    pub vault0: Pubkey,
    pub vault1: Pubkey,
    pub observation: Pubkey,
    pub tick_spacing: u16,
    pub liquidity: u128,
    pub sqrt_price: u128,
    pub tick_current: i32,
    pub status: u8,
    pub fee_on: u8,
    pub open_time: u64,
    pub bitmap: [u64; 16],
    pub dyn_fee: Option<DynFee>,
    pub trade_fee_rate: u32,
    pub ext_key: Pubkey,
    pub ext: Option<Ext>,
    /// start index -> 60 ticks
    pub arrays: HashMap<i32, Vec<Tick>>,
    pub fetched: Vec<i32>,
    pub amount0: u64,
    pub amount1: u64,
    pub config_loaded: bool,
    pub loaded: bool,
}

pub fn tick_array_pda(program: &Pubkey, pool: &Pubkey, start: i32) -> Pubkey {
    Pubkey::pda(&[b"tick_array", pool.as_ref(), &start.to_be_bytes()], program)
}

fn decode_array(d: &[u8]) -> Option<(i32, Vec<Tick>)> {
    if d.len() != ARRAY_LEN {
        return None;
    }
    let start = rd::i32_(d, 40);
    let mut ticks = Vec::with_capacity(60);
    for i in 0..60usize {
        let o = 44 + i * TICK_LEN;
        ticks.push(Tick {
            tick: rd::i32_(d, o),
            liquidity_net: rd::i128_(d, o + 4),
            liquidity_gross: rd::u128_(d, o + 20),
            orders_amount: rd::u64_(d, o + 124),
            part_filled_orders_remaining: rd::u64_(d, o + 132),
        });
    }
    Some((start, ticks))
}

/// Swap state carried through the loop (program: `SwapState`).
struct St {
    remaining: u64,
    calculated: u64,
    sqrt_price: u128,
    tick: i32,
    liquidity: u128,
    sqrt_price_next: u128,
    tick_next: i32,
    spacing: u16,
    base_fee_rate: u32,
    tsi: i32,
    dyn_fee: Option<DynFee>,
}

impl St {
    fn target(&mut self, tick_next: i32, zfo: bool, limit: u128) -> Option<u128> {
        self.tick_next = tick_next.clamp(m::MIN_TICK, m::MAX_TICK);
        self.sqrt_price_next = m::get_sqrt_price_at_tick(self.tick_next)?;
        let target = if (zfo && self.sqrt_price_next < limit) || (!zfo && self.sqrt_price_next > limit) { limit } else { self.sqrt_price_next };
        let ok = if zfo {
            self.tick >= self.tick_next && self.sqrt_price >= self.sqrt_price_next && self.sqrt_price >= target
        } else {
            self.tick_next > self.tick && self.sqrt_price_next >= self.sqrt_price && target >= self.sqrt_price
        };
        ok.then_some(target)
    }
    fn update_va(&mut self) {
        let tsi = self.tsi;
        if let Some(d) = &mut self.dyn_fee {
            d.update_volatility_accumulator(tsi);
        }
    }
    fn fee_rate(&self) -> Option<u32> {
        match &self.dyn_fee {
            Some(d) => Some((self.base_fee_rate + d.fee_rate(self.spacing)?).min(m::MAX_FEE_RATE_NUMERATOR)),
            None => Some(self.base_fee_rate),
        }
    }
    fn bounded(&self, target: u128, zfo: bool) -> Option<(bool, u128, Option<i32>)> {
        let Some(d) = &self.dyn_fee else { return Some((true, target, None)) };
        if self.liquidity == 0 || d.volatility_accumulator == d.max_volatility_accumulator {
            return Some((true, target, None));
        }
        let sp = self.spacing as i32;
        let bt = if zfo { self.tsi.saturating_mul(sp) } else { self.tsi.saturating_add(1).saturating_mul(sp) };
        let bt = bt.clamp(m::MIN_TICK, m::MAX_TICK);
        let bp = m::get_sqrt_price_at_tick(bt)?;
        Some(if zfo {
            if target > bp {
                (false, target, None)
            } else {
                (false, bp, Some(bt))
            }
        } else if target < bp {
            (false, target, None)
        } else {
            (false, bp, Some(bt))
        })
    }
    fn update_index(&mut self, zfo: bool, skipped: bool) {
        let Some(d) = self.dyn_fee else { return };
        if skipped {
            let ti = if self.sqrt_price == self.sqrt_price_next { self.tick_next } else { self.tick };
            let mut tsi = m::tick_spacing_index_from_tick(ti, self.spacing);
            if !zfo && ti % (self.spacing as i32) == 0 {
                tsi -= 1;
            }
            self.tsi = tsi;
            if d.volatility_accumulator != d.max_volatility_accumulator {
                self.update_va();
            }
        }
        self.tsi += if zfo { -1 } else { 1 };
    }
    /// `apply_swap_amounts` for an exact-input swap.
    fn apply(&mut self, amount_in: u64, amount_out: u64, fee: u64, fee_on_input: bool) -> Option<()> {
        let used = if fee_on_input { amount_in.checked_add(fee)? } else { amount_in };
        self.remaining = self.remaining.checked_sub(used)?;
        self.calculated = self.calculated.checked_add(amount_out)?;
        Some(())
    }
}

fn next_initialized(ticks: &[Tick], start: i32, cur: i32, spacing: u16, zfo: bool) -> Option<Tick> {
    if m::get_array_start_index(cur, spacing) != start {
        return None;
    }
    let off = (cur - start) / spacing as i32;
    if zfo {
        (0..=off).rev().map(|i| ticks[i as usize]).find(|t| t.is_initialized())
    } else {
        ((off + 1)..m::TICK_ARRAY_SIZE).map(|i| ticks[i as usize]).find(|t| t.is_initialized())
    }
}

fn first_initialized(ticks: &[Tick], zfo: bool) -> Option<Tick> {
    if zfo {
        ticks.iter().rev().find(|t| t.is_initialized()).copied()
    } else {
        ticks.iter().find(|t| t.is_initialized()).copied()
    }
}

impl Clmm {
    pub fn from_data(program: Pubkey, addr: Pubkey, d: &[u8]) -> Option<Self> {
        if d.len() != SIZE {
            return None;
        }
        let mut p = Clmm {
            program,
            addr,
            amm_config: Pubkey::default(),
            mint0: Pubkey::default(),
            mint1: Pubkey::default(),
            vault0: Pubkey::default(),
            vault1: Pubkey::default(),
            observation: Pubkey::default(),
            tick_spacing: 1,
            liquidity: 0,
            sqrt_price: 0,
            tick_current: 0,
            status: 0,
            fee_on: 0,
            open_time: 0,
            bitmap: [0; 16],
            dyn_fee: None,
            trade_fee_rate: 0,
            ext_key: Pubkey::pda(&[b"pool_tick_array_bitmap_extension", addr.as_ref()], &program),
            ext: None,
            arrays: HashMap::new(),
            fetched: vec![],
            amount0: 0,
            amount1: 0,
            config_loaded: false,
            loaded: false,
        };
        p.decode(d);
        Some(p)
    }

    fn decode(&mut self, d: &[u8]) {
        self.amm_config = rd::pk(d, 9);
        self.mint0 = rd::pk(d, 73);
        self.mint1 = rd::pk(d, 105);
        self.vault0 = rd::pk(d, 137);
        self.vault1 = rd::pk(d, 169);
        self.observation = rd::pk(d, 201);
        self.tick_spacing = rd::u16_(d, 235).max(1);
        self.liquidity = rd::u128_(d, 237);
        self.sqrt_price = rd::u128_(d, 253);
        self.tick_current = rd::i32_(d, 269);
        self.status = d[389];
        self.fee_on = d[390];
        for i in 0..16 {
            self.bitmap[i] = rd::u64_(d, 904 + i * 8);
        }
        self.open_time = rd::u64_(d, 1080);
        // DynamicFeeInfo (80 bytes, packed); all-zero means disabled
        let o = 1096;
        self.dyn_fee = if d[o..o + 80].iter().all(|b| *b == 0) {
            None
        } else {
            Some(DynFee {
                filter_period: rd::u16_(d, o),
                decay_period: rd::u16_(d, o + 2),
                reduction_factor: rd::u16_(d, o + 4),
                dynamic_fee_control: rd::u32_(d, o + 6),
                max_volatility_accumulator: rd::u32_(d, o + 10),
                tick_spacing_index_reference: rd::i32_(d, o + 14),
                volatility_reference: rd::u32_(d, o + 18),
                volatility_accumulator: rd::u32_(d, o + 22),
                last_update_timestamp: rd::u64_(d, o + 26),
            })
        };
    }

    fn index(&self) -> ArrayIndex<'_> {
        ArrayIndex { bitmap: &self.bitmap, ext: self.ext.as_ref(), spacing: self.tick_spacing }
    }

    /// Arrays a swap in this direction walks, in order (at most PATH).
    pub fn path(&self, zfo: bool) -> Vec<i32> {
        self.index().path(self.tick_current, zfo, PATH)
    }

    fn wanted(&self) -> Vec<i32> {
        let mut v = self.path(true);
        for s in self.path(false) {
            if !v.contains(&s) {
                v.push(s);
            }
        }
        v
    }

    fn fee_on_input(&self, zfo: bool) -> bool {
        match self.fee_on {
            1 => zfo,
            2 => !zfo,
            _ => true,
        }
    }

    fn uses_ext(&self) -> bool {
        self.tick_spacing < 15 && self.ext.is_some()
    }

    /// Exact-input swap of `amount` (already net of the input transfer fee). Returns (output before the
    /// output transfer fee, number of tick arrays used).
    pub fn swap(&self, zfo: bool, amount: u64, ts: u64) -> Option<(u64, usize)> {
        if amount == 0 || self.status & (1 << 4) != 0 || !self.config_loaded {
            return None;
        }
        let limit = if zfo { m::MIN_SQRT_PRICE_X64 + 1 } else { m::MAX_SQRT_PRICE_X64 - 1 };
        let ok = if zfo { limit < self.sqrt_price && limit > m::MIN_SQRT_PRICE_X64 } else { limit > self.sqrt_price && limit < m::MAX_SQRT_PRICE_X64 };
        if !ok {
            return None;
        }
        let path = self.path(zfo);
        let idx = self.index();
        let (mut first_contains, first) = idx.first(self.tick_current, zfo)?;
        let mut cur_valid = first;
        let mut cursor = 0usize;
        if path.first() != Some(&first) {
            return None;
        }
        let fee_on_input = self.fee_on_input(zfo);
        let mut st = St {
            remaining: amount,
            calculated: 0,
            sqrt_price: self.sqrt_price,
            tick: self.tick_current,
            liquidity: self.liquidity,
            sqrt_price_next: 0,
            tick_next: 0,
            spacing: self.tick_spacing,
            base_fee_rate: self.trade_fee_rate,
            tsi: 0,
            dyn_fee: self.dyn_fee,
        };
        if let Some(d) = &mut st.dyn_fee {
            st.tsi = m::tick_spacing_index_from_tick(st.tick, st.spacing);
            d.update_reference(st.tsi, ts);
        }
        while st.remaining != 0 && st.sqrt_price != limit {
            let ticks = self.arrays.get(&path[cursor])?;
            let mut nt = if let Some(t) = next_initialized(ticks, path[cursor], st.tick, st.spacing, zfo) {
                t
            } else if !first_contains {
                first_contains = true;
                first_initialized(ticks, zfo)?
            } else {
                let next = idx.next(cur_valid, zfo)??;
                while path[cursor] != next {
                    cursor += 1;
                    if cursor >= path.len() {
                        return None;
                    }
                }
                cur_valid = next;
                first_initialized(self.arrays.get(&next)?, zfo)?
            };
            if !nt.is_initialized() {
                return None;
            }
            let target = st.target(nt.tick, zfo, limit)?;
            let mut liquidity_next = st.liquidity;
            loop {
                st.update_va();
                let fee_rate = st.fee_rate()?;
                let (skipped, bounded, bounded_tick) = st.bounded(target, zfo)?;
                let step = if st.sqrt_price != bounded {
                    let s = m::compute_swap(st.sqrt_price, bounded, st.liquidity, st.remaining, fee_rate, true, zfo, fee_on_input)?;
                    st.apply(s.amount_in, s.amount_out, s.fee_amount, fee_on_input)?;
                    s
                } else {
                    m::Step { sqrt_price_next_x64: bounded, ..Default::default() }
                };
                let lo_before = nt.limit_order_unfilled_amount()?;
                if st.sqrt_price_next == step.sqrt_price_next_x64 {
                    let lo = m::match_limit_order(&mut nt, st.remaining, zfo, true, fee_rate, fee_on_input, st.sqrt_price_next)?;
                    if lo.amount_in != 0 || lo.amount_out != 0 || lo.amm_fee_amount != 0 {
                        st.apply(lo.amount_in, lo.amount_out, lo.amm_fee_amount, fee_on_input)?;
                    }
                    if nt.has_liquidity() && !nt.has_limit_orders() {
                        let net = if zfo { nt.liquidity_net.checked_neg()? } else { nt.liquidity_net };
                        liquidity_next = if net < 0 {
                            let z = st.liquidity.checked_sub(net.unsigned_abs())?;
                            if st.liquidity <= z {
                                return None;
                            }
                            z
                        } else {
                            st.liquidity.checked_add(net.unsigned_abs())?
                        };
                    }
                    st.tick = if (zfo && !nt.has_limit_orders()) || (!zfo && nt.has_limit_orders()) { st.tick_next - 1 } else { st.tick_next };
                } else if st.sqrt_price != step.sqrt_price_next_x64 {
                    st.tick = match bounded_tick {
                        Some(t) if step.sqrt_price_next_x64 == bounded => t,
                        _ => m::get_tick_at_sqrt_price(step.sqrt_price_next_x64)?,
                    };
                }
                st.sqrt_price = step.sqrt_price_next_x64;
                st.update_index(zfo, skipped);
                if st.remaining == 0 || st.sqrt_price == target {
                    let lo_after = nt.limit_order_unfilled_amount()?;
                    if st.remaining != 0 && lo_after != lo_before && lo_after != 0 {
                        return None;
                    }
                    break;
                }
            }
            st.liquidity = liquidity_next;
        }
        // no price limit given: the whole input must be consumed
        if st.remaining != 0 || st.calculated == 0 {
            return None;
        }
        Some((st.calculated, cursor + 1))
    }
}

impl Venue for Clmm {
    fn label(&self) -> &'static str {
        if self.program == PANCAKE {
            "PancakeSwap CLMM"
        } else {
            "Raydium CLMM"
        }
    }
    fn address(&self) -> Pubkey {
        self.addr
    }
    fn mints(&self) -> [Pubkey; 2] {
        [self.mint0, self.mint1]
    }
    fn deps(&self) -> Vec<Pubkey> {
        let mut v = vec![self.addr, self.amm_config, self.vault0, self.vault1];
        if self.tick_spacing < 15 {
            v.push(self.ext_key);
        }
        v.extend(self.wanted().into_iter().map(|s| tick_array_pda(&self.program, &self.addr, s)));
        v
    }
    fn apply(&mut self, accs: &AccountMap) -> Result<bool> {
        let fetched_for = self.wanted();
        let a = accs.get(&self.addr).ok_or_else(|| anyhow!("pool missing"))?;
        self.decode(&a.data);
        if let Some(c) = accs.get(&self.amm_config) {
            if c.data.len() >= 61 {
                self.trade_fee_rate = rd::u32_(&c.data, 47);
                self.config_loaded = true;
            }
        }
        if self.tick_spacing < 15 {
            if let Some(e) = accs.get(&self.ext_key).filter(|a| a.owner == self.program) {
                self.ext = Ext::parse(&e.data);
            }
        }
        self.amount0 = accs.get(&self.vault0).and_then(|a| token_amount(&a.data)).unwrap_or(0);
        self.amount1 = accs.get(&self.vault1).and_then(|a| token_amount(&a.data)).unwrap_or(0);
        let want = self.wanted();
        self.arrays.clear();
        for s in &want {
            let k = tick_array_pda(&self.program, &self.addr, *s);
            if let Some((start, t)) = accs.get(&k).filter(|a| a.owner == self.program).and_then(|a| decode_array(&a.data)) {
                if start == *s {
                    self.arrays.insert(*s, t);
                }
            }
        }
        self.fetched = want.clone();
        self.loaded = true;
        Ok(want.iter().any(|s| !fetched_for.contains(s)))
    }
    fn quote(&self, input: &Pubkey, amount_in: u64, ctx: &Ctx) -> Option<u64> {
        if !self.loaded || (ctx.ts as u64) <= self.open_time {
            return None;
        }
        let zfo = if *input == self.mint0 {
            true
        } else if *input == self.mint1 {
            false
        } else {
            return None;
        };
        if ctx.mint(&self.mint0).and_then(|m| m.transfer_hook).is_some() || ctx.mint(&self.mint1).and_then(|m| m.transfer_hook).is_some() {
            return None;
        }
        let out_mint = if zfo { self.mint1 } else { self.mint0 };
        let net_in = amount_in.checked_sub(ctx.fee_in(input, amount_in))?;
        let (out, _) = self.swap(zfo, net_in, ctx.ts as u64)?;
        out.checked_sub(ctx.fee_in(&out_mint, out)).filter(|o| *o > 0)
    }
    fn swap_ixs(&self, input: &Pubkey, amount_in: u64, min_out: u64, user: &Pubkey, src: &Pubkey, dst: &Pubkey, ctx: &Ctx) -> Result<Vec<Instruction>> {
        let zfo = *input == self.mint0;
        let (vin, vout, min_, mout) = if zfo { (self.vault0, self.vault1, self.mint0, self.mint1) } else { (self.vault1, self.vault0, self.mint1, self.mint0) };
        let net_in = amount_in.saturating_sub(ctx.fee_in(input, amount_in));
        let used = self.swap(zfo, net_in, ctx.ts as u64).map(|x| x.1).unwrap_or(PATH);
        let path = self.path(zfo);
        let mut data = anchor_disc("swap_v2").to_vec();
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_out.to_le_bytes());
        data.extend_from_slice(&0u128.to_le_bytes());
        data.push(1); // is_base_input
        let mut accounts = vec![
            AccountMeta::rs(*user),
            AccountMeta::r(self.amm_config),
            AccountMeta::w(self.addr),
            AccountMeta::w(*src),
            AccountMeta::w(*dst),
            AccountMeta::w(vin),
            AccountMeta::w(vout),
            AccountMeta::w(self.observation),
            AccountMeta::r(ids::TOKEN),
            AccountMeta::r(ids::TOKEN_2022),
            AccountMeta::r(ids::MEMO),
            AccountMeta::r(min_),
            AccountMeta::r(mout),
        ];
        if self.uses_ext() {
            accounts.push(AccountMeta::r(self.ext_key));
        }
        // the arrays the quote walks plus one spare in the same direction
        for s in path.iter().take((used + 1).min(PATH)) {
            accounts.push(AccountMeta::w(tick_array_pda(&self.program, &self.addr, *s)));
        }
        Ok(vec![Instruction { program_id: self.program, accounts, data }])
    }
    fn cu_estimate(&self) -> u32 {
        130_000
    }
    fn depth_hint(&self, input: &Pubkey) -> u128 {
        if *input == self.mint0 {
            self.amount1 as u128
        } else {
            self.amount0 as u128
        }
    }
    fn clone_box(&self) -> Box<dyn Venue> {
        Box::new(self.clone())
    }
    fn jup_swap(&self, _input: &Pubkey) -> Option<(Vec<u8>, bool)> {
        // RaydiumClmmV2: swap_v2 accounts, then the tick arrays, then a JUP6 terminator
        (self.program == PROGRAM).then(|| (vec![40u8], true))
    }
}

pub async fn discover(rpc: &Rpc, a: &Pubkey, b: &Pubkey) -> Result<Vec<Box<dyn Venue>>> {
    let (x, y) = if a < b { (a, b) } else { (b, a) };
    let mut out: Vec<Box<dyn Venue>> = vec![];
    let mut programs = vec![PROGRAM];
    if std::env::var("CLMM_PANCAKE").map(|v| v == "1").unwrap_or(true) {
        programs.push(PANCAKE);
    }
    for prog in programs {
        for (k, acc) in rpc.get_program_accounts(&prog, Some(SIZE), &[(73, *x), (105, *y)]).await? {
            if let Some(p) = Clmm::from_data(prog, k, &acc.data) {
                if p.liquidity > 0 && p.status & (1 << 4) == 0 {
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

    fn pool(spacing: u16, tick: i32) -> Clmm {
        let mut p = Clmm::from_data(PROGRAM, Pubkey([1; 32]), &vec![0u8; SIZE]).unwrap();
        p.tick_spacing = spacing;
        p.tick_current = tick;
        p.sqrt_price = m::get_sqrt_price_at_tick(tick).unwrap();
        p.trade_fee_rate = 2500;
        p.config_loaded = true;
        p.loaded = true;
        p
    }

    fn set_bit(p: &mut Clmm, start: i32) {
        let n = m::tick_count(p.tick_spacing);
        let bit = (start / n + 512) as usize;
        p.bitmap[bit / 64] |= 1 << (bit % 64);
    }

    #[test]
    fn swap_across_a_tick() {
        // spacing 10, price at tick 5; liquidity L on [-600, 600) plus 2L on [-600, 0)
        let mut p = pool(10, 5);
        let l: u128 = 1 << 70;
        p.liquidity = l;
        let mut a0 = vec![Tick::default(); 60];
        let mut am = vec![Tick::default(); 60];
        // array 0 covers [0, 600): tick 0 at offset 0
        a0[0] = Tick { tick: 0, liquidity_net: -(2 * l as i128), liquidity_gross: 2 * l, ..Default::default() };
        // array -600 covers [-600, 0): tick -600 at offset 0
        am[0] = Tick { tick: -600, liquidity_net: 3 * l as i128, liquidity_gross: 3 * l, ..Default::default() };
        p.arrays.insert(0, a0);
        p.arrays.insert(-600, am);
        set_bit(&mut p, 0);
        set_bit(&mut p, -600);
        assert_eq!(p.path(true), vec![0, -600]);
        let small = p.swap(true, 1_000, 0).unwrap();
        assert_eq!(small.1, 1);
        // a larger swap crosses tick 0 into the deeper range and uses the second array
        let (out, used) = p.swap(true, 1u64 << 60, 0).unwrap();
        assert_eq!(used, 2);
        assert!(out > 0 && out < 1u64 << 60);
        // more output per unit than the same input on liquidity L alone
        let mut thin = p.clone();
        thin.arrays.get_mut(&0).unwrap()[0].liquidity_net = 0;
        let (out_thin, _) = thin.swap(true, 1u64 << 60, 0).unwrap();
        assert!(out > out_thin);
    }

    #[test]
    fn limit_order_on_boundary_tick() {
        // one-for-zero swap with thin liquidity reaches tick 10 at once and fills a limit order selling
        // token 0 there (price 1.0001^10, fee 0.25% on input)
        let mut p = pool(10, 5);
        p.liquidity = 1 << 20;
        let mut a0 = vec![Tick::default(); 60];
        a0[1] = Tick { tick: 10, orders_amount: 1_000_000, ..Default::default() };
        a0[59] = Tick { tick: 590, liquidity_net: -(1i128 << 20), liquidity_gross: 1 << 20, ..Default::default() };
        p.arrays.insert(0, a0);
        set_bit(&mut p, 0);
        let (out, _) = p.swap(false, 500_000, 0).unwrap();
        // ~500k * 0.9975 / 1.001 from the order plus a few hundred units from the curve
        assert!(out > 497_000 && out < 499_000, "{out}");
        // an order bigger than the swap stays partly unfilled; a swap bigger than order + range fails
        assert!(p.swap(false, 10_000_000, 0).is_none());
    }
}
