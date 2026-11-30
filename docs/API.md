# PayPhone API Reference (v1)

Base URL: `http://localhost:8080` (engine). Every response is
`{ "data": … }` or `{ "error": { "type", "message", "code" } }`.

## Authentication

Signed headers on every authenticated call:

```text
X-PayPhone-Key:       pk_{tier}_{key_id}
X-PayPhone-Timestamp: unix seconds (±300s window)
X-PayPhone-Signature: hex(HMAC_SHA256(sk, "{ts}.{METHOD}.{path}.{sha256_hex(raw_body)}"))
```

For GET requests, hash the empty string. Path in the canonical string is the
ENGINE path (starts with `/v1`). All amounts are integer minor units —
floats are forbidden.

## Endpoints

### Health
| | |
|---|---|
| `GET /health` | Liveness + capabilities: version, uptime, demo_mode, simnet stats, registered mainnet networks, oracle source, supported assets, rate limit. |

### Chains (multi-network capability sheet)
| | |
|---|---|
| `GET /v1/chains` | Every settleable venue with a **live liveness probe**: 7 real EVM mainnets — `base` (8453), `ethereum` (1), `arbitrum` (42161), `polygon` (137), `optimism` (10), `bsc` (56), `avalanche` (43114) — each with verified chain id, settleable tokens (real contract addresses + per-network decimals), confirmation depth and explorer prefix; plus 4 watch-only non-EVM mainnets — `bitcoin` (Esplora), `solana` (JSON-RPC), `tron` (TronGrid), `stellar` (Horizon: XLM + Circle-issuer USDC, stroop precision, ledger-final confirmations) — and `simnet` (demo) when enabled. |

