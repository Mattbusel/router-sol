//! Venues whose pricing is not public (prop AMMs such as HumidiFi, BisonFi, Obsidian, ZeroFi, Tessera,
//! GoonFi, SolFi) reached through Jupiter's deployed, permissionless aggregator program
//! (JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4) as an executor: we write our own `route_v2` route plan
//! with one step per pool. Nothing is deployed and Jupiter takes no fee on `route_v2`.
//!
//! Pool templates (the `Swap` enum value and the account slice) are harvested from Jupiter `/build`
//! answers; the user's accounts in the slice are replaced by placeholders. These venues have no local
//! math: their output curve is sampled with `simulateTransaction` at a few sizes before routing, and the
//! final route is simulated like every other.

use super::{Ctx, Venue};
use crate::pubkey::{ata, ids, Pubkey};
use crate::rpc::{AccountMap, Rpc, B64};
use crate::tx::{AccountMeta, Instruction};
use anyhow::{anyhow, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::OnceLock;

pub const JUP: Pubkey = crate::pk!("JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4");
const ROUTE_V2: [u8; 8] = [187, 100, 250, 204, 49, 196, 175, 20];
const SHARED_ROUTE_V2: [u8; 8] = [209, 152, 83, 147, 124, 254, 216, 233];
pub const USER: Pubkey = Pubkey([0xEE; 32]);
pub const SRC: Pubkey = Pubkey([0xED; 32]);
pub const DST: Pubkey = Pubkey([0xEC; 32]);

static TYPES: OnceLock<Value> = OnceLock::new();
fn types() -> &'static Value {
    TYPES.get_or_init(|| serde_json::from_str(include_str!("jup_swap_types.json")).expect("swap types"))
}

/// Advance `o` past one borsh value of type `ty` (from Jupiter's IDL).
fn skip(ty: &Value, d: &[u8], o: &mut usize) -> Option<()> {
    if let Some(s) = ty.as_str() {
        let n = match s {
            "u8" | "i8" | "bool" => 1,
            "u16" | "i16" => 2,
            "u32" | "i32" => 4,
            "u64" | "i64" => 8,
            "u128" | "i128" => 16,
            "pubkey" => 32,
            "bytes" => {
                let n = u32::from_le_bytes(d.get(*o..*o + 4)?.try_into().ok()?) as usize;
                *o += 4;
                n
            }
            _ => return None,
        };
        *o += n;
        return (*o <= d.len()).then_some(());
    }
    if let Some(v) = ty.get("vec") {
        let n = u32::from_le_bytes(d.get(*o..*o + 4)?.try_into().ok()?) as usize;
        *o += 4;
        for _ in 0..n {
            skip(v, d, o)?;
        }
        return Some(());
    }
    if let Some(v) = ty.get("option") {
        let tag = *d.get(*o)?;
        *o += 1;
        return if tag == 0 { Some(()) } else { skip(v, d, o) };
    }
    if let Some(a) = ty.get("array") {
        for _ in 0..a[1].as_u64()? {
            skip(&a[0], d, o)?;
        }
        return Some(());
    }
    let name = ty.get("defined")?.as_str()?;
    let t = types().get(name)?;
    if let Some(fields) = t.get("struct").and_then(|f| f.as_array()) {
        for f in fields {
            skip(f, d, o)?;
        }
        return Some(());
    }
    let variants = t.get("enum")?.as_array()?;
    let idx = *d.get(*o)? as usize;
    *o += 1;
    for f in variants.get(idx)?.as_array()? {
        skip(f, d, o)?;
    }
    Some(())
}

fn nonce() -> u128 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let c = N.fetch_add(1, Ordering::Relaxed) as u128;
    let mut x = t ^ (c << 64) ^ 0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C834;
    // xorshift mix
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x
}

/// Variants with a per-swap id: replay protection, so each use gets a fresh one. (Scorch's u128 is not an
/// id: it carries the pool's parameters, and a random value fails with InvalidInstructionData, so it is
/// kept as harvested.)
fn with_fresh_ids(swap: &[u8]) -> Vec<u8> {
    let mut s = swap.to_vec();
    if let "HumidiFi" | "HumidiFiV2" = swap_name(swap).as_str() {
        if s.len() >= 9 {
            s[1..9].copy_from_slice(&(nonce() as u64).to_le_bytes());
        }
    }
    s
}

