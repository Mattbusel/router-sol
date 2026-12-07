//! Raydium CPMM (raydium-io/raydium-cp-swap). Mirrors `swap_base_input`: Token-2022 transfer fee off the
//! input, reserves = vault - (protocol + fund + creator fees), trade fee ceil on input (plus the creator fee
//! on input or output by `creator_fee_on`), constant product floor, transfer fee off the output.

use super::{rd, Ctx, Venue};
use crate::pubkey::{anchor_disc, Pubkey};
use crate::rpc::{AccountMap, Rpc};
use crate::token::token_amount;
use crate::tx::{AccountMeta, Instruction};
use anyhow::{anyhow, Result};

pub const PROGRAM: Pubkey = crate::pk!("CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C");
pub const AUTHORITY: Pubkey = crate::pk!("GpMZbSM2GgvTKHJirzeGfMFoaZ8UR2X7F4v8vHTvxFbL");
pub const SIZE: usize = 637;
const FEE_DEN: u128 = 1_000_000;

#[derive(Clone, Debug, Default)]
pub struct RaydiumCpmm {
    pub addr: Pubkey,
    pub amm_config: Pubkey,
    pub vault0: Pubkey,
    pub vault1: Pubkey,
    pub mint0: Pubkey,
    pub mint1: Pubkey,
    pub prog0: Pubkey,
    pub prog1: Pubkey,
    pub observation: Pubkey,
    pub status: u8,
    pub fees0: u64,
    pub fees1: u64,
    pub open_time: u64,
    pub creator_fee_on: u8,
    pub enable_creator_fee: bool,
    pub trade_fee_rate: u64,
    pub creator_fee_rate: u64,
    pub amount0: u64,
    pub amount1: u64,
    pub loaded: bool,
}

impl RaydiumCpmm {
    pub fn from_data(addr: Pubkey, d: &[u8]) -> Option<Self> {
        if d.len() != SIZE {
            return None;
        }
        let mut p = RaydiumCpmm { addr, ..Default::default() };
        p.decode(d);
        Some(p)
    }

    fn decode(&mut self, d: &[u8]) {
        self.amm_config = rd::pk(d, 8);
        self.vault0 = rd::pk(d, 72);
        self.vault1 = rd::pk(d, 104);
        self.mint0 = rd::pk(d, 168);
        self.mint1 = rd::pk(d, 200);
        self.prog0 = rd::pk(d, 232);
        self.prog1 = rd::pk(d, 264);
        self.observation = rd::pk(d, 296);
        self.status = rd::u8_(d, 329);
        let protocol0 = rd::u64_(d, 341);
        let protocol1 = rd::u64_(d, 349);
        let fund0 = rd::u64_(d, 357);
        let fund1 = rd::u64_(d, 365);
        self.open_time = rd::u64_(d, 373);
        self.creator_fee_on = rd::u8_(d, 389);
        self.enable_creator_fee = rd::u8_(d, 390) != 0;
        let creator0 = rd::u64_(d, 397);
        let creator1 = rd::u64_(d, 405);
        self.fees0 = protocol0.saturating_add(fund0).saturating_add(creator0);
        self.fees1 = protocol1.saturating_add(fund1).saturating_add(creator1);
    }

    fn creator_on_input(&self, zero_for_one: bool) -> bool {
        match self.creator_fee_on {
            0 => true,
            1 => zero_for_one,
            2 => !zero_for_one,
            _ => false,
        }
    }

    /// Pool-side swap with the input already net of transfer fee. Returns gross output before output transfer fee.
    pub fn swap_base_input(&self, actual_in: u64, zero_for_one: bool) -> Option<u64> {
        let r0 = self.amount0.checked_sub(self.fees0)? as u128;
        let r1 = self.amount1.checked_sub(self.fees1)? as u128;
        let (rin, rout) = if zero_for_one { (r0, r1) } else { (r1, r0) };
        let input = actual_in as u128;
        let creator_rate = if self.enable_creator_fee { self.creator_fee_rate } else { 0 };
        let on_input = self.creator_on_input(zero_for_one);
        let less_fees = if on_input {
            let total_fee = (input * (self.trade_fee_rate + creator_rate) as u128).div_ceil(FEE_DEN);
            input.checked_sub(total_fee)?
        } else {
            let trade_fee = (input * self.trade_fee_rate as u128).div_ceil(FEE_DEN);
            input.checked_sub(trade_fee)?
        };
        let swapped = less_fees.checked_mul(rout)? / rin.checked_add(less_fees)?;
        let out = if on_input {
            swapped
        } else {
            let creator_fee = (swapped * creator_rate as u128).div_ceil(FEE_DEN);
            swapped.checked_sub(creator_fee)?
        };
        if out == 0 || swapped >= rout {
            return None;
        }
        u64::try_from(out).ok()
    }
}

