/**
 * PayPhone × Stellar — the first non-EVM leg of the super address.
 *
 * SECURITY MODEL (identical promises to the EVM wallet, one new chain):
 *
 * 1. The Stellar key is derived LOCALLY from the SAME 12-word BIP-39
 *    mnemonic the user already holds, at the standard Stellar path
 *    m/44'/148'/account' (SEP-0005 — Freighter/Trezor-compatible). One
 *    phrase, two keyspaces: EVM on m/44'/60'/…, Stellar on m/44'/148'/….
 *    The keys are cryptographically unrelated by design — an EVM key can
 *    never sign for a Stellar account and vice versa — but the ONE backup
 *    phrase recovers BOTH. That is the super address.
 * 2. Derivation = BIP-39 seed (PBKDF2-HMAC-SHA512) → SLIP-0010 ed25519
 *    chain → Keypair. Implemented here with WebCrypto only; the resulting
 *    keypair + strkey come from the canonical @stellar/stellar-sdk, never
 *    hand-rolled.
 * 3. NOTHING here transmits key material. Balances read Horizon (public
 *    REST). Transactions are built in memory, signed in memory, submitted
 *    to Horizon directly. The engine never sees a Stellar secret — it
 *    cannot: there is no field for one.
 * 4. The one network call that is NOT a read: `POST /v1/stellar/bind`,
 *    which publishes phone → G-address for SEP-2 federation. It carries an
 *    ed25519 PROOF-OF-CONTROL signature over
 *    `payphone-stellar-bind-v1|{phone}|{address}` — the engine verifies it
 *    against the address itself, so binding is a capability of the KEY,
 *    not of whoever knows the phone number.
 *
 * UI SAFETY (the cross-chain rules that cannot be bent):
 * - Every Stellar surface labels itself "Stellar network · G… address".
 * - A `0x…` address is NEVER accepted as a Stellar recipient and a `G…`
 *   address is never shown next to a "copy for MetaMask" affordance —
 *   wrong-ledger transfers are unrecoverable by anyone.
 * - Exchanges that credit XLM/USDC deposits with a MEMO are supported:
 *   the send flow takes an optional memo, and the receive screen warns
 *   when a deposit without a memo may be rejected by an exchange.
 */

import {
  Asset,
  Horizon,
  Keypair,
  Memo,
  Networks,
  Operation,
  TransactionBuilder,
} from "@stellar/stellar-sdk";

const HORIZON_URL = "https://horizon.stellar.org";
export const STELLAR_NETWORK_PASSPHRASE = Networks.PUBLIC;
export const STELLAR_EXPLORER_TX = "https://stellar.expert/explorer/public/tx/";

/** Circle's own USDC issuer on Stellar — the issuer, not the code, makes
 * the asset real. Mirrors the engine registry (engine/src/chains/registry.rs). */
export const STELLAR_USDC_ISSUER =
  "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN";

function server(): Horizon.Server {
  return new Horizon.Server(HORIZON_URL, { appName: "PayPhone" });
}

// ------------------------------------------------- SEP-0005 derivation ----

/** BIP-39 seed: PBKDF2-HMAC-SHA512(mnemonic, "mnemonic"+passphrase, 2048) → 64 B. */
async function bip39Seed(mnemonic: string, passphrase = ""): Promise<Uint8Array> {
  const enc = new TextEncoder();
  const base = await crypto.subtle.importKey(
    "raw",
    enc.encode(mnemonic.normalize("NFKD")),
    "PBKDF2",
    false,
    ["deriveBits"]
  );
  const bits = await crypto.subtle.deriveBits(
    {
      name: "PBKDF2",
      hash: "SHA-512",
      salt: enc.encode(`mnemonic${passphrase.normalize("NFKD")}`),
      iterations: 2048,
    },
    base,
    512
  );
  return new Uint8Array(bits);
}

async function hmacSha512(key: Uint8Array, data: Uint8Array): Promise<Uint8Array> {
  const k = await crypto.subtle.importKey(
    "raw",
    key as BufferSource,
    { name: "HMAC", hash: "SHA-512" },
    false,
    ["sign"]
  );
  return new Uint8Array(await crypto.subtle.sign("HMAC", k, data as BufferSource));
}