/// Variants carrying router-issued, time-limited authorization (HumidiFi router tokens) cannot be replayed.
pub fn reusable(swap: &[u8]) -> bool {
    !swap_name(swap).starts_with("HumidiFiRouter")
}

pub fn swap_name(swap: &[u8]) -> String {
    types()["Swap"]["names"].get(swap.first().copied().unwrap_or(255) as usize).and_then(|n| n.as_str()).unwrap_or("?").to_string()
}

#[derive(Clone, Debug)]
pub struct JupStep {
    pub label: String,
    pub pool: Pubkey,
    pub program: Pubkey,
    pub input: Pubkey,
    pub output: Pubkey,
    pub swap: Vec<u8>,
    pub slice: Vec<AccountMeta>,
    /// (amount_in, simulated amount_out), increasing
    pub samples: Vec<(u64, u64)>,
    /// compute units the step used in sampling (max)
    pub cu: u64,
    /// why sampling stopped early, if it did
    pub sample_error: Option<String>,
}

impl JupStep {
    pub fn key(&self) -> (Pubkey, Pubkey, Pubkey) {
        (self.pool, self.input, self.output)
    }

    /// The step as its own `route_v2` instruction.
    pub fn instruction(&self, amount_in: u64, min_out: u64, user: &Pubkey, src: &Pubkey, dst: &Pubkey, ctx: &Ctx) -> Instruction {
        let mut data = ROUTE_V2.to_vec();
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_out.max(1).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes()); // slippage_bps: quoted_out is already our minimum
        data.extend_from_slice(&0u16.to_le_bytes()); // platform_fee_bps
        data.extend_from_slice(&0u16.to_le_bytes()); // positive_slippage_bps
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&with_fresh_ids(&self.swap));
        data.extend_from_slice(&10_000u16.to_le_bytes());
        data.push(0);
        data.push(1);
        let mut accounts = vec![
            AccountMeta::rs(*user),
            AccountMeta::w(*src),
            AccountMeta::w(*dst),
            AccountMeta::r(self.input),
            AccountMeta::r(self.output),
            AccountMeta::r(ctx.token_program(&self.input)),
            AccountMeta::r(ctx.token_program(&self.output)),
            AccountMeta::r(JUP),
            AccountMeta::r(event_authority()),
            AccountMeta::r(JUP),
        ];
        for a in &self.slice {
            let k = if a.pubkey == USER {
                *user
            } else if a.pubkey == SRC {
                *src
            } else if a.pubkey == DST {
                *dst
            } else {
                a.pubkey
            };
            // signer flags inside the slice must not demand signatures from anyone but the user
            accounts.push(AccountMeta { pubkey: k, is_signer: a.is_signer && k == *user, is_writable: a.is_writable });
        }
        Instruction { program_id: JUP, accounts, data }
    }
}

pub fn event_authority() -> Pubkey {
    Pubkey::pda(&[b"__event_authority"], &JUP)
}

