//! Meteora DLMM (LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo). Port of `quote_exact_in` from MeteoraAg/dlmm-sdk
//! commons: base + variable fee (volatility accumulator), fee on input or output by `collect_fee_mode`,
//! market-maker liquidity first then processed and open limit orders inside each bin.

use super::{rd, Ctx, Venue};
use crate::pubkey::{anchor_disc, ids, Pubkey};
use crate::rpc::{AccountMap, Rpc};
use crate::tx::{AccountMeta, Instruction};
use anyhow::{anyhow, Result};
use ethnum::U256;
use std::collections::BTreeMap;

pub const PROGRAM: Pubkey = crate::pk!("LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo");
pub const SIZE: usize = 904;
const BINS: i32 = 70;
const BITMAP_HALF: i32 = 512;
const FEE_PRECISION: u128 = 1_000_000_000;
const MAX_FEE_RATE: u128 = 100_000_000;
const BPS: u128 = 10_000;
const LIMIT_ORDER_FEE_SHARE: u128 = 5_000;
const ARRAYS_EACH_SIDE: usize = 4;

#[derive(Clone, Copy, Debug, Default)]
pub struct Bin {
    pub amount_x: u64,
    pub amount_y: u64,
    pub price: u128,
    pub open_order: u64,
    pub processed_remaining: u64,
    pub ask_side: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Params {
    pub base_factor: u16,
    pub filter_period: u16,
    pub decay_period: u16,
    pub reduction_factor: u16,
    pub variable_fee_control: u32,
    pub max_volatility_accumulator: u32,
    pub protocol_share: u16,
    pub base_fee_power_factor: u8,
    pub function_type: u8,
    pub collect_fee_mode: u8,
    pub volatility_accumulator: u32,
    pub volatility_reference: u32,
    pub index_reference: i32,
    pub last_update_timestamp: i64,
    pub bin_step: u16,
    pub active_id: i32,
}

#[derive(Clone, Debug, Default)]
pub struct Dlmm {
    pub addr: Pubkey,
    pub p: Params,
    pub pair_type: u8,
    pub status: u8,
    pub activation_type: u8,
    pub activation_point: u64,
    pub mint_x: Pubkey,
    pub mint_y: Pubkey,
    pub reserve_x: Pubkey,
    pub reserve_y: Pubkey,
    pub oracle: Pubkey,
    pub bitmap: [u64; 16],
    pub rewards_empty: bool,
    pub prog_x: Pubkey,
    pub prog_y: Pubkey,
    /// bin array index -> 70 bins
    pub arrays: BTreeMap<i32, Vec<Bin>>,
    pub loaded: bool,
}

pub fn bin_array_index(bin_id: i32) -> i32 {
    bin_id.div_euclid(BINS)
}

pub fn bin_array_pda(pair: &Pubkey, index: i32) -> Pubkey {
    Pubkey::pda(&[b"bin_array", pair.as_ref(), &(index as i64).to_le_bytes()], &PROGRAM)
}

fn mul_shr(x: u128, y: u128, up: bool) -> Option<u64> {
    let p = U256::from(x) * U256::from(y);
    let mut r = p >> 64;
    if up && (p & U256::from(u64::MAX)) != U256::ZERO {
        r += U256::ONE;
    }
    u64::try_from(r).ok()
}

fn shl_div(x: u128, y: u128, up: bool) -> Option<u64> {
    if y == 0 {
        return None;
    }
    let n = U256::from(x) << 64;
    let d = U256::from(y);
    let mut q = n / d;
    if up && n % d != U256::ZERO {
        q += U256::ONE;
    }
    u64::try_from(q).ok()
}

fn amount_out_at(amount_in: u64, price: u128, swap_for_y: bool, up: bool) -> Option<u64> {
    if swap_for_y {
        mul_shr(price, amount_in as u128, up)
    } else {
        shl_div(amount_in as u128, price, up)
    }
}

fn amount_in_at(amount_out: u64, price: u128, swap_for_y: bool, up: bool) -> Option<u64> {
    if swap_for_y {
        shl_div(amount_out as u128, price, up)
    } else {
        mul_shr(amount_out as u128, price, up)
    }
}

impl Params {
    fn base_fee(&self) -> u128 {
        self.base_factor as u128 * self.bin_step as u128 * 10 * 10u128.pow(self.base_fee_power_factor as u32)
    }
    fn variable_fee(&self) -> u128 {
        if self.variable_fee_control == 0 {
            return 0;
        }
        let v = self.volatility_accumulator as u128 * self.bin_step as u128;
        (self.variable_fee_control as u128 * v * v).div_ceil(100_000_000_000)
    }
    fn total_fee(&self) -> u128 {
        (self.base_fee() + self.variable_fee()).min(MAX_FEE_RATE)
    }
    /// fee on an amount that already includes the fee
    fn fee_from_amount(&self, amount_with_fee: u64) -> u64 {
        ((amount_with_fee as u128 * self.total_fee() + FEE_PRECISION - 1) / FEE_PRECISION) as u64
    }
    /// fee to add on top of an amount that excludes the fee
    fn fee_on(&self, amount: u64) -> u64 {
        let r = self.total_fee();
        let den = FEE_PRECISION - r;
        ((amount as u128 * r + den - 1) / den) as u64
    }
    fn update_references(&mut self, ts: i64) {
        let elapsed = ts - self.last_update_timestamp;
        if elapsed >= self.filter_period as i64 {
            self.index_reference = self.active_id;
            if elapsed < self.decay_period as i64 {
                self.volatility_reference = (self.volatility_accumulator as u64 * self.reduction_factor as u64 / BPS as u64) as u32;
            } else {
                self.volatility_reference = 0;
            }
        }
    }
    fn update_volatility_accumulator(&mut self) {
        let delta = (self.index_reference as i64 - self.active_id as i64).unsigned_abs();
        let v = self.volatility_reference as u64 + delta * BPS as u64;
        self.volatility_accumulator = v.min(self.max_volatility_accumulator as u64) as u32;
    }
}

struct Fill {
    amount_in: u64,
    amount_left: u64,
    out: u64,
}

fn fill_layer(price: u128, amount: u64, max_out: u64, swap_for_y: bool) -> Option<Fill> {
    if max_out == 0 {
        return Some(Fill { amount_in: 0, amount_left: amount, out: 0 });
    }
    let max_in = amount_in_at(max_out, price, swap_for_y, true)?;
    if amount >= max_in {
        Some(Fill { amount_in: max_in, amount_left: amount - max_in, out: max_out })
    } else {
        Some(Fill { amount_in: amount, amount_left: 0, out: amount_out_at(amount, price, swap_for_y, false)? })
    }
}

impl Bin {
    fn lo_amounts(&self, swap_for_y: bool) -> (u64, u64) {
        if (swap_for_y && !self.ask_side) || (!swap_for_y && self.ask_side) {
            (self.open_order, self.processed_remaining)
        } else {
            (0, 0)
        }
    }
    fn max_out(&self, swap_for_y: bool, lo: bool) -> u64 {
        let mm = if swap_for_y { self.amount_y } else { self.amount_x };
        if !lo {
            return mm;
        }
        let (o, p) = self.lo_amounts(swap_for_y);
        mm.saturating_add(o).saturating_add(p)
    }
    /// (amount_in consumed incl. fee, amount_out excl. fee)
    fn quote_exact_in(&self, p: &Params, in_amount: u64, swap_for_y: bool, lo: bool, fee_on_input: bool) -> Option<(u64, u64)> {
        let mut excluded_in = in_amount;
        if fee_on_input {
            excluded_in = in_amount.checked_sub(p.fee_from_amount(in_amount))?;
        }
        let mm = if swap_for_y { self.amount_y } else { self.amount_x };
        let f1 = fill_layer(self.price, excluded_in, mm, swap_for_y)?;
        let (mut total_in, mut total_out, mut left) = (f1.amount_in, f1.out, f1.amount_left);
        if lo && left > 0 {
            let (open, processed) = self.lo_amounts(swap_for_y);
            let f2 = fill_layer(self.price, left, processed, swap_for_y)?;
            total_in += f2.amount_in;
            total_out += f2.out;
            left = f2.amount_left;
            if left > 0 {
                let f3 = fill_layer(self.price, left, open, swap_for_y)?;
                total_in += f3.amount_in;
                total_out += f3.out;
                left = f3.amount_left;
            }
        }
        let mut included_in = in_amount;
        if left > 0 {
            excluded_in = excluded_in.checked_sub(left)?;
            included_in = if fee_on_input { excluded_in.checked_add(p.fee_on(excluded_in))? } else { excluded_in };
        }
        let _ = total_in;
        let mut out = total_out;
        if !fee_on_input {
            out = out.checked_sub(p.fee_from_amount(out))?;
        }
        Some((included_in, out))
    }
}

fn decode_bins(d: &[u8]) -> Option<Vec<Bin>> {
    if d.len() < 56 + 70 * 144 {
        return None;
    }
    let mut v = Vec::with_capacity(70);
    for i in 0..70 {
        let o = 56 + i * 144;
        v.push(Bin {
            amount_x: rd::u64_(d, o),
            amount_y: rd::u64_(d, o + 8),
            price: rd::u128_(d, o + 16),
            open_order: rd::u64_(d, o + 112),
            processed_remaining: rd::u64_(d, o + 128),
            ask_side: d[o + 140] != 0,
        });
    }
    Some(v)
}

impl Dlmm {
    pub fn from_data(addr: Pubkey, d: &[u8]) -> Option<Self> {
        if d.len() != SIZE {
            return None;
        }
        let mut p = Dlmm { addr, ..Default::default() };
        p.decode(d);
        Some(p)
    }

