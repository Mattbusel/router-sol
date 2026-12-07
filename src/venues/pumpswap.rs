//! PumpSwap AMM (pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA). Math follows @pump-fun/pump-swap-sdk 2.2:
//! quotes price against effective quote reserves (vault + signed `virtual_quote_reserves`), fees by
//! market-cap tier from the fee program's FeeConfig (canonical pump pools) or flat fees otherwise.
//! Sells use `sell` (exact base in); buys use `buy_exact_quote_in` (exact quote in).

use super::{rd, Ctx, Venue};
use crate::pubkey::{anchor_disc, ata, ids, Pubkey};
use crate::rpc::{AccountMap, Rpc};
use crate::token::token_amount;
use crate::tx::{AccountMeta, Instruction};
use anyhow::{anyhow, Result};

pub const PROGRAM: Pubkey = crate::pk!("pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA");
pub const PUMP: Pubkey = crate::pk!("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P");
pub const FEE_PROGRAM: Pubkey = crate::pk!("pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ");
const MAYHEM_SUPPLY: u128 = 1_000_000_000_000_000;

#[derive(Clone, Copy, Debug, Default)]
pub struct Fees {
    pub lp: u64,
    pub protocol: u64,
    pub creator: u64,
}

#[derive(Clone, Debug, Default)]
pub struct FeeConfig {
    pub flat: Fees,
    pub tiers: Vec<(u128, Fees)>,
    pub stable_tiers: Vec<(u128, Fees)>,
    pub exotic: Fees,
}

#[derive(Clone, Debug, Default)]
pub struct Global {
    pub lp_bps: u64,
    pub protocol_bps: u64,
    pub creator_bps: u64,
    pub disable_flags: u8,
    pub protocol_recipient: Pubkey,
    pub reserved_recipient: Pubkey,
    pub buyback_recipient: Pubkey,
    pub creator_fee_configurable: bool,
}

#[derive(Clone, Debug, Default)]
pub struct PumpSwap {
    pub addr: Pubkey,
    pub creator: Pubkey,
    pub base_mint: Pubkey,
    pub quote_mint: Pubkey,
    pub base_vault: Pubkey,
    pub quote_vault: Pubkey,
    pub coin_creator: Pubkey,
    pub mayhem: bool,
    pub cashback: bool,
    pub virtual_quote: i128,
    pub creator_fee_bps: u64,
    pub base_amount: u64,
    pub quote_amount: u64,
    pub global: Global,
    pub fee_config: Option<FeeConfig>,
    pub loaded: bool,
}

pub fn global_config() -> Pubkey {
    Pubkey::pda(&[b"global_config"], &PROGRAM)
}
pub fn fee_config_pda() -> Pubkey {
    Pubkey::pda(&[b"fee_config", PROGRAM.as_ref()], &FEE_PROGRAM)
}

fn fee(amount: u128, bps: u64) -> u128 {
    (amount * bps as u128).div_ceil(10_000)
}

fn read_fees(d: &[u8], o: usize) -> Fees {
    Fees { lp: rd::u64_(d, o), protocol: rd::u64_(d, o + 8), creator: rd::u64_(d, o + 16) }
}

fn read_tiers(d: &[u8], o: &mut usize) -> Option<Vec<(u128, Fees)>> {
    let n = rd::u32_(d, *o) as usize;
    *o += 4;
    let mut v = vec![];
    for _ in 0..n {
        if *o + 40 > d.len() {
            return None;
        }
        v.push((rd::u128_(d, *o), read_fees(d, *o + 16)));
        *o += 40;
    }
    Some(v)
}

impl FeeConfig {
    pub fn parse(d: &[u8]) -> Option<FeeConfig> {
        if d.len() < 69 {
            return None;
        }
        let flat = read_fees(d, 41);
        let mut o = 65;
        let tiers = read_tiers(d, &mut o)?;
        let stable_tiers = if o + 4 <= d.len() { read_tiers(d, &mut o).unwrap_or_default() } else { vec![] };
        let exotic = if o + 24 <= d.len() { read_fees(d, o) } else { Fees::default() };
        Some(FeeConfig { flat, tiers, stable_tiers, exotic })
    }
}