impl Venue for RaydiumCpmm {
    fn label(&self) -> &'static str {
        "Raydium CPMM"
    }
    fn address(&self) -> Pubkey {
        self.addr
    }
    fn mints(&self) -> [Pubkey; 2] {
        [self.mint0, self.mint1]
    }
    fn deps(&self) -> Vec<Pubkey> {
        vec![self.addr, self.amm_config, self.vault0, self.vault1]
    }
    fn apply(&mut self, accs: &AccountMap) -> Result<bool> {
        let a = accs.get(&self.addr).ok_or_else(|| anyhow!("pool missing"))?;
        self.decode(&a.data);
        let c = accs.get(&self.amm_config).ok_or_else(|| anyhow!("config missing"))?;
        anyhow::ensure!(c.data.len() >= 124, "config size");
        self.trade_fee_rate = rd::u64_(&c.data, 12);
        self.creator_fee_rate = rd::u64_(&c.data, 108);
        self.amount0 = accs.get(&self.vault0).and_then(|a| token_amount(&a.data)).ok_or_else(|| anyhow!("vault0"))?;
        self.amount1 = accs.get(&self.vault1).and_then(|a| token_amount(&a.data)).ok_or_else(|| anyhow!("vault1"))?;
        self.loaded = true;
        Ok(false)
    }
    fn quote(&self, input: &Pubkey, amount_in: u64, ctx: &Ctx) -> Option<u64> {
        if !self.loaded || self.status & 0b100 != 0 || (ctx.ts as u64) < self.open_time {
            return None;
        }
        let zero_for_one = if *input == self.mint0 {
            true
        } else if *input == self.mint1 {
            false
        } else {
            return None;
        };
        let (min, mout) = if zero_for_one { (self.mint0, self.mint1) } else { (self.mint1, self.mint0) };
        if ctx.mint(&min).and_then(|m| m.transfer_hook).is_some() || ctx.mint(&mout).and_then(|m| m.transfer_hook).is_some() {
            return None;
        }
        let actual_in = amount_in.checked_sub(ctx.fee_in(&min, amount_in))?;
        if actual_in == 0 {
            return None;
        }
        let gross = self.swap_base_input(actual_in, zero_for_one)?;
        let net = gross.checked_sub(ctx.fee_in(&mout, gross))?;
        (net > 0).then_some(net)
    }
    fn swap_ixs(&self, input: &Pubkey, amount_in: u64, min_out: u64, user: &Pubkey, src: &Pubkey, dst: &Pubkey, _ctx: &Ctx) -> Result<Vec<Instruction>> {
        let zero_for_one = *input == self.mint0;
        let (vin, vout, pin, pout, min, mout) = if zero_for_one {
            (self.vault0, self.vault1, self.prog0, self.prog1, self.mint0, self.mint1)
        } else {
            (self.vault1, self.vault0, self.prog1, self.prog0, self.mint1, self.mint0)
        };
        let mut data = anchor_disc("swap_base_input").to_vec();
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_out.to_le_bytes());
        Ok(vec![Instruction {
            program_id: PROGRAM,
            accounts: vec![
                AccountMeta::rs(*user),
                AccountMeta::r(AUTHORITY),
                AccountMeta::r(self.amm_config),
                AccountMeta::w(self.addr),
                AccountMeta::w(*src),
                AccountMeta::w(*dst),
                AccountMeta::w(vin),
                AccountMeta::w(vout),
                AccountMeta::r(pin),
                AccountMeta::r(pout),
                AccountMeta::r(min),
                AccountMeta::r(mout),
                AccountMeta::w(self.observation),
            ],
            data,
        }])
    }
    fn cu_estimate(&self) -> u32 {
        45_000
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
        // RaydiumCP: the swap_base_input accounts
        Some((vec![46], false))
    }
}

pub async fn discover(rpc: &Rpc, a: &Pubkey, b: &Pubkey) -> Result<Vec<Box<dyn Venue>>> {
    let mut out: Vec<Box<dyn Venue>> = vec![];
    // the program stores the pair with the smaller mint first
    let (x, y) = if a < b { (a, b) } else { (b, a) };
    {
        for (k, acc) in rpc.get_program_accounts(&PROGRAM, Some(SIZE), &[(168, *x), (200, *y)]).await? {
            if let Some(p) = RaydiumCpmm::from_data(k, &acc.data) {
                out.push(Box::new(p));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpmm_fee_and_curve() {
        let p = RaydiumCpmm { amount0: 1_000_000, amount1: 4_000_000, trade_fee_rate: 2_500, loaded: true, ..Default::default() };
        // fee = ceil(10_000 * 2500 / 1e6) = 25; in = 9_975; out = 9_975 * 4e6 / (1e6 + 9_975)
        let want = (9_975u128 * 4_000_000 / (1_000_000 + 9_975)) as u64;
        assert_eq!(p.swap_base_input(10_000, true), Some(want));
    }
}