impl Venue for JupStep {
    fn label(&self) -> &'static str {
        // labels are few and long-lived; leak once per distinct label
        static LABELS: OnceLock<std::sync::Mutex<HashMap<String, &'static str>>> = OnceLock::new();
        let m = LABELS.get_or_init(Default::default);
        let mut g = m.lock().unwrap();
        if let Some(s) = g.get(&self.label) {
            return s;
        }
        let s: &'static str = Box::leak(format!("{} (via JUP6)", self.label).into_boxed_str());
        g.insert(self.label.clone(), s);
        s
    }
    fn address(&self) -> Pubkey {
        self.pool
    }
    fn mints(&self) -> [Pubkey; 2] {
        [self.input, self.output]
    }
    fn deps(&self) -> Vec<Pubkey> {
        vec![]
    }
    fn apply(&mut self, _accs: &AccountMap) -> Result<bool> {
        Ok(false)
    }
    /// Directional: only `input` -> `output` is known. Interpolates the simulated samples.
    fn quote(&self, input: &Pubkey, amount_in: u64, _ctx: &Ctx) -> Option<u64> {
        if *input != self.input || self.samples.is_empty() {
            return None;
        }
        let mut prev = (0u64, 0u64);
        for &(x, y) in &self.samples {
            if amount_in <= x {
                if amount_in == x {
                    return Some(y);
                }
                let f = (amount_in - prev.0) as f64 / (x - prev.0).max(1) as f64;
                return Some((prev.1 as f64 + f * (y as f64 - prev.1 as f64)) as u64);
            }
            prev = (x, y);
        }
        None
    }
    fn swap_ixs(&self, _input: &Pubkey, amount_in: u64, min_out: u64, user: &Pubkey, src: &Pubkey, dst: &Pubkey, ctx: &Ctx) -> Result<Vec<Instruction>> {
        Ok(vec![self.instruction(amount_in, min_out, user, src, dst, ctx)])
    }
    fn cu_estimate(&self) -> u32 {
        if self.cu > 0 {
            (self.cu as u32).saturating_sub(40_000).max(30_000) * 12 / 10 + 10_000
        } else {
            150_000
        }
    }
    fn depth_hint(&self, _input: &Pubkey) -> u128 {
        self.samples.last().map(|s| s.1 as u128).unwrap_or(0)
    }
    fn clone_box(&self) -> Box<dyn Venue> {
        Box::new(self.clone())
    }
    fn as_jup(&self) -> Option<&JupStep> {
        Some(self)
    }
    fn add_sample(&mut self, x: u64, y: u64) {
        if self.samples.iter().any(|s| s.0 == x) {
            return;
        }
        self.samples.push((x, y));
        self.samples.sort();
    }
}

