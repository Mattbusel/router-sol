# Integrating router-sol

For the Tensorust lead agent wiring this engine into qstate swap (`qstate-notary/service/lib/swap`) and the
provider exchange API (`qstate-ledger`, exchange.tensorust.com).

## What the service returns

`cargo run --release --bin server` (env `RPC_URL`, optional `WSS_URL` for the live account feed, `JUPITER_API_KEY`
for the competitor reference and prop-AMM templates, `PORT`, default 8787).

```
GET /quote?inputMint=<mint>&outputMint=<mint>&amount=<raw units>&taker=<wallet>
          [&slippageBps=50][&competitorOut=<raw>][&feeShareBps=5000][&feeAccountOwner=<wallet>]
```

Answer (strings are raw token units):

| field | meaning |
|---|---|
| `expectedOut` | our route's output from local exact math |
| `simulatedOut` | output measured by `simulateTransaction` of the returned transaction (sigVerify=false) as `taker` |
| `userOut` | what the user is quoted: `simulatedOut - fee` |
| `fee` | our fee, a share of the improvement over `competitorOut` only (0 when we do not beat it) |
| `competitorOut`, `competitorSource` | the reference used: the caller's `competitorOut`, else the better of Jupiter Metis `/build` and `/order` (fetched by the service) |
| `beatsCompetitor` | `true` only when our simulated output is above the reference; route to the competitor otherwise |
| `minOut` | per-leg minimums summed (slippage applied) |
| `transaction` | base64 unsigned v0 transaction; the taker signs it and sends it |
| `legs` | pools, amounts, venue labels |
| `computeUnits`, `txBytes`, `slot`, `stateMs`, `routeUs` | diagnostics |

Without `taker` only the route and `expectedOut` come back (no RPC simulation), which is the fast path for
price discovery.

The transaction is the venues' own swap instructions (Raydium AMM v4 `SwapBaseInV2`, Raydium CPMM
`swap_base_input`, Orca `swap_v2`, Meteora DLMM `swap2`, PumpSwap `sell` / `buy_exact_quote_in`). Prop-AMM
pools (BisonFi, Obsidian, ZeroFi, Tessera, GoonFi, SolFi, Scorch, Manifest, Byreal, Deriverse...) go through
Jupiter's deployed program `JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4` with **our** route plan
(`route_v2`, no Jupiter fee on this instruction). Nothing of ours is deployed on chain.

## Fee rule (implemented in `src/fees.rs`)

`quote = max(our simulated route, best competitor)`. Our fee = `feeShareBps` of `(ours - competitorOut)`, taken
from the output with a `TransferChecked` to `feeAccountOwner`'s ATA inside the same transaction, after the
swaps. If we do not beat the competitor, `fee = 0` and the integrator should route to the competitor: the
user is never worse off.

## qstate swap (lib/swap)

1. Add a source `tensorust-sol` to `ADAPTERS` (kind `solana-transaction`, chains `["solana"]`).
2. In `candidates()` for same-chain Solana, use `["tensorust-sol", "jupiter"]` so `runSources` compares them.
3. Adapter: call `jupiter(ctx)` first (already there) to get Jupiter's `outAmount`, then
   `GET <router>/quote?...&taker=ctx.taker&competitorOut=<jupiter outAmount>&feeAccountOwner=<RECIPIENT.solana>&feeShareBps=5000`.
   Return `{ source: "tensorust-sol", buy_amount: userOut, min_buy_amount: minOut, tx: { chain: "solana",
   encoding: "base64", serialized: transaction, version: 0, signer: ctx.taker } }`. If `fee == "0"`, return
   Jupiter's quote instead (same rule as above).
4. The existing `platformFeeBps` on the Jupiter path stays as is; on the router path the fee is only the
   improvement share, so the disclosure text should say so.

## Provider exchange API (qstate-ledger, exchange.tensorust.com)

Wallet aggregators (Exodus/XO Swap, SwapKit, Ledger, Trezor) call the provider API and pick the best price per
swap. For Solana same-chain pairs, the exchange API's quote handler should call `/quote` with the wallet's
`taker`, and `competitorOut` = the best price the provider can see (Jupiter `/order` net for the same trade).
The answer's `userOut` is the amount the provider quotes; the `transaction` is what the wallet signs.

## Running it

- Benchmark: GitHub Actions `bench` workflow (`gh workflow run bench -R Mattbusel/router-sol -f max_trades=... `),
  results as artifacts and in `bench/`. `report` turns the JSONL into the markdown tables.
- RPC: works on `https://api.mainnet-beta.solana.com` (getProgramAccounts with memcmp filters, simulateTransaction,
  accountSubscribe). Public limits (about 10 requests/s per IP, 4/s per method) cap a single server at a few quotes
  per second with simulation.
- Jupiter key: the competitor reference and the prop-AMM templates come from Jupiter's API (free key: 1 request/s
  per organisation, shared with qstate swap).
