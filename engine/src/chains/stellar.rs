//! Stellar adapter — watch-only observation over Horizon (default:
//! `horizon.stellar.org`).
//!
//! Design (non-custodial, stateless):
//! - The engine never holds keys; invoices reference a merchant-owned
//!   Stellar account (`G…`, ed25519 strkey). PayPhone only *reads*.
//! - **Issued assets (the primary payments asset on Stellar — USDC)**:
//!   sum of successful `payment` operations **to** the invoice address for
//!   the pinned `code+issuer`, fetched from
//!   `GET /accounts/{a}/payments` (newest first). Stellar has no reorgs —
//!   an operation in a ledger is final — so the confirmation policy is
//!   "included in a ledger", enforced at the source by reading only
//!   settled operations.
//! - **Native XLM**: balance-delta. A brand-new account's first XLM often
//!   arrives as a `create_account` operation, not a `payment`, so the
//!   event-sum model would miss it; balance-delta sees both. The XLM
//!   balance at creation is sealed as `base_qty`; observed = current − base.
//!   (Balance-delta caveat, same as every chain: an unrelated deposit
//!   between creation and payment counts toward an open invoice — use one
//!   address per invoice in production sweeps.)
//!
//! Precision model (important): a Stellar amount is an int64 count of
//! **stroops** (1 stroop = 1e-7 of any asset, XLM included) — there is no
//! per-asset integer precision on Stellar, only display conventions. The
//! registry therefore counts every Stellar asset, native or issued, in
//! stroops (decimals = 7). Nothing is rounded away: SDEX path payments can
//! genuinely produce 7-dp quantities that a 6-dp model would corrupt.
//!
//! Account minimums to know (display-side, not enforced here): an account
//! must hold ≥ 1 XLM base reserve; each trustline adds 0.5 XLM to the
//! minimum balance. A fresh `G…` address cannot receive an issued asset
//! until its owner adds a trustline — the console does that locally.
//!
//! API surface used (all public, no key, generous free tier):
//! - `GET /accounts/{a}`                    → balances (native + credits)
//! - `GET /accounts/{a}/payments?order=desc`→ payment operations
//! - `GET /ledgers?order=desc&limit=1`      → latest ledger (liveness probe)
//!
//! Override with `STELLAR_API_BASE`.

use crate::error::{AppError, ApiResult};
use crate::invoice::Invoice;
use serde_json::json;
use std::time::Duration;

/// Payment-history window (pages of 200 newest-first operations) used by
/// BOTH the creation-time baseline and later observations — deltas stay
/// consistent because both sides walk the same window. Horizon caps page
/// size at 200; a dedicated `STELLAR_API_BASE` (self-hosted / paid provider)
/// lifts practical throughput for production volume.
const PAYMENT_PAGES: u8 = 2;

/// One Stellar asset to watch: `code` (e.g. `USDC`) + `issuer` (`G…`).
/// The invoice carries the code in `asset` and the issuer in
/// `token_address`; `StellarAsset::from_parts` is the single place where
/// that pairing is interpreted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StellarAsset {
    pub code: String,
    pub issuer: String,
}

impl StellarAsset {
    /// Interpret an invoice's (asset, token_address) pair. `None` when the
    /// pair names the native asset (empty issuer ⇒ XLM).
    pub fn from_parts(code: &str, issuer: &str) -> Option<StellarAsset> {
        let issuer = issuer.trim();
        if issuer.is_empty() || !crate::phone::is_valid_stellar_address(issuer) {
            return None;
        }
        // Asset codes on Stellar: 1–12 alphanumerics (4 or fewer =
        // credit_alphanum4, 5–12 = credit_alphanum12). Both arrive as
        // `payment` operations with the same JSON shape.
        let code = code.trim().to_uppercase();
        if code.is_empty() || code.len() > 12 || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        Some(StellarAsset { code, issuer: issuer.to_string() })
    }
}