/// One `route_v2` for a whole route made of executor steps: token index 0 is the input, 1 the output,
/// 2.. the intermediate tokens. Splits are bps of what each index holds, so the second hop spends exactly
/// what the first produced, and the minimum output is checked once for the whole route.
#[allow(clippy::too_many_arguments)]
pub fn route_instruction(
    legs: &[(&JupStep, u64, u8)],
    input: &Pubkey,
    output: &Pubkey,
    amount_in: u64,
    min_out: u64,
    user: &Pubkey,
    src: &Pubkey,
    dst: &Pubkey,
    ctx: &Ctx,
) -> Instruction {
    let mut index: Vec<Pubkey> = vec![*input, *output];
    for (st, _, _) in legs {
        for m in [st.input, st.output] {
            if !index.contains(&m) {
                index.push(m);
            }
        }
    }
    let idx = |m: &Pubkey| index.iter().position(|x| x == m).unwrap() as u8;
    let acct = |m: &Pubkey| -> Pubkey {
        if m == input {
            *src
        } else if m == output {
            *dst
        } else {
            ata(user, m, &ctx.token_program(m))
        }
    };
    // bps of each index's total planned input, remainder to the last step of that index
    let mut totals: HashMap<Pubkey, u64> = HashMap::new();
    for (st, a, _) in legs {
        *totals.entry(st.input).or_default() += *a;
    }
    let mut given: HashMap<Pubkey, u16> = HashMap::new();
    let mut remaining: HashMap<Pubkey, usize> = HashMap::new();
    for (st, _, _) in legs {
        *remaining.entry(st.input).or_default() += 1;
    }
    let mut data = ROUTE_V2.to_vec();
    data.extend_from_slice(&amount_in.to_le_bytes());
    data.extend_from_slice(&min_out.max(1).to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    data.extend_from_slice(&(legs.len() as u32).to_le_bytes());
    let mut ordered: Vec<&(&JupStep, u64, u8)> = legs.iter().collect();
    ordered.sort_by_key(|l| l.2);
    for (st, a, _) in ordered.iter().map(|l| **l) {
        let r = remaining.get_mut(&st.input).unwrap();
        *r -= 1;
        let g = given.entry(st.input).or_default();
        let bps = if *r == 0 { 10_000 - *g } else { ((a as u128 * 10_000) / totals[&st.input].max(1) as u128) as u16 };
        *g += bps;
        data.extend_from_slice(&with_fresh_ids(&st.swap));
        data.extend_from_slice(&bps.to_le_bytes());
        data.push(idx(&st.input));
        data.push(idx(&st.output));
    }
    let mut accounts = vec![
        AccountMeta::rs(*user),
        AccountMeta::w(*src),
        AccountMeta::w(*dst),
        AccountMeta::r(*input),
        AccountMeta::r(*output),
        AccountMeta::r(ctx.token_program(input)),
        AccountMeta::r(ctx.token_program(output)),
        AccountMeta::r(JUP),
        AccountMeta::r(event_authority()),
        AccountMeta::r(JUP),
    ];
    for (st, _, _) in ordered.iter().map(|l| **l) {
        let (s_acc, d_acc) = (acct(&st.input), acct(&st.output));
        for a in &st.slice {
            let k = if a.pubkey == USER {
                *user
            } else if a.pubkey == SRC {
                s_acc
            } else if a.pubkey == DST {
                d_acc
            } else {
                a.pubkey
            };
            accounts.push(AccountMeta { pubkey: k, is_signer: a.is_signer && k == *user, is_writable: a.is_writable });
        }
    }
    Instruction { program_id: JUP, accounts, data }
}

const COMMON: &[Pubkey] = &[ids::TOKEN, ids::TOKEN_2022, ids::SYSTEM, ids::ATA, ids::MEMO, ids::COMPUTE_BUDGET, JUP];

/// Extract one template per route step from a Jupiter `/build` answer made for `taker`.
pub async fn harvest(rpc: &Rpc, raw: &Value, taker: &Pubkey) -> Result<Vec<JupStep>> {
    let ix = &raw["swapInstruction"];
    let data = B64.decode_str(ix["data"].as_str().ok_or_else(|| anyhow!("no swap data"))?)?;
    let accs: Vec<AccountMeta> = ix["accounts"]
        .as_array()
        .ok_or_else(|| anyhow!("no accounts"))?
        .iter()
        .filter_map(|a| Some(AccountMeta { pubkey: a["pubkey"].as_str()?.parse().ok()?, is_signer: a["isSigner"].as_bool()?, is_writable: a["isWritable"].as_bool()? }))
        .collect();
    let (mut o, fixed) = if data.starts_with(&ROUTE_V2) {
        (8 + 8 + 8 + 2 + 2 + 2, 10)
    } else if data.starts_with(&SHARED_ROUTE_V2) {
        (8 + 1 + 8 + 8 + 2 + 2 + 2, 12)
    } else {
        return Err(anyhow!("not a route_v2 instruction"));
    };
    let program_authority = if fixed == 12 { Some(accs[0].pubkey) } else { None };
    let n = u32::from_le_bytes(data.get(o..o + 4).ok_or_else(|| anyhow!("short"))?.try_into()?) as usize;
    o += 4;
    let swap_ty = serde_json::json!({"defined": "Swap"});
    let mut swaps = vec![];
    for _ in 0..n {
        let start = o;
        skip(&swap_ty, &data, &mut o).ok_or_else(|| anyhow!("cannot parse swap variant {}", data.get(start).copied().unwrap_or(0)))?;
        swaps.push(data[start..o].to_vec());
        o += 4; // bps u16, input_index u8, output_index u8
    }
    let plan = raw["routePlan"].as_array().cloned().unwrap_or_default();
    if plan.len() != n {
        return Err(anyhow!("route plan has {} entries, instruction {n}", plan.len()));
    }
    let rem = &accs[fixed.min(accs.len())..];
    let keys: Vec<Pubkey> = rem.iter().map(|a| a.pubkey).collect();
    let infos = rpc.get_multiple_meta(&keys).await?;
    let is_prog: Vec<bool> = infos.iter().zip(&keys).map(|(a, k)| a.as_ref().map(|a| a.executable).unwrap_or(false) && !COMMON.contains(k)).collect();
    // slice boundaries: each slice starts with its venue program. For a step, that is the first executable
    // after the previous step's pool that is not the previous step's own program (slices can repeat their
    // program for CPI events, and some venues list a second program before their pool).
    let mut starts = vec![];
    let mut from = 0usize;
    let mut prev_prog: Option<Pubkey> = None;
    for p in &plan {
        let pool: Pubkey = p["swapInfo"]["ammKey"].as_str().unwrap_or_default().parse()?;
        let kpos = (from..keys.len()).find(|i| keys[*i] == pool).ok_or_else(|| anyhow!("pool {pool} not in accounts"))?;
        let s = (from..=kpos).find(|i| is_prog[*i] && Some(keys[*i]) != prev_prog).ok_or_else(|| anyhow!("no program before pool {pool}"))?;
        starts.push(s);
        prev_prog = Some(keys[s]);
        from = kpos + 1;
    }
    if starts.first() != Some(&0) {
        return Err(anyhow!("first slice does not start at the first remaining account"));
    }
    let mut out = vec![];
    for (i, p) in plan.iter().enumerate() {
        if !reusable(&swaps[i]) {
            continue;
        }
        let end = starts.get(i + 1).copied().unwrap_or(keys.len());
        let input: Pubkey = p["swapInfo"]["inputMint"].as_str().unwrap_or_default().parse()?;
        let output: Pubkey = p["swapInfo"]["outputMint"].as_str().unwrap_or_default().parse()?;
        let owners: Vec<Pubkey> = std::iter::once(*taker).chain(program_authority).collect();
        let src_set: Vec<Pubkey> = owners.iter().flat_map(|w| [ata(w, &input, &ids::TOKEN), ata(w, &input, &ids::TOKEN_2022)]).collect();
        let dst_set: Vec<Pubkey> = owners.iter().flat_map(|w| [ata(w, &output, &ids::TOKEN), ata(w, &output, &ids::TOKEN_2022)]).collect();
        let slice: Vec<AccountMeta> = rem[starts[i] + 1..end]
            .iter()
            .map(|a| {
                let k = if owners.contains(&a.pubkey) {
                    USER
                } else if src_set.contains(&a.pubkey) {
                    SRC
                } else if dst_set.contains(&a.pubkey) {
                    DST
                } else {
                    a.pubkey
                };
                AccountMeta { pubkey: k, ..a.clone() }
            })
            .collect();
        let mut full = vec![AccountMeta::r(keys[starts[i]])];
        full.extend(slice);
        out.push(JupStep {
            label: p["swapInfo"]["label"].as_str().unwrap_or("?").to_string(),
            pool: p["swapInfo"]["ammKey"].as_str().unwrap_or_default().parse()?,
            program: keys[starts[i]],
            input,
            output,
            swap: swaps[i].clone(),
            slice: full,
            samples: vec![],
            cu: 0,
            sample_error: None,
        });
    }
    Ok(out)
}

/// Sample a step's output curve with simulateTransaction at each size in `sizes` (increasing).
/// `user` must hold the step's input (in `src`, or native SOL when the input is wSOL and `src` is None).
#[allow(clippy::too_many_arguments)]
pub async fn sample(
    rpc: &Rpc,
    step: &mut JupStep,
    sizes: &[u64],
    user: &Pubkey,
    src: Option<Pubkey>,
    fee_payer: &Pubkey,
    ctx: &Ctx,
    tables: &[crate::tx::LookupTable],
    blockhash: &[u8; 32],
    pre_ixs: &[Instruction],
) -> Result<()> {
    use crate::token::{create_ata_idempotent, sync_native, system_transfer, token_amount};
    use crate::tx::{compile_v0, pick_tables, set_compute_unit_limit, unsigned_tx};
    let pin = ctx.token_program(&step.input);
    let pout = ctx.token_program(&step.output);
    let dst = ata(user, &step.output, &pout);
    let (_, pre) = rpc.get_multiple_accounts(&[dst]).await?;
    let pre_amt = pre.first().cloned().flatten().and_then(|a| token_amount(&a.data)).unwrap_or(0);
    let mut pts = vec![];
    step.sample_error = None;
    step.cu = 0;
    for &a in sizes {
        let mut ixs = vec![set_compute_unit_limit(1_000_000)];
        ixs.extend(pre_ixs.iter().cloned());
        let s = match src {
            Some(s) => s,
            None if step.input == ids::WSOL => {
                let w = ata(user, &ids::WSOL, &ids::TOKEN);
                ixs.push(create_ata_idempotent(fee_payer, user, &ids::WSOL, &ids::TOKEN));
                ixs.push(system_transfer(user, &w, a));
                ixs.push(sync_native(&w));
                w
            }
            None => ata(user, &step.input, &pin),
        };
        ixs.push(create_ata_idempotent(fee_payer, user, &step.output, &pout));
        ixs.push(step.instruction(a, 1, user, &s, &dst, ctx));
        let chosen = pick_tables(fee_payer, &ixs, tables, 4);
        let Ok(c) = compile_v0(fee_payer, &ixs, &chosen, blockhash) else { break };
        let tx = unsigned_tx(&c);
        if tx.len() > crate::tx::PACKET_DATA_SIZE {
            return Err(anyhow!("{} step does not fit a transaction ({} bytes)", step.label, tx.len()));
        }
        let sim = rpc.simulate(&tx, &[dst]).await?;
        if let Some(e) = &sim.err {
            let n = sim.logs.len();
            step.sample_error = Some(format!("at {a}: {e} | {}", sim.logs[n.saturating_sub(3)..].join(" | ")));
            break; // larger sizes will not fill either
        }
        step.cu = step.cu.max(sim.units);
        let post = sim.accounts.first().cloned().flatten().and_then(|a| token_amount(&a.data)).unwrap_or(0);
        let out = post.saturating_sub(pre_amt);
        if out == 0 {
            break;
        }
        pts.push((a, out));
    }
    step.samples = pts;
    Ok(())
}

trait DecodeStr {
    fn decode_str(&self, s: &str) -> Result<Vec<u8>>;
}
impl DecodeStr for base64::engine::GeneralPurpose {
    fn decode_str(&self, s: &str) -> Result<Vec<u8>> {
        use base64::Engine;
        Ok(self.decode(s)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(input: Pubkey, output: Pubkey, pool: u8) -> JupStep {
        JupStep {
            label: "BisonFi".into(),
            pool: Pubkey([pool; 32]),
            program: Pubkey([200; 32]),
            input,
            output,
            swap: vec![205, 1],
            slice: vec![AccountMeta::r(Pubkey([200; 32])), AccountMeta::r(USER), AccountMeta::w(SRC), AccountMeta::w(DST)],
            samples: vec![],
            cu: 0,
            sample_error: None,
        }
    }

    #[test]
    fn route_plan_bps_and_indices() {
        let (i, m, o) = (Pubkey([1; 32]), Pubkey([2; 32]), Pubkey([3; 32]));
        let (a, b, c) = (step(i, m, 10), step(i, o, 11), step(m, o, 12));
        let user = Pubkey([9; 32]);
        let ctx = Ctx::default();
        let ix = route_instruction(&[(&a, 300, 1), (&b, 700, 1), (&c, 280, 2)], &i, &o, 1000, 5, &user, &Pubkey([7; 32]), &Pubkey([8; 32]), &ctx);
        let d = &ix.data;
        let mut p = 8 + 8 + 8 + 2 + 2 + 2;
        assert_eq!(u32::from_le_bytes(d[p..p + 4].try_into().unwrap()), 3);
        p += 4;
        let mut steps = vec![];
        for _ in 0..3 {
            let bps = u16::from_le_bytes([d[p + 2], d[p + 3]]);
            steps.push((bps, d[p + 4], d[p + 5]));
            p += 6;
        }
        // index 0 = input, 1 = output, 2 = the intermediate token
        assert_eq!(steps, vec![(3000, 0, 2), (7000, 0, 1), (10000, 2, 1)]);
        // slice placeholders resolve to the user and the right token accounts
        assert_eq!(ix.accounts[11].pubkey, user);
        assert_eq!(ix.accounts[12].pubkey, Pubkey([7; 32]));
        assert_eq!(ix.accounts[13].pubkey, crate::pubkey::ata(&user, &m, &ids::TOKEN));
    }

    #[test]
    fn variant_lengths() {
        // BisonFiMarketBackedV3 { a_to_b: bool } is variant 205 with one byte of fields
        let d = [205u8, 1, 0xAA];
        let mut o = 0;
        skip(&serde_json::json!({"defined": "Swap"}), &d, &mut o).unwrap();
        assert_eq!(o, 2);
        assert_eq!(swap_name(&d), "BisonFiMarketBackedV3");
    }
}
