# What it takes to go live

## Works today (no spend)

- Engine, router, transaction builder and simulation on the public RPC `https://api.mainnet-beta.solana.com`.
- The fee rule: no fee unless we beat the best competitor; the fee is a share of the improvement only.
- No on-chain deployment. Native venues use their own swap instructions; prop-AMM legs use Jupiter's deployed
  `route_v2` with our route plan, and Jupiter charges nothing on that instruction.

## Needed for production traffic

1. **A server host** with a long-lived process (the websocket pool feed needs one). A serverless function
   cannot hold the account subscriptions. Cost: a small VPS or Fly.io machine. Needs Matthew's OK (spend).
2. **Throughput.**
   - **RPC:** the public mainnet RPC allows about 10 requests/s per IP and 4/s per method. One quote that
     prices prop AMMs by simulation uses 5 to 25 simulations, so the public RPC serves well under one quote per
     second. A paid RPC (Helius, Triton) lifts that. Needs Matthew's OK (spend).
   - **Jupiter key:** the free tier is 1 request/s per organisation. A paid tier (Developer, 10 requests/s) is
     needed for the competitor reference at volume. Needs Matthew's OK (spend).
3. **Integration wiring** (Claude): the `tensorust-sol` source in qstate swap and the Solana leg of the exchange
   API; see [INTEGRATION.md](INTEGRATION.md).

## Limits to know

- **HumidiFi:** Jupiter routes reach it through router tokens that HumidiFi issues to Jupiter. They are
  time-limited, so we cannot replay them.
- **JupiterZ RFQ:** market-maker quotes inside Jupiter `/order` are not reachable by other routers. On majors at
  size they often beat every on-chain route.
- **Hadron:** pools reached through Jupiter's program failed in simulation with Hadron's own error 7; they are
  skipped.
- **Prop-AMM templates:** they come from Jupiter `/build` answers, so a prop-AMM pool is usable only after
  Jupiter has routed through it once.
- **Two-hop routes mixing native and executor legs:** these use fixed second-hop amounts. The amounts are sized
  from a first simulation (5 bps margin), and the remainder stays in the user's intermediate account. Routes made
  only of executor legs are one `route_v2` with exact amounts.
- **Not native yet:** Raydium CLMM (dynamic fees and in-tick limit orders). Its pools are still routed through
  the executor when Jupiter has used them.
