/**
 * SEP-0005 derivation conformance check — the five official test vectors
 * from stellar/stellar-protocol (ecosystem/sep-0005.md). The shipped
 * derivation (src/lib/payphone/stellar.ts) must reproduce ALL of them,
 * byte-for-byte, before any Stellar UI ever shows a derived address.
 *
 * Run: bun scripts/check_stellar_derivation.ts
 */
import { stellarKeypairFromMnemonic } from "../src/lib/payphone/stellar";

const VECTORS: { mnemonic: string; passphrase?: string; expect: string }[] = [
  {
    mnemonic: "illness spike retreat truth genius clock brain pass fit cave bargain toe",
    expect: "GDRXE2BQUC3AZNPVFSCEZ76NJ3WWL25FYFK6RGZGIEKWE4SOOHSUJUJ6",
  },
  {
    mnemonic: "resource asthma orphan phone ice canvas fire useful arch jewel impose vague theory cushion top",
    expect: "GAVXVW5MCK7Q66RIBWZZKZEDQTRXWCZUP4DIIFXCCENGW2P6W4OA34RH",
  },
  {
    mnemonic: "bench hurt jump file august wise shallow faculty impulse spring exact slush thunder author capable act festival slice deposit sauce coconut afford frown better",
    expect: "GC3MMSXBWHL6CPOAVERSJITX7BH76YU252WGLUOM5CJX3E7UCYZBTPJQ",
  },
  {
    mnemonic: "cable spray genius state float twenty onion head street palace net private method loan turn phrase state blanket interest dry amazing dress blast tube",
    passphrase: "p4ssphr4se",
    expect: "GDAHPZ2NSYIIHZXM56Y36SBVTV5QKFIZGYMMBHOU53ETUSWTP62B63EQ",
  },
  {
    mnemonic: "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
    expect: "GB3JDWCQJCWMJ3IILWIGDTQJJC5567PGVEVXSCVPEQOTDN64VJBDQBYX",
  },
];

let failed = 0;
for (const [i, v] of VECTORS.entries()) {
  const kp = await stellarKeypairFromMnemonic(v.mnemonic, 0, v.passphrase ?? "");
  const got = kp.publicKey();
  const ok = got === v.expect;
  if (!ok) failed++;
  console.log(`  test ${i + 1}: ${ok ? "PASS" : "FAIL"}  got ${got}`);
  if (!ok) console.log(`           expected ${v.expect}`);
}

if (failed > 0) {
  console.error(`\n${failed}/${VECTORS.length} vectors FAILED — do not ship.`);
  process.exit(1);
}
console.log(`\nAll ${VECTORS.length} SEP-0005 vectors reproduce exactly.`);