fn tier(tiers: &[(u128, Fees)], mcap: u128) -> Option<Fees> {
    let first = tiers.first()?;
    if mcap < first.0 {
        return Some(first.1);
    }
    tiers.iter().rev().find(|t| mcap >= t.0).map(|t| t.1).or(Some(first.1))
}

impl Global {
    pub fn parse(d: &[u8]) -> Option<Global> {
        if d.len() < 321 {
            return None;
        }
        let mut g = Global {
            lp_bps: rd::u64_(d, 40),
            protocol_bps: rd::u64_(d, 48),
            disable_flags: d[56],
            protocol_recipient: rd::pk(d, 57),
            creator_bps: rd::u64_(d, 313),
            ..Default::default()
        };
        if d.len() >= 418 {
            g.reserved_recipient = rd::pk(d, 385);
        }
        if d.len() >= 675 {
            g.buyback_recipient = rd::pk(d, 643);
        }
        if d.len() >= 941 {
            g.creator_fee_configurable = d[940] != 0;
        }
        Some(g)
    }
}

impl PumpSwap {
    pub fn from_data(addr: Pubkey, d: &[u8]) -> Option<Self> {
        if d.len() < 211 {
            return None;
        }
        let mut p = PumpSwap { addr, ..Default::default() };
        p.decode(d);
        Some(p)
    }

    fn decode(&mut self, d: &[u8]) {
        self.creator = rd::pk(d, 11);
        self.base_mint = rd::pk(d, 43);
        self.quote_mint = rd::pk(d, 75);
        self.base_vault = rd::pk(d, 139);
        self.quote_vault = rd::pk(d, 171);
        if d.len() >= 243 {
            self.coin_creator = rd::pk(d, 211);
        }
        if d.len() >= 245 {
            self.mayhem = d[243] != 0;
            self.cashback = d[244] != 0;
        }
        if d.len() >= 261 {
            self.virtual_quote = rd::i128_(d, 245);
        }
        if d.len() >= 269 {
            self.creator_fee_bps = rd::u64_(d, 261);
        }
    }

    fn is_pump_pool(&self) -> bool {
        Pubkey::pda(&[b"pool-authority", self.base_mint.as_ref()], &PUMP) == self.creator
    }

    fn eff_quote(&self) -> u128 {
        (self.quote_amount as i128 + self.virtual_quote).max(0) as u128
    }

    fn fees(&self, supply: u64) -> Fees {
        let Some(fc) = &self.fee_config else {
            return Fees { lp: self.global.lp_bps, protocol: self.global.protocol_bps, creator: self.global.creator_bps };
        };
        let base = self.base_amount as u128;
        let circ = if self.mayhem { MAYHEM_SUPPLY } else { supply as u128 };
        let mcap = if base == 0 { 0 } else { self.eff_quote() * circ / base };
        let mut f = if !self.is_pump_pool() {
            fc.flat
        } else if self.quote_mint == ids::WSOL || self.quote_mint.is_default() {
            tier(&fc.tiers, mcap).unwrap_or(fc.flat)
        } else if self.quote_mint == ids::USDC {
            tier(if fc.stable_tiers.is_empty() { &fc.tiers } else { &fc.stable_tiers }, mcap).unwrap_or(fc.flat)
        } else if fc.exotic.lp == 0 && fc.exotic.protocol == 0 && fc.exotic.creator == 0 {
            fc.flat
        } else {
            fc.exotic
        };
        if self.global.creator_fee_configurable && self.creator_fee_bps > 0 {
            f.creator = self.creator_fee_bps;
        }
        if self.coin_creator.is_default() {
            f.creator = 0;
        }
        f
    }

    /// base -> quote (`sell`)
    pub fn sell_out(&self, base_in: u64, supply: u64) -> Option<u64> {
        let (b, q) = (self.base_amount as u128, self.eff_quote());
        if b == 0 || q == 0 {
            return None;
        }
        let raw = q * base_in as u128 / (b + base_in as u128);
        let f = self.fees(supply);
        let out = raw.checked_sub(fee(raw, f.lp) + fee(raw, f.protocol) + fee(raw, f.creator))?;
        u64::try_from(out).ok().filter(|o| *o > 0)
    }

