//! HTTP API surface (v1).
//!
//! Every response is wrapped as `{ "data": … }` or `{ "error": { … } }`.
//! Authenticated routes use the request-signing protocol from [`crate::keys`].

use crate::chains::registry;
use crate::chains::ChainKind;
use crate::config::Config;
use crate::error::{ApiResult, AppError};
use crate::fees;
use crate::invoice::{
    self, asset_amount_string, fee_breakdown, resolve_status, sign_token, verify_token, Invoice,
    InvoiceWithStatus, InvoiceStatus,
};
use crate::keys::{self, MerchantContext, Tier};
use crate::oracle::{Oracle, SUPPORTED_ASSETS};
use crate::phone;
use crate::ratelimit::RateLimiter;
use crate::webhooks;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Shared application state.
pub struct AppState {
    pub config: Config,
    pub oracle: Oracle,
    pub simnet: Option<Arc<crate::chains::simnet::SimNet>>,
    pub evm: Option<crate::chains::evm::EvmAdapter>,
    pub bitcoin: Option<crate::chains::bitcoin::BitcoinAdapter>,
    pub solana: Option<crate::chains::solana::SolanaAdapter>,
    pub tron: Option<crate::chains::tron::TronAdapter>,
    pub stellar: Option<crate::chains::stellar::StellarAdapter>,
    pub coordinator: crate::chains::Coordinator,
    pub limiter: RateLimiter,
    pub started: Instant,
    /// Cached live RPC probes for `/v1/chains` (network → (payload, ts)).
    pub chain_probe: std::sync::Mutex<std::collections::HashMap<String, (serde_json::Value, u64)>>,
    /// Tier-activation replay guard: `network:tx_hash` pairs already consumed
    /// by `POST /v1/tiers/activate` (per-process memory — a restart forgets;
    /// rotating `PAYPHONE_TREASURY_ADDRESS` invalidates all historic proofs).
    pub tier_used_tx: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Guardian-recovery registry: phone_hash → [`RecoveryRecord`]. The engine
    /// holds ONLY client-encrypted ciphertext — zero knowledge, no honeypot.
    pub recovery: std::sync::Mutex<std::collections::HashMap<String, RecoveryRecord>>,
    /// Connector registry: client_id → [`crate::connectors::ConnectorRecord`]
    /// (the universal receiver). Secrets are stored only as master-keyed
    /// HMACs; per-process memory like `recovery`.
    pub connectors: std::sync::Mutex<std::collections::HashMap<String, crate::connectors::ConnectorRecord>>,
    /// Stellar federation registry (SEP-2): phone_hash → stellar `G…`
    /// account id. The binding is published BY the wallet owner (it signs
    /// the POST with its merchant key), and read by anyone — a phone number
    /// is PayPhone's public identity. Per-process memory like `recovery`.
    pub stellar_bindings: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

/// A Guardian-recovery enrollment. Zero-knowledge by construction:
///
/// - `envelope` is the wallet secret ALREADY encrypted in the user's browser
///   under a recovery passphrase that is never transmitted — the engine
///   stores ciphertext it mathematically cannot open.
/// - The phone number lives only as its salted HMAC (the phone_pepper
///   pattern shared with identity lookup) — raw numbers are never persisted.
/// - The recovery code lives only as a peppered hash, never the code.
///
/// Breaking into a record therefore requires ALL THREE user-held secrets:
/// the phone (SIM possession), the recovery code, and the recovery
/// passphrase — and the claim endpoint is rate-limited per phone hash.
#[derive(Clone)]
pub struct RecoveryRecord {
    pub address: String,
    /// HMAC-SHA256(pepper, recovery_code) — hex. Never the code itself.
    pub code_hash: String,
    /// Opaque client-encrypted blob (a JSON keystore envelope), ≤ 8 KiB.
    pub envelope: String,
    pub created_at: u64,
    /// Claim counter — a simple on-record audit trail.
    pub claims: u32,
    pub last_claim: Option<u64>,
}

pub type Ctx = State<Arc<AppState>>;

// ------------------------------------------------------------- helpers ----

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn rand_hex(n_bytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; n_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

pub(crate) fn ok(data: Value) -> Response {
    (StatusCode::OK, Json(json!({ "data": data }))).into_response()
}

pub(crate) fn ok_created(data: Value) -> Response {
    (StatusCode::CREATED, Json(json!({ "data": data }))).into_response()
}

/// Enforce the per-key rate limit.
pub(crate) fn guard(state: &AppState, key: &str) -> ApiResult<()> {
    if state.limiter.check(key) {
        Ok(())
    } else {
        Err(AppError::rate_limited())
    }
}

/// Extract and verify merchant credentials from signed headers.
fn require_auth(
    state: &AppState,
    headers: &HeaderMap,
    method: &str,
    path: &str,
    body: &[u8],
) -> ApiResult<MerchantContext> {
    let h = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let pk = h("x-payphone-key").ok_or(AppError::missing_auth())?;
    let ts = h("x-payphone-timestamp").ok_or(AppError::missing_auth())?;
    let sig = h("x-payphone-signature").ok_or(AppError::missing_auth())?;
    keys::verify_signed_request(&state.config, &pk, &ts, method, path, body, &sig)
}

/// Parse a JSON body with a friendly error.
pub(crate) fn parse_body<T: for<'de> Deserialize<'de>>(raw: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(raw).map_err(|e| AppError::bad_request(format!("invalid JSON body: {e}")))
}

/// Public base URL for payment links: env override, else the forwarded
/// origin (`X-Forwarded-Host`/`X-Forwarded-Proto` from the edge), else Host.
fn checkout_base(_state: &AppState, headers: &HeaderMap) -> String {
    if let Some(url) = std::env::var("PAYPHONE_CHECKOUT_URL").ok().filter(|s| !s.is_empty()) {
        return url.trim_end_matches('/').to_string();
    }
    let fwd_host = headers.get("x-forwarded-host").and_then(|v| v.to_str().ok());
    let host = fwd_host
        .or_else(|| headers.get("host").and_then(|v| v.to_str().ok()))
        .unwrap_or("localhost:3000");
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or(if host.contains("localhost") || host.contains("127.0.0.1") { "http" } else { "https" });
    format!("{proto}://{host}")
}

// ---------------------------------------------------------------- health ---

/// `GET /health` — liveness + capability discovery.
async fn health(State(state): Ctx) -> ApiResult<Response> {
    let simnet_stats = match &state.simnet {
        Some(s) => s.stats(),
        None => json!(null),
    };
    Ok(ok(json!({
        "status": "ok",
        "service": "payphone-engine",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": state.started.elapsed().as_secs(),
        "demo_mode": state.config.demo_mode,
        "simnet_enabled": state.config.simnet_enabled,
        "simnet": simnet_stats,
        "chains": {
            "simnet": state.config.simnet_enabled,
            "evm_networks": registry::NETWORKS.iter().map(|n| n.name).collect::<Vec<_>>(),
            "bitcoin": state.bitcoin.is_some(),
            "solana": state.solana.is_some(),
            "tron": state.tron.is_some(),
        },
        "oracle_source": state.oracle.source_health().await,
        "supported_assets": SUPPORTED_ASSETS,
        "asset_count": SUPPORTED_ASSETS.len(),
        "rate_limit_per_min": state.config.rate_limit_per_min,
    })))
}

// ------------------------------------------------------------------- keys --

#[derive(Deserialize)]
struct IssueKeyReq {
    tier: String,
}

/// `POST /v1/keys` — issue a merchant credential. The secret is shown ONCE.
///
/// Autonomous onboarding: `free` and `starter` are OPEN — anyone, anywhere,
/// self-serves without any token. Higher tiers carry the operator's pricing,
/// so they need either the `X-Admin-Token` (set `PAYPHONE_ADMIN_TOKEN`) or —
/// tokenless and worldwide — an on-chain payment to the treasury via
/// `POST /v1/tiers/activate`.
async fn issue_key(State(state): Ctx, headers: HeaderMap, body: axum::body::Bytes) -> ApiResult<Response> {
    guard(&state, "keys")?;
    let req: IssueKeyReq = parse_body(&body)?;
    let tier = Tier::parse(&req.tier)?;

    // Open tiers skip the gate entirely; paid tiers stay operator-gated here
    // (the tokenless payment path lives in /v1/tiers/activate).
    if !matches!(tier, Tier::Free | Tier::Starter) {
        if let Ok(admin) = std::env::var("PAYPHONE_ADMIN_TOKEN") {
            let provided = headers
                .get("x-admin-token")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if provided != admin {
                return Err(AppError::forbidden(
                    "admin token required for this tier — or unlock it autonomously via POST /v1/tiers/activate (on-chain payment to the treasury)",
                ));
            }
        }
    }
    let (pk, sk) = keys::issue_key(&state.config.master_key, tier);
    let fee = fees::for_tier(tier.as_str());
    Ok(ok_created(json!({
        "public_key": pk,
        "secret_key": sk,
        "tier": tier.as_str(),
        "fee_bps": fee.map(|f| f.bps).unwrap_or(150),
        "warning": "store this secret in your vault now — it cannot be retrieved again",
    })))
}

// ------------------------------------------------------------------ tiers --

#[derive(Deserialize)]
struct ActivateTierReq {
    tier: String,
    network: String,
    tx_hash: String,
}

/// What the chain said about a tier-activation payment.
struct ActivationProof {
    payer: String,
    asset: String,
    qty: String,
    usd_cents: f64,
    confirmations: u64,
}

/// `GET /v1/tiers` — the public tier catalog: which tiers are open to the
/// whole world, which unlock themselves via on-chain payment, at what price.
/// Full transparency — the rules are the API.
async fn list_tiers(State(state): Ctx) -> ApiResult<Response> {
    guard(&state, "tiers")?;
    let purchasable = state.config.treasury.is_some();
    let treasury_note = if purchasable {
        "treasury configured — autonomous activation enabled"
    } else {
        "PAYPHONE_TREASURY_ADDRESS unset — paid tiers require the admin token"
    };
    let rows: Vec<Value> = fees::SCHEDULE
        .iter()
        .map(|t| {
            let open = matches!(t.tier, "free" | "starter");
            let price = state.config.tier_price(t.tier);
            let issuance = if open {
                "open"
            } else if purchasable && price.is_some() {
                "on-chain payment"
            } else {
                "admin token"
            };
            json!({
                "tier": t.tier,
                "fee_bps": t.bps,
                "included_volume_usd_cents": t.included_volume_usd_cents,
                "max_invoices_per_month": if t.max_invoices_per_month == u64::MAX {
                    json!("unlimited")
                } else {
                    json!(t.max_invoices_per_month)
                },
                "features": t.features,
                "issuance": issuance,
                "price_usd_cents": price,
            })
        })
        .collect();
    Ok(ok(json!({
        "tiers": rows,
        "treasury": state.config.treasury,
        "rules": {
            "open_tiers": ["free", "starter"],
            "how_to_upgrade": "Pay the tier's USD value — any supported asset, any supported EVM network — to the treasury address, then POST /v1/tiers/activate with {tier, network, tx_hash}. The engine verifies the payment on-chain and returns the new key.",
            "valuation": "stablecoins at parity; other assets at the live oracle rate; the payment must cover the full price",
            "confirmations": "each network's standard confirmation policy (see /v1/chains)",
            "single_use": "one tx_hash unlocks one tier exactly once",
            "fallback": "the admin token still issues any tier (operator override)",
        },
        "notes": [
            treasury_note,
            "activation proofs are EVM-only in v1 (bitcoin/solana/tron pending)",
        ],
    })))
}

/// Verify the on-chain payment behind a tier activation: the transaction
/// must be mined, successful, addressed to the treasury (native path) or
/// carry an ERC-20 `Transfer` to it (token path), carry the network's
/// standard confirmation depth, and be worth the tier's price at the live
/// oracle rate. Every failure says exactly what to fix — nobody sane should
/// have to guess.
async fn verify_activation_payment(
    state: &AppState,
    tier: Tier,
    network: &str,
    tx_hash: &str,
    treasury: &str,
    price_cents: u64,
) -> ApiResult<ActivationProof> {
    let spec = registry::find(network)
        .ok_or_else(|| AppError::bad_request(format!("unknown network '{network}'")))?;
    let evm = state
        .evm
        .as_ref()
        .ok_or_else(|| AppError::unavailable("EVM adapter unavailable"))?;

    let (tx, receipt, confirmations) = evm.transaction_with_receipt(network, tx_hash).await?;

    let receipt = receipt.ok_or_else(|| {
        AppError::bad_request("payment seen but not yet mined — wait a few seconds and retry")
    })?;
    let status = crate::chains::evm::parse_hex_quantity(receipt["status"].as_str().unwrap_or("0x1"))
        .unwrap_or(1);
    if status != 1 {
        return Err(AppError::bad_request(
            "this transaction reverted on-chain — the payment never happened",
        ));
    }
    if confirmations < spec.confirmations {
        return Err(AppError::bad_request(format!(
            "payment detected but {confirmations}/{} confirmations — retry in a minute",
            spec.confirmations
        )));
    }

    let treasury_l = treasury.to_lowercase();
    let native_qty = tx["value"]
        .as_str()
        .and_then(crate::chains::evm::parse_hex_quantity)
        .unwrap_or(0);

    let (asset, qty_base, decimals) = if native_qty > 0 {
        // Native path: the tx itself moves the chain's coin to the treasury.
        let to = tx["to"].as_str().map(|s| s.to_lowercase()).unwrap_or_default();
        if to != treasury_l {
            return Err(AppError::bad_request(format!(
                "recipient mismatch — this transaction sends native {} to {to} but the treasury is {treasury_l}",
                spec.native
            )));
        }
        (spec.native.to_string(), native_qty, 18u8)
    } else {
        // Token path: the tx calls a token contract; the payment is the
        // largest `Transfer` log inside this transaction that lands on the
        // treasury. Unlisted tokens are named, not guessed at.
        let logs = receipt["logs"].as_array().cloned().unwrap_or_default();
        let mut best: Option<(String, u128, u8)> = None;
        for log in &logs {
            let Some((qty, _, _)) = crate::chains::evm::decode_transfer(log) else { continue };
            let topics = log["topics"].as_array().cloned().unwrap_or_default();
            if topics.len() != 3 {
                continue;
            }
            let Some(to_addr) = crate::chains::evm::topic_to_address(topics[2].as_str().unwrap_or("")) else {
                continue;
            };
            if to_addr != treasury_l {
                continue;
            }
            let token_addr = log["address"].as_str().unwrap_or("");
            let Some(t) = registry::token_by_address(network, token_addr) else {
                return Err(AppError::bad_request(format!(
                    "this transaction pays with an unlisted token contract ({token_addr}) — pay in a listed asset (see /v1/chains)"
                )));
            };
            if best.as_ref().map(|(_, q, _)| qty > *q).unwrap_or(true) {
                best = Some((t.symbol.to_string(), qty, t.decimals));
            }
        }
        match best {
            Some(b) => b,
            None => {
                return Err(AppError::bad_request(format!(
                    "no transfer to the treasury ({treasury_l}) found in this transaction — send the payment directly to the treasury address"
                )))
            }
        }
    };

    let qty = crate::chains::evm::base_units_to_decimal(qty_base, decimals);
    let qty_f: f64 = qty.parse().unwrap_or(0.0);
    let rate = state.oracle.rate(&asset).await?;
    let paid_usd = qty_f * rate.usd;
    if paid_usd * 100.0 + 0.5 < price_cents as f64 {
        return Err(AppError::bad_request(format!(
            "underpaid: this payment is ≈ {paid_usd:.2} USD but the {} tier costs {:.2} USD (received {qty} {asset} on {network})",
            tier.as_str(),
            price_cents as f64 / 100.0
        )));
    }

    Ok(ActivationProof {
        payer: tx["from"].as_str().unwrap_or("unknown").to_string(),
        asset,
        qty,
        usd_cents: paid_usd * 100.0,
        confirmations,
    })
}

/// `POST /v1/tiers/activate` — the autonomous, worldwide path to a paid
/// tier. Pay the tier's USD value to the treasury on-chain (any supported
/// asset, any EVM network), hand the engine the tx hash, and it verifies
/// the payment and returns a fresh key at that tier. No admin token, no
/// human in the loop, no waiting for office hours. The admin token keeps
/// working as the operator override (see `POST /v1/keys`).
async fn activate_tier(State(state): Ctx, body: axum::body::Bytes) -> ApiResult<Response> {
    guard(&state, "tiers")?;
    let req: ActivateTierReq = parse_body(&body)?;
    let tier = Tier::parse(&req.tier)?;

    if matches!(tier, Tier::Free | Tier::Starter) {
        return Err(AppError::bad_request(format!(
            "'{}' is an open tier — no payment needed: POST /v1/keys with {{\"tier\":\"{}\"}}",
            tier.as_str(),
            tier.as_str()
        )));
    }
    let treasury = state.config.treasury.clone().ok_or_else(|| {
        AppError::unavailable(
            "this node has no treasury configured (PAYPHONE_TREASURY_ADDRESS) — paid tiers are admin-issued only",
        )
    })?;
    let price_cents = state.config.tier_price(tier.as_str()).ok_or_else(|| {
        AppError::bad_request(format!("tier '{}' has no activation price", tier.as_str()))
    })?;

    let network = req.network.trim().to_lowercase();
    if !state.config.evm_network_available(&network) {
        return Err(AppError::bad_request(format!(
            "activation payments run on EVM networks — valid: {}",
            registry::NETWORKS.iter().map(|n| n.name).collect::<Vec<_>>().join(", ")
        )));
    }

    let raw = req.tx_hash.trim().to_lowercase();
    let tx_hash = if raw.starts_with("0x") { raw } else { format!("0x{raw}") };
    if tx_hash.len() != 66 || !tx_hash[2..].chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(AppError::bad_request(
            "tx_hash must be a 32-byte transaction hash (0x + 64 hex characters)",
        ));
    }
    let replay_key = format!("{network}:{tx_hash}");
    {
        let mut used = state.tier_used_tx.lock().unwrap();
        if used.contains(&replay_key) {
            return Err(AppError::bad_request(
                "this transaction was already used to activate a tier — one payment unlocks one tier, once",
            ));
        }
        // Reserve through verification; released on failure so honest
        // retries (pending → mined, typo corrections) still work, while a
        // concurrent double-submit can never double-issue from one payment.
        used.insert(replay_key.clone());
    }

    let proof =
        match verify_activation_payment(&state, tier, &network, &tx_hash, &treasury, price_cents).await {
            Ok(p) => p,
            Err(e) => {
                state.tier_used_tx.lock().unwrap().remove(&replay_key);
                return Err(e);
            }
        };

    let (pk, sk) = keys::issue_key(&state.config.master_key, tier);
    let fee_bps = fees::for_tier(tier.as_str()).map(|f| f.bps).unwrap_or(150);
    Ok(ok_created(json!({
        "public_key": pk,
        "secret_key": sk,
        "tier": tier.as_str(),
        "fee_bps": fee_bps,
        "warning": "store this secret in your vault now — it cannot be retrieved again",
        "activation": {
            "network": network,
            "tx_hash": tx_hash,
            "payer": proof.payer,
            "asset": proof.asset,
            "qty": proof.qty,
            "usd_value_cents": proof.usd_cents as u64,
            "price_usd_cents": price_cents,
            "confirmations": proof.confirmations,
        },
    })))
}

// --------------------------------------------------------------- invoices --

#[derive(Deserialize)]
pub(crate) struct CreateInvoiceReq {
    /// Amount in USD cents (integer minor units — floats are forbidden).
    pub(crate) amount_usd_cents: u64,
    /// Asset the payer sends, e.g. USDC, ETH, BTC, SOL, TRX.
    #[serde(default = "default_asset")]
    pub(crate) asset: String,
    /// `simnet` (demo) | `evm` | `bitcoin` | `solana` | `tron`.
    /// EMPTY = auto-route: the asset catalog picks the default settlement
    /// venue (BTC→bitcoin, SOL→solana, USDC→evm/base, …).
    #[serde(default)]
    pub(crate) chain: String,
    /// Network within the chain (`base`, `ethereum`, `mainnet`, …).
    /// EMPTY = the venue's default.
    #[serde(default)]
    pub(crate) network: String,
    /// Merchant-owned receiving address (non-custodial).
    pub(crate) wallet: String,
    /// ERC-20/SPL/TRC-20 contract override (empty = registry-resolved).
    #[serde(default)]
    pub(crate) token_address: String,
    /// Free-text description (hashed into the token, never stored raw).
    #[serde(default)]
    pub(crate) description: String,
    /// Invoice TTL override.
    pub(crate) ttl_secs: Option<u64>,
    /// Merchant webhook endpoint for this invoice's events.
    #[serde(default)]
    pub(crate) webhook_url: String,
}

fn default_asset() -> String { "USDC".into() }

/// `POST /v1/invoices` — create a stateless invoice.
///
/// The merchant names **what** (asset + amount + wallet); the engine decides
/// **where**: an omitted `chain`/`network` auto-routes through the asset
/// catalog (`BTC` → bitcoin/mainnet, `SOL` → solana/mainnet, `USDC` →
/// evm/base, `ARB` → evm/arbitrum, …). Every asset resolution below is
/// registry-driven and verified at registry build time.
async fn create_invoice(
    State(state): Ctx,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let ctx = require_auth(&state, &headers, "POST", "/v1/invoices", &body)?;
    guard(&state, &ctx.public_key)?;
    let req: CreateInvoiceReq = parse_body(&body)?;
    let payload = build_invoice_payload(&state, &ctx, req, &headers).await?;
    Ok(ok_created(payload))
}

/// Shared invoice-building core — validation → chain routing → settlement
/// resolution → balance baseline → rate-locked pricing → token signing.
/// Used by `POST /v1/invoices` (merchant keys) and by the connector
/// universal receiver (`POST /v1/connect/payments`, client credentials), so
/// every payment request in the system gets identical treatment: same fees,
/// same auto-routing, same non-custodial address semantics.
pub(crate) async fn build_invoice_payload(
    state: &AppState,
    ctx: &MerchantContext,
    req: CreateInvoiceReq,
    headers: &HeaderMap,
) -> ApiResult<Value> {
    // ---- validation ------------------------------------------------------
    if req.amount_usd_cents == 0 || req.amount_usd_cents > 1_000_000_000_00 {
        return Err(AppError::bad_request("amount_usd_cents must be 1..=100,000,000,000"));
    }
    let asset = req.asset.trim().to_uppercase();
    if asset.is_empty() {
        return Err(AppError::bad_request("asset required"));
    }

    // ---- chain & network routing (asset catalog drives the default) -------
    let (chain_name, network) = if req.chain.trim().is_empty() {
        let spec = registry::find_asset(&asset).ok_or_else(|| AppError::bad_request(format!(
            "unknown asset '{asset}' — the full catalog is at GET /v1/assets"
        )))?;
        if spec.default_chain == "none" {
            return Err(AppError::bad_request(format!(
                "asset '{asset}' is priced for quotes but not yet settleable — \n                 settleable alternatives are listed in GET /v1/assets"
            )));
        }
        (spec.default_chain.to_string(), spec.default_network.to_string())
    } else {
        let network = req.network.trim().to_string();
        // Default network per chain kind when omitted.
        let net = if network.is_empty() {
            match ChainKind::parse(&req.chain)? {
                ChainKind::Simnet => "simnet".to_string(),
                ChainKind::Evm => registry::find_asset(&asset)
                    .filter(|a| a.default_chain == "evm")
                    .map(|a| a.default_network.to_string())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "base".to_string()),
                ChainKind::Bitcoin | ChainKind::Solana | ChainKind::Tron | ChainKind::Stellar => "mainnet".to_string(),
            }
        } else {
            network
        };
        (req.chain.trim().to_string(), net)
    };
    let kind = ChainKind::parse(&chain_name)?;
    let network = if network.eq_ignore_ascii_case("mainnet") && kind == ChainKind::Evm {
        // Legacy alias: "mainnet" means Ethereum canonical on EVM chains.
        "ethereum".to_string()
    } else {
        network
    };
    state.coordinator.ensure_chain_available(kind, &network, state.config.simnet_enabled)?;
    phone::validate_wallet(kind.as_str(), &req.wallet)?;

