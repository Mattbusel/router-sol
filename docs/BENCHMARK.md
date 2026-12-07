# Benchmark method

The harness is `src/bin/bench.rs`; the tables come from `src/bin/report.rs`. Raw per-trade records (JSON lines)
are in `bench/`.

## Per trade

1. **Wallet.** Find a mainnet wallet that really holds the input: an exchange wallet's native SOL or its USDC/USDT
   ATA, or the token's largest non-frozen holder that is an ordinary wallet (on-curve owner). The trade then runs
   as a **fresh wallet**, funded by that holder inside the same transaction. Every account the fresh wallet ends with
   starts at zero, so the simulated post-balance is exactly the route's output. Busy exchange wallets change balance
   between a separate read and a simulation. No balances are invented.
2. **Templates.** Call Jupiter `/build` (Metis) for the trade. Its lookup tables and its route's prop-AMM pools are
   kept as executor templates (`src/venues/jupexec.rs`).
3. **Our state.** Read the state for every pool of the pair and of the two-hop pairs through SOL, USDC and USDT at
   the latest slot. Pools are found with getProgramAccounts filters and refreshed with getMultipleAccounts (the
   service keeps them live over accountSubscribe).
4. **Executor curves.** Executor venues get their output curve sampled with `simulateTransaction` at 4 sizes.
   After routing, each executor leg is measured once more at the size the router chose, and the route is re-run.
5. **Route.** Route with exact integer math for the native venues and the sampled curves for executor venues
   (splits and two-hop paths, at most 4 legs, one transaction under 1232 bytes).
6. **Simulate.** Build the full transaction from the venues' own instructions and `simulateTransaction` it
   (sigVerify=false, replaceRecentBlockhash). **Our number is the simulated balance of the fresh wallet's output
   account.** In two-hop routes, second hops are re-sized to what the first hop delivered in that simulation (5 bps
   margin) and simulated again. A failed or unbuildable route counts as a loss.
7. **Competitor quotes.** Jupiter `/order` (the meta-aggregator: Metis, JupiterZ RFQ, DFlow and OKX compete) is
   requested concurrently with our simulation. Right after, Metis is re-quoted, and DFlow and OKX are each isolated
   through `/order?excludeRouters=...`. The seconds between our simulation and the last competitor quote are
   recorded per trade.

## Comparisons (positive bps = we deliver more output)

- **best gross:** the best of Metis, `/order`, DFlow and OKX with Jupiter's platform fee added back. This is the
  strictest bar: it credits every competitor with output its users do not actually receive through `/order`.
- **best on-chain:** the same, excluding JupiterZ RFQ (off-chain market makers with last look).
- **/order net:** what a user of Jupiter's meta-aggregator receives.
- **Metis, DFlow, OKX:** each one alone.

## Caveats

- Competitor numbers are their quoted `outAmount`; ours is a simulation of the exact transaction we would hand
  the wallet.
- Quotes are seconds apart, not the same slot: Jupiter exposes no slot to quote against. Price moves within those
  seconds add noise both ways.
- Prop-AMM curves come from simulation, so the router's split between them is based on 4 samples per pool. The
  final simulation still decides the reported number.
- **Fee add-back.** DFlow and OKX are read through Jupiter `/order` with `excludeRouters`. Their "gross" numbers add
  back the `feeBps` Jupiter reports for that answer; Jupiter's docs state that `outAmount` is already net of that
  fee. If an isolated answer did not in fact carry the fee, the add-back overstates that competitor by the fee
  (about 10 bps on most tokens). "/order net" and Metis need no add-back.
