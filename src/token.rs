//! SPL Token / Token-2022 account parsing, transfer fees and the setup instructions a swap needs.

use crate::pubkey::{ata, ids, Pubkey};
use crate::tx::{AccountMeta, Instruction};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferFee {
    pub epoch: u64,
    pub max_fee: u64,
    pub bps: u16,
}

#[derive(Clone, Debug, Default)]
pub struct MintInfo {
    pub program: Pubkey,
    pub decimals: u8,
    pub supply: u64,
    pub older_fee: Option<TransferFee>,
    pub newer_fee: Option<TransferFee>,
    /// Token-2022 transfer hook program (swaps through hooked mints need extra accounts; we skip them).
    pub transfer_hook: Option<Pubkey>,
}

impl MintInfo {
    pub fn parse(owner: &Pubkey, data: &[u8]) -> Option<MintInfo> {
        if data.len() < 82 {
            return None;
        }
        let supply = u64::from_le_bytes(data[36..44].try_into().ok()?);
        let decimals = data[44];
        let mut m = MintInfo { program: *owner, decimals, supply, ..Default::default() };
        if *owner == ids::TOKEN_2022 && data.len() > 166 {
            let mut p = 166;
            while p + 4 <= data.len() {
                let ty = u16::from_le_bytes([data[p], data[p + 1]]);
                let len = u16::from_le_bytes([data[p + 2], data[p + 3]]) as usize;
                let body = data.get(p + 4..p + 4 + len)?;
                match ty {
                    1 if len >= 108 => {
                        // TransferFeeConfig: authority(32) withdraw_authority(32) withheld(8) older(18) newer(18)
                        let fee = |o: usize| TransferFee {
                            epoch: u64::from_le_bytes(body[o..o + 8].try_into().unwrap()),
                            max_fee: u64::from_le_bytes(body[o + 8..o + 16].try_into().unwrap()),
                            bps: u16::from_le_bytes(body[o + 16..o + 18].try_into().unwrap()),
                        };
                        m.older_fee = Some(fee(72));
                        m.newer_fee = Some(fee(90));
                    }
                    14 if len >= 64 => {
                        let prog = Pubkey::from_slice(&body[32..64]);
                        if !prog.is_default() {
                            m.transfer_hook = Some(prog);
                        }
                    }
                    0 => break,
                    _ => {}
                }
                p += 4 + len;
            }
        }
        Some(m)
    }

    pub fn fee_at(&self, epoch: u64) -> Option<TransferFee> {
        match (self.older_fee, self.newer_fee) {
            (_, Some(n)) if epoch >= n.epoch => Some(n),
            (Some(o), _) => Some(o),
            _ => None,
        }
    }

    /// Fee withheld when `amount` is transferred (Token-2022 rounding: ceil, capped).
    pub fn transfer_fee(&self, amount: u64, epoch: u64) -> u64 {
        let Some(f) = self.fee_at(epoch) else { return 0 };
        if f.bps == 0 || amount == 0 {
            return 0;
        }
        let raw = (amount as u128 * f.bps as u128).div_ceil(10_000) as u64;
        raw.min(f.max_fee)
    }

    pub fn net_of_fee(&self, amount: u64, epoch: u64) -> u64 {
        amount.saturating_sub(self.transfer_fee(amount, epoch))
    }
}

pub struct TokenAccount {
    pub mint: Pubkey,
    pub owner: Pubkey,
    pub amount: u64,
}

pub fn parse_token_account(data: &[u8]) -> Option<TokenAccount> {
    if data.len() < 72 {
        return None;
    }
    Some(TokenAccount {
        mint: Pubkey::from_slice(&data[0..32]),
        owner: Pubkey::from_slice(&data[32..64]),
        amount: u64::from_le_bytes(data[64..72].try_into().ok()?),
    })
}

pub fn token_amount(data: &[u8]) -> Option<u64> {
    parse_token_account(data).map(|t| t.amount)
}

pub fn create_ata_idempotent(payer: &Pubkey, owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Instruction {
    Instruction {
        program_id: ids::ATA,
        accounts: vec![
            AccountMeta::ws(*payer),
            AccountMeta::w(ata(owner, mint, token_program)),
            AccountMeta::r(*owner),
            AccountMeta::r(*mint),
            AccountMeta::r(ids::SYSTEM),
            AccountMeta::r(*token_program),
        ],
        data: vec![1],
    }
}

pub fn system_transfer(from: &Pubkey, to: &Pubkey, lamports: u64) -> Instruction {
    let mut data = 2u32.to_le_bytes().to_vec();
    data.extend_from_slice(&lamports.to_le_bytes());
    Instruction { program_id: ids::SYSTEM, accounts: vec![AccountMeta::ws(*from), AccountMeta::w(*to)], data }
}

pub fn sync_native(account: &Pubkey) -> Instruction {
    Instruction { program_id: ids::TOKEN, accounts: vec![AccountMeta::w(*account)], data: vec![17] }
}

pub fn close_account(account: &Pubkey, dest: &Pubkey, owner: &Pubkey) -> Instruction {
    Instruction {
        program_id: ids::TOKEN,
        accounts: vec![AccountMeta::w(*account), AccountMeta::w(*dest), AccountMeta::rs(*owner)],
        data: vec![9],
    }
}

/// SPL token `TransferChecked` (works for both token programs; Token-2022 transfer fees apply).
pub fn transfer_checked(program: &Pubkey, src: &Pubkey, mint: &Pubkey, dst: &Pubkey, owner: &Pubkey, amount: u64, decimals: u8) -> Instruction {
    let mut data = vec![12u8];
    data.extend_from_slice(&amount.to_le_bytes());
    data.push(decimals);
    Instruction {
        program_id: *program,
        accounts: vec![AccountMeta::w(*src), AccountMeta::r(*mint), AccountMeta::w(*dst), AccountMeta::rs(*owner)],
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_fee_rounding() {
        let m = MintInfo {
            newer_fee: Some(TransferFee { epoch: 0, max_fee: 1_000, bps: 100 }),
            older_fee: Some(TransferFee { epoch: 0, max_fee: 1_000, bps: 100 }),
            ..Default::default()
        };
        assert_eq!(m.transfer_fee(101, 5), 2); // ceil(1.01)
        assert_eq!(m.transfer_fee(1_000_000, 5), 1_000); // capped
        assert_eq!(m.net_of_fee(100, 5), 99);
    }
}