    fn decode(&mut self, d: &[u8]) {
        let p = &mut self.p;
        p.base_factor = rd::u16_(d, 8);
        p.filter_period = rd::u16_(d, 10);
        p.decay_period = rd::u16_(d, 12);
        p.reduction_factor = rd::u16_(d, 14);
        p.variable_fee_control = rd::u32_(d, 16);
        p.max_volatility_accumulator = rd::u32_(d, 20);
        p.protocol_share = rd::u16_(d, 32);
        p.base_fee_power_factor = d[34];
        p.function_type = d[35];
        p.collect_fee_mode = d[36];
        p.volatility_accumulator = rd::u32_(d, 40);
        p.volatility_reference = rd::u32_(d, 44);
        p.index_reference = rd::i32_(d, 48);
        p.last_update_timestamp = rd::i64_(d, 56);
        p.active_id = rd::i32_(d, 76);
        p.bin_step = rd::u16_(d, 80);
        self.pair_type = d[75];
        self.status = d[82];
        self.activation_type = d[86];
        self.mint_x = rd::pk(d, 88);
        self.mint_y = rd::pk(d, 120);
        self.reserve_x = rd::pk(d, 152);
        self.reserve_y = rd::pk(d, 184);
        self.rewards_empty = rd::pk(d, 264).is_default() && rd::pk(d, 408).is_default();
        self.oracle = rd::pk(d, 552);
        for i in 0..16 {
            self.bitmap[i] = rd::u64_(d, 584 + i * 8);
        }
        self.activation_point = rd::u64_(d, 816);
        self.prog_x = if d[880] == 1 { ids::TOKEN_2022 } else { ids::TOKEN };
        self.prog_y = if d[881] == 1 { ids::TOKEN_2022 } else { ids::TOKEN };
    }

