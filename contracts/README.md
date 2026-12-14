# Contracts

The covenants Striker settles with, written once in Arkade Language and shared by every
implementation. Rust and TypeScript load the same compiled artifact; golden vectors pin the bytes.

| File                                       | What                                                                                                                                                                                                            |
| ------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [offer.ark](./offer.ark)                   | The maker's offer: fill at the signed price (sell BTC, sell the asset), renewal by Striker, owner withdraw, unilateral exit                                                                                     |
| `offer.json`                               | Its artifact, compiled by `arkadec` 0.2.0. Checked in; never edit by hand                                                                                                                                       |
| [loader.ts](./loader.ts)                   | Artifact → scripts, taproot tree, address. arkd is the only co-signer: `<OPERATOR_KEY:fn>` is arkd's key tweaked by `fn`                                                                                        |
| [offer.ts](./offer.ts)                     | The offer's constructor values (maker, epoch, asset; Striker's renew key and window, the maker's renewal fee cap `maxFee`), quote encoding, quote tag and signature, fill witness                               |
| [crates/contracts](../crates/contracts)    | The Rust twin of `loader.ts` and `offer.ts` (`striker-contracts`), on ark-core/ark-script; embeds `offer.json`                                                                                                  |
| [vectors/offer.json](./vectors/offer.json) | Fixed inputs → Arkade Scripts, leaves (tree order), pkScript, address; a buyBtc and a sellBtc quote with digest and fill witness; the same instance with asset group index 0x8000, and with a non-zero `maxFee` |

```sh
cargo install arkade-compiler --version 0.2.0 --locked   # once: the pinned compiler
npm run contracts   # compile offer.ark → offer.json, regenerate vectors/offer.json
npm test            # offline: artifact matches its source; the loader reproduces the vectors
cargo test          # offline: the Rust loader reproduces the same vectors
```

A change to `offer.ark` changes the address of every new offer. Regenerate the artifact and the
vectors in the same commit, and review the vector diff like code.

## Checked so far

- Both loaders, TypeScript and Rust, reproduce `vectors/offer.json` byte for byte: Arkade
  Scripts, leaves, pkScript, address, quote tag and digest, signature, fill witness, for a quote
  on each side and for an asset group index of 0x8000 (a three-byte script number).
- The loader's owner, exit and Fill leaves equal the spike's hand-built ones for the same keys and
  script, byte for byte.
- On regtest (arkd v0.9.27), the spike's arkd offers are now built from this artifact: Ark Labs'
  Intents client trades against it over Nostr (`npm run harness`, `spike/70`), and arkd itself
  rejects a fill that underpays the maker by one sat (`input 1: … OP_VERIFY failed`, `spike/60`).
- Renewal (`harness/tests/30-renew`): Striker renews an offer through a real batch with arkd as
  the only co-signer (no emulator); script and assets carry over and the expiry moves out, at the
  same value or `maxFee` sats less (arkd takes the difference as fee, more than its regtest fee
  program asks for). arkd refuses, at registration, a renewal that pays `maxFee` + 1, changes
  script or assets, adds an onchain output, names another or an extra cosigner, comes before the
  window, or lacks Striker's signature, and refuses an offchain spend through the renew leaf.
- The other paths on arkd (`harness/tests/70-covenant-paths`): sellBtc fills a pure-sats offer
  (the asset lookup on the maker input reads 0) and refuses each attack at its own check; a
  buyBtc price check with products above 2^64 refuses a fill one sat short (exact big-integer
  products, no wrap-around); the owner leaf withdraws with arkd's co-signature. The exit leaf:
  an L1 unroll, refused before arkd's exit delay and spent by the maker alone after it
  (`npm run harness:exit`, ~30 minutes of wall-clock time).

## Renewal

Offers rest unattended, so Striker renews them: `renew` is a batch-registration-only path whose
leaf needs Striker's key (`striker`), so nobody else can register a renewal and lock the offer out
of fills for a round. The renewed output must keep script and assets exactly and may be at most
`maxFee` sats short of the input: arkd's fee is the intent's Σin − Σout, so that is what a renewal
can pay arkd. arkd's intent fee program charges nothing for inputs near expiry today (Mutinynet,
mainnet and regtest), but the operator can change it at runtime; with `maxFee` (the maker's
choice per offer, 1000 sats by default, as in Ark Labs' `DelegatedVtxo`) offers stay renewable if
it does. The renew function is `requireRenewal` inlined with the value flag off and this cap
added, as Ark Labs' `DelegatedVtxo` `renew` does. Unlike theirs, it also pins the proof to exactly
two outputs, the renewed coin and the extension packet: only Striker can register a renewal (its
key is in the leaf), and without the pin it could add an output of its own and keep up to `maxFee`
sats per renewal instead of paying them to arkd. The cost is one offer per renewal intent; many
intents still share a batch. `cosigner` pins Striker's tree-signer key as the batch's only cosigner, so the renewed tree is signed by arkd and Striker
alone. Quotes are bound to maker, epoch, asset and side, not to the Striker key or window: the
epoch is the maker's explicit nonce, and bumping it is how a maker voids every earlier quote.

The renew leaf assumes arkd's intent proof layout: proof input 0 is the BIP322 message input and
`onchain_output_indexes` is serialized as `[]`. An arkd upgrade must re-run
`harness/tests/30-renew.test.ts`.

arkd script-checks `estimate-intent-fee` and `delete` proofs as well as registrations, so `renew`
admits all three: an estimate gets every renewal check (it carries the registration's fields), and
a `delete` (only Striker can sign the leaf) must have just one zero-value output, the packet
carrying the script. Striker asks arkd for the fee before registering and withdraws a renewal that
failed (`harness/tests/30-renew.test.ts`).
