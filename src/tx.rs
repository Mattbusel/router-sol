//! Instructions, address lookup tables and v0 transaction compilation (wire format), without `solana-sdk`.

use crate::pubkey::{ids, Pubkey};
use anyhow::{bail, Result};
use std::collections::{BTreeMap, HashMap};

/// Largest serialized transaction the network accepts.
pub const PACKET_DATA_SIZE: usize = 1232;
/// Account locks one transaction may take.
pub const MAX_TX_ACCOUNTS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountMeta {
    pub pubkey: Pubkey,
    pub is_signer: bool,
    pub is_writable: bool,
}

impl AccountMeta {
    pub fn w(pubkey: Pubkey) -> Self {
        AccountMeta { pubkey, is_signer: false, is_writable: true }
    }
    pub fn r(pubkey: Pubkey) -> Self {
        AccountMeta { pubkey, is_signer: false, is_writable: false }
    }
    pub fn ws(pubkey: Pubkey) -> Self {
        AccountMeta { pubkey, is_signer: true, is_writable: true }
    }
    pub fn rs(pubkey: Pubkey) -> Self {
        AccountMeta { pubkey, is_signer: true, is_writable: false }
    }
}

#[derive(Clone, Debug)]
pub struct Instruction {
    pub program_id: Pubkey,
    pub accounts: Vec<AccountMeta>,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct LookupTable {
    pub key: Pubkey,
    pub addresses: Vec<Pubkey>,
}

impl LookupTable {
    /// Parse an address lookup table account (meta is 56 bytes, then 32-byte addresses).
    pub fn parse(key: Pubkey, data: &[u8]) -> Option<LookupTable> {
        if data.len() < 56 || u32::from_le_bytes(data[0..4].try_into().ok()?) != 1 {
            return None;
        }
        let deactivation = u64::from_le_bytes(data[4..12].try_into().ok()?);
        if deactivation != u64::MAX {
            return None;
        }
        let addresses = data[56..].chunks_exact(32).map(Pubkey::from_slice).collect();
        Some(LookupTable { key, addresses })
    }
}

pub fn set_compute_unit_limit(units: u32) -> Instruction {
    let mut data = vec![2u8];
    data.extend_from_slice(&units.to_le_bytes());
    Instruction { program_id: ids::COMPUTE_BUDGET, accounts: vec![], data }
}

pub fn set_compute_unit_price(micro_lamports: u64) -> Instruction {
    let mut data = vec![3u8];
    data.extend_from_slice(&micro_lamports.to_le_bytes());
    Instruction { program_id: ids::COMPUTE_BUDGET, accounts: vec![], data }
}

pub fn compact_u16(out: &mut Vec<u8>, mut v: usize) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        b |= 0x80;
        out.push(b);
    }
}

#[derive(Default, Clone, Copy)]
struct KeyFlags {
    signer: bool,
    writable: bool,
    invoked: bool,
    order: usize,
}

pub struct Compiled {
    pub message: Vec<u8>,
    pub num_signers: usize,
    pub static_keys: Vec<Pubkey>,
    pub num_accounts: usize,
    pub tables_used: Vec<Pubkey>,
}

/// Compile a v0 message. Keys that are not signers or invoked programs are moved into the given lookup
/// tables when a table holds them (tables are tried in the order given).
pub fn compile_v0(payer: &Pubkey, ixs: &[Instruction], tables: &[LookupTable], blockhash: &[u8; 32]) -> Result<Compiled> {
    let mut flags: HashMap<Pubkey, KeyFlags> = HashMap::new();
    let mut order = 0usize;
    let mut touch = |k: Pubkey, s: bool, w: bool, inv: bool, flags: &mut HashMap<Pubkey, KeyFlags>| {
        let e = flags.entry(k).or_insert_with(|| {
            order += 1;
            KeyFlags { order, ..Default::default() }
        });
        e.signer |= s;
        e.writable |= w;
        e.invoked |= inv;
    };
    touch(*payer, true, true, false, &mut flags);
    for ix in ixs {
        touch(ix.program_id, false, false, true, &mut flags);
        for a in &ix.accounts {
            touch(a.pubkey, a.is_signer, a.is_writable, false, &mut flags);
        }
    }
    // Index lookup table contents.
    let mut where_in: HashMap<Pubkey, (usize, u8)> = HashMap::new();
    for (ti, t) in tables.iter().enumerate() {
        for (i, a) in t.addresses.iter().enumerate().take(256) {
            where_in.entry(*a).or_insert((ti, i as u8));
        }
    }
    let mut keys: Vec<(Pubkey, KeyFlags)> = flags.into_iter().collect();
    keys.sort_by_key(|(_, f)| f.order);
    let mut ws = vec![];
    let mut rs = vec![];
    let mut wn = vec![];
    let mut rn = vec![];
    // per table: (writable idx, readonly idx, writable keys, readonly keys)
    let mut lookups: BTreeMap<usize, (Vec<u8>, Vec<u8>, Vec<Pubkey>, Vec<Pubkey>)> = BTreeMap::new();
    for (k, f) in &keys {
        if f.signer {
            if f.writable { ws.push(*k) } else { rs.push(*k) }
            continue;
        }
        if !f.invoked {
            if let Some((ti, idx)) = where_in.get(k) {
                let e = lookups.entry(*ti).or_default();
                if f.writable {
                    e.0.push(*idx);
                    e.2.push(*k);
                } else {
                    e.1.push(*idx);
                    e.3.push(*k);
                }
                continue;
            }
        }
        if f.writable { wn.push(*k) } else { rn.push(*k) }
    }
    // payer must be first
    ws.retain(|k| k != payer);
    ws.insert(0, *payer);
    let num_signers = ws.len() + rs.len();
    let mut static_keys = vec![];
    static_keys.extend(&ws);
    static_keys.extend(&rs);
    static_keys.extend(&wn);
    static_keys.extend(&rn);
    let mut index: HashMap<Pubkey, u8> = HashMap::new();
    for (i, k) in static_keys.iter().enumerate() {
        index.insert(*k, i as u8);
    }
    let mut next = static_keys.len();
    for (_, (_, _, wk, _)) in &lookups {
        for k in wk {
            index.insert(*k, next as u8);
            next += 1;
        }
    }
    for (_, (_, _, _, rk)) in &lookups {
        for k in rk {
            index.insert(*k, next as u8);
            next += 1;
        }
    }
    if next > 256 {
        bail!("too many accounts: {next}");
    }
    let mut m = vec![0x80u8];
    m.push(num_signers as u8);
    m.push(rs.len() as u8);
    m.push(rn.len() as u8);
    compact_u16(&mut m, static_keys.len());
    for k in &static_keys {
        m.extend_from_slice(&k.0);
    }
    m.extend_from_slice(blockhash);
    compact_u16(&mut m, ixs.len());
    for ix in ixs {
        m.push(index[&ix.program_id]);
        compact_u16(&mut m, ix.accounts.len());
        for a in &ix.accounts {
            m.push(index[&a.pubkey]);
        }
        compact_u16(&mut m, ix.data.len());
        m.extend_from_slice(&ix.data);
    }
    compact_u16(&mut m, lookups.len());
    let mut tables_used = vec![];
    for (ti, (wi, ri, _, _)) in &lookups {
        m.extend_from_slice(&tables[*ti].key.0);
        tables_used.push(tables[*ti].key);
        compact_u16(&mut m, wi.len());
        m.extend_from_slice(wi);
        compact_u16(&mut m, ri.len());
        m.extend_from_slice(ri);
    }
    Ok(Compiled { message: m, num_signers, static_keys, num_accounts: next, tables_used })
}