    /// quote -> base (`buy_exact_quote_in`)
    pub fn buy_out(&self, quote_in: u64, supply: u64) -> Option<u64> {
        let (b, q) = (self.base_amount as u128, self.eff_quote());
        if b == 0 || q == 0 {
            return None;
        }
        let f = self.fees(supply);
        let spendable = quote_in as u128;
        let total_bps = (f.lp + f.protocol + f.creator) as u128;
        let mut eff = spendable * 10_000 / (10_000 + total_bps);
        let (lp, pr, cr) = (fee(eff, f.lp), fee(eff, f.protocol), fee(eff, f.creator));
        let total = eff + lp + pr + cr;
        if total > spendable {
            eff -= total - spendable;
        }
        if eff <= 1 {
            return None;
        }
        let x = eff - 1;
        let out = b * x / (q + x);
        u64::try_from(out).ok().filter(|o| *o > 0)
    }
}

impl Venue for PumpSwap {
    fn label(&self) -> &'static str {
        "PumpSwap"
    }
    fn address(&self) -> Pubkey {
        self.addr
    }
    fn mints(&self) -> [Pubkey; 2] {
        [self.base_mint, self.quote_mint]
    }
    fn deps(&self) -> Vec<Pubkey> {
        vec![self.addr, self.base_vault, self.quote_vault, global_config(), fee_config_pda()]
    }
    fn apply(&mut self, accs: &AccountMap) -> Result<bool> {
        let a = accs.get(&self.addr).ok_or_else(|| anyhow!("pool missing"))?;
        self.decode(&a.data);
        self.base_amount = accs.get(&self.base_vault).and_then(|a| token_amount(&a.data)).ok_or_else(|| anyhow!("base vault"))?;
        self.quote_amount = accs.get(&self.quote_vault).and_then(|a| token_amount(&a.data)).ok_or_else(|| anyhow!("quote vault"))?;
        self.global = accs.get(&global_config()).and_then(|a| Global::parse(&a.data)).ok_or_else(|| anyhow!("global config"))?;
        self.fee_config = accs.get(&fee_config_pda()).and_then(|a| FeeConfig::parse(&a.data));
        self.loaded = true;
        Ok(false)
    }
    fn quote(&self, input: &Pubkey, amount_in: u64, ctx: &Ctx) -> Option<u64> {
        if !self.loaded {
            return None;
        }
        let supply = ctx.mint(&self.base_mint)?.supply;
        if ctx.mint(&self.base_mint).and_then(|m| m.transfer_hook).is_some() || ctx.fee_in(&self.base_mint, 1_000_000_000) > 0 || ctx.fee_in(&self.quote_mint, 1_000_000_000) > 0 {
            return None;
        }
        if *input == self.base_mint {
            if self.global.disable_flags & 0b10000 != 0 {
                return None;
            }
            self.sell_out(amount_in, supply)
        } else if *input == self.quote_mint {
            if self.global.disable_flags & 0b1000 != 0 {
                return None;
            }
            self.buy_out(amount_in, supply)
        } else {
            None
        }
    }
    fn swap_ixs(&self, input: &Pubkey, amount_in: u64, min_out: u64, user: &Pubkey, src: &Pubkey, dst: &Pubkey, ctx: &Ctx) -> Result<Vec<Instruction>> {
        let sell = *input == self.base_mint;
        let bprog = ctx.token_program(&self.base_mint);
        let qprog = ctx.token_program(&self.quote_mint);
        let (user_base, user_quote) = if sell { (*src, *dst) } else { (*dst, *src) };
        let recipient = if self.mayhem && !self.global.reserved_recipient.is_default() { self.global.reserved_recipient } else { self.global.protocol_recipient };
        let creator_vault_auth = Pubkey::pda(&[b"creator_vault", self.coin_creator.as_ref()], &PROGRAM);
        let mut accounts = vec![
            AccountMeta::w(self.addr),
            AccountMeta::ws(*user),
            AccountMeta::r(global_config()),
            AccountMeta::r(self.base_mint),
            AccountMeta::r(self.quote_mint),
            AccountMeta::w(user_base),
            AccountMeta::w(user_quote),
            AccountMeta::w(self.base_vault),
            AccountMeta::w(self.quote_vault),
            AccountMeta::r(recipient),
            AccountMeta::w(ata(&recipient, &self.quote_mint, &qprog)),
            AccountMeta::r(bprog),
            AccountMeta::r(qprog),
            AccountMeta::r(ids::SYSTEM),
            AccountMeta::r(ids::ATA),
            AccountMeta::r(Pubkey::pda(&[b"__event_authority"], &PROGRAM)),
            AccountMeta::r(PROGRAM),
            AccountMeta::w(ata(&creator_vault_auth, &self.quote_mint, &qprog)),
            AccountMeta::r(creator_vault_auth),
        ];
        let mut data;
        if sell {
            data = anchor_disc("sell").to_vec();
            data.extend_from_slice(&amount_in.to_le_bytes());
            data.extend_from_slice(&min_out.to_le_bytes());
        } else {
            accounts.push(AccountMeta::r(Pubkey::pda(&[b"global_volume_accumulator"], &PROGRAM)));
            accounts.push(AccountMeta::w(Pubkey::pda(&[b"user_volume_accumulator", user.as_ref()], &PROGRAM)));
            data = anchor_disc("buy_exact_quote_in").to_vec();
            data.extend_from_slice(&amount_in.to_le_bytes());
            data.extend_from_slice(&min_out.to_le_bytes());
            data.push(0); // track_volume: false
        }
        accounts.push(AccountMeta::r(fee_config_pda()));
        accounts.push(AccountMeta::r(FEE_PROGRAM));
        let uva = Pubkey::pda(&[b"user_volume_accumulator", user.as_ref()], &PROGRAM);
        if self.cashback {
            accounts.push(AccountMeta::w(ata(&uva, &self.quote_mint, &qprog)));
            if sell {
                accounts.push(AccountMeta::w(uva));
            }
        }
        if !self.coin_creator.is_default() {
            accounts.push(AccountMeta::r(Pubkey::pda(&[b"pool-v2", self.base_mint.as_ref()], &PROGRAM)));
        }
        if !self.global.buyback_recipient.is_default() {
            accounts.push(AccountMeta::r(self.global.buyback_recipient));
            accounts.push(AccountMeta::w(ata(&self.global.buyback_recipient, &self.quote_mint, &qprog)));
        }
        Ok(vec![Instruction { program_id: PROGRAM, accounts, data }])
    }
    fn cu_estimate(&self) -> u32 {
        80_000
    }
    fn depth_hint(&self, input: &Pubkey) -> u128 {
        if *input == self.base_mint {
            self.eff_quote()
        } else {
            self.base_amount as u128
        }
    }
    fn clone_box(&self) -> Box<dyn Venue> {
        Box::new(self.clone())
    }
}

