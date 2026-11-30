"use client";

/**
 * PayPhone × Stellar — the non-EVM leg, rendered as one card.
 *
 * Everything sensitive stays in this tab: the ed25519 keypair is derived
 * from the SAME 12-word phrase the user already backs up (SEP-0005
 * m/44'/148'/0', conformance-tested against all five official vectors),
 * lives in a React ref (never state, never localStorage), signs locally,
 * and talks to Horizon directly. The engine only ever sees: a federation
 * bind (with a proof-of-control signature), and reads.
 *
 * The card's first job is to NOT confuse anyone crossing chains:
 * - "Stellar network" is labeled on every surface, in the QR and in the
 *   copy toast.
 * - Recipients accept `G…` or `phone*domain` — never `0x…`.
 * - Exchange deposit memos are supported (optional memo field).
 */

import { useCallback, useEffect, useRef, useState } from "react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Separator } from "@/components/ui/separator";
import { useToast } from "@/hooks/use-toast";
import {
  AlertTriangle, ArrowDownToLine, ArrowRightLeft, CheckCircle2, Copy,
  ExternalLink, KeyRound, Loader2, RefreshCw, Search, Send, Sprout, Store,
} from "lucide-react";
import { QRCodeSVG } from "qrcode.react";
import { walletMnemonic } from "@/lib/payphone/wallet";
import { copyVerified } from "./bits";
import {
  STELLAR_EXPLORER_TX, STELLAR_USDC_ISSUER, isStellarAddress, shortStellar,
  stellarAssetSearch, stellarBalances, stellarBindAlias, stellarBuyOnSdex,
  stellarIssuerDomain, stellarMinReserve, stellarOrderbookQuote,
  stellarResolveFederation, stellarSend, stellarSetTrustline,
  type Keypair, type StellarAssetListing, type StellarBalance,
} from "@/lib/payphone/stellar";

const PHONE_KEY = "payphone.wallet.stellarPhone.v1";

function fmt(q: number): string {
  return q === 0 ? "0" : q.toFixed(7).replace(/0+$/, "").replace(/\.$/, ".0");
}