const HARDENED = 0x80000000;

function ser32be(n: number): Uint8Array {
  return new Uint8Array([
    (n >>> 24) & 0xff, (n >>> 16) & 0xff, (n >>> 8) & 0xff, n & 0xff,
  ]);
}

/** One hardened SLIP-0010 ed25519 child step. Per the SLIP-0010 spec (and
 * BIP-32's hardened form), the HMAC KEY is the parent CHAIN CODE and the
 * data is 0x00‖parentKey‖ser32(index+0x80000000) — ed25519 has no soft
 * paths, so this is the only branch. */
async function ckdHardened(
  key: Uint8Array,
  chainCode: Uint8Array,
  index: number
): Promise<{ key: Uint8Array<ArrayBuffer>; chainCode: Uint8Array<ArrayBuffer> }> {
  const data = new Uint8Array(1 + 32 + 4);
  data.set(key, 1);
  data.set(ser32be(index + HARDENED), 33);
  const i = await hmacSha512(chainCode, data);
  return { key: i.slice(0, 32) as Uint8Array<ArrayBuffer>, chainCode: i.slice(32) as Uint8Array<ArrayBuffer> };
}

/**
 * SEP-0005: BIP-39 seed → SLIP-0010 ed25519 at m/44'/148'/account' →
 * Stellar Keypair. Validated byte-for-byte against the five official
 * SEP-0005 test vectors (see scripts/check_stellar_derivation.ts).
 */
export async function stellarKeypairFromMnemonic(
  mnemonic: string,
  accountIndex = 0,
  passphrase = ""
): Promise<Keypair> {
  const seed = await bip39Seed(mnemonic, passphrase);
  // Master: I = HMAC-SHA512("ed25519 seed", seed).
  const master = await hmacSha512(new TextEncoder().encode("ed25519 seed"), seed);
  let node = { key: master.slice(0, 32), chainCode: master.slice(32) };
  for (const idx of [44, 148, accountIndex]) {
    node = await ckdHardened(node.key, node.chainCode, idx);
  }
  return Keypair.fromRawEd25519Seed(node.key);
}

// ------------------------------------------------------------- balances --

/** One readable balance line on a Stellar account. */
export interface StellarBalance {
  asset: string; // "XLM" or an issued code
  issuer: string | null; // null for native
  qty: number; // human units
  trustlineOpen: boolean; // issued assets: can this account RECEIVE more?
}

interface HorizonBalanceLine {
  asset_type: string;
  asset_code?: string;
  asset_issuer?: string;
  balance: string;
  limit?: string;
}

/** Read every balance on a `G…` account. Unactivated accounts (Horizon
 * 404) read as a legitimate zero — never an error wall. */
export async function stellarBalances(address: string): Promise<StellarBalance[]> {
  const res = await fetch(`${HORIZON_URL}/accounts/${address}`);
  if (res.status === 404) {
    return [{ asset: "XLM", issuer: null, qty: 0, trustlineOpen: true }];
  }
  if (!res.ok) throw new Error(`Horizon read failed (HTTP ${res.status})`);
  const body = (await res.json()) as { balances: HorizonBalanceLine[] };
  const out: StellarBalance[] = [];
  for (const line of body.balances ?? []) {
    if (line.asset_type === "native") {
      out.push({ asset: "XLM", issuer: null, qty: Number(line.balance), trustlineOpen: true });
      continue;
    }
    if (line.asset_type?.startsWith("credit_alphanum") && line.asset_code && line.asset_issuer) {
      const limit = Number(line.limit ?? "0");
      out.push({
        asset: line.asset_code,
        issuer: line.asset_issuer,
        qty: Number(line.balance),
        trustlineOpen: limit > 0 || !line.limit, // limit 0 = frozen line
      });
    }
  }
  return out;
}

/** True when the account exists on-ledger (it can hold issued assets). */
export async function stellarAccountExists(address: string): Promise<boolean> {
  const res = await fetch(`${HORIZON_URL}/accounts/${address}`);
  if (res.status === 404) return false;
  if (!res.ok) throw new Error(`Horizon read failed (HTTP ${res.status})`);
  return true;
}