pub async fn discover(rpc: &Rpc, a: &Pubkey, b: &Pubkey) -> Result<Vec<Box<dyn Venue>>> {
    let mut out: Vec<Box<dyn Venue>> = vec![];
    for (x, y) in [(a, b), (b, a)] {
        for (k, acc) in rpc.get_program_accounts(&PROGRAM, None, &[(43, *x), (75, *y)]).await? {
            if acc.data.len() < 211 || acc.data[..8] != [241, 154, 109, 4, 17, 177, 109, 188] {
                continue;
            }
            if let Some(p) = PumpSwap::from_data(k, &acc.data) {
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
    fn sell_and_buy_flat_fees() {
        let p = PumpSwap {
            base_amount: 1_000_000_000,
            quote_amount: 50_000_000_000,
            global: Global { lp_bps: 20, protocol_bps: 5, creator_bps: 5, ..Default::default() },
            coin_creator: Pubkey([9; 32]),
            loaded: true,
            ..Default::default()
        };
        let raw = 50_000_000_000u128 * 1_000_000 / (1_000_000_000 + 1_000_000);
        let want = raw - fee(raw, 20) - fee(raw, 5) - fee(raw, 5);
        assert_eq!(p.sell_out(1_000_000, 0), Some(want as u64));
        assert!(p.buy_out(1_000_000_000, 0).unwrap() > 0);
    }
}
