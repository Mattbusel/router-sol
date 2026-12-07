//! Raydium CLMM (CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK). Not routed yet: its current program adds
//! dynamic fees and in-tick limit orders on top of the Uniswap-v3 math, and a quote that is not exact
//! would only be caught at simulation. Discovery returns nothing until the port lands.

use super::Venue;
use crate::pubkey::Pubkey;
use crate::rpc::Rpc;
use anyhow::Result;

pub const PROGRAM: Pubkey = crate::pk!("CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK");

pub async fn discover(_rpc: &Rpc, _a: &Pubkey, _b: &Pubkey) -> Result<Vec<Box<dyn Venue>>> {
    Ok(vec![])
}
