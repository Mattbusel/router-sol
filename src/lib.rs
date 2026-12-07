//! Tensorust Solana routing engine.
//!
//! * [`venues`]: pool decoders, exact per-program quote math and each venue's own swap instruction.
//! * [`router`]: split + two-hop routing over concave output curves, refined with exact integer quotes.
//! * [`exec`]: one v0 transaction from the venues' instructions (lookup tables, min-out per leg), verified
//!   with `simulateTransaction`.
//! * [`compete`]: Jupiter Swap API v2 quotes (Metis, and the meta-aggregator where JupiterZ, DFlow and
//!   OKX compete) for the benchmark.
//! * [`fees`]: the fee rule: the user always gets at least the best competitor's price.

pub mod compete;
pub mod exec;
pub mod fees;
pub mod pubkey;
pub mod router;
pub mod rpc;
pub mod state;
pub mod token;
pub mod tx;
pub mod venues;

pub use pubkey::Pubkey;