export function StellarCard() {
  const { toast } = useToast();
  const kpRef = useRef<Keypair | null>(null);
  const [addr, setAddr] = useState<string | null>(null);
  const [derivable, setDerivable] = useState<boolean | null>(null); // null = still deriving
  const [balances, setBalances] = useState<StellarBalance[] | null>(null);
  const [balErr, setBalErr] = useState<string | null>(null);
  const [phone, setPhone] = useState("");
  const [alias, setAlias] = useState<string | null>(null);
  const [binding, setBinding] = useState(false);
  const [trustBusy, setTrustBusy] = useState<string | null>(null);

  // ---- send state
  const [dest, setDest] = useState("");
  const [resolvedAlias, setResolvedAlias] = useState<string | null>(null);
  const [assetSel, setAssetSel] = useState("XLM");
  const [amount, setAmount] = useState("");
  const [memo, setMemo] = useState("");
  const [sending, setSending] = useState(false);
  const [sentHash, setSentHash] = useState<string | null>(null);

  // ---- buy state (SDEX)
  const [query, setQuery] = useState("");
  const [listings, setListings] = useState<StellarAssetListing[] | null>(null);
  const [picked, setPicked] = useState<StellarAssetListing | null>(null);
  const [pickedDomain, setPickedDomain] = useState<string | undefined>(undefined);
  const [spendXlm, setSpendXlm] = useState("");
  const [quote, setQuote] = useState<{ pricePerUnit: number; askAmount: number } | null>(null);
  const [quoteBusy, setQuoteBusy] = useState(false);
  const [buying, setBuying] = useState(false);
  const [buyHash, setBuyHash] = useState<string | null>(null);

  // ---- derivation: one phrase, two keyspaces -----------------------------
  useEffect(() => {
    let live = true;
    (async () => {
      const m = walletMnemonic();
      if (!m) {
        if (live) setDerivable(false);
        return;
      }
      try {
        const { stellarKeypairFromMnemonic } = await import("@/lib/payphone/stellar");
        const kp = await stellarKeypairFromMnemonic(m, 0);
        if (!live) return;
        kpRef.current = kp;
        setAddr(kp.publicKey());
        setDerivable(true);
        const savedPhone = localStorage.getItem(PHONE_KEY);
        if (savedPhone) {
          setPhone(savedPhone);
          setAlias(`${savedPhone}*${window.location.host}`);
        }
      } catch (e) {
        if (live) {
          setDerivable(false);
          console.error("[stellar] derivation failed:", e);
        }
      }
    })();
    return () => { live = false; };
  }, []);

  const loadBalances = useCallback(async () => {
    if (!kpRef.current) return;
    setBalances(null);
    setBalErr(null);
    try {
      setBalances(await stellarBalances(kpRef.current.publicKey()));
    } catch (e) {
      setBalErr(String((e as Error).message ?? e));
    }
  }, []);

  useEffect(() => { if (addr) void loadBalances(); }, [addr, loadBalances]);

  // Destination input: accept G… or phone*domain — never 0x….
  useEffect(() => {
    let live = true;
    (async () => {
      setResolvedAlias(null);
      const v = dest.trim();
      if (v.includes("*")) {
        const r = await stellarResolveFederation(v).catch(() => null);
        if (live && r && isStellarAddress(r)) setResolvedAlias(r);
      }
    })();
    return () => { live = false; };
  }, [dest]);

  const effectiveDest = resolvedAlias ?? (isStellarAddress(dest) ? dest.trim() : null);

  async function copyAddress() {
    if (!addr) return;
    const ok = await copyVerified(addr);
    toast({
      title: ok ? "Stellar address copied" : "Copy failed",
      description: ok
        ? `${shortStellar(addr)} — Stellar network ONLY. A 0x… wallet can never read these funds.`
        : "Clipboard is unavailable here — select the address text and copy it manually.",
      variant: ok ? "default" : "destructive",
    });
  }

  async function publishAlias() {
    if (!kpRef.current) return;
    const p = phone.trim().replace(/\D/g, "");
    if (p.length < 8) {
      toast({ title: "Enter your phone number", description: "The alias is your phone number on this deployment's domain.", variant: "destructive" });
      return;
    }
    setBinding(true);
    try {
      await stellarBindAlias(kpRef.current, p);
      localStorage.setItem(PHONE_KEY, p);
      setAlias(`${p}*${window.location.host}`);
      toast({ title: "Alias published", description: `Senders can now pay ${p}*${window.location.host} instead of your G… address.` });
    } catch (e) {
      toast({ title: "Publish failed", description: String((e as Error).message ?? e), variant: "destructive" });
    } finally {
      setBinding(false);
    }
  }

  async function toggleTrustline(open: boolean) {
    if (!kpRef.current) return;
    setTrustBusy(open ? "open" : "close");
    try {
      await stellarSetTrustline(kpRef.current, "USDC", STELLAR_USDC_ISSUER, open);
      toast({ title: open ? "USDC trustline added" : "USDC trustline removed", description: open ? "This account can now receive USDC on Stellar." : "The line stays until the balance is spent — the chain requires a zero balance to drop it." });
      await loadBalances();
    } catch (e) {
      toast({ title: open ? "Couldn't add trustline" : "Couldn't remove trustline", description: String((e as Error).message ?? e), variant: "destructive" });
    } finally {
      setTrustBusy(null);
    }
  }

  async function send() {
    if (!kpRef.current || !effectiveDest || !amount) return;
    setSending(true); setSentHash(null);
    try {
      const sel = balances?.find((b) => b.asset === assetSel);
      const r = await stellarSend(kpRef.current, {
        destination: effectiveDest,
        asset: assetSel,
        issuer: sel?.issuer ?? (assetSel === "USDC" ? STELLAR_USDC_ISSUER : null),
        amount,
        memo,
      });
      setSentHash(r.hash);
      toast({ title: "Payment signed & submitted", description: `${amount} ${assetSel} → ${shortStellar(effectiveDest)}${r.created ? " (account created)" : ""}` });
      setTimeout(loadBalances, 6000);
    } catch (e) {
      toast({ title: "Send not completed", description: String((e as Error).message ?? e), variant: "destructive" });
    } finally {
      setSending(false);
    }
  }

  async function search() {
    if (!query.trim()) return;
    setListings(null); setPicked(null); setQuote(null);
    try {
      const found = await stellarAssetSearch(query);
      setListings(found);
      if (found.length === 0) {
        toast({ title: "No assets matched", description: `Nothing on the Stellar network trades under "${query.trim()}" yet.` });
      }
    } catch (e) {
      toast({ title: "Asset search failed", description: String((e as Error).message ?? e), variant: "destructive" });
    }
  }

  async function pick(l: StellarAssetListing) {
    setPicked(l); setQuote(null); setBuyHash(null);
    setPickedDomain(undefined);
    const d = await stellarIssuerDomain(l.issuer).catch(() => undefined);
    setPickedDomain(d);
    setQuoteBusy(true);
    try {
      setQuote(await stellarOrderbookQuote(l.code, l.issuer));
    } catch { setQuote(null); }
    finally { setQuoteBusy(false); }
  }

  async function buy() {
    if (!kpRef.current || !picked) return;
    setBuying(true); setBuyHash(null);
    try {
      const r = await stellarBuyOnSdex(kpRef.current, {
        buyCode: picked.code,
        buyIssuer: picked.issuer,
        spendXlm: spendXlm.trim(),
        slippagePct: 2,
      });
      setBuyHash(r.hash);
      toast({ title: "SDEX order submitted", description: `Spent ${spendXlm} XLM → at least ${r.minOut} ${picked.code}` });
      setTimeout(loadBalances, 8000);
    } catch (e) {
      toast({ title: "Buy not completed", description: String((e as Error).message ?? e), variant: "destructive" });
    } finally {
      setBuying(false);
    }
  }

  // ------------------------------------------------------------- render --
  if (derivable === null) return null;

  if (!derivable) {
    return (
      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2 text-base">
            <Store className="h-4 w-4 text-primary" /> Stellar network — your non-EVM account
          </CardTitle>
          <p className="text-sm text-muted-foreground">
            This wallet was imported from a raw private key, which only exists on EVM chains.
            To get a Stellar account from the same recovery phrase, restore the wallet from its
            12-word phrase (Security → Reveal / re-import). One phrase, both chains.
          </p>
        </CardHeader>
      </Card>
    );
  }

  const xlm = balances?.find((b) => b.asset === "XLM");
  const usdcLine = balances?.find((b) => b.asset === "USDC" && b.issuer === STELLAR_USDC_ISSUER);
  const assetOptions = balances?.filter((b) => b.qty > 0 || b.asset === "XLM").map((b) => b.asset) ?? ["XLM"];
  const reserve = stellarMinReserve(balances?.filter((b) => b.issuer).length ?? 0);

  return (
    <Card className="border-sky-500/30">
      <CardHeader className="flex-row items-start justify-between space-y-0">
        <div className="space-y-1.5">
          <CardTitle className="flex items-center gap-2 text-base">
            <Store className="h-4 w-4 text-sky-600" /> Stellar network — your non-EVM account
          </CardTitle>
          <p className="text-sm text-muted-foreground">
            Derived from the same 12 words (SEP-0005 m/44&apos;/148&apos;/0&apos;) — one backup recovers
            BOTH chains. Signed locally, always.
          </p>
        </div>
        <Button size="sm" variant="outline" onClick={loadBalances} disabled={!addr}>
          {balances === null && !balErr ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="mr-1.5 h-3.5 w-3.5" />}
          Refresh
        </Button>
      </CardHeader>
      <CardContent className="space-y-4">
        {/* cross-chain warning — non-negotiable */}
        <div className="flex items-start gap-2 rounded-md border border-sky-500/40 bg-sky-500/5 px-3 py-2.5">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-sky-600" />
          <p className="text-xs leading-relaxed text-foreground/90">
            <b>This is the Stellar network, not an EVM chain.</b> Receive with <span className="font-mono">G…</span>
            {" "}addresses (or your phone alias below) ONLY. Funds sent to a <span className="font-mono">0x…</span> address
            or on an EVM network cannot be recovered by anyone — there is no bridge, no undo.
          </p>
        </div>

        {/* address + QR */}
        <div className="flex flex-col gap-4 sm:flex-row">
          <div className="rounded-xl bg-white p-2 ring-1 ring-black/10">
            {addr && <QRCodeSVG value={addr} size={112} />}
          </div>
          <div className="min-w-0 flex-1 space-y-2">
            <p className="text-xs uppercase tracking-wide text-muted-foreground">Stellar address — G… account id</p>
            <span className="break-all font-mono text-sm">{addr}</span>
            <div className="flex flex-wrap gap-2">
              <Button size="sm" variant="outline" onClick={copyAddress}>
                <Copy className="mr-1.5 h-3.5 w-3.5" /> Copy
              </Button>
              {addr && (
                <Button size="sm" variant="outline" onClick={() => window.open(`https://stellar.expert/explorer/public/account/${addr}`, "_blank")}>
                  <ExternalLink className="mr-1.5 h-3.5 w-3.5" /> Explorer
                </Button>
              )}
            </div>
          </div>
        </div>

        {/* federation alias */}
        <div className="space-y-2 rounded-md border bg-muted/40 p-3">
          <p className="text-xs font-medium uppercase tracking-wide text-muted-foreground">Phone alias — the one-line address</p>
          {alias ? (
            <div className="flex flex-wrap items-center gap-2">
              <span className="break-all font-mono text-sm text-emerald-700 dark:text-emerald-400">{alias}</span>
              <Badge variant="outline" className="border-emerald-500/40 text-emerald-600"><CheckCircle2 className="mr-1 h-3 w-3" /> published</Badge>
              <Button size="sm" variant="ghost" onClick={async () => {
                const ok = await copyVerified(alias);
                toast({ title: ok ? "Alias copied" : "Copy failed", description: ok ? `${alias} resolves to your G… address via SEP-2 federation.` : "Clipboard unavailable — copy manually.", variant: ok ? "default" : "destructive" });
              }}>
                <Copy className="mr-1.5 h-3.5 w-3.5" /> Copy alias
              </Button>
            </div>
          ) : (
            <div className="flex flex-col gap-2 sm:flex-row">
              <Input inputMode="tel" placeholder="+254 712 345 678" value={phone} onChange={(e) => setPhone(e.target.value)} className="sm:max-w-xs" />
              <Button size="sm" variant="outline" disabled={binding || !phone.trim()} onClick={publishAlias}>
                {binding ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <KeyRound className="mr-1.5 h-3.5 w-3.5" />}
                Publish alias
              </Button>
            </div>
          )}
          <p className="text-xs text-muted-foreground">
            Publishing signs a proof-of-control signature with your Stellar key — only the key holder can point
            this alias. Senders on any wallet that speaks SEP-2 can pay <span className="font-mono">{phone || "your-phone"}*{typeof window !== "undefined" ? window.location.host : "…"}</span>.
          </p>
        </div>

        {/* balances */}
        <div className="space-y-2">
          <div className="flex items-center justify-between">
            <p className="text-xs font-medium uppercase tracking-wide text-muted-foreground">Balances</p>
            {xlm && Number(xlm.qty) < reserve && (
              <span className="text-[11px] text-amber-600">below the ~{reserve} XLM reserve — top up XLM to activate</span>
            )}
          </div>
          {balErr && (
            <div className="rounded-md border border-destructive/30 bg-destructive/5 px-3 py-2.5">
              <p className="text-sm text-destructive">Couldn&apos;t read Stellar balances.</p>
              <p className="mt-0.5 text-xs text-muted-foreground">{balErr}</p>
              <Button size="sm" variant="outline" className="mt-1.5" onClick={loadBalances}><RefreshCw className="mr-1.5 h-3.5 w-3.5" /> Try again</Button>
            </div>
          )}
          {balances && (
            <div className="space-y-1.5">
              {balances.map((b) => (
                <div key={`${b.asset}-${b.issuer ?? "native"}`} className="flex flex-wrap items-center justify-between gap-2 rounded-md border px-3 py-2">
                  <span className="flex items-center gap-2 text-sm font-medium">
                    {b.asset}
                    {b.issuer && <span className="text-[11px] text-muted-foreground font-normal">(issued)</span>}
                    {b.issuer && !b.trustlineOpen && <Badge variant="outline" className="border-amber-500/40 text-amber-600">line frozen</Badge>}
                  </span>
                  <span className="font-mono text-sm">{fmt(b.qty)}</span>
                </div>
              ))}
              {balances.length === 0 && <p className="text-sm text-muted-foreground">Account not activated yet — send it ≥ 1 XLM to bring it on-ledger.</p>}
            </div>
          )}
          {/* trustline toggle — the one action a fresh account needs for USDC */}
          <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border px-3 py-2">
            <span className="text-sm">
              USDC trustline (Circle)
              {usdcLine ? <Badge variant="outline" className="ml-2 border-emerald-500/40 text-emerald-600">open</Badge>
                : <Badge variant="outline" className="ml-2">not enabled</Badge>}
            </span>
            {usdcLine ? (
              <Button size="sm" variant="ghost" className="text-destructive hover:text-destructive" disabled={trustBusy !== null} onClick={() => toggleTrustline(false)}>
                {trustBusy === "close" ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : null} Remove
              </Button>
            ) : (
              <Button size="sm" variant="outline" className="border-emerald-500/40 text-emerald-600" disabled={trustBusy !== null} onClick={() => toggleTrustline(true)}>
                {trustBusy === "open" ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <CheckCircle2 className="mr-1.5 h-3.5 w-3.5" />} Add USDC line
              </Button>
            )}
          </div>
          <p className="text-[11px] text-muted-foreground">
            A Stellar account must opt in to an issued asset before receiving it (0.5 XLM extra reserve per line).
            Exchanges that credit USDC/XLM with a MEMO: your memo goes in the send form below.
          </p>
        </div>

        <Separator />

        {/* send */}
        <div className="space-y-3">
          <p className="text-sm font-medium">Send on Stellar</p>
          <div className="space-y-1.5">
            <Label>Recipient — G… address or phone*alias</Label>
            <Input placeholder="GA5Z…  or  +254712…*payphone.host" value={dest} onChange={(e) => setDest(e.target.value)} className="font-mono text-sm" />
            {dest.trim() && !effectiveDest && (
              <p className="text-xs text-amber-600">Waiting for a valid G… address or a resolvable alias…</p>
            )}
            {resolvedAlias && (
              <p className="flex items-center gap-1.5 text-xs text-emerald-600">
                <CheckCircle2 className="h-3.5 w-3.5" /> alias resolves to {shortStellar(resolvedAlias)}
              </p>
            )}
            {dest.trim() && !dest.includes("*") && dest.trim().startsWith("0x") && (
              <p className="flex items-center gap-1.5 text-xs font-medium text-destructive">
                <AlertTriangle className="h-3.5 w-3.5" /> That is an EVM address — it cannot hold Stellar funds.
              </p>
            )}
          </div>
          <div className="grid grid-cols-2 gap-2 sm:grid-cols-3">
            <div className="space-y-1.5">
              <Label>Asset</Label>
              <Select value={assetSel} onValueChange={setAssetSel}>
                <SelectTrigger><SelectValue /></SelectTrigger>
                <SelectContent>{assetOptions.map((a) => <SelectItem key={a} value={a}>{a}</SelectItem>)}</SelectContent>
              </Select>
            </div>
            <div className="space-y-1.5">
              <Label>Amount</Label>
              <Input inputMode="decimal" placeholder="0.00" value={amount} onChange={(e) => setAmount(e.target.value)} />
            </div>
            <div className="space-y-1.5 col-span-2 sm:col-span-1">
              <Label>Memo (exchanges require it)</Label>
              <Input placeholder="optional" value={memo} onChange={(e) => setMemo(e.target.value)} maxLength={28} />
            </div>
          </div>
          <Button className="w-full" disabled={!effectiveDest || !amount || sending || Number(amount) <= 0} onClick={send}>
            {sending ? <><Loader2 className="mr-2 h-4 w-4 animate-spin" /> Signing &amp; submitting…</> : <><Send className="mr-2 h-4 w-4" /> Sign &amp; send</>}
          </Button>
          {sentHash && (
            <a className="flex items-center gap-1.5 text-xs text-primary hover:underline" href={`${STELLAR_EXPLORER_TX}${sentHash}`} target="_blank" rel="noreferrer">
              <ArrowRightLeft className="h-3 w-3" /> {sentHash.slice(0, 8)}…{sentHash.slice(-6)} on StellarExpert ↗
            </a>
          )}
        </div>

        <Separator />

        {/* buy — SDEX */}
        <div className="space-y-3">
          <p className="text-sm font-medium flex items-center gap-1.5"><Sprout className="h-4 w-4 text-primary" /> Buy on the SDEX — search any token, including brand-new ones</p>
          <div className="flex gap-2">
            <Input placeholder="token code — e.g. USDC, AQUA…" value={query} onChange={(e) => setQuery(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && void search()} />
            <Button variant="outline" onClick={search} disabled={!query.trim()}><Search className="mr-1.5 h-3.5 w-3.5" /> Search</Button>
          </div>
          {listings && (
            <div className="space-y-1.5">
              {listings.map((l) => (
                <button key={`${l.code}-${l.issuer}`} type="button"
                  className={`flex w-full flex-wrap items-center justify-between gap-2 rounded-md border px-3 py-2 text-left text-sm hover:border-primary/50 ${picked?.issuer === l.issuer && picked?.code === l.code ? "border-primary" : ""}`}
                  onClick={() => void pick(l)}>
                  <span className="font-medium">{l.code}</span>
                  <span className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
                    {l.authRequired && <Badge variant="outline" className="text-[10px] text-amber-600">auth required</Badge>}
                    {shortStellar(l.issuer)} · {l.trustlines.toLocaleString()} holders
                  </span>
                </button>
              ))}
            </div>
          )}
          {picked && (
            <div className="space-y-2 rounded-md border bg-muted/40 p-3">
              <p className="text-xs text-muted-foreground">
                Buying <b>{picked.code}</b> from issuer {shortStellar(picked.issuer)}
                {pickedDomain && <> — issuer domain: <span className="font-mono">{pickedDomain}</span> (verify it before buying: a token code alone is forgeable)</>}
              </p>
              {quoteBusy ? (
                <p className="flex items-center gap-1.5 text-xs text-muted-foreground"><Loader2 className="h-3 w-3 animate-spin" /> reading the order book…</p>
              ) : quote ? (
                <p className="text-xs">Best ask: <b>1 {picked.code} ≈ {quote.pricePerUnit.toPrecision(6)} XLM</b> ({fmt(quote.askAmount)} at that price)</p>
              ) : (
                <p className="text-xs text-amber-600">No XLM market for {picked.code} right now — nothing to fill against.</p>
              )}
              <div className="grid gap-2 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label>Spend XLM</Label>
                  <Input inputMode="decimal" placeholder="10.00" value={spendXlm} onChange={(e) => setSpendXlm(e.target.value)} />
                </div>
                <div className="flex items-end">
                  <Button className="w-full" disabled={!quote || !spendXlm || buying || Number(spendXlm) <= 0} onClick={buy}>
                    {buying ? <><Loader2 className="mr-2 h-4 w-4 animate-spin" /> Filling…</> : <><ArrowDownToLine className="mr-2 h-4 w-4" /> Market buy (2% slip)</>}
                  </Button>
                </div>
              </div>
              {quote && spendXlm && Number(spendXlm) > 0 && (
                <p className="text-xs text-muted-foreground">
                  ≈ {(Number(spendXlm) / quote.pricePerUnit).toFixed(7)} {picked.code} minimum after slippage — the chain reverts the whole payment instead of overfilling.
                </p>
              )}
              {buyHash && (
                <a className="flex items-center gap-1.5 text-xs text-primary hover:underline" href={`${STELLAR_EXPLORER_TX}${buyHash}`} target="_blank" rel="noreferrer">
                  <ArrowRightLeft className="h-3 w-3" /> {buyHash.slice(0, 8)}…{buyHash.slice(-6)} on StellarExpert ↗
                </a>
              )}
            </div>
          )}
          <p className="text-[11px] text-muted-foreground">
            Bought tokens sit in your balances above — hold them, pay with them, or send them anywhere on Stellar.
          </p>
        </div>
      </CardContent>
    </Card>
  );
}