    // ---- asset settlement resolution (per chain kind) ----------------------
    // Answers: which contract watches the money, and what precision counts it?
    let (token_address, decimals): (String, u8) = match kind {
        ChainKind::Simnet => (String::new(), crate::oracle::decimals(&asset)),
        ChainKind::Evm => {
            let mut token_address = req.token_address.clone();
            if token_address.is_empty() {
                match registry::resolve_token(&network, &asset) {
                    Some(t) => token_address = t.address.to_string(),
                    None => {
                        let is_native = registry::find(&network)
                            .map(|n| n.native.eq_ignore_ascii_case(&asset))
                            .unwrap_or(false);
                        if !is_native {
                            let opts = registry::settleable_networks(&asset)
                                .iter()
                                .map(|(_, n)| *n)
                                .collect::<Vec<_>>()
                                .join(", ");
                            return Err(AppError::bad_request(format!(
                                "asset '{asset}' is not settleable on network '{network}' — try: {opts} (see GET /v1/assets)"
                            )));
                        }
                    }
                }
            }
            let dp = if token_address.is_empty() {
                registry::native_decimals(&network)
            } else {
                registry::token_by_address(&network, &token_address)
                    .or_else(|| registry::resolve_token(&network, &asset))
                    .map(|t| t.decimals)
                    .ok_or_else(|| AppError::bad_request(
                        "unknown ERC-20 decimals for the supplied token_address — register it in the chain registry",
                    ))?
            };
            (token_address, dp)
        }
        ChainKind::Bitcoin => {
            if asset != "BTC" {
                return Err(AppError::bad_request(format!(
                    "bitcoin settles in native 'BTC' only — '{asset}' is not settleable there"
                )));
            }
            (String::new(), 8)
        }
        ChainKind::Solana => {
            let mint = registry::resolve_offchain_token("solana", &asset);
            match (asset.as_str(), mint, req.token_address.is_empty()) {
                (_, Some(t), true) => (t.address.to_string(), t.decimals),
                (_, None, true) if asset == "SOL" => (String::new(), 9),
                (_, None, true) => return Err(AppError::bad_request(format!(
                    "asset '{asset}' is not settleable on solana — settleable: SOL, USDC"
                ))),
                _ => (req.token_address.clone(), 6), // custom SPL mint override
            }
        }
        ChainKind::Tron => {
            let contract = registry::resolve_offchain_token("tron", &asset);
            match (asset.as_str(), contract, req.token_address.is_empty()) {
                (_, Some(t), true) => (t.address.to_string(), t.decimals),
                (_, None, true) if asset == "TRX" => (String::new(), 6),
                (_, None, true) => return Err(AppError::bad_request(format!(
                    "asset '{asset}' is not settleable on tron — settleable: TRX, USDT"
                ))),
                _ => (req.token_address.clone(), 6), // custom TRC-20 override
            }
        }
        ChainKind::Stellar => {
            let issued = registry::resolve_offchain_token("stellar", &asset);
            match (asset.as_str(), issued, req.token_address.is_empty()) {
                (_, Some(t), true) => (t.address.to_string(), t.decimals),
                (_, None, true) if asset == "XLM" => (String::new(), 7),
                (_, None, true) => return Err(AppError::bad_request(format!(
                    "asset '{asset}' is not settleable on stellar — settleable: XLM, USDC"
                ))),
                // Custom issuer override: any valid `G…` issuer + alnum code.
                // Counts in stroops (7dp) — Stellar's native precision.
                _ => {
                    if crate::chains::stellar::StellarAsset::from_parts(&asset, &req.token_address).is_none() {
                        return Err(AppError::bad_request(format!(
                            "token_address '{0}' is not a valid Stellar issuer for asset '{1}'",
                            req.token_address, asset
                        )));
                    }
                    (req.token_address.clone(), 7)
                }
            }
        }
    };

