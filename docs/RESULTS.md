# Benchmark results

**Bottom line (December 7, 2026; 199 routed trades plus 52 brand-new-pool trades, public RPC):**
- **vs Jupiter `/order` net** (the price Jupiter's meta-aggregator users actually receive): we are ahead on
  SOL-stable (median +0.85 bps) and trending tokens (45% of trades won), and level on stables. We trail on
  majors (median -6.4 bps).
- **vs the best competitor** (every competitor's quote with Jupiter's fee added back): we do **not** beat it.
  Medians run from -0.05 bps on stables to -14.5 bps on majors.
- **By route type** (vs the best on-chain router, n in brackets): direct routes with prop-AMM legs -0.7 bps
  (35); direct routes on native pools -6.5 bps (50); two-hop routes -9 to -14 bps (48).
- **Brand-new pools** (quoted about 90 s after creation): in 20 of 52 trades neither Jupiter nor we could quote.
  Where both quoted (25), we trail the best on-chain router by a median of 10 bps and beat Jupiter `/order` net in
  18 of 25 (median +10 bps).

**Run details.** Files: `bench/seg2.jsonl` (60 min, 174 trades, all classes, interleaved; trades of $100k and
$1M were not reached in this window) and `bench/new2-brand-new-pools.jsonl` (26 pools created live during the
run). Workflow runs: https://github.com/Mattbusel/router-sol/actions/runs/47866835494 and
https://github.com/Mattbusel/router-sol/actions/runs/47866841414.

226 trades recorded; 199 reached routing (27 skipped before routing: no wallet holding the input, or no price).

Method: see [BENCHMARK.md](BENCHMARK.md). bps = (ours - competitor) / competitor x 10,000. Ours is the simulated output of the exact transaction; a failed or unbuildable route counts as -10,000 bps (a loss). Win/tie/loss threshold: 0.05 bps.


## vs Best competitor, fees added back (Metis, Jupiter /order incl. JupiterZ RFQ, DFlow, OKX)

| class | size (USD) | trades | win | tie | loss | median bps | p10 | p90 |
|---|---|---|---|---|---|---|---|---|
| sol-stable | 100 | 4 | 0% | 0% | 100% | -6.85 | -10000.00 | -0.71 |
| sol-stable | 1,000 | 3 | 0% | 0% | 100% | -2.58 | -2.69 | -1.16 |
| **sol-stable** | all sizes | 7 | 0% | 0% | 100% | -2.69 | -8.04 | -1.16 |
| stable | 100 | 2 | 0% | 50% | 50% | -0.05 | -0.10 | -0.00 |
| stable | 1,000 | 2 | 0% | 50% | 50% | -0.47 | -0.95 | +0.01 |
| stable | 10,000 | 2 | 0% | 100% | 0% | -0.03 | -0.05 | -0.00 |
| stable | 100,000 | 1 | 0% | 0% | 100% | -0.78 | -0.78 | -0.78 |
| **stable** | all sizes | 7 | 0% | 57% | 43% | -0.05 | -0.78 | -0.00 |
| major | 100 | 46 | 2% | 4% | 93% | -12.51 | -10000.00 | -0.73 |
| major | 1,000 | 27 | 0% | 11% | 89% | -16.90 | -38.66 | -0.05 |
| **major** | all sizes | 73 | 1% | 7% | 92% | -14.53 | -247.74 | -0.10 |
| trending | 100 | 40 | 0% | 8% | 92% | -8.02 | -10000.00 | -0.45 |
| trending | 1,000 | 20 | 0% | 5% | 95% | -15.96 | -23.31 | -5.04 |
| **trending** | all sizes | 60 | 0% | 7% | 93% | -12.88 | -10000.00 | -0.45 |
| brand-new | 100 | 26 | 0% | 8% | 92% | -10000.00 | -10000.00 | -10.00 |
| brand-new | 1,000 | 26 | 19% | 0% | 81% | -9997.76 | -10000.00 | +55.34 |
| **brand-new** | all sizes | 52 | 10% | 4% | 87% | -10000.00 | -10000.00 | +0.00 |
| **all** | all sizes | 199 | 3% | 8% | 89% | -14.53 | -10000.00 | -0.05 |

## vs Best on-chain router (Metis, DFlow, OKX; RFQ excluded), fees added back

| class | size (USD) | trades | win | tie | loss | median bps | p10 | p90 |
|---|---|---|---|---|---|---|---|---|
| sol-stable | 100 | 4 | 0% | 0% | 100% | -3.71 | -10000.00 | -0.16 |
| sol-stable | 1,000 | 3 | 0% | 0% | 100% | -2.58 | -2.69 | -0.83 |
| **sol-stable** | all sizes | 7 | 0% | 0% | 100% | -2.69 | -3.97 | -0.83 |
| stable | 100 | 2 | 0% | 50% | 50% | -0.05 | -0.10 | -0.00 |
| stable | 1,000 | 2 | 0% | 50% | 50% | -0.47 | -0.95 | +0.02 |
| stable | 10,000 | 2 | 0% | 100% | 0% | -0.03 | -0.05 | -0.00 |
| stable | 100,000 | 1 | 0% | 0% | 100% | -0.78 | -0.78 | -0.78 |
| **stable** | all sizes | 7 | 0% | 57% | 43% | -0.05 | -0.78 | -0.00 |
| major | 100 | 46 | 4% | 7% | 89% | -7.82 | -10000.00 | -0.31 |
| major | 1,000 | 27 | 0% | 22% | 78% | -4.84 | -38.42 | -0.00 |
| **major** | all sizes | 73 | 3% | 12% | 85% | -7.55 | -211.21 | -0.00 |
| trending | 100 | 40 | 0% | 8% | 92% | -7.24 | -10000.00 | -0.45 |
| trending | 1,000 | 20 | 0% | 15% | 85% | -14.73 | -23.31 | -0.02 |
| **trending** | all sizes | 60 | 0% | 10% | 90% | -11.51 | -10000.00 | -0.20 |
| brand-new | 100 | 26 | 0% | 8% | 92% | -10000.00 | -10000.00 | -10.00 |
| brand-new | 1,000 | 26 | 19% | 0% | 81% | -9997.76 | -10000.00 | +55.34 |
| **brand-new** | all sizes | 52 | 10% | 4% | 87% | -10000.00 | -10000.00 | +0.00 |
| **all** | all sizes | 199 | 4% | 11% | 86% | -10.20 | -10000.00 | -0.00 |

## vs Jupiter /order as its users receive it (net of Jupiter fee)

| class | size (USD) | trades | win | tie | loss | median bps | p10 | p90 |
|---|---|---|---|---|---|---|---|---|
| sol-stable | 100 | 4 | 25% | 0% | 75% | -4.85 | -10000.00 | +1.29 |
| sol-stable | 1,000 | 3 | 100% | 0% | 0% | +1.16 | +0.85 | +1.94 |
| **sol-stable** | all sizes | 7 | 57% | 0% | 43% | +0.85 | -6.04 | +1.29 |
| stable | 100 | 2 | 0% | 100% | 0% | +0.00 | +0.00 | +0.00 |
| stable | 1,000 | 2 | 0% | 50% | 50% | -0.38 | -0.78 | +0.01 |
| stable | 10,000 | 2 | 0% | 100% | 0% | +0.03 | +0.00 | +0.05 |
| stable | 100,000 | 1 | 0% | 0% | 100% | -0.73 | -0.73 | -0.73 |
| **stable** | all sizes | 7 | 0% | 71% | 29% | +0.00 | -0.73 | +0.01 |
| major | 100 | 46 | 33% | 2% | 65% | -5.16 | -10000.00 | +5.18 |
| major | 1,000 | 27 | 19% | 11% | 70% | -8.30 | -28.69 | +4.33 |
| **major** | all sizes | 73 | 27% | 5% | 67% | -6.40 | -237.98 | +5.44 |
| trending | 100 | 40 | 57% | 0% | 42% | +1.35 | -10000.00 | +10.01 |
| trending | 1,000 | 20 | 20% | 5% | 75% | -5.96 | -13.31 | +1.99 |
| **trending** | all sizes | 60 | 45% | 2% | 53% | -1.20 | -10000.00 | +9.92 |
| brand-new | 100 | 26 | 31% | 4% | 65% | -10000.00 | -10000.00 | +10.01 |
| brand-new | 1,000 | 26 | 38% | 4% | 58% | -9997.76 | -10000.00 | +159.91 |
| **brand-new** | all sizes | 52 | 35% | 4% | 62% | -10000.00 | -10000.00 | +85.87 |
| **all** | all sizes | 199 | 35% | 6% | 59% | -4.38 | -10000.00 | +10.01 |

## vs Jupiter Metis (/build, no fee)

| class | size (USD) | trades | win | tie | loss | median bps | p10 | p90 |
|---|---|---|---|---|---|---|---|---|
| sol-stable | 100 | 4 | 0% | 0% | 100% | -3.68 | -10000.00 | -0.16 |
| sol-stable | 1,000 | 3 | 0% | 33% | 67% | -0.16 | -0.83 | -0.01 |
| **sol-stable** | all sizes | 7 | 0% | 14% | 86% | -0.83 | -3.91 | -0.16 |
| stable | 100 | 2 | 0% | 100% | 0% | +0.00 | +0.00 | +0.00 |
| stable | 1,000 | 2 | 0% | 50% | 50% | -0.35 | -0.72 | +0.02 |
| stable | 10,000 | 2 | 0% | 100% | 0% | -0.01 | -0.03 | +0.01 |
| stable | 100,000 | 1 | 0% | 0% | 100% | -0.45 | -0.45 | -0.45 |
| **stable** | all sizes | 7 | 0% | 71% | 29% | +0.00 | -0.45 | +0.01 |
| major | 100 | 46 | 4% | 9% | 87% | -6.42 | -10000.00 | -0.04 |
| major | 1,000 | 27 | 0% | 26% | 74% | -4.06 | -38.02 | +0.00 |
| **major** | all sizes | 73 | 3% | 15% | 82% | -5.66 | -209.39 | +0.00 |
| trending | 100 | 40 | 8% | 10% | 82% | -5.50 | -10000.00 | -0.00 |
| trending | 1,000 | 20 | 0% | 20% | 80% | -8.82 | -23.31 | -0.00 |
| **trending** | all sizes | 60 | 5% | 13% | 82% | -6.01 | -10000.00 | -0.00 |
| brand-new | 100 | 26 | 15% | 8% | 77% | -10000.00 | -10000.00 | +15.08 |
| brand-new | 1,000 | 26 | 27% | 12% | 62% | -9997.76 | -10000.00 | +119.52 |
| **brand-new** | all sizes | 52 | 21% | 10% | 69% | -10000.00 | -10000.00 | +103.35 |
| **all** | all sizes | 199 | 8% | 15% | 77% | -6.52 | -10000.00 | +0.00 |

## vs DFlow (isolated via /order, fee added back)

| class | size (USD) | trades | win | tie | loss | median bps | p10 | p90 |
|---|---|---|---|---|---|---|---|---|
| sol-stable | 100 | 4 | 25% | 0% | 75% | -3.45 | -10000.00 | +1.24 |
| sol-stable | 1,000 | 3 | 33% | 0% | 67% | -2.07 | -2.58 | +0.28 |
| **sol-stable** | all sizes | 7 | 29% | 0% | 71% | -2.58 | -3.97 | +0.28 |
| stable | 100 | 2 | 0% | 100% | 0% | -0.00 | -0.00 | +0.00 |
| stable | 1,000 | 2 | 0% | 50% | 50% | -0.34 | -0.71 | +0.03 |
| stable | 10,000 | 2 | 0% | 100% | 0% | +0.02 | -0.00 | +0.03 |
| stable | 100,000 | 1 | 0% | 100% | 0% | +0.02 | +0.02 | +0.02 |
| **stable** | all sizes | 7 | 0% | 86% | 14% | +0.00 | -0.00 | +0.03 |
| major | 100 | 46 | 17% | 22% | 61% | -2.09 | -10000.00 | +0.26 |
| major | 1,000 | 27 | 15% | 37% | 48% | -0.02 | -8.27 | +0.11 |
| **major** | all sizes | 73 | 16% | 27% | 56% | -1.14 | -209.08 | +0.35 |
| trending | 100 | 40 | 12% | 10% | 78% | -4.45 | -10000.00 | +0.05 |
| trending | 1,000 | 20 | 15% | 10% | 75% | -4.63 | -18.30 | +0.09 |
| **trending** | all sizes | 60 | 13% | 10% | 77% | -4.45 | -10000.00 | +0.09 |
| brand-new | 100 | 26 | 15% | 0% | 85% | -10000.00 | -10000.00 | +34.17 |
| brand-new | 1,000 | 26 | 23% | 0% | 77% | -9997.76 | -10000.00 | +266.00 |
| **brand-new** | all sizes | 52 | 19% | 0% | 81% | -10000.00 | -10000.00 | +245.61 |
| **all** | all sizes | 199 | 16% | 16% | 68% | -4.35 | -10000.00 | +0.56 |

## vs OKX (isolated via /order, fee added back)

| class | size (USD) | trades | win | tie | loss | median bps | p10 | p90 |
|---|---|---|---|---|---|---|---|---|
| sol-stable | 100 | 4 | 50% | 0% | 50% | -0.59 | -10000.00 | +2.71 |
| sol-stable | 1,000 | 3 | 33% | 0% | 67% | -1.92 | -2.69 | +2.25 |
| **sol-stable** | all sizes | 7 | 43% | 0% | 57% | -1.92 | -3.04 | +2.25 |
| stable | 100 | 2 | 0% | 50% | 50% | -0.04 | -0.10 | +0.03 |
| stable | 1,000 | 2 | 0% | 50% | 50% | -0.46 | -0.95 | +0.04 |
| stable | 10,000 | 2 | 0% | 100% | 0% | -0.03 | -0.05 | -0.00 |
| stable | 100,000 | 1 | 0% | 0% | 100% | -0.78 | -0.78 | -0.78 |
| **stable** | all sizes | 7 | 0% | 57% | 43% | -0.05 | -0.78 | +0.03 |
| major | 100 | 46 | 7% | 9% | 85% | -7.49 | -10000.00 | -0.01 |
| major | 1,000 | 27 | 15% | 22% | 63% | -3.92 | -38.42 | +0.05 |
| **major** | all sizes | 73 | 10% | 14% | 77% | -6.59 | -211.21 | +0.00 |
| trending | 100 | 25 | 12% | 12% | 76% | -7.33 | -10000.00 | +0.20 |
| trending | 1,000 | 10 | 0% | 30% | 70% | -5.62 | -18.66 | -0.02 |
| **trending** | all sizes | 35 | 9% | 17% | 74% | -7.09 | -10000.00 | +0.00 |
| brand-new | 100 | 25 | 16% | 0% | 84% | -10000.00 | -10000.00 | +140.61 |
| brand-new | 1,000 | 25 | 24% | 0% | 76% | -10000.00 | -10000.00 | +413.11 |
| **brand-new** | all sizes | 50 | 20% | 0% | 80% | -10000.00 | -10000.00 | +181.68 |
| **all** | all sizes | 172 | 13% | 12% | 75% | -8.14 | -10000.00 | +0.24 |

## Brand-new pools (quoted seconds after the pool was created)

52 trades on 26 new tokens, median 90.9 s after creation. Our route simulated successfully on 25; Jupiter /order returned no quote on 20, /build (Metis) on 20.


## Our failures (counted as losses above)

- 20 x no route found
- 4 x simulation: {"InstructionError":[6,{"Custom":6002}]}
- 3 x simulation: {"InstructionError":[6,{"Custom":1}]}
- 3 x simulation: {"InstructionError":[6,{"Custom":6004}]}
- 2 x simulation: {"InstructionError":[6,{"Custom":6024}]}
- 2 x simulation: {"InstructionError":[7,{"Custom":1}]}
- 1 x simulation: {"InstructionError":[8,{"Custom":6001}]}
- 1 x simulation: {"InstructionError":[9,{"Custom":6023}]}
- 1 x simulation: {"InstructionError":[5,{"Custom":6038}]}
- 1 x simulation: {"InstructionError":[8,{"Custom":1}]}
- 1 x simulation: {"InstructionError":[4,{"Custom":1}]}
- 1 x simulation: {"InstructionError":[4,{"Custom":6038}]}
- 1 x simulation: {"InstructionError":[9,{"Custom":6024}]}

Our pre-simulation estimate vs simulation (bps): median +0.000, p10 -4.271, p90 +1.608 (n=158).

Legs by venue in our routes: Orca Whirlpool 118, Meteora DLMM 56, Hadron (via JUP6) 31, Raydium AMM v4 27, BisonFi (via JUP6) 24, Raydium CLMM (via JUP6) 23, PumpSwap 17, Meteora DAMM v2 16, Byreal (via JUP6) 7, Deriverse (via JUP6) 7, Manifest (via JUP6) 4, PancakeSwap (via JUP6) 3, GoonFi V2 (via JUP6) 2, Meteora (via JUP6) 2, Raydium CPMM 1, Meteora DLMM Pro (via JUP6) 1, Denali (via JUP6) 1, Archer (via JUP6) 1, Pump.fun Amm (via JUP6) 1.

Compute units of our transactions: median 124,837, p90 206,213.

Seconds from our simulation to the last competitor quote: median 4.0, p90 15.0.

## Earlier run (seg1, superseded)

`bench/seg1-superseded.jsonl`, 324 trades, kept for the record. Two faults in that run's harness and executor, both
fixed before seg2:

1. **Fixed 50 bps buffer.** Two-hop routes whose first hop was a simulation-priced (executor) venue spent their
   second hop with a fixed 50 bps buffer. That left about 0.5% of the intermediate token unspent, and the router
   did not price the buffer in. These routes were 112 of the 233 successful trades: median -54 bps against the
   best on-chain router, and -45 bps between our estimate and the simulation. Fixed: the second hop is now
   re-sized to what the first hop delivered, measured in simulation with a 5 bps margin, and the router prices
   that margin in.
2. **Measurement through busy wallets.** Our output was measured as the balance change of an exchange wallet's
   account, with the starting balance read in a separate call. Those wallets transact constantly, which added
   noise both ways and corrupted some executor samples. Fixed: every simulation now runs as a fresh wallet,
   funded by the real holder inside the same transaction, so its output account starts at zero.

In that run, direct routes were already close to the best on-chain router: median -1.5 bps with executor legs
(n=53) and -4.2 bps with native venues only (n=43).

## Service check (the HTTP service in GitHub Actions, run 47882742915)

| request | our simulated out | competitor (source) | fee taken | user gets | tx |
|---|---|---|---|---|---|
| 10 SOL -> USDC, taker given | 603.252206 USDC (BisonFi via JUP6) | 603.180996 (Jupiter /order) | 0.035605 (half of +1.2 bps) | 603.216601 | 651 bytes, 91.5k CU, simulation ok |
| 5 SOL -> JUP, taker given | 1,491.961645 JUP (Whirlpool + DLMM) | 1,492.099793 (Jupiter /order) | 0 (we are 0.9 bps behind) | 1,491.961645 | 842 bytes, 86.6k CU, simulation ok |
| 1 SOL -> USDC, price only | 60.275695 USDC expected (3 legs) | none requested | | | routing took 3.2 ms; the first call discovered pools (48 s) |

When we do not beat the reference, the answer says `beatsCompetitor: false` and the integrator routes to the competitor.