    fn has_liquidity(&self, idx: i32) -> bool {
        if !(-BITMAP_HALF..BITMAP_HALF).contains(&idx) {
            return false;
        }
        let bit = (idx + BITMAP_HALF) as usize;
        self.bitmap[bit / 64] >> (bit % 64) & 1 == 1
    }

    /// Next bin array index with liquidity from `start` (inclusive) in the swap direction.
    fn next_array(&self, start: i32, swap_for_y: bool) -> Option<i32> {
        let mut i = start;
        while (-BITMAP_HALF..BITMAP_HALF).contains(&i) {
            if self.has_liquidity(i) {
                return Some(i);
            }
            i += if swap_for_y { -1 } else { 1 };
        }
        None
    }

    fn tracked_indexes(&self) -> Vec<i32> {
        let c = bin_array_index(self.p.active_id);
        let mut v = vec![];
        for dir in [true, false] {
            let mut s = c;
            for _ in 0..ARRAYS_EACH_SIDE {
                match self.next_array(s, dir) {
                    Some(i) => {
                        v.push(i);
                        s = if dir { i - 1 } else { i + 1 };
                    }
                    None => break,
                }
            }
        }
        v.sort();
        v.dedup();
        v
    }

    fn support_limit_order(&self) -> bool {
        match self.p.function_type {
            2 => true,
            1 => false,
            0 => self.rewards_empty,
            _ => false,
        }
    }

    fn fee_on_input(&self, swap_for_y: bool) -> bool {
        match self.p.collect_fee_mode {
            0 => true,
            1 => !swap_for_y,
            _ => true,
        }
    }