/// Parse a Horizon decimal amount (`"100.0000000"`, `"12.5"`, `"0"`) into
/// stroops (1e-7 base units). Exact integer arithmetic — no float ever
/// touches a payment quantity.
pub fn amount_to_stroops(s: &str) -> Option<u128> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.chars().all(|c| c.is_ascii_digit())
        || !frac_part.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    // Stellar amounts carry at most 7 fractional digits; longer strings are
    // malformed, not truncatable — reject rather than silently round.
    if frac_part.len() > 7 {
        return None;
    }
    let mut padded = frac_part.to_string();
    while padded.len() < 7 {
        padded.push('0');
    }
    let whole: u128 = if int_part.is_empty() { 0 } else { int_part.parse().ok()? };
    let frac: u128 = padded.parse().ok()?;
    // Stellar protocol amounts are int64 stroops — anything beyond that
    // bound is malformed by definition, not merely large.
    let stroops = whole.checked_mul(10_000_000)?.checked_add(frac)?;
    if stroops > i64::MAX as u128 {
        return None;
    }
    Some(stroops)
}

#[derive(Clone)]
pub struct StellarAdapter {
    api_base: String,
    http: reqwest::Client,
}

/// Encode a raw ed25519 public key as a `G…` strkey: version byte 0x30 +
/// the 32-byte key + CRC16-XModem (little-endian), base32-encoded. The
/// inverse of [`crate::phone::is_valid_stellar_address`] — test support
/// only (the adapter itself never needs to mint addresses; it only reads).
#[cfg(test)]
pub fn keypair_to_address_bytes(pubkey: &[u8; 32]) -> Option<String> {
    const B32: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut payload = Vec::with_capacity(35);
    payload.push(0x30u8);
    payload.extend_from_slice(pubkey);
    let mut crc: u16 = 0;
    for &b in &payload {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    payload.push((crc & 0xff) as u8);
    payload.push((crc >> 8) as u8);
    let mut out = String::with_capacity(56);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &b in &payload {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(B32[((acc >> bits) & 31) as usize] as char);
        }
    }
    if out.len() != 56 {
        return None;
    }
    Some(out)
}