    // ---- fee & address ----------------------------------------------------
    let bps = fees::for_tier(ctx.tier.as_str()).map(|t| t.bps).unwrap_or(150);
    let address = match kind {
        ChainKind::Simnet => phone::simnet_invoice_address(
            &format!("{}|{}", ctx.public_key, rand_hex(6)), &state.config.signing_key),
        // Real chains: the merchant's own receiving address, non-custodial.
        _ => req.wallet.clone(),
    };

    // ---- baseline balance + observation window (stateless matching) -------
    let (base_qty, birth_block) = match kind {
        ChainKind::Simnet => (0u128, 0u64), // unique address per invoice
        ChainKind::Evm => {
            let evm = state.evm.as_ref()
                .ok_or_else(|| AppError::unavailable("no EVM RPC configured"))?;
            let token = if token_address.is_empty() {
                None
            } else {
                Some(crate::chains::evm::Erc20 {
                    address: token_address.clone(),
                    decimals,
                })
            };
            // One round-trip each: tip marks the observation window start,
            // the balance snapshot powers native-asset delta matching.
            let tip = evm.block_number(&network).await?;
            let bal = evm.balance(&network, &req.wallet, token.as_ref()).await?;
            (bal, tip)
        }
        ChainKind::Bitcoin => {
            let btc = state.bitcoin.as_ref()
                .ok_or_else(|| AppError::unavailable("no Bitcoin API configured"))?;
            // Confirmed-balance baseline + birth height for the receipt window.
            let bal = btc.confirmed_balance(&req.wallet).await?;
            let tip = btc.tip_height().await?;
            (bal, tip)
        }
        ChainKind::Solana => {
            let sol = state.solana.as_ref()
                .ok_or_else(|| AppError::unavailable("no Solana RPC configured"))?;
            let bal = if token_address.is_empty() {
                sol.balance_lamports(&req.wallet).await?
            } else {
                sol.balance_spl(&req.wallet, &token_address).await?
            };
            (bal, 0) // balance-delta needs no birth marker
        }
        ChainKind::Tron => {
            let tron = state.tron.as_ref()
                .ok_or_else(|| AppError::unavailable("no Tron API configured"))?;
            if token_address.is_empty() {
                let bal = tron.balance_sun(&req.wallet).await?;
                (bal, 0)
            } else {
                // Event-sum model: baseline = confirmed transfers already on
                // the address, so only *new* payments count as observed.
                let (baseline, _) = tron
                    .confirmed_transfers_to(&req.wallet, &token_address, 2)
                    .await?;
                (baseline, 0)
            }
        }
        ChainKind::Stellar => {
            let st = state.stellar.as_ref()
                .ok_or_else(|| AppError::unavailable("no Stellar API configured"))?;
            if token_address.is_empty() {
                // Native XLM balance-delta — sees create_account AND payment.
                let bal = st.native_balance_stroops(&req.wallet).await?;
                (bal, 0)
            } else {
                // Issued-asset event-sum: baseline = payments already on the
                // address for this exact code+issuer pair.
                let asset_pair = crate::chains::stellar::StellarAsset::from_parts(&asset, &token_address)
                    .ok_or_else(|| AppError::bad_request(
                        "invalid Stellar asset pair (code, issuer)"
                    ))?;
                let (baseline, _) = st.asset_payments_to(&req.wallet, &asset_pair, 2).await?;
                (baseline, 0)
            }
        }
    };

    // ---- pricing (rate-locked at the chain's own precision) ----------------
    let rate = state.oracle.rate(&asset).await?;
    let qte = invoice::expected_qty_dp(req.amount_usd_cents, rate.usd, decimals);
    let asset_amount = crate::chains::evm::base_units_to_decimal(qte, decimals);

