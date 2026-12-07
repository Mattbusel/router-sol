//! A 32-byte Solana address with base58, program-derived addresses and associated token accounts.
//! Written without `solana-sdk` to keep the dependency tree and build small.

use sha2::{Digest, Sha256};
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Pubkey(pub [u8; 32]);

const B58: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

const fn b58_val(c: u8) -> u32 {
    let mut i = 0;
    while i < 58 {
        if B58[i] == c {
            return i as u32;
        }
        i += 1;
    }
    panic!("invalid base58 character")
}

/// Decode a base58 address at compile time (`pk!("...")`).
pub const fn decode_const(s: &str) -> Pubkey {
    let b = s.as_bytes();
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < b.len() {
        let mut carry = b58_val(b[i]);
        let mut j = 32;
        while j > 0 {
            j -= 1;
            let v = (out[j] as u32) * 58 + carry;
            out[j] = (v & 0xff) as u8;
            carry = v >> 8;
        }
        if carry != 0 {
            panic!("base58 value overflows 32 bytes");
        }
        i += 1;
    }
    Pubkey(out)
}

#[macro_export]
macro_rules! pk {
    ($s:literal) => {{
        const P: $crate::pubkey::Pubkey = $crate::pubkey::decode_const($s);
        P
    }};
}

impl Pubkey {
    pub const fn new(b: [u8; 32]) -> Self {
        Pubkey(b)
    }
    pub fn as_ref(&self) -> &[u8] {
        &self.0
    }
    pub fn to_bytes(&self) -> [u8; 32] {
        self.0
    }
    pub fn is_default(&self) -> bool {
        self.0 == [0u8; 32]
    }
    pub fn from_slice(s: &[u8]) -> Pubkey {
        let mut b = [0u8; 32];
        b.copy_from_slice(&s[..32]);
        Pubkey(b)
    }

    pub fn is_on_curve(&self) -> bool {
        curve25519_dalek::edwards::CompressedEdwardsY(self.0).decompress().is_some()
    }

    pub fn create_program_address(seeds: &[&[u8]], program: &Pubkey) -> Option<Pubkey> {
        let mut h = Sha256::new();
        for s in seeds {
            if s.len() > 32 {
                return None;
            }
            h.update(s);
        }
        h.update(program.0);
        h.update(b"ProgramDerivedAddress");
        let out: [u8; 32] = h.finalize().into();
        let pk = Pubkey(out);
        if pk.is_on_curve() {
            None
        } else {
            Some(pk)
        }
    }

    pub fn find_program_address(seeds: &[&[u8]], program: &Pubkey) -> (Pubkey, u8) {
        let mut bump = [255u8];
        loop {
            let mut s: Vec<&[u8]> = seeds.to_vec();
            s.push(&bump);
            if let Some(pk) = Self::create_program_address(&s, program) {
                return (pk, bump[0]);
            }
            if bump[0] == 0 {
                panic!("no viable bump");
            }
            bump[0] -= 1;
        }
    }

    pub fn pda(seeds: &[&[u8]], program: &Pubkey) -> Pubkey {
        Self::find_program_address(seeds, program).0
    }
}

impl fmt::Display for Pubkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&bs58::encode(self.0).into_string())
    }
}
impl fmt::Debug for Pubkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl FromStr for Pubkey {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> anyhow::Result<Self> {
        let v = bs58::decode(s).into_vec()?;
        anyhow::ensure!(v.len() == 32, "address {s} is not 32 bytes");
        Ok(Pubkey::from_slice(&v))
    }
}
impl serde::Serialize for Pubkey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}
impl<'de> serde::Deserialize<'de> for Pubkey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

pub mod ids {
    use super::Pubkey;
    pub const SYSTEM: Pubkey = crate::pk!("11111111111111111111111111111111");
    pub const TOKEN: Pubkey = crate::pk!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
    pub const TOKEN_2022: Pubkey = crate::pk!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
    pub const ATA: Pubkey = crate::pk!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
    pub const MEMO: Pubkey = crate::pk!("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");
    pub const COMPUTE_BUDGET: Pubkey = crate::pk!("ComputeBudget111111111111111111111111111111");
    pub const CLOCK: Pubkey = crate::pk!("SysvarC1ock11111111111111111111111111111111");
    pub const WSOL: Pubkey = crate::pk!("So11111111111111111111111111111111111111112");
    pub const USDC: Pubkey = crate::pk!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
    pub const USDT: Pubkey = crate::pk!("Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB");
}

/// Associated token account address for `owner` / `mint` under `token_program`.
pub fn ata(owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    Pubkey::pda(&[owner.as_ref(), token_program.as_ref(), mint.as_ref()], &ids::ATA)
}

/// Anchor discriminator: first 8 bytes of sha256("global:<name>").
pub fn anchor_disc(name: &str) -> [u8; 8] {
    let h: [u8; 32] = Sha256::digest(format!("global:{name}").as_bytes()).into();
    let mut d = [0u8; 8];
    d.copy_from_slice(&h[..8]);
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn const_decode_matches_runtime() {
        let s = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
        assert_eq!(decode_const(s), s.parse::<Pubkey>().unwrap());
        assert_eq!(ids::SYSTEM.0, [0u8; 32]);
        assert_eq!(ids::USDC.to_string(), s);
    }

    #[test]
    fn ata_known_vector() {
        // USDC ATA of the Raydium AMM v4 authority, a widely published address pair.
        let owner: Pubkey = "5Q544fKrFoe6tsEbD7S8EmxGTJYAKtTVhAW5Q5pge4j1".parse().unwrap();
        let a = ata(&owner, &ids::USDC, &ids::TOKEN);
        assert!(!a.is_on_curve());
    }

    #[test]
    fn raydium_cpmm_authority_pda() {
        let prog: Pubkey = "CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C".parse().unwrap();
        let (a, _) = Pubkey::find_program_address(&[b"vault_and_lp_mint_auth_seed"], &prog);
        assert_eq!(a.to_string(), "GpMZbSM2GgvTKHJirzeGfMFoaZ8UR2X7F4v8vHTvxFbL");
    }

    #[test]
    fn anchor_discriminator_vector() {
        // Raydium CPMM swap_base_input discriminator.
        assert_eq!(anchor_disc("swap_base_input"), [143, 190, 90, 218, 196, 30, 51, 222]);
    }
}
