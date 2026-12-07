//! Meteora DAMM v2 (cp-amm, cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG), where most Meteora launches graduate.
//! Port of `get_swap_result_from_exact_input` from MeteoraAg/damm-v2: base fee from the pool's scheduler
//! (time linear/exponential, market-cap linear/exponential, or flat), plus the variable fee from the stored
//! volatility accumulator, capped by fee version; the fee is taken on input or output by `collect_fee_mode`;
//! the curve is one concentrated range (sqrt prices in Q64.64, liquidity scaled by 2^64) or, for compounding
//! pools, constant product on the stored reserves.

use super::{rd, Ctx, Venue};
use crate::pubkey::{anchor_disc, Pubkey};
use crate::rpc::{AccountMap, Rpc};
use crate::tx::{AccountMeta, Instruction};
use anyhow::{anyhow, Result};
use ethnum::U256;

pub const PROGRAM: Pubkey = crate::pk!("cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG");
pub const POOL_AUTHORITY: Pubkey = crate::pk!("HLnpSz9h2S4hiLQ43rnSD9XkcUThA7B8hQMKmDaiTLcC");
const DISC: [u8; 8] = [241, 154, 109, 4, 17, 177, 109, 188];
const FEE_DENOMINATOR: u128 = 1_000_000_000;
const ONE_Q64: u128 = 1 << 64;

#[derive(Clone, Debug, Default)]
pub struct Damm {
    pub addr: Pubkey,
    pub base_fee: [u8; 32],
    pub dyn_initialized: bool,
    pub variable_fee_control: u32,
    pub bin_step: u16,
    pub volatility_accumulator: u128,
    pub init_sqrt_price: u128,
    pub mint_a: Pubkey,
    pub mint_b: Pubkey,
    pub vault_a: Pubkey,
    pub vault_b: Pubkey,
    pub liquidity: u128,
    pub sqrt_min_price: u128,
    pub sqrt_max_price: u128,
    pub sqrt_price: u128,
    pub activation_point: u64,
    pub activation_type: u8,
    pub pool_status: u8,
    pub collect_fee_mode: u8,
    pub fee_version: u8,
    pub token_a_amount: u64,
    pub token_b_amount: u64,
    pub loaded: bool,
}

/// Q64.64 power used by the exponential schedulers (same bit-by-bit squaring as the program).
fn pow_q64(base: u128, exp: u32) -> Option<u128> {
    if exp == 0 {
        return Some(ONE_Q64);
    }
    if exp >= 0x80000 {
        return None;
    }
    let mut invert = false;
    let mut sq = base;
    let mut result = ONE_Q64;
    if sq >= result {
        sq = u128::MAX.checked_div(sq)?;
        invert = true;
    }
    for bit in 0..19 {
        if exp & (1 << bit) > 0 {
            result = result.checked_mul(sq)? >> 64;
        }
        sq = sq.checked_mul(sq)? >> 64;
    }
    if result == 0 {
        return None;
    }
    if invert {
        result = u128::MAX.checked_div(result)?;
    }
    Some(result)
}

fn fee_in_period(cliff: u64, reduction: u64, period: u64) -> Option<u64> {
    if reduction == 0 {
        return Some(cliff);
    }
    let bps = (reduction as u128) << 64;
    let base = ONE_Q64.checked_sub(bps / 10_000)?;
    let r = pow_q64(base, period as u32)?;
    let fee: U256 = (U256::from(r) * U256::from(cliff)) >> 64u32;
    u64::try_from(fee).ok()
}

fn mul_div(a: U256, b: U256, d: U256, up: bool) -> Option<U256> {
    if d == U256::ZERO {
        return None;
    }
    let p = a.checked_mul(b)?;
    let q = p / d;
    Some(if up && p % d != U256::ZERO { q + 1 } else { q })
}

impl Damm {
    pub fn from_data(addr: Pubkey, d: &[u8]) -> Option<Self> {
        if d.len() < 728 || d[..8] != DISC {
            return None;
        }
        let mut p = Damm { addr, ..Default::default() };
        p.decode(d);
        Some(p)
    }

    fn decode(&mut self, d: &[u8]) {
        self.base_fee.copy_from_slice(&d[8..40]);
        self.dyn_initialized = d[56] != 0;
        self.variable_fee_control = rd::u32_(d, 68);
        self.bin_step = rd::u16_(d, 72);
        self.volatility_accumulator = rd::u128_(d, 120);
        self.init_sqrt_price = rd::u128_(d, 152);
        self.mint_a = rd::pk(d, 168);
        self.mint_b = rd::pk(d, 200);
        self.vault_a = rd::pk(d, 232);
        self.vault_b = rd::pk(d, 264);
        self.liquidity = rd::u128_(d, 360);
        self.sqrt_min_price = rd::u128_(d, 424);
        self.sqrt_max_price = rd::u128_(d, 440);
        self.sqrt_price = rd::u128_(d, 456);
        self.activation_point = rd::u64_(d, 472);
        self.activation_type = d[480];
        self.pool_status = d[481];
        self.collect_fee_mode = d[484];
        self.fee_version = d[486];
        self.token_a_amount = rd::u64_(d, 680);
        self.token_b_amount = rd::u64_(d, 688);
    }