    let ttl = req.ttl_secs.unwrap_or(state.config.invoice_ttl_secs).clamp(60, 86_400);
    let invoice = Invoice {
        v: 1,
        id: format!("inv_{}", rand_hex(8)),
        mid: ctx.public_key.clone(),
        tier: ctx.tier.as_str().to_string(),
        amount_minor: req.amount_usd_cents,
        currency: "USD".into(),
        asset,
        chain: kind.as_str().to_string(),
        network: network.clone(),
        address,
        token_address,
        description_hash: invoice::hash_description(&req.description),
        fee_bps: bps,
        base_qty,
        qte,
        iat: now_secs(),
        exp: now_secs() + ttl,
        nce: rand_hex(6),
        whu: req.webhook_url.clone(),
        birth_block,
    };
    let token = sign_token(&state.config.signing_key, &invoice)?;
    let base = checkout_base(&state, &headers);
    let payment_url = format!("{base}/#/pay/{}?t={token}", invoice.id);

    let fb = fee_breakdown(&invoice);
    // Revenue engine, made concrete: when the operator configured a treasury
    // (`PAYPHONE_TREASURY_ADDRESS`), every invoice names the fee recipient and
    // the exact fee quantity — priced at the rate locked into this invoice —
    // so the fee line can be settled as transparently as the payment itself.
    let fee_recipient = state.config.treasury.as_ref().map(|addr| {
        let fee_qty = invoice::fee_qty_for(&invoice);
        json!({
            "address": addr,
            "asset": invoice.asset,
            "network": invoice.network,
            "fee_qty": fee_qty.to_string(),
            "fee_amount_decimal": crate::chains::evm::base_units_to_decimal(fee_qty, decimals),
        })
    });
    Ok(json!({
        "invoice": invoice,
        "token": token,
        "payment_url": payment_url,
        "checkout_path": format!("/#/pay/{}?t={token}", invoice.id),
        "rate": rate,
        "asset_amount": asset_amount,
        "fee": fb,
        "fee_recipient": fee_recipient,
        "ttl_secs": ttl,
    }))
}