/** Native XLM reserve math: base 1 XLM + 0.5 per trustline + 0.5 per sub-entry. */
export function stellarMinReserve(trustlines: number, otherEntries = 0): number {
  return 1 + 0.5 * (trustlines + otherEntries);
}

// ------------------------------------------------------------ trustline --

/**
 * Add (or remove) a trustline for an issued asset — the ONE action a fresh
 * Stellar account needs before it can receive USDC. Built with
 * `change_trust`, signed LOCALLY with the derived keypair, submitted
 * straight to Horizon. Removing a line fails if the balance is non-zero
 * (the chain enforces it — that error is surfaced verbatim, not hidden).
 */
export async function stellarSetTrustline(
  keypair: Keypair,
  assetCode: string,
  issuer: string,
  open: boolean
): Promise<string> {
  const asset = new Asset(assetCode, issuer);
  const account = await server().loadAccount(keypair.publicKey());
  const tx = new TransactionBuilder(account, {
    fee: await stellarFee(),
    networkPassphrase: STELLAR_NETWORK_PASSPHRASE,
    memo: Memo.none(),
  })
    .addOperation(
      Operation.changeTrust({
        asset,
        limit: open ? "922337203685.4775807" : "0", // int64 stroop max
      })
    )
    .setTimeout(120)
    .build();
  tx.sign(keypair);
  const submitted = await server().submitTransaction(tx);
  return submitted.hash;
}

async function stellarFee(): Promise<string> {
  // Base fee with a small headroom — ledger congestion on Stellar shows up
  // as fee-market pressure; 2× base keeps a payment from being dropped.
  const res = await fetch(`${HORIZON_URL}/fee_stats`);
  if (!res.ok) return "2000"; // 2× base fee fallback
  const stats = (await res.json()) as { last_ledger_base_fee: string };
  const base = Number(stats.last_ledger_base_fee ?? "100");
  return String(Math.max(base * 2, 200));
}

// ----------------------------------------------------------------- send --

export interface StellarSendResult {
  hash: string;
  created: boolean; // destination account was created (first XLM)
  explorerUrl: string;
}

/**
 * Send XLM or an issued asset to a `G…` address (or a `phone*domain`
 * federation alias). Non-custodial end to end: the keypair signs here.
 *
 * - Native XLM to a NONEXISTENT account → `create_account` (the only way a
 *   fresh account can be funded; requires ≥ 1 XLM — enforced on-chain).
 * - Issued assets to a destination without a matching trustline are
 *   REJECTED before signing — a transfer the chain would bounce anyway,
 *   caught with an explanation instead of an inscrutable tx_failed.
 * - Optional text memo (≤ 28 bytes UTF-8), which exchanges require.
 */
export async function stellarSend(
  keypair: Keypair,
  opts: {
    destination: string;
    asset: string; // "XLM" or issued code
    issuer?: string | null;
    amount: string; // human decimal
    memo?: string;
  }
): Promise<StellarSendResult> {
  // strkey validation from the SDK itself — a malformed address can never
  // reach a signature.
  const dest = Keypair.fromPublicKey(opts.destination.trim()).publicKey();

  const memo = opts.memo?.trim()
    ? Memo.text(opts.memo.trim())
    : Memo.none();

  const exists = await stellarAccountExists(dest);
  const isNative = opts.asset === "XLM";
  const amount = opts.amount.trim();
  if (!/^\d+(\.\d{1,7})?$/.test(amount) || Number(amount) <= 0) {
    throw new Error("Amount must be a positive decimal with at most 7 decimals.");
  }
  if (!isNative && !opts.issuer) {
    throw new Error(`"${opts.asset}" needs an issuer address on Stellar.`);
  }

  const builder0 = new TransactionBuilder(
    await server().loadAccount(keypair.publicKey()),
    { fee: await stellarFee(), networkPassphrase: STELLAR_NETWORK_PASSPHRASE, memo }
  );
  let tx;
  if (isNative && !exists) {
    if (Number(amount) < 1) {
      throw new Error(
        "A brand-new Stellar account needs at least 1 XLM to be created (the chain's base reserve). Send 1 XLM or more."
      );
    }
    tx = builder0
      .addOperation(Operation.createAccount({ destination: dest, startingBalance: amount }))
      .setTimeout(120)
      .build();
  } else {
    if (!isNative && exists) {
      // Trustline pre-flight: the chain bounces payments for a missing
      // line — surface that BEFORE signing, with the fix in the message.
      const destBalances = await stellarBalances(dest);
      const hasLine = destBalances.some(
        (b) => b.asset === opts.asset.toUpperCase() && b.trustlineOpen
      );
      if (!hasLine) {
        throw new Error(
          `The destination has no open ${opts.asset.toUpperCase()} trustline — Stellar accounts must opt in to an asset before receiving it. Ask the recipient to add the ${opts.asset.toUpperCase()} line first.`
        );
      }
    }
    const asset = isNative ? Asset.native() : new Asset(opts.asset, opts.issuer!);
    tx = builder0
      .addOperation(Operation.payment({ destination: dest, asset, amount }))
      .setTimeout(120)
      .build();
  }
  tx.sign(keypair);
  const submitted = await server().submitTransaction(tx);
  return {
    hash: submitted.hash,
    created: isNative && !exists,
    explorerUrl: `${STELLAR_EXPLORER_TX}${submitted.hash}`,
  };
}