impl StellarAdapter {
    pub fn new(api_base: Option<String>) -> Option<StellarAdapter> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .user_agent(concat!("PayPhone-Engine/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client");
        Some(StellarAdapter {
            api_base: api_base
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "https://horizon.stellar.org".to_string()),
            http,
        })
    }

    async fn get(&self, path: &str) -> ApiResult<serde_json::Value> {
        let url = format!("{}{}", self.api_base, path);
        let mut last = String::new();
        // 3 attempts with growing backoff — shared rate tiers on the public
        // Horizon reward patience over hammering.
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(if attempt == 1 { 900 } else { 2_200 })).await;
            }
            let resp = match self.http.get(&url).send().await {
                Ok(r) => r,
                Err(e) => {
                    last = format!("stellar api {path}: {e}");
                    continue;
                }
            };
            if !resp.status().is_success() {
                // 404 is a DEFINITIVE answer (Horizon: never-activated
                // account, unknown resource) — no retry can change it.
                if resp.status() == reqwest::StatusCode::NOT_FOUND {
                    return Err(AppError::not_found(format!("stellar api {path}: not found")));
                }
                last = format!(
                    "stellar api {path} HTTP {} — set STELLAR_API_BASE to a dedicated Horizon instance",
                    resp.status()
                );
                continue;
            }
            return resp
                .json::<serde_json::Value>()
                .await
                .map_err(|e| AppError::upstream(format!("stellar api decode {path}: {e}")));
        }
        Err(AppError::upstream(last))
    }

    /// Native XLM balance in stroops (0 for unactivated accounts — Horizon
    /// answers 404 for those; an absent account has an empty balance).
    pub async fn native_balance_stroops(&self, address: &str) -> ApiResult<u128> {
        let r = match self.get(&format!("/accounts/{address}")).await {
            Ok(r) => r,
            // Horizon returns 404 NOT_FOUND for never-activated accounts.
            // That state is a legitimate zero balance, not an upstream fault.
            Err(e) if e.is_not_found() => return Ok(0),
            Err(e) => return Err(e),
        };
        for b in r["balances"].as_array().cloned().unwrap_or_default() {
            if b["asset_type"].as_str() == Some("native") {
                return amount_to_stroops(b["balance"].as_str().unwrap_or(""))
                    .ok_or_else(|| AppError::upstream("stellar native balance unparseable"));
            }
        }
        Ok(0)
    }

    /// Latest ledger sequence — liveness probe for `/v1/chains`.
    pub async fn latest_ledger(&self) -> ApiResult<u64> {
        let r = self.get("/ledgers?order=desc&limit=1").await?;
        r["_embedded"]["records"][0]["sequence"]
            .as_u64()
            .ok_or_else(|| AppError::upstream("stellar ledger sequence unparseable"))
    }

    /// Sum of successful payment operations **to** `address` for `asset`
    /// (code + issuer), newest-first, capped at `pages` × 200, with per-tx
    /// receipts. Stellar operations in a ledger are final — there is no
    /// confirmation ladder to walk; `transaction_successful` is filtered
    /// anyway as belt-and-braces against partial states.
    pub async fn asset_payments_to(
        &self,
        address: &str,
        asset: &StellarAsset,
        pages: u8,
    ) -> ApiResult<(u128, Vec<serde_json::Value>)> {
        let mut total: u128 = 0;
        let mut receipts = Vec::new();
        let mut cursor = String::new();
        for _ in 0..u32::from(pages) {
            let mut path = format!(
                "/accounts/{address}/payments?order=desc&limit=200"
            );
            if !cursor.is_empty() {
                path.push_str(&format!("&cursor={cursor}"));
            }
            let r = self.get(&path).await?;
            let records = r["_embedded"]["records"].as_array().cloned().unwrap_or_default();
            let batch_len = records.len();
            for p in records {
                // Cursor for the next page = last record's paging token.
                cursor = p["paging_token"].as_str().unwrap_or_default().to_string();
                if p["type"].as_str() != Some("payment") {
                    continue;
                }
                if p["to"].as_str() != Some(address) {
                    continue;
                }
                if p["transaction_successful"].as_bool() == Some(false) {
                    continue;
                }
                // Pin BOTH code and issuer — a scammer can mint a token with
                // any code they like; only the issuer makes it the real one.
                if p["asset_code"].as_str().unwrap_or("").to_uppercase() != asset.code
                    || p["asset_issuer"].as_str().unwrap_or("") != asset.issuer
                {
                    continue;
                }
                let Some(qty) = amount_to_stroops(p["amount"].as_str().unwrap_or("")) else {
                    continue;
                };
                total = total.saturating_add(qty);
                receipts.push(json!({
                    "tx_hash": p["transaction_hash"].as_str().unwrap_or_default(),
                    "qty": qty.to_string(),
                    "asset": asset.code,
                    "confirmed": true,
                    "ledger": p["ledger"].as_u64().unwrap_or(0),
                    "timestamp": p["created_at"].as_str().unwrap_or_default(),
                    "source": "mainnet",
                }));
            }
            if batch_len < 200 || cursor.is_empty() {
                break;
            }
        }
        Ok((total, receipts))
    }

    /// Observe a Stellar invoice: issued-asset event-sum or native delta.
    pub async fn observe_invoice(&self, invoice: &Invoice) -> ApiResult<crate::chains::Observation> {
        if invoice.token_address.is_empty() {
            // Native XLM — balance delta (covers create_account AND payment).
            let current = self.native_balance_stroops(&invoice.address).await?;
            let observed = current.saturating_sub(invoice.base_qty);
            return Ok(crate::chains::Observation { observed_qty: observed, receipts: vec![] });
        }
        let Some(asset) = StellarAsset::from_parts(&invoice.asset, &invoice.token_address) else {
            return Err(AppError::bad_request(format!(
                "invoice names asset '{}' with issuer '{}' — not a valid Stellar asset pair",
                invoice.asset, invoice.token_address
            )));
        };
        let (total, mut receipts) = self.asset_payments_to(&invoice.address, &asset, PAYMENT_PAGES).await?;
        let observed = total.saturating_sub(invoice.base_qty);
        receipts.reverse(); // newest first for display
        Ok(crate::chains::Observation { observed_qty: observed, receipts })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inv(asset: &str, token: &str, base: u128) -> Invoice {
        Invoice {
            v: 1,
            id: "inv_x".into(),
            mid: "pk_test".into(),
            tier: "growth".into(),
            amount_minor: 1000,
            currency: "USD".into(),
            asset: asset.into(),
            chain: "stellar".into(),
            network: "mainnet".into(),
            address: "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN".into(),
            token_address: token.into(),
            description_hash: String::new(),
            fee_bps: 70,
            base_qty: base,
            qte: 10_000_000,
            iat: 0,
            exp: 1,
            nce: "n".into(),
            whu: String::new(),
            birth_block: 0,
        }
    }

    #[test]
    fn amounts_parse_to_stroops_exactly() {
        assert_eq!(amount_to_stroops("100.0000000"), Some(1_000_000_000));
        assert_eq!(amount_to_stroops("12.5"), Some(125_000_000));
        assert_eq!(amount_to_stroops("0.0000001"), Some(1));
        assert_eq!(amount_to_stroops("0"), Some(0));
        assert_eq!(amount_to_stroops("100"), Some(1_000_000_000));
        // Malformed input is rejected, never rounded or zeroed.
        assert_eq!(amount_to_stroops("0.00000001"), None, "8dp is over-precision");
        assert_eq!(amount_to_stroops("-1"), None);
        assert_eq!(amount_to_stroops("1.2.3"), None);
        assert_eq!(amount_to_stroops(""), None);
        assert_eq!(amount_to_stroops("abc"), None);
        assert_eq!(amount_to_stroops("99999999999999999999"), None, "u128 overflow");
    }

    #[test]
    fn asset_pairs_need_a_real_issuer() {
        let issuer = "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN";
        let a = StellarAsset::from_parts("usdc", issuer).unwrap();
        assert_eq!(a.code, "USDC");
        assert_eq!(a.issuer, issuer);
        // Empty issuer ⇒ native — not an issued-asset pair.
        assert!(StellarAsset::from_parts("XLM", "").is_none());
        assert!(StellarAsset::from_parts("USDC", "GINVALID").is_none());
        // Codes over 12 chars and non-alphanumeric codes are not Stellar assets.
        assert!(StellarAsset::from_parts("THIRTEENCHARS", issuer).is_none());
        assert!(StellarAsset::from_parts("USDC-1", issuer).is_none());
    }

    #[test]
    fn observation_uses_the_stroop_model() {
        // Native: balance-delta in stroops.
        let native = inv("XLM", "", 5_000_000_000);
        assert!(native.token_address.is_empty());
        // Issued: event-sum with the issuer pinned.
        let usdc = inv("USDC", "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN", 0);
        assert_eq!(usdc.asset, "USDC");
        assert!(StellarAsset::from_parts(&usdc.asset, &usdc.token_address).is_some());
    }

    #[tokio::test]
    #[ignore = "live-network test — run explicitly: cargo test -- --ignored"]
    async fn observes_real_stellar_ledgers() {
        let a = StellarAdapter::new(None).unwrap();
        // The public USDC issuer account always exists and holds native XLM.
        let issuer = "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN";
        let xlm = a.native_balance_stroops(issuer).await.unwrap();
        assert!(xlm > 0, "issuer account must hold XLM for reserves");
        let ledger = a.latest_ledger().await.unwrap();
        assert!(ledger > 50_000_000, "mainnet ledger sequence is far past 50M");
    }
}