    fn base_fee_numerator(&self, current_point: u64) -> Option<u64> {
        let b = &self.base_fee;
        let cliff = rd::u64_(b, 0);
        let mode = b[8];
        let n_period = rd::u16_(b, 14) as u64;
        match mode {
            0 | 1 => {
                let freq = rd::u64_(b, 16);
                let reduction = rd::u64_(b, 24);
                if freq == 0 {
                    return Some(cliff);
                }
                let period = if current_point < self.activation_point { n_period } else { ((current_point - self.activation_point) / freq).min(n_period) };
                if mode == 0 {
                    cliff.checked_sub(reduction.checked_mul(period)?)
                } else {
                    fee_in_period(cliff, reduction, period)
                }
            }
            2 => Some(cliff),
            3 | 4 => {
                let step_bps = rd::u32_(b, 16) as u128;
                let expiration = rd::u32_(b, 20) as u64;
                let reduction = rd::u64_(b, 24);
                let expired = current_point > self.activation_point.saturating_add(expiration) || current_point < self.activation_point;
                let period = if expired {
                    n_period
                } else if self.sqrt_price <= self.init_sqrt_price || step_bps == 0 {
                    0
                } else {
                    let passed = (U256::from(self.sqrt_price - self.init_sqrt_price) * U256::from(10_000u32) / U256::from(self.init_sqrt_price)) / U256::from(step_bps);
                    if passed > U256::from(n_period) { n_period } else { passed.as_u64() }
                };
                if mode == 3 {
                    cliff.checked_sub(reduction.checked_mul(period)?)
                } else {
                    fee_in_period(cliff, reduction, period)
                }
            }
            _ => None,
        }
    }

    fn variable_fee(&self) -> Option<u128> {
        if !self.dyn_initialized {
            return Some(0);
        }
        let v = self.volatility_accumulator.checked_mul(self.bin_step as u128)?;
        let sq = v.checked_mul(v)?;
        let f = sq.checked_mul(self.variable_fee_control as u128)?;
        Some(f.div_ceil(100_000_000_000))
    }

    pub fn fee_numerator(&self, current_point: u64) -> Option<u64> {
        let max = if self.fee_version == 0 { 500_000_000u128 } else { 990_000_000u128 };
        let total = (self.base_fee_numerator(current_point)? as u128).checked_add(self.variable_fee()?)?;
        Some(total.min(max) as u64)
    }

    /// Exact input inside the pool (input already net of transfer fee). Returns gross output.
    pub fn swap_exact_in(&self, amount_in: u64, a_to_b: bool, current_point: u64) -> Option<u64> {
        if self.pool_status != 0 || current_point < self.activation_point {
            return None;
        }
        let num = self.fee_numerator(current_point)? as u128;
        let fee_of = |x: u64| -> Option<u64> { u64::try_from((x as u128 * num).div_ceil(FEE_DENOMINATOR)).ok() };
        // fees on input: OnlyB (1) and Compounding (2) when B is sold; otherwise on output
        let fees_on_input = matches!(self.collect_fee_mode, 1 | 2) && !a_to_b;
        let x = if fees_on_input { amount_in.checked_sub(fee_of(amount_in)?)? } else { amount_in };
        let out = if self.collect_fee_mode == 2 {
            let (rin, rout) = if a_to_b { (self.token_a_amount, self.token_b_amount) } else { (self.token_b_amount, self.token_a_amount) };
            u64::try_from(rout as u128 * x as u128 / (rin as u128 + x as u128)).ok()?
        } else {
            if self.liquidity == 0 || self.sqrt_price == 0 {
                return None;
            }
            let l = U256::from(self.liquidity);
            let sp = U256::from(self.sqrt_price);
            if a_to_b {
                let product = U256::from(x).checked_mul(sp)?;
                let next = mul_div(l, sp, l + product, true)?;
                if next < U256::from(self.sqrt_min_price) {
                    return None;
                }
                let d: U256 = (l * (sp - next)) >> 128u32;
                u64::try_from(d).ok()?
            } else {
                let next: U256 = sp + (U256::from(x) << 128u32) / l;
                if next > U256::from(self.sqrt_max_price) {
                    return None;
                }
                let d = mul_div(l, next - sp, sp.checked_mul(next)?, false)?;
                u64::try_from(d).ok()?
            }
        };
        let out = if fees_on_input { out } else { out.checked_sub(fee_of(out)?)? };
        (out > 0).then_some(out)
    }
}