/// Wire transaction with zeroed signatures (for simulation with sigVerify=false, or for the wallet to sign).
pub fn unsigned_tx(c: &Compiled) -> Vec<u8> {
    let mut t = vec![];
    compact_u16(&mut t, c.num_signers);
    t.extend(std::iter::repeat(0u8).take(64 * c.num_signers));
    t.extend_from_slice(&c.message);
    t
}

/// Choose lookup tables greedily so that the most non-signer, non-program keys get compressed.
pub fn pick_tables(payer: &Pubkey, ixs: &[Instruction], candidates: &[LookupTable], max_tables: usize) -> Vec<LookupTable> {
    let mut need: std::collections::HashSet<Pubkey> = std::collections::HashSet::new();
    let mut invoked = std::collections::HashSet::new();
    for ix in ixs {
        invoked.insert(ix.program_id);
    }
    for ix in ixs {
        for a in &ix.accounts {
            if !a.is_signer && a.pubkey != *payer && !invoked.contains(&a.pubkey) {
                need.insert(a.pubkey);
            }
        }
    }
    let mut chosen = vec![];
    let sets: Vec<std::collections::HashSet<Pubkey>> =
        candidates.iter().map(|t| t.addresses.iter().take(256).cloned().collect()).collect();
    let mut used = vec![false; candidates.len()];
    while chosen.len() < max_tables && !need.is_empty() {
        let mut best = None;
        let mut best_gain = 1usize; // a table costs 34 bytes; it must save at least two keys
        for (i, s) in sets.iter().enumerate() {
            if used[i] {
                continue;
            }
            let gain = need.iter().filter(|k| s.contains(k)).count();
            if gain > best_gain {
                best_gain = gain;
                best = Some(i);
            }
        }
        let Some(i) = best else { break };
        used[i] = true;
        need.retain(|k| !sets[i].contains(k));
        chosen.push(candidates[i].clone());
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_u16_encoding() {
        let mut v = vec![];
        compact_u16(&mut v, 0x7f);
        assert_eq!(v, vec![0x7f]);
        v.clear();
        compact_u16(&mut v, 0x80);
        assert_eq!(v, vec![0x80, 0x01]);
        v.clear();
        compact_u16(&mut v, 0x3fff);
        assert_eq!(v, vec![0xff, 0x7f]);
    }

    #[test]
    fn compile_with_lookup() {
        let payer = Pubkey([1; 32]);
        let prog = Pubkey([2; 32]);
        let a = Pubkey([3; 32]);
        let b = Pubkey([4; 32]);
        let ix = Instruction { program_id: prog, accounts: vec![AccountMeta::w(a), AccountMeta::r(b), AccountMeta::ws(payer)], data: vec![9] };
        let t = LookupTable { key: Pubkey([5; 32]), addresses: vec![b, a] };
        let c = compile_v0(&payer, &[ix.clone()], &[t], &[0; 32]).unwrap();
        assert_eq!(c.static_keys, vec![payer, prog]);
        assert_eq!(c.num_accounts, 4);
        let c2 = compile_v0(&payer, &[ix], &[], &[0; 32]).unwrap();
        assert_eq!(c2.static_keys.len(), 4);
        assert_eq!(c2.static_keys[0], payer);
        assert_eq!(c2.static_keys[1], a); // writable non-signer before readonly
    }
}