    fn active(&self, ctx: &Ctx) -> bool {
        if self.status != 0 {
            return false;
        }
        let now = if self.activation_type == 0 { ctx.slot } else { ctx.ts as u64 };
        now >= self.activation_point
    }

    /// Exact-in swap inside the pool (input already net of transfer fee). Returns (gross out, arrays used).
    pub fn swap_exact_in(&self, amount_in: u64, swap_for_y: bool, ts: i64) -> Option<(u64, Vec<i32>)> {
        let mut p = self.p.clone();
        p.update_references(ts);
        let lo = self.support_limit_order();
        let fee_on_input = self.fee_on_input(swap_for_y);
        let mut left = amount_in;
        let mut out: u64 = 0;
        let mut used = vec![];
        while left > 0 {
            let idx = self.next_array(bin_array_index(p.active_id), swap_for_y)?;
            let bins = self.arrays.get(&idx)?;
            if used.last() != Some(&idx) {
                used.push(idx);
            }
            if idx != bin_array_index(p.active_id) {
                p.active_id = if swap_for_y { idx * BINS + BINS - 1 } else { idx * BINS };
            }
            loop {
                if bin_array_index(p.active_id) != idx || left == 0 {
                    break;
                }
                let b = &bins[(p.active_id - idx * BINS) as usize];
                if b.max_out(swap_for_y, lo) > 0 {
                    p.update_volatility_accumulator();
                    let (consumed, o) = b.quote_exact_in(&p, left, swap_for_y, lo, fee_on_input)?;
                    if consumed > 0 {
                        left = left.checked_sub(consumed)?;
                        out = out.checked_add(o)?;
                    }
                }
                if left > 0 {
                    p.active_id = if swap_for_y { p.active_id - 1 } else { p.active_id + 1 };
                }
            }
        }
        Some((out, used))
    }
}

impl Venue for Dlmm {
    fn label(&self) -> &'static str {
        "Meteora DLMM"
    }
    fn address(&self) -> Pubkey {
        self.addr
    }
    fn mints(&self) -> [Pubkey; 2] {
        [self.mint_x, self.mint_y]
    }
    fn deps(&self) -> Vec<Pubkey> {
        let mut v = vec![self.addr];
        v.extend(self.tracked_indexes().into_iter().map(|i| bin_array_pda(&self.addr, i)));
        v
    }
    fn apply(&mut self, accs: &AccountMap) -> Result<bool> {
        let a = accs.get(&self.addr).ok_or_else(|| anyhow!("pair missing"))?;
        let before = self.tracked_indexes();
        self.decode(&a.data);
        let now = self.tracked_indexes();
        self.arrays.clear();
        for i in &now {
            if let Some(acc) = accs.get(&bin_array_pda(&self.addr, *i)) {
                if let Some(b) = decode_bins(&acc.data) {
                    self.arrays.insert(*i, b);
                }
            }
        }
        self.loaded = true;
        Ok(before != now)
    }
    fn quote(&self, input: &Pubkey, amount_in: u64, ctx: &Ctx) -> Option<u64> {
        if !self.loaded || !self.active(ctx) {
            return None;
        }
        let swap_for_y = if *input == self.mint_x {
            true
        } else if *input == self.mint_y {
            false
        } else {
            return None;
        };
        let (min, mout) = if swap_for_y { (self.mint_x, self.mint_y) } else { (self.mint_y, self.mint_x) };
        if ctx.mint(&min).and_then(|m| m.transfer_hook).is_some() || ctx.mint(&mout).and_then(|m| m.transfer_hook).is_some() {
            return None;
        }
        let net_in = amount_in.checked_sub(ctx.fee_in(&min, amount_in))?;
        let (gross, _) = self.swap_exact_in(net_in, swap_for_y, ctx.ts)?;
        let net = gross.checked_sub(ctx.fee_in(&mout, gross))?;
        (net > 0).then_some(net)
    }
    fn swap_ixs(&self, input: &Pubkey, amount_in: u64, min_out: u64, user: &Pubkey, src: &Pubkey, dst: &Pubkey, ctx: &Ctx) -> Result<Vec<Instruction>> {
        let swap_for_y = *input == self.mint_x;
        let net_in = amount_in.saturating_sub(ctx.fee_in(input, amount_in));
        let used = self.swap_exact_in(net_in, swap_for_y, ctx.ts).map(|x| x.1).unwrap_or_default();
        let event_authority = Pubkey::pda(&[b"__event_authority"], &PROGRAM);
        let mut data = anchor_disc("swap2").to_vec();
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_out.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes()); // RemainingAccountsInfo { slices: [] }
        let mut accounts = vec![
            AccountMeta::w(self.addr),
            AccountMeta::r(PROGRAM), // no bitmap extension
            AccountMeta::w(self.reserve_x),
            AccountMeta::w(self.reserve_y),
            AccountMeta::w(*src),
            AccountMeta::w(*dst),
            AccountMeta::r(self.mint_x),
            AccountMeta::r(self.mint_y),
            AccountMeta::w(self.oracle),
            AccountMeta::r(PROGRAM), // no host fee
            AccountMeta::rs(*user),
            AccountMeta::r(self.prog_x),
            AccountMeta::r(self.prog_y),
            AccountMeta::r(ids::MEMO),
            AccountMeta::r(event_authority),
            AccountMeta::r(PROGRAM),
        ];
        // bin arrays the swap walks through, plus one spare in the same direction
        let mut idxs = used;
        if let Some(last) = idxs.last().copied() {
            if let Some(n) = self.next_array(if swap_for_y { last - 1 } else { last + 1 }, swap_for_y) {
                idxs.push(n);
            }
        }
        if idxs.is_empty() {
            idxs.push(bin_array_index(self.p.active_id));
        }
        for i in idxs {
            accounts.push(AccountMeta::w(bin_array_pda(&self.addr, i)));
        }
        Ok(vec![Instruction { program_id: PROGRAM, accounts, data }])
    }
    fn cu_estimate(&self) -> u32 {
        110_000
    }
    fn depth_hint(&self, input: &Pubkey) -> u128 {
        let swap_for_y = *input == self.mint_x;
        self.arrays.values().flatten().map(|b| if swap_for_y { b.amount_y as u128 } else { b.amount_x as u128 }).sum()
    }
    fn clone_box(&self) -> Box<dyn Venue> {
        Box::new(self.clone())
    }
    fn jup_swap(&self, _input: &Pubkey) -> Option<(Vec<u8>, bool)> {
        // MeteoraDlmmSwapV2 { RemainingAccountsInfo { slices: [] } }: swap2 accounts, bin arrays, JUP6
        Some((vec![75, 0, 0, 0, 0], true))
    }
}

