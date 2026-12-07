# Changelog

## 0.1.0

- Lean Solana layer without `solana-sdk`: addresses and PDAs, v0 message compilation with address lookup tables,
  JSON-RPC client with polite pacing, account decoders for SPL Token and Token-2022 (transfer fees, hooks).
- Native venues with exact program math and each program's own swap instruction: Raydium AMM v4
  (`SwapBaseInV2`), Raydium CPMM, Orca Whirlpools (fixed and dynamic tick arrays, adaptive fees, via
  `orca_whirlpools_core`), Meteora DLMM (dynamic fees, limit-order layers), Meteora DAMM v2 (fee schedulers,
  dynamic fee, concentrated and compounding pools), PumpSwap.
- Executor venues: prop AMMs and others reached through Jupiter's deployed `route_v2` with our own route plan,
  priced by simulation.
- Router: split and two-hop routing over concave output curves (exact sup-convolution), refined with integer
  quotes, trimmed to the transaction budget.
- Live state: getProgramAccounts discovery per pair, accountSubscribe feed, getMultipleAccounts refresh.
- Fee rule: the user always gets at least the best competitor; our fee comes only from the improvement.
- HTTP service (`server`), benchmark (`bench`, including a live brand-new-pool mode) and report (`report`).