/// `GET /v1/invoices/:id?token=…` — live status, observed straight from the chain.
async fn get_invoice(
    State(state): Ctx,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Response> {
    let token = q.get("token").ok_or_else(|| AppError::bad_request("token query parameter required"))?;
    let inv = verify_token(&state.config.signing_key, token)?;
    if inv.id != id {
        return Err(AppError::bad_request("token does not belong to this invoice id"));
    }
    guard(&state, &format!("inv:{}", inv.mid))?;

    let observation = state.coordinator.observe(&inv).await?;
    let now = now_secs();
    let status = resolve_status(&inv, observation.observed_qty, now);

    // Poll-driven event emission (v1): fire webhook on transitions.
    if status != InvoiceStatus::Pending {
        let event = match status {
            InvoiceStatus::Paid => "invoice.paid",
            InvoiceStatus::Underpaid => "invoice.underpaid",
            InvoiceStatus::Expired => "invoice.expired",
            InvoiceStatus::Pending => unreachable!(),
        };
        webhooks::spawn_emit(
            &state.config,
            Some(&inv.whu),
            event,
            &inv.id,
            json!({
                "status": status.as_str(),
                "observed_qty": observation.observed_qty.to_string(),
                "chain": inv.chain,
                "asset": inv.asset,
            }),
        );
    }

    let rate = state.oracle.rate(&inv.asset).await.ok();
    // Fee destination for this invoice (display decimals mirror the
    // settlement resolution used at creation; `fee_qty` is the exact,
    // rate-locked quantity — the settlement truth in base units).
    let fee_decimals: u8 = if inv.token_address.is_empty() {
        match inv.chain.as_str() {
            "bitcoin" => 8,
            "solana" => 9,
            "tron" => 6,
            "stellar" => 7,
            "simnet" => crate::oracle::decimals(&inv.asset),
            _ => registry::native_decimals(&inv.network),
        }
    } else if matches!(inv.chain.as_str(), "solana" | "tron" | "stellar") {
        registry::resolve_offchain_token(&inv.chain, &inv.asset)
            .map(|t| t.decimals)
            // Custom-issuer fallback: Stellar assets are always stroops.
            .unwrap_or(if inv.chain == "stellar" { 7 } else { 6 })
    } else {
        registry::resolve_token(&inv.network, &inv.asset)
            .map(|t| t.decimals)
            .unwrap_or(18)
    };
    let fee_recipient = state.config.treasury.as_ref().map(|addr| {
        let fee_qty = invoice::fee_qty_for(&inv);
        json!({
            "address": addr,
            "asset": inv.asset,
            "network": inv.network,
            "fee_qty": fee_qty.to_string(),
            "fee_amount_decimal": crate::chains::evm::base_units_to_decimal(fee_qty, fee_decimals),
        })
    });
    let with_status = InvoiceWithStatus {
        invoice: inv.clone(),
        status: status.clone(),
        observed_qty: observation.observed_qty,
        seconds_left: inv.seconds_left(now),
    };
    // Token holders (payers) can read the invoice — the merchant's webhook
    // endpoint is the merchant's business, not the payer's. (The token itself
    // embeds it; stripping it here removes the free API-level read.)
    let mut with_status = with_status;
    with_status.invoice.whu = String::new();
    Ok(ok(json!({
        "invoice": with_status,
        "fee": fee_breakdown(&inv),
        "fee_recipient": fee_recipient,
        "rate": rate,
        "asset_amount": rate.as_ref().map(|r| asset_amount_string(inv.amount_minor, r.usd)).unwrap_or_default(),
        "receipts": observation.receipts,
        "remaining_qty": inv.remaining_qty(observation.observed_qty).to_string(),
        "demo_mode": state.config.demo_mode,
    })))
}

// ----------------------------------------------------------------- chains --

/// `GET /v1/chains` — the live multi-network capability sheet.
///
/// Every registered mainnet with its verified chain id, settleable tokens,
/// confirmation policy, explorer and a cached RPC liveness probe. This is
/// both operator diagnostics and the public "what can I settle in" answer.
async fn list_chains(State(state): Ctx) -> ApiResult<Response> {
    const PROBE_TTL_SECS: u64 = 60;
    let now = now_secs();
    let mut networks = Vec::new();

    for net in crate::chains::registry::NETWORKS {
        // Probe from cache; on miss, ask the chain for its real chain id.
        let cached = {
            let cache = state.chain_probe.lock().unwrap();
            cache.get(net.name).and_then(|(v, at)| {
                if now.saturating_sub(*at) < PROBE_TTL_SECS {
                    Some(v.clone())
                } else {
                    None
                }
            })
        };
        let probe = match cached {
            Some(p) => p,
            None => {
                let p = match state.evm.as_ref() {
                    Some(evm) => match evm.chain_id(net.name).await {
                        Ok(id) => json!({
                            "rpc_live": true,
                            "chain_id_reported": id,
                            "chain_id_matches": id == net.chain_id,
                        }),
                        Err(e) => json!({ "rpc_live": false, "error": e.to_string() }),
                    },
                    None => json!({ "rpc_live": false, "error": "evm adapter unavailable" }),
                };
                state
                    .chain_probe
                    .lock()
                    .unwrap()
                    .insert(net.name.to_string(), (p.clone(), now));
                p
            }
        };

        let rpc_source = state
            .config
            .evm_rpcs
            .iter()
            .find(|(n, _url)| n == net.name)
            .map(|(_, url)| {
                if url == net.public_rpcs[0] {
                    "default-public"
                } else {
                    "custom"
                }
            })
            .unwrap_or("unconfigured");

        networks.push(json!({
            "name": net.name,
            "kind": "evm",
            "chain_id": net.chain_id,
            "native_asset": net.native,
            "settleable_tokens": net.tokens.iter().map(|t| json!({
                "symbol": t.symbol,
                "address": t.address,
                "decimals": t.decimals,
            })).collect::<Vec<_>>(),
            "confirmations_required": net.confirmations,
            "explorer_tx": net.explorer_tx,
            "rpc_source": rpc_source,
            "probe": probe,
        }));
    }

    // ---- non-EVM watch-only mainnets ---------------------------------------
    for c in registry::OFFCHAIN_CHAINS {
        let probe = {
            let cached = {
                let cache = state.chain_probe.lock().unwrap();
                cache.get(c.chain).and_then(|(v, at)| {
                    if now.saturating_sub(*at) < PROBE_TTL_SECS {
                        Some(v.clone())
                    } else {
                        None
                    }
                })
            };
            match cached {
                Some(p) => p,
                None => {
                    let p = match c.chain {
                        "bitcoin" => match state.bitcoin.as_ref() {
                            Some(b) => match b.tip_height().await {
                                Ok(h) => json!({ "rpc_live": true, "tip_height": h }),
                                Err(e) => json!({ "rpc_live": false, "error": e.to_string() }),
                            },
                            None => json!({ "rpc_live": false, "error": "bitcoin adapter unavailable" }),
                        },
                        "solana" => match state.solana.as_ref() {
                            Some(s) => match s.slot().await {
                                Ok(slot) => json!({ "rpc_live": true, "slot": slot }),
                                Err(e) => json!({ "rpc_live": false, "error": e.to_string() }),
                            },
                            None => json!({ "rpc_live": false, "error": "solana adapter unavailable" }),
                        },
                        "tron" => match state.tron.as_ref() {
                            Some(t) => match t.block_number().await {
                                Ok(b) => json!({ "rpc_live": true, "block": b }),
                                Err(e) => json!({ "rpc_live": false, "error": e.to_string() }),
                            },
                            None => json!({ "rpc_live": false, "error": "tron adapter unavailable" }),
                        },
                        "stellar" => match state.stellar.as_ref() {
                            Some(s) => match s.latest_ledger().await {
                                Ok(l) => json!({ "rpc_live": true, "ledger": l }),
                                Err(e) => json!({ "rpc_live": false, "error": e.to_string() }),
                            },
                            None => json!({ "rpc_live": false, "error": "stellar adapter unavailable" }),
                        },
                        _ => json!({ "rpc_live": false, "error": "unknown chain" }),
                    };
                    state
                        .chain_probe
                        .lock()
                        .unwrap()
                        .insert(c.chain.to_string(), (p.clone(), now));
                    p
                }
            }
        };
        networks.push(json!({
            "name": c.name,
            "kind": c.chain,
            "chain_id": null,
            "native_asset": c.native,
            "settleable_tokens": c.tokens.iter().map(|t| json!({
                "symbol": t.symbol,
                "address": t.address,
                "decimals": t.decimals,
            })).collect::<Vec<_>>(),
            "confirmations_required": c.confirmations,
            "explorer_tx": match c.chain {
                "bitcoin" => "https://blockstream.info/tx/",
                "solana" => "https://solscan.io/tx/",
                "stellar" => "https://stellar.expert/explorer/public/tx/",
                _ => "https://tronscan.org/#/transaction/",
            },
            "rpc_source": "default-public",
            "probe": probe,
        }));
    }

    // Demo chain, kept last for clarity.
    if state.config.simnet_enabled {
        networks.push(json!({
            "name": "simnet",
            "kind": "simnet",
            "chain_id": null,
            "native_asset": "SIM",
            "settleable_tokens": [{ "symbol": "USDC", "address": "simnet-native", "decimals": 6 }],
            "confirmations_required": 0,
            "explorer_tx": null,
            "rpc_source": "built-in",
            "probe": { "rpc_live": true, "note": "built-in demo chain — no real funds" },
        }));
    }

    Ok(ok(json!({
        "networks": networks,
        "count": networks.len(),
        "note": "all networks except simnet are real mainnets; payments settle to merchant-owned wallets (non-custodial)",
    })))
}

// ----------------------------------------------------------------- assets --

/// `GET /v1/assets` — the full invoice-able asset catalog.
///
/// This is the machine-readable answer to "which crypto can I bill in?":
/// each row names the asset, its default settlement venue (used when an
/// invoice request omits `chain`/`network`) and every network where it can
/// actually settle. Quote-only majors are listed with `settleable: false`
/// so integrations can render them (and their roadmap status) honestly.
async fn list_assets(State(state): Ctx) -> ApiResult<Response> {
    guard(&state, "assets")?;
    let assets: Vec<Value> = registry::ASSET_CATALOG
        .iter()
        .map(|a| {
            let settle = registry::settleable_networks(a.symbol);
            json!({
                "symbol": a.symbol,
                "name": a.name,
                "decimals": a.decimals,
                "default_chain": a.default_chain,
                "default_network": a.default_network,
                "settleable": !settle.is_empty(),
                "settleable_networks": settle
                    .iter()
                    .map(|(c, n)| json!({ "chain": c, "network": n }))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    let settleable_count = assets
        .iter()
        .filter(|a| a["settleable"].as_bool().unwrap_or(false))
        .count();
    Ok(ok(json!({
        "assets": assets,
        "count": assets.len(),
        "settleable_count": settleable_count,
        "note": "invoice creation auto-routes to default_chain/default_network when 'chain' is omitted; quote-only assets settle nowhere yet",
    })))
}

// ------------------------------------------------------------------ rates --

/// `GET /v1/rates?assets=BTC,ETH,USDC`
async fn get_rates(
    State(state): Ctx,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Response> {
    let assets = q.get("assets").cloned().unwrap_or_else(|| "BTC,ETH,USDC".into());
    guard(&state, "rates")?;
    let rates = state.oracle.rates(&assets).await?;
    Ok(ok(json!({ "rates": rates })))
}

/// `GET /v1/quote?amount_usd_cents=2500&asset=USDC` — conversion quote with
/// the conversion spread (a PayPhone revenue line, shown transparently).
async fn get_quote(
    State(state): Ctx,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Response> {
    guard(&state, "quote")?;
    let amount: u64 = q
        .get("amount_usd_cents")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| AppError::bad_request("amount_usd_cents required"))?;
    let asset = q.get("asset").cloned().unwrap_or_else(|| "USDC".into()).to_uppercase();
    let spread_bps: u64 = q.get("spread_bps").and_then(|s| s.parse().ok()).unwrap_or(40).clamp(0, 500);

    let rate = state.oracle.rate(&asset).await?;
    let usd = amount as f64 / 100.0;
    let gross_qty = usd / rate.usd;
    let net_qty = gross_qty * (1.0 - spread_bps as f64 / 10_000.0);
    Ok(ok(json!({
        "amount_usd_cents": amount,
        "asset": asset,
        "rate_usd": rate.usd,
        "rate_source": rate.source,
        "spread_bps": spread_bps,
        "gross_qty": format!("{gross_qty:.6}"),
        "quoted_qty": format!("{net_qty:.6}"),
        "spread_cost_usd_cents": (amount as f64 * spread_bps as f64 / 10_000.0) as u64,
        "note": "spread funds instant-conversion liquidity operations",
    })))
}

// ------------------------------------------------------------------- fees --

/// `GET /v1/fees/schedule` — the public revenue model, full transparency.
/// Also names the live treasury (protocol fee recipient) when configured.
async fn fee_schedule(State(state): Ctx) -> ApiResult<Response> {
    guard(&state, "fees")?;
    Ok(ok(json!({
        "schedule": fees::SCHEDULE,
        "split": { "protocol_pct": fees::SPLIT.0, "referrer_pct": fees::SPLIT.1, "operations_pct": fees::SPLIT.2 },
        "treasury": state.config.treasury,
    })))
}

/// `GET /v1/fees/quote?amount_usd_cents=10000&tier=growth`
async fn fee_quote(
    State(state): Ctx,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Response> {
    guard(&state, "fees")?;
    let amount: u64 = q
        .get("amount_usd_cents")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| AppError::bad_request("amount_usd_cents required"))?;
    let tier = q.get("tier").cloned().unwrap_or_else(|| "growth".into());
    let bps = fees::for_tier(&tier).map(|t| t.bps).ok_or_else(|| AppError::bad_request("unknown tier"))?;
    Ok(ok(json!({ "fee": fees::compute(amount, bps, &tier) })))
}

// --------------------------------------------------------------- identity --

#[derive(Deserialize)]
struct PhoneReq {
    phone: String,
    #[serde(default)]
    default_country: Option<String>,
}

/// `POST /v1/identity/resolve` — phone number → chain identity.
async fn resolve_phone(
    State(state): Ctx,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let ctx = require_auth(&state, &headers, "POST", "/v1/identity/resolve", &body)?;
    guard(&state, &ctx.public_key)?;
    let req: PhoneReq = parse_body(&body)?;
    let e164 = phone::normalize_e164(&req.phone, req.default_country.as_deref())?;
    let hash = phone::phone_hash(&e164, &state.config.phone_pepper);
    let pid = phone::payphone_id(&hash);
    let sim_addr = phone::simnet_address(&hash, &state.config.signing_key);

    let registered = state.simnet.as_ref().and_then(|s| s.resolve(&hash));
    Ok(ok(json!({
        "payphone_id": pid,
        "phone_hash": hash,
        "masked_phone": mask_phone(&e164),
        "simnet_address": sim_addr,
        "registered": registered.is_some(),
        "wallet": registered.as_ref().map(|r| r.wallet.clone()),
        "registered_at": registered.as_ref().map(|r| r.registered_at),
        "privacy": "raw phone numbers are never logged or persisted — only this salted hash",
    })))
}

/// `POST /v1/identity/lookup` — PUBLIC, rate-limited phone → payment address
/// resolution for the PayPhone Wallet and third-party clients. Deliberately
/// narrower than `/v1/identity/resolve`: returns only what a payer needs to
/// pay — the derived PayPhone ID / deterministic simnet address and, when the
/// recipient registered one, their real payout wallet. No merchant auth
/// required (a consumer wallet holds no API keys); rate-limited per looked-up
/// number and the response carries no hash material.
#[derive(Deserialize)]
struct LookupReq {
    phone: String,
    #[serde(default)]
    default_country: Option<String>,
}

async fn lookup_phone(State(state): Ctx, body: axum::body::Bytes) -> ApiResult<Response> {
    let req: LookupReq = parse_body(&body)?;
    let e164 = phone::normalize_e164(&req.phone, req.default_country.as_deref())?;
    let hash = phone::phone_hash(&e164, &state.config.phone_pepper);
    // Per-number rate limit — cheap ops, and probing the same number in a
    // loop is throttled by the shared limiter budget.
    guard(&state, &format!("lookup:{}", hash))?;
    let pid = phone::payphone_id(&hash);
    let sim_addr = phone::simnet_address(&hash, &state.config.signing_key);
    let registered = state.simnet.as_ref().and_then(|s| s.resolve(&hash));
    Ok(ok(json!({
        "payphone_id": pid,
        "masked_phone": mask_phone(&e164),
        "simnet_address": sim_addr,
        "registered": registered.is_some(),
        "wallet": registered.as_ref().map(|r| r.wallet.clone()),
        "privacy": "raw phone numbers are never logged or persisted — only this salted hash",
    })))
}

// ---------------------------------------------------------------- wallet ---

// ------------------------------------------------------ guardian recovery ---

#[derive(Deserialize)]
struct GuardianRegisterReq {
    phone: String,
    #[serde(default)]
    default_country: Option<String>,
    address: String,
    recovery_code: String,
    envelope: String,
}

/// `POST /v1/wallet/recovery/register` — enroll a wallet in Guardian
/// recovery, the forgot-everything lifeline for non-technical users. The
/// client encrypts the wallet secret under a SEPARATE recovery passphrase
/// in the browser and uploads only that ciphertext, with the phone number
/// and a setup-time recovery code. The engine stores:
/// - the phone as its salted hash only (raw number never persisted),
/// - a peppered hash of the recovery code (never the code),
/// - the envelope as an opaque string it cannot decrypt.
///
/// Re-registering the same phone overwrites — a restored wallet re-enrolls
/// and the previous envelope becomes unreachable, by design. This keeps
/// every enrollment fresh and revocable by the only person who can produce
/// a valid claim.
async fn guardian_register(State(state): Ctx, body: axum::body::Bytes) -> ApiResult<Response> {
    let req: GuardianRegisterReq = parse_body(&body)?;
    let e164 = phone::normalize_e164(&req.phone, req.default_country.as_deref())?;
    let hash = phone::phone_hash(&e164, &state.config.phone_pepper);
    guard(&state, &format!("recovery-reg:{}", hash))?;

    let code = req.recovery_code.trim().to_string();
    if code.len() < 8 || code.len() > 128 {
        return Err(AppError::bad_request(
            "recovery code must be 8–128 characters — together with your phone and recovery passphrase it unlocks the backup",
        ));
    }
    let envelope = req.envelope.trim().to_string();
    if envelope.len() < 64 || envelope.len() > 8_192 {
        return Err(AppError::bad_request(
            "envelope must be 64–8192 bytes of client-encrypted material",
        ));
    }
    crate::phone::validate_wallet("evm", req.address.trim())?;

    let record = RecoveryRecord {
        address: req.address.trim().to_lowercase(),
        code_hash: phone::phone_hash(&code, &state.config.phone_pepper),
        envelope,
        created_at: now_secs(),
        claims: 0,
        last_claim: None,
    };
    state.recovery.lock().unwrap().insert(hash.clone(), record);
    Ok(ok_created(json!({
        "recovery_id": phone::payphone_id(&hash),
        "masked_phone": mask_phone(&e164),
        "registered": true,
        "zero_knowledge": "the engine holds ciphertext only — the recovery passphrase never left your device",
        "next": "write down BOTH the phone number and the recovery code; the backup needs all three secrets",
    })))
}

#[derive(Deserialize)]
struct GuardianClaimReq {
    phone: String,
    #[serde(default)]
    default_country: Option<String>,
    recovery_code: String,
}

/// `POST /v1/wallet/recovery/claim` — phone + recovery code → the encrypted
/// envelope. The passphrase check happens on the CLIENT (the engine never
/// sees the recovery passphrase; a wrong one yields an envelope that fails
/// to decrypt — indistinguishable from noise to this server). The mismatch
/// error is deliberately identical for a wrong phone and a wrong code, so
/// probing cannot learn which half is right. Claims are rate-limited per
/// phone hash and counted on the record.
async fn guardian_claim(State(state): Ctx, body: axum::body::Bytes) -> ApiResult<Response> {
    let req: GuardianClaimReq = parse_body(&body)?;
    let e164 = phone::normalize_e164(&req.phone, req.default_country.as_deref())?;
    let hash = phone::phone_hash(&e164, &state.config.phone_pepper);
    guard(&state, &format!("recovery-claim:{}", hash))?;
    let code = req.recovery_code.trim().to_string();

    let mismatch = || {
        AppError::not_found(
            "no recovery record matches this phone number and recovery code — check both, or restore from your 12-word phrase or backup file",
        )
    };
    let snapshot = state.recovery.lock().unwrap().get(&hash).cloned();
    let Some(record) = snapshot else { return Err(mismatch()) };
    if record.code_hash != phone::phone_hash(&code, &state.config.phone_pepper) {
        return Err(mismatch());
    }
    let claims = {
        let mut map = state.recovery.lock().unwrap();
        if let Some(rec) = map.get_mut(&hash) {
            rec.claims += 1;
            rec.last_claim = Some(now_secs());
            rec.claims
        } else {
            record.claims + 1
        }
    };
    Ok(ok(json!({
        "address": record.address,
        "envelope": record.envelope,
        "claims": claims,
        "note": "decrypt this envelope with your recovery passphrase — locally; the engine never sees it",
    })))
}

// ---------------------------------------------------------------- stellar --

#[derive(Deserialize)]
struct StellarBindReq {
    phone: String,
    #[serde(default)]
    default_country: Option<String>,
    address: String,
    /// Hex ed25519 signature over `payphone-stellar-bind-v1|{phone}|{address}`
    /// made with the account's secret — proof the caller CONTROLS this
    /// address. Without it anyone could repoint someone else's federation
    /// alias to a lookalike account; with it, only the key holder can.
    signature: String,
}

/// The exact bytes a Stellar bind must sign (mirrored by the console). A
/// versioned, pipe-delimited, length-unambiguous message — no JSON, so no
/// serialization ambiguity between languages.
fn stellar_bind_message(phone: &str, address: &str) -> Vec<u8> {
    format!("payphone-stellar-bind-v1|{phone}|{address}").into_bytes()
}

/// `POST /v1/stellar/bind` — publish the Stellar receiving account for a
/// phone identity. This is the write half of SEP-2 federation: afterwards,
/// `GET /v1/stellar/federation?q=<phone>*<any-domain>` resolves to the
/// account, so senders can pay `+1555…*payphone-div0.onrender.com` instead
/// of copying a 56-character `G…` string.
///
/// Authentication is the ed25519 proof-of-control signature, NOT merchant
/// keys: the person binding is the wallet's OWNER (a phone identity, not a
/// merchant), and possession of the account's secret key is exactly the
/// credential needed to point its money. The signature covers both the
/// phone and the address, so it cannot be replayed for any other pair.
/// Re-binding overwrites — repointing is always the key holder's power.
async fn stellar_bind(
    State(state): Ctx,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let req: StellarBindReq = parse_body(&body)?;
    let e164 = phone::normalize_e164(&req.phone, req.default_country.as_deref())?;
    let hash = phone::phone_hash(&e164, &state.config.phone_pepper);
    // Rate limit PER IDENTITY (never a shared bucket — one attacker must
    // not be able to exhaust everyone's ability to bind).
    guard(&state, &format!("bind:{}", hex::encode(Sha256::digest(hash.as_bytes()))))?;
    let pid = phone::payphone_id(&hash);
    let addr = req.address.trim().to_string();
    crate::phone::validate_wallet("stellar", &addr)?;

    // Proof of control: the ed25519 signature made with the account's own
    // secret key must verify against the account id. This is what makes the
    // alias table un-spoofable — binding is a capability of the KEY, not of
    // whoever happens to know the phone number.
    verify_stellar_bind_signature(&addr, &e164, &req.signature)?;

    state.stellar_bindings.lock().unwrap().insert(hash, addr.clone());
    Ok(ok_created(json!({
        "payphone_id": pid,
        "masked_phone": mask_phone(&e164),
        "stellar_address": addr,
        "federation": format!("{pid}*payphone"),
        "next": "senders can now resolve phone*domain aliases via GET /v1/stellar/federation",
    })))
}

/// Verify the bind signature: decode the account id strkey to its raw
/// ed25519 public key and check the hex signature over the canonical
/// message. Every failure mode is a 400 with a message that names what to
/// redo — never a bare 500.
fn verify_stellar_bind_signature(address: &str, e164: &str, sig_hex: &str) -> ApiResult<()> {
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    let pubkey_bytes = stellar_address_pubkey(address)
        .ok_or_else(|| AppError::bad_request("cannot decode Stellar account id"))?;
    let vk = VerifyingKey::from_bytes(&pubkey_bytes)
        .map_err(|_| AppError::bad_request("invalid ed25519 public key in account id"))?;
    let sig_bytes = hex::decode(sig_hex.trim().to_lowercase())
        .map_err(|_| AppError::bad_request("signature is not valid hex"))?;
    if sig_bytes.len() != 64 {
        return Err(AppError::bad_request("ed25519 signature must be 64 bytes of hex"));
    }
    let sig = Signature::from_bytes(
        sig_bytes
            .as_slice()
            .try_into()
            .map_err(|_| AppError::bad_request("ed25519 signature must be 64 bytes"))?,
    );
    let msg = stellar_bind_message(e164, address);
    vk.verify(&msg, &sig)
        .map_err(|_| AppError::bad_request(
            "bind signature does not verify — sign 'payphone-stellar-bind-v1|{phone}|{address}' with this account's secret",
        ))
}

/// Decode a `G…` strkey to its 32-byte ed25519 public key (base32 + CRC
/// already validated by [`crate::phone::is_valid_stellar_address`]).
fn stellar_address_pubkey(address: &str) -> Option<[u8; 32]> {
    if !crate::phone::is_valid_stellar_address(address) {
        return None;
    }
    const B32: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut out = [0u8; 35];
    let mut n = 0usize;
    for c in address.bytes() {
        let v = B32.iter().position(|&b| b == c)? as u32;
        acc = (acc << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out[n] = ((acc >> bits) & 0xff) as u8;
            n += 1;
        }
    }
    if n != 35 || bits != 0 {
        return None;
    }
    out[1..33].try_into().ok()
}

#[derive(Deserialize)]
struct FederationQuery {
    q: String,
    #[serde(default)]
    #[allow(dead_code)] // parsed for SEP-2 conformance; only `name` is resolved
    r#type: Option<String>,
}

/// `GET /v1/stellar/federation?q=<name>*<domain>&type=name` — the SEP-2
/// federation server. Unauthenticated by design (federation clients are
/// arbitrary wallets, not PayPhone merchants); rate-limited per query to
/// keep the free tier honest. Resolution accepts BOTH name forms:
/// - a phone number (digits, with or without the leading `+`),
/// - a `ph_…` PayPhone ID.
///
/// The domain part is accepted and ignored: federation aliases are
/// namespaced by whatever domain served the stellar.toml, but the binding
/// itself lives in this engine — wallets on any domain land in one table.
async fn stellar_federation(
    State(state): Ctx,
    Query(q): Query<FederationQuery>,
) -> ApiResult<Response> {
    let raw = q.q.trim();
    guard(&state, &format!("fed:{}", hex::encode(Sha256::digest(raw.as_bytes()))))?;

    let (name, _domain) = raw
        .split_once('*')
        .map(|(n, d)| (n.trim().to_string(), d.trim().to_lowercase()))
        .unwrap_or((raw.to_string(), "payphone".to_string()));
    if name.is_empty() {
        return Err(AppError::bad_request(
            "malformed federation query — expected name*domain (SEP-2)",
        ));
    }

    // Direct hash first (the common case: digits / +digits), then a
    // `ph_…` PayPhone-ID scan (the map is small and per-process).
    let resolved: Option<String> = if name.len() > 2 && name.chars().all(|c| c.is_ascii_digit() || c == '+') {
        let candidate = if name.starts_with('+') { name.clone() } else { format!("+{name}") };
        match phone::normalize_e164(&candidate, None) {
            Ok(e164) => {
                let hash = phone::phone_hash(&e164, &state.config.phone_pepper);
                state.stellar_bindings.lock().unwrap().get(&hash).cloned()
            }
            Err(_) => None,
        }
    } else if name.starts_with("ph_") {
        let map = state.stellar_bindings.lock().unwrap();
        map.iter()
            .find(|(hash, _)| phone::payphone_id(hash) == name)
            .map(|(_, addr)| addr.clone())
    } else {
        None
    };

    match resolved {
        Some(addr) if crate::phone::is_valid_stellar_address(&addr) => Ok(ok(json!({
            "stellar_address": addr,
            "memo_type": "none",
        }))),
        _ => Err(AppError::not_found(format!(
            "no Stellar account is bound to '{name}' — the identity can publish one via POST /v1/stellar/bind"
        ))),
    }
}

#[derive(Deserialize)]
struct ActivityQuery {
    network: String,
    address: String,
    /// Trailing look-back window in blocks (clamped 100..10 000). Default
    /// 1 500 ≈ 50 min on a 2 s-block rollup (OP/World Chain/Base), ~5 h on
    /// Ethereum, ~1.25 h on Polygon — always longer than an exchange
    /// withdrawal's "processing" phase.
    #[serde(default = "default_activity_window")]
    blocks: u64,
}

fn default_activity_window() -> u64 {
    1_500
}

/// Query parameters for the multi-network activity scan.
#[derive(Deserialize)]
struct AllActivityQuery {
    /// Lookback window in blocks (clamped 200..20 000 by the adapter).
    blocks: Option<u64>,
    /// `in` | `out` | `both` (default `both`).
    direction: Option<String>,
    /// Comma-separated network filter (default: every configured network).
    networks: Option<String>,
}

/// `GET /v1/wallet/activity` — PUBLIC incoming-transfer feed: the wallet's
/// "money radar". Everything that landed on `address` on `network` inside
/// the trailing window — every settleable token, real tx hashes, sender,
/// confirmation state and explorer links. This is the anti-anxiety feature:
/// a deposit from an exchange (OKX → WLD on OP Mainnet, say) shows up here
/// the moment it is on-chain, before the user has time to panic.
///
/// No auth — a consumer wallet holds no API keys (same posture as
/// `/v1/identity/lookup`); rate-limited per looked-up address; carries no
/// secrets and holds nothing — it only READS public chain data. Native-asset
/// deposits are covered by `native_balance` (they emit no Transfer logs).
async fn wallet_activity(State(state): Ctx, Query(q): Query<ActivityQuery>) -> ApiResult<Response> {
    let spec = registry::find(&q.network).ok_or_else(|| {
        AppError::bad_request(format!("unknown network '{}' — see GET /v1/chains", q.network))
    })?;
    crate::phone::validate_wallet("evm", &q.address)?;
    let window = q.blocks.clamp(100, 10_000);
    guard(&state, &format!("activity:{}", q.address.to_lowercase()))?;
    let evm = state
        .evm
        .as_ref()
        .ok_or_else(|| AppError::unavailable("no EVM RPC configured"))?;

    // Native balance stays visible even when token reads hiccup (empty
    // string = unreadable — the UI shows "—", never a fake zero).
    let native_balance = evm
        .balance(&q.network, &q.address, None)
        .await
        .map(|b| {
            crate::chains::evm::base_units_to_decimal(b, registry::native_decimals(&q.network))
        })
        .unwrap_or_default();

    let incoming = evm.incoming_transfers(&q.network, &q.address, window).await?;
    let incoming_count = incoming.len();
    Ok(ok(json!({
        "network": spec.name,
        "chain_id": spec.chain_id,
        "address": q.address,
        "window_blocks": window,
        "native_asset": spec.native,
        "native_balance": native_balance,
        "confirmations_required": spec.confirmations,
        "incoming": incoming,
        "incoming_count": incoming_count,
        "note": "every incoming transfer is read straight from the chain — funds move address-to-address and PayPhone never holds them",
    })))
}

/// `GET /v1/wallet/:address/activity` — PUBLIC full-visibility activity scan
/// (the superset of [`wallet_activity`]): one call fans out across EVERY
/// configured EVM network, scanning BOTH directions for ANY token via
/// topic-only `eth_getLogs` (adaptive chunks ride the RPC mesh). Each row
/// carries the network the transfer ACTUALLY landed on — the network the
/// sender used, not the one any UI picked — so “picked Optimism, sent on
/// World Chain” still shows the money with a Worldscan link.
/// Per-network gateway hiccups degrade to honest `notes`, never to hidden
/// transfers. Overlapping polls share a 5 s server-side cache.
async fn wallet_activity_all(State(state): Ctx, Path(address): Path<String>, Query(q): Query<AllActivityQuery>) -> ApiResult<Response> {
    guard(&state, &format!("activity-all:{}", address.to_lowercase()))?;
    let evm = state
        .evm
        .as_ref()
        .ok_or_else(|| AppError::unavailable("no EVM RPC configured"))?;
    let direction = crate::chains::evm::ActivityDirection::parse(q.direction.as_deref().unwrap_or("both"))
        .ok_or_else(|| AppError::bad_request("direction must be one of: in, out, both"))?;
    let networks: Option<Vec<String>> = q.networks.as_ref().map(|s| {
        s.split(',')
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect()
    });
    let payload = evm
        .address_activity(
            &address,
            q.blocks.unwrap_or(crate::chains::evm::DEFAULT_ACTIVITY_WINDOW),
            direction,
            networks.as_deref(),
        )
        .await?;
    Ok(ok(payload))
}

/// `GET /v1/wallet/:address/balances?network=<name>` — PUBLIC server-side
/// balance sheet: native + every settleable token on one network, read from
/// the engine's own RPC pool. The console's wallet used to read balances
/// from the browser (viem direct to public RPCs); a phone on a weak radio
/// or one throttled gateway turned that into "no balances readable" with no
/// recovery. Server-side reads remove that whole failure class. `network`
/// defaults to worldchain — the flagship chain of the phone-number loop.
async fn wallet_balances(State(state): Ctx, Path(address): Path<String>, Query(q): Query<BalancesQuery>) -> ApiResult<Response> {
    guard(&state, &format!("wallet-balances:{}", address.to_lowercase()))?;
    let evm = state
        .evm
        .as_ref()
        .ok_or_else(|| AppError::unavailable("no EVM RPC configured"))?;
    let network = q.network.as_deref().unwrap_or("worldchain").trim().to_lowercase();
    let payload = evm.address_balances(&address, &network).await?;
    Ok(ok(payload))
}

#[derive(Deserialize)]
struct BalancesQuery {
    network: Option<String>,
}

#[derive(Deserialize)]
struct RegisterReq {
    phone: String,
    wallet: String,
    #[serde(default)]
    default_country: Option<String>,
}

/// `POST /v1/identity/register` — bind a phone hash to a payout wallet.
async fn register_phone(
    State(state): Ctx,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let ctx = require_auth(&state, &headers, "POST", "/v1/identity/register", &body)?;
    guard(&state, &ctx.public_key)?;
    let req: RegisterReq = parse_body(&body)?;
    let e164 = phone::normalize_e164(&req.phone, req.default_country.as_deref())?;
    let hash = phone::phone_hash(&e164, &state.config.phone_pepper);
    let pid = phone::payphone_id(&hash);
    phone::validate_wallet("simnet", &req.wallet)?;

    let sim = state.simnet.as_ref().ok_or_else(|| AppError::unavailable("simnet disabled"))?;
    let block = sim.register(&hash, &req.wallet, &pid)?;
    Ok(ok_created(json!({
        "payphone_id": pid,
        "wallet": req.wallet,
        "tx": { "height": block.height, "hash": block.hash },
        "next": "payments to this PayPhone ID now route to the registered wallet",
    })))
}

#[derive(Deserialize)]
struct EscrowReq {
    phone: String,
    #[serde(default = "default_asset")]
    asset: String,
    amount_usd_cents: u64,
    #[serde(default)]
    default_country: Option<String>,
}

/// `POST /v1/identity/escrow` — pay a phone number that isn't registered yet.
/// Funds lock behind a claim code (delivered by SMS in production; returned
/// in the API response only in demo mode).
async fn create_escrow(
    State(state): Ctx,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let ctx = require_auth(&state, &headers, "POST", "/v1/identity/escrow", &body)?;
    guard(&state, &ctx.public_key)?;
    let req: EscrowReq = parse_body(&body)?;
    if req.amount_usd_cents == 0 || req.amount_usd_cents > 100_000_000_00 {
        return Err(AppError::bad_request("amount_usd_cents out of range"));
    }
    let e164 = phone::normalize_e164(&req.phone, req.default_country.as_deref())?;
    let hash = phone::phone_hash(&e164, &state.config.phone_pepper);
    let pid = phone::payphone_id(&hash);

    // 6-digit claim code. Journal stores only its hash.
    let code = format!("{:06}", rand::random::<u32>() % 1_000_000);
    let code_hash = hex::encode(Sha256::digest(code.as_bytes()));

    let sim = state.simnet.as_ref().ok_or_else(|| AppError::unavailable("simnet disabled"))?;
    let (escrow_id, block) = sim.escrow(&hash, &req.asset.to_uppercase(), req.amount_usd_cents, &code_hash, "payer")?;

    Ok(ok_created(json!({
        "escrow_id": escrow_id,
        "payphone_id": pid,
        "asset": req.asset.to_uppercase(),
        "amount_usd_cents": req.amount_usd_cents,
        "tx": { "height": block.height, "hash": block.hash },
        "claim_code": code,
        "claim_code_delivery": if state.config.demo_mode {
            "DEMO: returned inline. Production delivers via SMS to the phone number."
        } else {
            "Delivered via SMS to the recipient."
        },
        "next": "recipient registers a wallet and claims with this code",
    })))
}

#[derive(Deserialize)]
struct ClaimReq {
    escrow_id: String,
    phone: String,
    code: String,
    #[serde(default)]
    default_country: Option<String>,
}

/// `POST /v1/identity/claim` — recipient proves phone ownership and receives
/// the escrowed funds into their registered wallet.
async fn claim_escrow(
    State(state): Ctx,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    guard(&state, "claim")?;
    let req: ClaimReq = parse_body(&body)?;
    let e164 = phone::normalize_e164(&req.phone, req.default_country.as_deref())?;
    let hash = phone::phone_hash(&e164, &state.config.phone_pepper);

    let sim = state.simnet.as_ref().ok_or_else(|| AppError::unavailable("simnet disabled"))?;
    let (amount, wallet, block) = sim.claim(&req.escrow_id, &req.code, &hash)?;
    Ok(ok(json!({
        "escrow_id": req.escrow_id,
        "released_amount_usd_cents": amount,
        "wallet": wallet,
        "tx": { "height": block.height, "hash": block.hash },
    })))
}

fn mask_phone(e164: &str) -> String {
    let digits = &e164[1..];
    if digits.len() <= 4 {
        return format!("+••••{digits}");
    }
    format!("+••• {}", &digits[digits.len() - 4..])
}

// --------------------------------------------------------------- webhooks --

#[derive(Deserialize)]
struct TestWebhookReq {
    url: String,
    #[serde(default)]
    event: Option<String>,
}

/// `POST /v1/webhooks/test` — send a signed test event to your endpoint.
async fn test_webhook(
    State(state): Ctx,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let ctx = require_auth(&state, &headers, "POST", "/v1/webhooks/test", &body)?;
    guard(&state, &ctx.public_key)?;
    let req: TestWebhookReq = parse_body(&body)?;
    if !req.url.starts_with("http://") && !req.url.starts_with("https://") {
        return Err(AppError::bad_request("webhook url must be http(s)"));
    }
    let event = req.event.unwrap_or_else(|| "invoice.paid".into());
    let payload = webhooks::build_event(&event, "inv_test_0000", json!({ "status": "paid", "test": true }));
    let ts = now_secs();
    let body_str = serde_json::to_string(&payload).unwrap();
    let sig = keys::compute_event_signature(&state.config.signing_key, ts, &body_str);
    let delivery = webhooks::deliver(&state.config, &req.url, &event, &payload).await;

    Ok(ok(json!({
        "event": event,
        "payload": payload,
        "headers": {
            "X-PayPhone-Event": event,
            "X-PayPhone-Timestamp": ts.to_string(),
            "X-PayPhone-Signature": sig,
        },
        "delivery": match &delivery {
            Ok((attempts, status)) => json!({ "delivered": true, "attempts": attempts, "status": status }),
            Err(e) => json!({ "delivered": false, "error": e }),
        },
        "verify_hint": "signature = hex(HMAC_SHA256(webhook_secret, \"{timestamp}.{raw_body}\"))",
    })))
}

#[derive(Deserialize)]
struct VerifyWebhookReq {
    secret: String,
    timestamp: String,
    signature: String,
    payload: String,
}

/// `POST /v1/webhooks/verify` — teach-by-doing endpoint: verify a signature
/// exactly the way the SDKs do. SECURITY: the engine verifies the CALLER's
/// secret and returns only the verdict. It must NEVER sign caller-chosen
/// payloads with the engine's own signing key — that key also authenticates
/// invoice access tokens, so a "helpful" expected_signature here would be a
/// public signature oracle (forge any invoice token, read any invoice,
/// deliver fake paid events).
async fn verify_webhook(State(state): Ctx, body: axum::body::Bytes) -> ApiResult<Response> {
    let _ = &state;
    guard(&state, "verify")?;
    let req: VerifyWebhookReq = parse_body(&body)?;
    if req.secret.trim().is_empty() {
        return Err(AppError::bad_request(
            "secret is required — this endpoint verifies YOUR webhook secret; the engine never signs payloads with its own key",
        ));
    }
    let ts: u64 = req
        .timestamp
        .parse()
        .map_err(|_| AppError::bad_request("timestamp must be unix seconds"))?;
    let expected = keys::compute_event_signature(req.secret.trim(), ts, &req.payload);
    let valid = keys::constant_time_eq(&expected, req.signature.trim().to_lowercase().as_str());
    Ok(ok(json!({
        "valid": valid,
        "algorithm": "hex(HMAC_SHA256(secret, \"{timestamp}.{payload}\"))",
    })))
}

// ----------------------------------------------------------------- simnet --

/// `GET /v1/simnet/blocks?limit=25` — the chain explorer feed.
async fn simnet_blocks(
    State(state): Ctx,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Response> {
    let sim = state.simnet.as_ref().ok_or_else(|| AppError::unavailable("simnet disabled"))?;
    guard(&state, "simnet")?;
    let limit: usize = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(25).min(200);
    Ok(ok(json!({ "blocks": sim.recent_blocks(limit), "stats": sim.stats() })))
}

#[derive(Deserialize)]
struct SimPayReq {
    to: String,
    #[serde(default = "default_asset")]
    asset: String,
    amount_minor: u64,
    #[serde(default)]
    invoice_id: Option<String>,
    #[serde(default)]
    from: Option<String>,
    /// Invoice token: lets the engine settle the protocol fee alongside the
    /// payment (fee priced from the signed object, not the client).
    #[serde(default)]
    token: Option<String>,
}

/// `POST /v1/simnet/pay` — the demo wallet: inject a payment into SimNet.
/// Disabled entirely when `PAYPHONE_SIMNET=0`.
async fn simnet_pay(State(state): Ctx, body: axum::body::Bytes) -> ApiResult<Response> {
    let sim = state.simnet.as_ref().ok_or_else(|| AppError::unavailable("simnet disabled"))?;
    guard(&state, "simnet")?;
    let req: SimPayReq = parse_body(&body)?;
    phone::validate_wallet("simnet", &req.to)?;
    if req.amount_minor == 0 || req.amount_minor > 1_000_000_000_000 {
        return Err(AppError::bad_request("amount_minor out of range"));
    }
    let block = sim.pay(
        &req.to,
        &req.asset.to_uppercase(),
        req.amount_minor as u128,
        req.invoice_id.as_deref(),
        req.from.as_deref().unwrap_or("simnet-wallet"),
    )?;
    // Revenue engine, made observable: with a treasury configured, the fee
    // travels WITH the payment — a second SimNet transaction payer →
    // treasury, priced from the signed invoice token at the locked rate.
    let mut fee_tx = None;
    if let (Some(treasury), Some(tok)) = (state.config.treasury.as_ref(), req.token.as_deref()) {
        if let Ok(inv) = invoice::verify_token(&state.config.signing_key, tok) {
            let id_matches = req.invoice_id.as_deref().map_or(true, |id| id == inv.id);
            if id_matches && inv.chain == "simnet" {
                let fee_qty = invoice::fee_qty_for(&inv);
                if fee_qty > 0 {
                    let fee_block = sim.pay(
                        treasury,
                        &inv.asset.to_uppercase(),
                        fee_qty,
                        Some(&format!("fee:{}", inv.id)),
                        req.from.as_deref().unwrap_or("simnet-wallet"),
                    )?;
                    fee_tx = Some(json!({
                        "height": fee_block.height,
                        "hash": fee_block.hash,
                        "ts": fee_block.ts,
                        "to": treasury,
                        "asset": inv.asset.to_uppercase(),
                        "qty": fee_qty.to_string(),
                    }));
                }
            }
        }
    }
    Ok(ok_created(json!({
        "tx": { "height": block.height, "hash": block.hash, "ts": block.ts },
        "fee_tx": fee_tx,
        "to": req.to,
        "amount_minor": req.amount_minor.to_string(),
        "balance_after": sim.balance(&req.to).to_string(),
        "demo": true,
    })))
}

/// `GET /v1/simnet/balance/:address`
async fn simnet_balance(State(state): Ctx, Path(address): Path<String>) -> ApiResult<Response> {
    let sim = state.simnet.as_ref().ok_or_else(|| AppError::unavailable("simnet disabled"))?;
    guard(&state, "simnet")?;
    Ok(ok(json!({
        "address": address,
        "balance_minor": sim.balance(&address).to_string(),
    })))
}

// ----------------------------------------------------------------- router --

/// Build the full v1 router.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/health", get(health))
        .route("/v1/chains", get(list_chains))
        .route("/v1/assets", get(list_assets))
        .route("/v1/keys", post(issue_key))
        .route("/v1/tiers", get(list_tiers))
        .route("/v1/tiers/activate", post(activate_tier))
        .route("/v1/invoices", post(create_invoice))
        .route("/v1/invoices/:id", get(get_invoice))
        .route("/v1/rates", get(get_rates))
        .route("/v1/quote", get(get_quote))
        .route("/v1/fees/schedule", get(fee_schedule))
        .route("/v1/fees/quote", get(fee_quote))
        .route("/v1/identity/resolve", post(resolve_phone))
        .route("/v1/identity/lookup", post(lookup_phone))
        .route("/v1/identity/register", post(register_phone))
        .route("/v1/identity/escrow", post(create_escrow))
        .route("/v1/identity/claim", post(claim_escrow))
        .route("/v1/wallet/recovery/register", post(guardian_register))
        .route("/v1/wallet/recovery/claim", post(guardian_claim))
        // Stellar — federation alias resolution (SEP-2) + the owner-only
        // write that publishes a phone's receiving account.
        .route("/v1/stellar/bind", post(stellar_bind))
        .route("/v1/stellar/federation", get(stellar_federation))
        .route("/v1/wallet/activity", get(wallet_activity))
        .route("/v1/wallet/:address/activity", get(wallet_activity_all))
        .route("/v1/wallet/:address/balances", get(wallet_balances))
        .route("/v1/webhooks/test", post(test_webhook))
        .route("/v1/webhooks/verify", post(verify_webhook))
        .route("/v1/simnet/blocks", get(simnet_blocks))
        .route("/v1/simnet/pay", post(simnet_pay))
        .route("/v1/simnet/balance/:address", get(simnet_balance))
        // Connectors — the universal payment receiver (own module).
        .merge(crate::connectors::router())
        // PayPal bridge — verify the owner's own PayPal REST credentials.
        .merge(crate::paypal::router())
        // Earn — staking, lending and governance for the self-custody wallet.
        .merge(crate::earn::router())
        // Delegate — the earning autopilot: scans every network for idle
        // balances, matches the registry, builds the plan the wallet signs.
        .merge(crate::delegate::router())
        // TxRelay — prepare/broadcast for transactions the WALLET signs;
        // the mesh replaces the flaky browser-gateway path.
        .merge(crate::txrelay::router())
        .fallback(not_found)
        .with_state(state)
}

async fn not_found() -> Response {
    AppError::not_found("route not found — see docs/API.md").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wallet console (TypeScript, @stellar/stellar-sdk) must sign the
    /// EXACT same bytes the engine verifies. This test pins the canonical
    /// message and verifies a deterministic-keypair signature — the console
    /// derives the same keypair from the same seed (SEP-0005 test seed) and
    /// must produce a signature that verifies here. Any divergence between
    /// the two implementations breaks the bind flow loudly, at test time,
    /// not in production.
    #[test]
    fn stellar_bind_signature_verifies() {
        // Deterministic 32-byte seed (all bytes 1..=32) — same seed the
        // console cross-check script uses.
        let seed: [u8; 32] = core::array::from_fn(|i| (i + 1) as u8);
        let signing = ed25519_dalek::SigningKey::from_bytes(&seed);
        let vk = signing.verifying_key();
        let address = crate::chains::stellar::keypair_to_address_bytes(&vk.to_bytes())
            .expect("strkey encode of a real pubkey must succeed");
        assert!(crate::phone::is_valid_stellar_address(&address));

        let e164 = "+15551234567";
        let msg = stellar_bind_message(e164, &address);
        assert_eq!(
            String::from_utf8(msg.clone()).unwrap(),
            format!("payphone-stellar-bind-v1|{e164}|{address}")
        );
        use ed25519_dalek::Signer;
        let sig = signing.sign(&msg);
        verify_stellar_bind_signature(&address, e164, &hex::encode(sig.to_bytes())).unwrap();
        // Tampered phone / address / signature must all fail closed.
        assert!(verify_stellar_bind_signature(&address, "+15551234568", &hex::encode(sig.to_bytes())).is_err());
        assert!(verify_stellar_bind_signature(&address, e164, &"0".repeat(128)).is_err());
        assert!(verify_stellar_bind_signature(&address, e164, "zz").is_err());
    }

    #[test]
    fn stellar_address_pubkey_roundtrip() {
        // Circle's USDC issuer: decode must yield 32 bytes, and a truncated /
        // wrong-version strkey must decode to nothing.
        let issuer = "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN";
        let pk = stellar_address_pubkey(issuer).unwrap();
        assert_eq!(pk.len(), 32);
        assert!(stellar_address_pubkey("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").is_none(),
            "CRC must reject an all-zero fake strkey");
    }
}