pub async fn discover(rpc: &Rpc, a: &Pubkey, b: &Pubkey) -> Result<Vec<Box<dyn Venue>>> {
    let mut out: Vec<Box<dyn Venue>> = vec![];
    for (x, y) in [(a, b), (b, a)] {
        for (k, acc) in rpc.get_program_accounts(&PROGRAM, Some(SIZE), &[(88, *x), (120, *y)]).await? {
            if let Some(p) = Dlmm::from_data(k, &acc.data) {
                let idx = bin_array_index(p.p.active_id);
                if p.status == 0 && (-BITMAP_HALF..BITMAP_HALF).contains(&idx) && p.bitmap.iter().any(|w| *w != 0) {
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
    fn array_index_floor() {
        assert_eq!(bin_array_index(0), 0);
        assert_eq!(bin_array_index(69), 0);
        assert_eq!(bin_array_index(70), 1);
        assert_eq!(bin_array_index(-1), -1);
        assert_eq!(bin_array_index(-70), -1);
        assert_eq!(bin_array_index(-71), -2);
    }

    #[test]
    fn single_bin_fill_with_fee_on_input() {
        let one = 1u128 << 64; // price 1.0
        let p = Params { base_factor: 10_000, bin_step: 10, max_volatility_accumulator: 0, active_id: 5, ..Default::default() };
        // base fee = 10_000 * 10 * 10 = 1e6 / 1e9 = 0.1%
        let mut d = Dlmm { p: p.clone(), loaded: true, ..Default::default() };
        d.bitmap[(0 + BITMAP_HALF) as usize / 64] |= 1 << ((0 + BITMAP_HALF) as usize % 64);
        let mut bins = vec![Bin::default(); 70];
        bins[5] = Bin { amount_x: 0, amount_y: 1_000_000, price: one, ..Default::default() };
        d.arrays.insert(0, bins);
        let (out, used) = d.swap_exact_in(10_000, true, 0).unwrap();
        // fee = ceil(10_000 * 1e6 / 1e9) = 10; out = 9_990 at price 1
        assert_eq!(out, 9_990);
        assert_eq!(used, vec![0]);
    }
}