### Assets (invoice-able catalog — drives asset-first invoicing)
| | |
|---|---|
| `GET /v1/assets` | Every asset the engine can price (57 today), each with `default_chain` + `default_network` (the venue used when an invoice omits routing), `decimals` on the default network, `settleable` flag and the full `settleable_networks[]` list. 38 assets settle today across the 11 real chains (XLM now settles on `stellar`; USDC also on `stellar` via Circle's issuer); the rest (XRP, DOGE, ADA, TON…) are priced for quotes with settlement on the roadmap. |

### Keys
| | |
|---|---|
| `POST /v1/keys` `{tier}` | Issue a merchant credential. Secret returned **once**. `free` and `starter` are **open** — anyone, worldwide, self-serves with no token. Higher tiers need `X-Admin-Token` (operator override, `PAYPHONE_ADMIN_TOKEN`) **or** an autonomous on-chain activation (next row). |

### Tiers (autonomous onboarding)
| | |
|---|---|
| `GET /v1/tiers` | Public tier catalog: which tiers are `open`, which unlock via `on-chain payment`, at what `price_usd_cents` (env-repriceable: `PAYPHONE_TIER_PRICE_<TIER>_CENTS`; defaults growth $99 / scale $499 / enterprise $1,999), the treasury address, and the activation rules. |
| `POST /v1/tiers/activate` `{tier, network, tx_hash}` | **The tokenless path to a paid tier.** Pay the tier's USD value to the treasury — any supported asset (stablecoins at parity, others at the live oracle rate) on any supported EVM network — then submit the tx hash. The engine verifies on-chain: mined + successful, recipient is the treasury (native) or carries an ERC-20 `Transfer` to it, the network's standard confirmation depth, and full price coverage. Returns the new key (secret shown once) + a full `activation` receipt. Each `tx_hash` unlocks exactly one tier, once (per-process replay guard). `free`/`starter` need no payment — use `POST /v1/keys`. EVM proofs only in v1. |

### Invoices
| | |
|---|---|
| `POST /v1/invoices` (auth) | Create. **Asset-first**: body is `amount_usd_cents` (1…10¹³), `asset` (any catalog symbol — `BTC`, `SOL`, `TRX`, `XLM`, `USDC`, `LINK`, `PEPE`… see `GET /v1/assets`), `wallet` (your receiving address on that chain), and *optionally* `chain` + `network`. **When `chain` is omitted the engine auto-routes through the asset catalog** (`BTC`→bitcoin/mainnet, `SOL`→solana/mainnet, `TRX`→tron/mainnet, `XLM`→stellar/mainnet, `USDC`→evm/base, `ARB`→evm/arbitrum, `PEPE`→evm/bsc…). Explicit `chain`: `evm`\|`bitcoin`\|`solana`\|`tron`\|`stellar`\|`simnet`; `network` defaults per chain (`base` for EVM, `mainnet` elsewhere; legacy `mainnet` alias on EVM → `ethereum`). Multi-chain assets can pin any network from their `settleable_networks` (e.g. `USDT` on `tron` settles TRC-20, on `bsc` at 6dp via the verified Tether contract, on `base`…). Token contracts (ERC-20 / SPL mint / TRC-20 / Stellar issuer) resolve automatically from the registry. Optional: `token_address?` (custom contract or Stellar issuer; decimals must be registered), `description?` (hashed into token), `ttl_secs?` (60–86400, default 900), `webhook_url?`. Returns invoice + `token` + `payment_url` + `asset_amount` (rate-locked at the chain's own precision) + `fee` breakdown + `birth_block`. Addresses are validated **cryptographically** at creation (base58check for BTC/TRON, bech32/bech32m for SegWit/taproot, 32-byte pubkey for Solana, strkey CRC16-XModem for Stellar) — a typo'd address is rejected, not paid to the void. |
| `GET /v1/invoices/:id?token=` | Live status observed **from the chain**: `pending` \| `paid` \| `underpaid` \| `expired`, `observed_qty`, `receipts[]`, `remaining_qty`, fee breakdown. Emits webhooks on transitions. Quantities (`qte`, `base_qty`, `observed_qty`, `remaining_qty`) travel as **decimal strings** — 18-decimal stablecoins exceed u64/JS-safe integers. EVM receipts are real on-chain transfers: `tx_hash`, `block`, `qty`, `confirmations`, `required_confirmations`, `confirmed`, `explorer_url`; TRON receipts carry real tx ids from confirmed TRC-20 transfers; Bitcoin receipts link blockstream explorer txs. A payment counts toward `observed_qty` only after the network's confirmation depth. |

### Connectors (universal payment receiver)
| | |
|---|---|
| `POST /v1/connectors` | Mint a connector — the credential pair ANY platform can hold. Body: `{label?, default_wallet?, routes?: [{asset, chain?, network?, wallet}], webhook_url?}`. Open self-service, rate-limited. `default_wallet` infers its chain from the address shape and becomes the `*` (any-asset) route; explicit `routes[]` win per asset (`chain` optional — inferred from the network or the asset catalog). Wallets are shape-validated per chain at config time, so a payment can never fail with a confusing address error later. Returns `client_id` (`cn_…`) + `client_secret` (`cs_…`) **once**; the engine stores only `HMAC-SHA256(master_key, "cs|{id}|{secret}")` — a leaked database cannot mint payments. |
| `GET /v1/connectors/:client_id` (secret) | The connector's own view: label, route table, webhook, recent payments. |
| `POST /v1/connectors/:client_id/config` (secret) | Replace label / the WHOLE route table / webhook (replace semantics — routing truth is one consistent list). |
| `POST /v1/connectors/:client_id/rotate` (secret) | New secret (the old one dies), shown once. |
| `POST /v1/connect/payments` (secret) | **The universal receiver call.** Any platform holding the credentials mints a payment request: `{asset, amount_usd_cents, network?, reference?, description?, webhook_url?, ttl_secs?}`. The engine resolves the destination from the route table (exact asset beats `*`; a pinned route network wins over the caller's hint; an unpinned route honors the hint, else the asset-catalog default), then runs the FULL invoice pipeline: auto-routing, rate-locked `asset_amount`, 1.00% starter fee, hosted `payment_url`. Funds land address-to-address in the route wallet — non-custodial, the engine never holds them. Auth: plain `X-PayPhone-Client` + `X-PayPhone-Secret` headers (platforms authenticate; they don't HMAC-sign). |
| `GET /v1/connect/payments/:id` (secret) | Live status observed from the chain (`pending`/`paid`/`underpaid`/`expired`, `receipts[]`, `remaining_qty`); fires the connector webhook on transitions. |
| `GET /v1/connect/payments` (secret) | The connector's payment log (newest first, last 50). |

Connector trust model: the secret is verify-only (keyed HMAC at rest, constant-time compare), the route table is the single source of routing truth (only the secret holder can change where money lands), and records are per-process memory — a restart forgets connectors and owners re-create them (documented v1 trade-off; persistence is the first R&D follow-up).

### PayPal bridge (the owner's own PayPal account)
| | |
|---|---|
| `POST /v1/paypal/verify` `{client_id, client_secret, environment?}` | Verify the caller's OWN PayPal REST credentials LIVE: performs the client-credentials grant against `https://api-m.sandbox.paypal.com` (default) or `https://api-m.paypal.com` (`environment: "live"`). Returns PayPal's own `app_id`, token type/expiry and the granted scope list — proof the keys work, without storing them. Credentials are pass-through: one TLS call, then discarded (never persisted, never logged, never echoed). Errors pass through PayPal's own reason (`invalid_client` → 401 with guidance). Open endpoint, one shared rate-limit budget. |
| `POST /v1/paypal/balance` `{client_id, client_secret, environment?}` | Read-only USD balance via PayPal's reporting API. Needs the PayPal app/account to have balances-reporting permission; when PayPal refuses, the error says so honestly and notes the USD→PYUSD bridge doesn't require it. |

The USD → PYUSD → wallet bridge these power: PayPal USD balance → buy PYUSD in the PayPal app → send PYUSD on-chain to the destination wallet (Ethereum/Arbitrum) → the engine observes it like any asset payment (paid at network depth, webhook fires). Console: the dashboard's **PayPal** tab walks all steps with the destination pre-filled.

### Earn & governance (the wallet as an earning, governing participant)
| | |
|---|---|
| `GET /v1/earn/opportunities` | The curated earning registry: liquid staking, DeFi lending, governance, plus roadmap entries (NFT gallery, dApp consent surface). Each entry: verified contract addresses, `execution` (`wallet_flow` / `positions_only` / `manual`), honest `risks[]`, concrete `steps[]`, and a `reward_source` that explains mechanically where yield comes from — **no APY is ever quoted** (live rates live at the protocols). Operators extend or replace the set via `PAYPHONE_EARN_REGISTRY_JSON` (same validation). |
| `GET /v1/earn/positions?network=&address=` | Live on-chain read of what `address` HOLDS across the registry's watchable contracts (stETH, wstETH, governance tokens) plus the native balance — straight through the RPC mesh, failover included. |
| `GET /v1/governance/power?opportunity=&address=` | Voting power for a governance entry: token balance + delegated votes at the measurement block. OZ ERC20Votes reads `getVotes(address, lastSettledBlock)`; Compound-style tokens (UNI) read `getCurrentVotes(address)` per the entry's `votes_function`. |
| `POST /v1/governance/vote-calldata` `{opportunity, proposal_id: "45", support: 0\|1\|2}` | The exact transaction the wallet signs to cast a vote (`castVote(uint256,uint8)` on the entry's governor): `{to, value: "0x0", data, chain_id}`. 0=against, 1=for, 2=abstain. |
| `POST /v1/governance/delegate-calldata` `{opportunity, delegatee}` | The transaction that activates voting power: `delegate(address)` on the governance token itself. Delegation moves voting power, never tokens. |

Non-custodial invariant: every earning flow ends in a transaction the WALLET
signs locally (console: **Wallet → Earn & Governance**, same keystore as
sends). The engine builds bytes and reads chains — it holds no keys, never
broadcasts on the user's behalf, and never quotes yield numbers. Default
registry ships only addresses verified against the protocols' own
documentation (docs.lido.fi, developers.uniswap.org, aave.com); an entry
that cannot be verified ships as `status: "roadmap"` with no address, never
as a guess. Full guide: `docs/EARN.md`.

### Rates & conversion
| | |
|---|---|
| `GET /v1/rates?assets=BTC,ETH,USDC` | Aggregated USD prices with `source` and `stale` flags. |
| `GET /v1/quote?amount_usd_cents=&asset=&spread_bps?=40` | Conversion quote; spread is a revenue line, returned transparently. |

### Fees (public revenue model)
| | |
|---|---|
| `GET /v1/fees/schedule` | All tiers (bps, included volume, features) + 60/25/15 split. |
| `GET /v1/fees/quote?amount_usd_cents=&tier=` | Exact breakdown for an amount. |

### Phone identity
| | |
|---|---|
| `POST /v1/identity/resolve` (auth) `{phone, default_country?}` | E.164 normalize → salted hash → `{payphone_id, phone_hash, masked_phone, registered, wallet?}`. Raw numbers never logged/stored. |
| `POST /v1/identity/register` (auth) `{phone, wallet}` | Bind hash → payout wallet. |
| `POST /v1/identity/escrow` (auth) `{phone, amount_usd_cents}` | Lock funds for an unregistered number. Returns `escrow_id` + `claim_code` (demo: inline; production: delivered via SMS; journal stores only its SHA-256). |
| `POST /v1/identity/claim` `{escrow_id, phone, code}` | Verify code → release to the registered wallet. Single-use. |

### Webhooks
| | |
|---|---|
| `POST /v1/webhooks/test` (auth) `{url, event?}` | Send a signed test event; returns payload, headers, delivery result. |
| `POST /v1/webhooks/verify` `{secret, timestamp, signature, payload}` | Teach-by-doing verification endpoint. |

Delivery headers: `X-PayPhone-Event`, `X-PayPhone-Timestamp`,
`X-PayPhone-Signature: hex(HMAC(secret, "{ts}.{raw_body}"))`. Events:
`invoice.paid`, `invoice.underpaid`, `invoice.expired`. Retries: 3 (1s/3s).

### Wallet activity (transfer visibility — "where is my money?")
| | |
|---|---|
| `GET /v1/wallet/activity?network=&address=&blocks=` | Public **money radar** (per-network): every settleable-token `Transfer` **to** `address` on `network` in the trailing window — real tx hashes, sender, confirmations vs finality depth, explorer links — plus the live native balance. |
| `GET /v1/wallet/:address/activity?blocks=&direction=&networks=` | Public **full-visibility scan** (superset): one call fans out across **every configured EVM network**, both directions, ANY token (topic-only `eth_getLogs` — adaptive chunk sizes ride the RPC mesh). Each row carries the network the transfer **actually landed on**. |

Query parameters (multi-network route): `blocks` (lookback, default 2000,
clamped 200–20000), `direction` (`in`/`out`/`both`, default `both`),
`networks` (comma-separated filter, default all). Response `data`:
`{ address, window_blocks, scanned_networks, skipped_networks[], transfers[]
({network, chain_id, direction, asset, asset_address, decimals, qty,
counterparty, tx_hash, block, confirmations, required_confirmations,
confirmed, status, explorer_url}), transfer_count, native_balances[],
block_time_secs{}, notes[], scanned_at, cache }`.

Why it exists: a direct transfer to a PayPhone address is not an invoice —
but it is still the user's money. A deposit that any block explorer can see
is never invisible here, whichever network the sender actually used: pick
Optimism in the UI and the exchange sends on World Chain? The scan reports
the WLD transfer under `worldchain` with a Worldscan link. Per-network
gateway hiccups degrade to honest `notes` — never to silently hidden
transfers. Overlapping polls share a 5 s server-side cache.

### SimNet (development chain — disabled with `PAYPHONE_SIMNET=0`)
| | |
|---|---|
| `GET /v1/simnet/blocks?limit=` | Explorer feed: hash-chained blocks + stats. |
| `POST /v1/simnet/pay` `{to, asset, amount_minor, invoice_id?, from?}` | Inject a payment (the "demo wallet"). |
| `GET /v1/simnet/balance/:address` | Lifetime received by an address. |

### Stellar (SEP-2 federation — phone aliases for `G…` accounts)
| | |
|---|---|
| `POST /v1/stellar/bind` `{phone, address, signature, default_country?}` | Publish the Stellar receiving account for a phone identity. `signature` is a hex ed25519 signature over `payphone-stellar-bind-v1|{e164}|{address}` made with the account's secret — **proof of control**, so only the key holder can point the alias (replayable for no other phone/address pair). Re-binding overwrites. |
| `GET /v1/stellar/federation?q=name*domain&type=name` | SEP-2 federation server (unauthenticated, rate-limited per query). `name` = phone digits (with/without `+`) or a `ph_…` PayPhone ID. Resolves `{stellar_address, memo_type:"none"}` or 404. Any deployment serving `/.well-known/stellar.toml` points `FEDERATION_SERVER` here. |

## Errors

| HTTP | type | meaning |
|---|---|---|
| 400 | `bad_request` | Malformed input |
| 401 | `invalid_signature` | Signature mismatch / stale timestamp |
| 401 | `missing_credentials` | Signed headers absent |
| 403 | `forbidden` | Admin-gated action |
| 404 | `not_found` | Unknown route or escrow |
| 429 | `rate_limited` | Token bucket exhausted |
| 502 | `upstream_unavailable` | Chain RPC / oracle failure |
| 503 | `unavailable` / `engine_offline` | Capability disabled / engine down |

## Rate limits

Token bucket per API key: 240 requests/min, burst 120. Scale globally at
your edge, or wait for on-chain metering in the FeeVault.