// ------------------------------------------------------------------ SDEX --

/** A searchable asset on the Stellar network (Horizon asset directory). */
export interface StellarAssetListing {
  code: string;
  issuer: string;
  accounts: number; // how many accounts hold it — a spam gauge
  trustlines: number;
  authRequired: boolean; // issuer must approve holders — not freely tradable
}

/** Search the network's asset directory (new coins included). */
export async function stellarAssetSearch(query: string): Promise<StellarAssetListing[]> {
  const q = encodeURIComponent(query.trim());
  const res = await fetch(`${HORIZON_URL}/assets?search=${q}&limit=12`);
  if (!res.ok) throw new Error(`Horizon asset search failed (HTTP ${res.status})`);
  const body = (await res.json()) as {
    _embedded: {
      records: {
        asset_code: string;
        asset_issuer: string;
        accounts: { authorized: number };
        balances: { authorized: number };
        flags: { auth_required: boolean };
      }[];
    };
  };
  return (body._embedded?.records ?? []).map((r) => ({
    code: r.asset_code,
    issuer: r.asset_issuer,
    accounts: r.accounts?.authorized ?? 0,
    trustlines: r.balances?.authorized ?? 0,
    authRequired: r.flags?.auth_required ?? false,
  }));
}

/** Look up one issuer's home domain (the sanity check behind a token code). */
export async function stellarIssuerDomain(issuer: string): Promise<string | undefined> {
  try {
    const res = await fetch(`${HORIZON_URL}/accounts/${issuer}`);
    if (!res.ok) return undefined;
    const body = (await res.json()) as { home_domain?: string };
    return body.home_domain;
  } catch {
    return undefined;
  }
}

/** Best SDEX ask for `buyAsset` priced in XLM (buying with native). */
export async function stellarOrderbookQuote(
  buyCode: string,
  buyIssuer: string
): Promise<{ pricePerUnit: number; askAmount: number } | null> {
  const params = new URLSearchParams({
    selling_asset_type: "native",
    buying_asset_type: "credit_alphanum4or12",
    buying_asset_code: buyCode,
    buying_asset_issuer: buyIssuer,
    limit: "1",
  });
  const res = await fetch(`${HORIZON_URL}/order_book?${params}`);
  if (!res.ok) throw new Error(`Horizon order book failed (HTTP ${res.status})`);
  const body = (await res.json()) as {
    asks: { price: string; amount: string }[];
    bids: unknown[];
  };
  const best = body.asks?.[0];
  if (!best) return null; // empty book — no market right now
  return { pricePerUnit: Number(best.price), askAmount: Number(best.amount) };
}

/**
 * Market-buy `buyCode` from the SDEX with XLM — `path_payment_strict_send`:
 * you spend EXACTLY the XLM you typed, receive at least `minOut`
 * (buyQty × (1 − slippage)), and the chain reverts the whole thing instead
 * of filling at a worse price. Signed locally; non-custodial.
 */