impl Venue for Damm {
    fn label(&self) -> &'static str {
        "Meteora DAMM v2"
    }
    fn address(&self) -> Pubkey {
        self.addr
    }
    fn mints(&self) -> [Pubkey; 2] {
        [self.mint_a, self.mint_b]
    }
    fn deps(&self) -> Vec<Pubkey> {
        vec![self.addr]
    }
    fn apply(&mut self, accs: &AccountMap) -> Result<bool> {
        let a = accs.get(&self.addr).ok_or_else(|| anyhow!("pool missing"))?;
        self.decode(&a.data);
        self.loaded = true;
        Ok(false)
    }
    fn quote(&self, input: &Pubkey, amount_in: u64, ctx: &Ctx) -> Option<u64> {
        if !self.loaded {
            return None;
        }
        let a_to_b = if *input == self.mint_a {
            true
        } else if *input == self.mint_b {
            false
        } else {
            return None;
        };
        let (min, mout) = if a_to_b { (self.mint_a, self.mint_b) } else { (self.mint_b, self.mint_a) };
        if ctx.mint(&min).and_then(|m| m.transfer_hook).is_some() || ctx.mint(&mout).and_then(|m| m.transfer_hook).is_some() {
            return None;
        }
        let point = if self.activation_type == 0 { ctx.slot } else { ctx.ts as u64 };
        let net_in = amount_in.checked_sub(ctx.fee_in(&min, amount_in))?;
        let gross = self.swap_exact_in(net_in, a_to_b, point)?;
        let net = gross.checked_sub(ctx.fee_in(&mout, gross))?;
        (net > 0).then_some(net)
    }
    fn swap_ixs(&self, _input: &Pubkey, amount_in: u64, min_out: u64, user: &Pubkey, src: &Pubkey, dst: &Pubkey, ctx: &Ctx) -> Result<Vec<Instruction>> {
        let mut data = anchor_disc("swap").to_vec();
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_out.to_le_bytes());
        Ok(vec![Instruction {
            program_id: PROGRAM,
            accounts: vec![
                AccountMeta::r(POOL_AUTHORITY),
                AccountMeta::w(self.addr),
                AccountMeta::w(*src),
                AccountMeta::w(*dst),
                AccountMeta::w(self.vault_a),
                AccountMeta::w(self.vault_b),
                AccountMeta::r(self.mint_a),
                AccountMeta::r(self.mint_b),
                AccountMeta::rs(*user),
                AccountMeta::r(ctx.token_program(&self.mint_a)),
                AccountMeta::r(ctx.token_program(&self.mint_b)),
                AccountMeta::r(PROGRAM), // no referral account
                AccountMeta::r(Pubkey::pda(&[b"__event_authority"], &PROGRAM)),
                AccountMeta::r(PROGRAM),
            ],
            data,
        }])
    }
    fn cu_estimate(&self) -> u32 {
        60_000
    }
    fn depth_hint(&self, input: &Pubkey) -> u128 {
        // virtual reserves of the active range: L / sqrt(P) for A, L * sqrt(P) for B (both / 2^64)
        if self.sqrt_price == 0 {
            return 0;
        }
        if *input == self.mint_a {
            ((U256::from(self.liquidity) * U256::from(self.sqrt_price)) >> 128u32).as_u128()
        } else {
            (U256::from(self.liquidity) / U256::from(self.sqrt_price)).as_u128()
        }
    }
    fn clone_box(&self) -> Box<dyn Venue> {
        Box::new(self.clone())
    }
    fn jup_swap(&self, _input: &Pubkey) -> Option<(Vec<u8>, bool)> {
        // MeteoraDammV2WithRemainingAccounts: the swap accounts, then JUP6
        Some((vec![108], true))
    }
}

pub async fn discover(rpc: &Rpc, a: &Pubkey, b: &Pubkey) -> Result<Vec<Box<dyn Venue>>> {
    let mut out: Vec<Box<dyn Venue>> = vec![];
    for (x, y) in [(a, b), (b, a)] {
        for (k, acc) in rpc.get_program_accounts(&PROGRAM, None, &[(168, *x), (200, *y)]).await? {
            if let Some(p) = Damm::from_data(k, &acc.data) {
                if p.pool_status == 0 && (p.liquidity > 0 || p.collect_fee_mode == 2) {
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
    fn exponential_fee_halves() {
        // reduction 5000 bps per period: 2 periods -> cliff / 4
        assert_eq!(fee_in_period(1_000_000, 5_000, 2), Some(250_000));
        assert_eq!(fee_in_period(1_000_000, 0, 7), Some(1_000_000));
    }

    #[test]
    fn concentrated_swap_both_ways() {
        let p = Damm {
            liquidity: 1u128 << 110, // effective liquidity 2^46 (DAMM v2 stores it scaled by 2^64)
            sqrt_price: 1u128 << 64,
            sqrt_min_price: 1,
            sqrt_max_price: u128::MAX,
            base_fee: {
                let mut b = [0u8; 32];
                b[0..8].copy_from_slice(&2_500_000u64.to_le_bytes()); // 0.25% flat
                b[8] = 2;
                b
            },
            fee_version: 1,
            loaded: true,
            ..Default::default()
        };
        let o1 = p.swap_exact_in(1_000_000, true, 0).unwrap();
        let o2 = p.swap_exact_in(1_000_000, false, 0).unwrap();
        // price 1 with deep liquidity: about 0.25% fee off the output
        assert!(o1 > 997_000 && o1 < 997_600, "{o1}");
        assert!(o2 > 997_000 && o2 < 997_600, "{o2}");
    }
}
