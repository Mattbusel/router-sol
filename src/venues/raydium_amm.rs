//! Raydium AMM v4 (constant product). Quotes follow `process_swap_base_in_v2` in raydium-io/raydium-amm:
//! reserves are vault balances minus `need_take_pnl`, fee = ceil(in * swap_fee_num / swap_fee_den),
//! out = floor(reserve_out * in_after_fee / (reserve_in + in_after_fee)). Swaps use instruction 16
//! (SwapBaseInV2), which needs no OpenBook accounts.

use super::{rd, Ctx, Venue};
use crate::pubkey::{ids, Pubkey};
use crate::rpc::{AccountMap, Rpc};
use crate::token::token_amount;
use crate::tx::{AccountMeta, Instruction};
use anyhow::{anyhow, Result};

pub const PROGRAM: Pubkey = crate::pk!("675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8");
pub const AUTHORITY: Pubkey = crate::pk!("5Q544fKrFoe6tsEbD7S8EmxGTJYAKtTVhAW5Q5pge4j1");
pub const SIZE: usize = 752;

#[derive(Clone, Debug, Default)]
pub struct RaydiumAmm {
    pub addr: Pubkey,
    pub coin_mint: Pubkey,
    pub pc_mint: Pubkey,
    pub coin_vault: Pubkey,
    pub pc_vault: Pubkey,
    pub status: u64,
    pub open_time: u64,
    pub fee_num: u64,
    pub fee_den: u64,
    pub pnl_coin: u64,
    pub pnl_pc: u64,
    pub coin_amount: u64,
    pub pc_amount: u64,
    pub loaded: bool,
}

impl RaydiumAmm {
    pub fn from_data(addr: Pubkey, d: &[u8]) -> Option<Self> {
        if d.len() != SIZE {
            return None;
        }
        let mut p = RaydiumAmm { addr, ..Default::default() };
        p.decode(d);
        Some(p)
    }

    fn decode(&mut self, d: &[u8]) {
        self.status = rd::u64_(d, 0);
        self.fee_num = rd::u64_(d, 176);
        self.fee_den = rd::u64_(d, 184);
        self.pnl_coin = rd::u64_(d, 192);
        self.pnl_pc = rd::u64_(d, 200);
        self.open_time = rd::u64_(d, 224);
        self.coin_vault = rd::pk(d, 336);
        self.pc_vault = rd::pk(d, 368);
        self.coin_mint = rd::pk(d, 400);
        self.pc_mint = rd::pk(d, 432);
    }

    fn swap_enabled(&self, ts: i64) -> bool {
        match self.status {
            1 | 6 => true,
            7 => ts as u64 >= self.open_time,
            _ => false,
        }
    }

    /// Exact output for a coin->pc (`coin_in`) or pc->coin swap.
    pub fn amount_out(&self, amount_in: u64, coin_in: bool) -> Option<u64> {
        if amount_in == 0 || self.fee_den == 0 {
            return None;
        }
        let tc = self.coin_amount.checked_sub(self.pnl_coin)? as u128;
        let tp = self.pc_amount.checked_sub(self.pnl_pc)? as u128;
        let fee = (amount_in as u128 * self.fee_num as u128).div_ceil(self.fee_den as u128);
        let x = amount_in as u128 - fee;
        let (rin, rout) = if coin_in { (tc, tp) } else { (tp, tc) };
        let out = rout.checked_mul(x)? / rin.checked_add(x)?;
        if out == 0 || out >= rout {
            return None;
        }
        u64::try_from(out).ok()
    }
}

impl Venue for RaydiumAmm {
    fn label(&self) -> &'static str {
        "Raydium AMM v4"
    }
    fn address(&self) -> Pubkey {
        self.addr
    }
    fn mints(&self) -> [Pubkey; 2] {
        [self.coin_mint, self.pc_mint]
    }
    fn deps(&self) -> Vec<Pubkey> {
        vec![self.addr, self.coin_vault, self.pc_vault]
    }
    fn apply(&mut self, accs: &AccountMap) -> Result<bool> {
        let a = accs.get(&self.addr).ok_or_else(|| anyhow!("pool missing"))?;
        self.decode(&a.data);
        self.coin_amount = accs.get(&self.coin_vault).and_then(|a| token_amount(&a.data)).ok_or_else(|| anyhow!("coin vault"))?;
        self.pc_amount = accs.get(&self.pc_vault).and_then(|a| token_amount(&a.data)).ok_or_else(|| anyhow!("pc vault"))?;
        self.loaded = true;
        Ok(false)
    }
    fn quote(&self, input: &Pubkey, amount_in: u64, ctx: &Ctx) -> Option<u64> {
        if !self.loaded || !self.swap_enabled(ctx.ts) {
            return None;
        }
        let coin_in = if *input == self.coin_mint {
            true
        } else if *input == self.pc_mint {
            false
        } else {
            return None;
        };
        self.amount_out(amount_in, coin_in)
    }
    fn swap_ixs(&self, _input: &Pubkey, amount_in: u64, min_out: u64, user: &Pubkey, src: &Pubkey, dst: &Pubkey, _ctx: &Ctx) -> Result<Vec<Instruction>> {
        let mut data = vec![16u8];
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_out.to_le_bytes());
        Ok(vec![Instruction {
            program_id: PROGRAM,
            accounts: vec![
                AccountMeta::r(ids::TOKEN),
                AccountMeta::w(self.addr),
                AccountMeta::r(AUTHORITY),
                AccountMeta::w(self.coin_vault),
                AccountMeta::w(self.pc_vault),
                AccountMeta::w(*src),
                AccountMeta::w(*dst),
                AccountMeta::rs(*user),
            ],
            data,
        }])
    }
    fn cu_estimate(&self) -> u32 {
        35_000
    }
    fn depth_hint(&self, input: &Pubkey) -> u128 {
        if *input == self.coin_mint {
            self.pc_amount as u128
        } else {
            self.coin_amount as u128
        }
    }
    fn clone_box(&self) -> Box<dyn Venue> {
        Box::new(self.clone())
    }
    fn jup_swap(&self, _input: &Pubkey) -> Option<(Vec<u8>, bool)> {
        // RaydiumV2: the SwapBaseInV2 accounts
        Some((vec![105], false))
    }
}

pub async fn discover(rpc: &Rpc, a: &Pubkey, b: &Pubkey) -> Result<Vec<Box<dyn Venue>>> {
    let mut out: Vec<Box<dyn Venue>> = vec![];
    for (x, y) in [(a, b), (b, a)] {
        for (k, acc) in rpc.get_program_accounts(&PROGRAM, Some(SIZE), &[(400, *x), (432, *y)]).await? {
            if let Some(p) = RaydiumAmm::from_data(k, &acc.data) {
                if matches!(p.status, 1 | 6 | 7) {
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
    fn constant_product_matches_program_formula() {
        let p = RaydiumAmm { fee_num: 25, fee_den: 10_000, coin_amount: 1_000_000_000, pc_amount: 2_000_000_000, loaded: true, status: 6, ..Default::default() };
        // fee = ceil(1_000_000 * 25 / 10_000) = 2_500; x = 997_500; out = 2e9 * 997_500 / (1e9 + 997_500)
        let want = (2_000_000_000u128 * 997_500 / (1_000_000_000 + 997_500)) as u64;
        assert_eq!(p.amount_out(1_000_000, true), Some(want));
    }
}