export async function stellarBuyOnSdex(
  keypair: Keypair,
  opts: { buyCode: string; buyIssuer: string; spendXlm: string; slippagePct: number }
): Promise<{ hash: string; minOut: string; explorerUrl: string }> {
  const quote = await stellarOrderbookQuote(opts.buyCode, opts.buyIssuer);
  if (!quote) {
    throw new Error(`No SDEX market for ${opts.buyCode} priced in XLM right now — nothing to fill against.`);
  }
  const spend = Number(opts.spendXlm);
  if (!Number.isFinite(spend) || spend <= 0) throw new Error("Enter the XLM amount to spend.");
  const estQty = spend / quote.pricePerUnit;
  const minOut = estQty * (1 - opts.slippagePct / 100);
  if (minOut <= 0) throw new Error("Slippage leaves a zero minimum — raise the slippage tolerance.");

  const account = await server().loadAccount(keypair.publicKey());
  const tx = new TransactionBuilder(account, {
    fee: await stellarFee(),
    networkPassphrase: STELLAR_NETWORK_PASSPHRASE,
    memo: Memo.none(),
  })
    .addOperation(
      Operation.pathPaymentStrictSend({
        sendAsset: Asset.native(),
        sendAmount: opts.spendXlm,
        destination: keypair.publicKey(),
        destAsset: new Asset(opts.buyCode, opts.buyIssuer),
        destMin: minOut.toFixed(7),
        path: [],
      })
    )
    .setTimeout(120)
    .build();
  tx.sign(keypair);
  const submitted = await server().submitTransaction(tx);
  return {
    hash: submitted.hash,
    minOut: minOut.toFixed(7),
    explorerUrl: `${STELLAR_EXPLORER_TX}${submitted.hash}`,
  };
}

// ------------------------------------------------------------- federation --

/**
 * Resolve a `name*domain` federation alias against THIS deployment's
 * engine (SEP-2 server). Returns the `G…` account or null.
 */
export async function stellarResolveFederation(alias: string): Promise<string | null> {
  const res = await fetch(`/api/v1/stellar/federation?q=${encodeURIComponent(alias)}&type=name`);
  if (!res.ok) return null;
  const body = (await res.json()) as { data?: { stellar_address?: string } };
  return body.data?.stellar_address ?? null;
}

/**
 * Publish phone → G-address federation binding. Signs the engine's
 * canonical message `payphone-stellar-bind-v1|{phone}|{address}` with the
 * account's own secret (proof of control) — cross-checked byte-for-byte
 * against the engine's ed25519-dalek verifier in CI.
 */
export async function stellarBindAlias(keypair: Keypair, phone: string): Promise<void> {
  const e164 = phone.startsWith("+") ? phone : `+${phone.replace(/\D/g, "")}`;
  const address = keypair.publicKey();
  const msg = new TextEncoder().encode(`payphone-stellar-bind-v1|${e164}|${address}`);
  const sig = keypair.sign(msg);
  const res = await fetch("/api/v1/stellar/bind", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      phone: e164,
      address,
      signature: Array.from(sig, (b) => b.toString(16).padStart(2, "0")).join(""),
    }),
  });
  if (!res.ok) {
    const body = (await res.json().catch(() => null)) as { error?: { message?: string } } | null;
    throw new Error(body?.error?.message ?? `Federation bind failed (HTTP ${res.status})`);
  }
}

// -------------------------------------------------------------- helper UI --

/** Is this string a valid Stellar `G…` address (SDK strkey check)? */
export function isStellarAddress(s: string): boolean {
  try {
    return /^G[A-Z2-7]{55}$/.test(s.trim()) && Keypair.fromPublicKey(s.trim()).publicKey() === s.trim();
  } catch {
    return false;
  }
}

/** Short display form: GA5Z…4KZVN. */
export function shortStellar(a: string): string {
  return a.length > 15 ? `${a.slice(0, 8)}…${a.slice(-6)}` : a;
}

// Re-export the SDK types the UI needs without importing the SDK twice.
export type { Keypair } from "@stellar/stellar-sdk";
