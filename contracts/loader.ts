// Loads an `arkadec` artifact (contracts/*.json) into scripts, a taproot tree and an address.
// Deliberately thin, so the Rust loader can match it byte for byte (checked by golden vectors):
//
//   <OPERATOR_KEY>          arkd's signer key (x-only)
//   <OPERATOR_KEY:fn>       arkd's signer key tweaked by fn's Arkade Script: arkd co-signs. There
//                           is no emulator reading; the separate emulator is out of scope.
//   <OPERATOR_EXIT_DELAY>   arkd's unilateral exit delay as a BIP68 time-based sequence
//   <param>, <param.field>  a constructor value; AssetId flattens to `.txid` (pushed in the VM's
//                           internal byte order, the reverse of the serialized id) and `.gidx`
//
// Tokens: `OP_N` (0–16) small ints, `OP_X` opcodes, decimal script numbers, `0x…` byte pushes.
// Leaves keep the artifact's spend-group order, which fixes the tree and so the address.
import { arkade, asset, type TapLeafScript, VtxoScript } from '@arkade-os/sdk';
import { Script } from '@scure/btc-signer';

export interface Artifact {
  contractName: string;
  constructorInputs: { name: string; type: string }[];
  functions: {
    name: string;
    arkade?: { inputs: { name: string; type: string }[]; asm: string[] };
    leaves: { name: string; witness: { name: string; type: string; injected?: boolean }[]; asm: string[] }[];
  }[];
}

/** What the operator contributes to every instance: its signer key and unilateral exit delay. */
export interface Operator {
  key: Uint8Array;
  exitDelaySeconds: bigint;
}
/** Constructor values by name: `pubkey`/`bytes32`/`bytes` as bytes, `int` as bigint, `AssetId` as its string id. */
export type Args = Record<string, Uint8Array | bigint | string>;

type Op = string | number | bigint | Uint8Array;
const hexBytes = (s: string) => Uint8Array.from(Buffer.from(s, 'hex'));

/** BIP68: type flag (bit 22) and the delay in units of 512 seconds. */
export function bip68Seconds(seconds: bigint): bigint {
  if (seconds <= 0n || seconds % 512n !== 0n || seconds / 512n > 0xffffn) {
    throw new RangeError(`exit delay ${seconds}s is not a positive multiple of 512 below 2^25`);
  }
  return (1n << 22n) | (seconds / 512n);
}

/** Flattens constructor values to the placeholder paths the artifact uses. */
function flatten(artifact: Artifact, args: Args): Map<string, Op> {
  const out = new Map<string, Op>();
  for (const { name, type } of artifact.constructorInputs) {
    const v = args[name];
    if (v === undefined) throw new Error(`${artifact.contractName}: missing constructor value "${name}"`);
    if (type === 'AssetId') {
      const id = asset.AssetId.fromString(String(v)).serialize(); // txid (32) ‖ gidx (u16 LE)
      out.set(`${name}.txid`, id.slice(0, 32).reverse());
      out.set(`${name}.gidx`, BigInt(new DataView(id.buffer, id.byteOffset + 32, 2).getUint16(0, true)));
    } else if (type === 'pubkey' || type === 'bytes32') {
      if (!(v instanceof Uint8Array) || v.length !== 32) {
        throw new Error(`${artifact.contractName}: "${name}" must be 32 bytes`);
      }
      out.set(name, v);
    } else if (type === 'bytes') {
      if (!(v instanceof Uint8Array)) throw new Error(`${artifact.contractName}: "${name}" must be bytes`);
      out.set(name, v);
    } else if (type === 'int') {
      if (typeof v !== 'bigint') throw new Error(`${artifact.contractName}: "${name}" must be a bigint`);
      out.set(name, v);
    } else throw new Error(`${artifact.contractName}: constructor type ${type} is not supported yet`);
  }
  return out;
}

/** Script encoders take numbers, not bigints; every value here is far below 2^53. */
const num = (v: Op): Op => {
  if (typeof v !== 'bigint') return v;
  if (v > BigInt(Number.MAX_SAFE_INTEGER) || v < -BigInt(Number.MAX_SAFE_INTEGER)) {
    throw new RangeError(`script number ${v} out of range`);
  }
  return Number(v);
};

function ops(asm: string[], resolve: (placeholder: string) => Op): Op[] {
  return asm.map(token => num(tokenOp(token, resolve)));
}
function tokenOp(token: string, resolve: (placeholder: string) => Op): Op {
  {
    if (token.startsWith('<') && token.endsWith('>')) return resolve(token.slice(1, -1));
    const small = /^OP_(\d+)$/.exec(token);
    if (small) return Number(small[1]);
    if (token.startsWith('OP_')) return token.slice(3);
    if (/^-?\d+$/.test(token)) return BigInt(token);
    if (/^0x([0-9a-f]{2})*$/i.test(token)) return hexBytes(token.slice(2));
    throw new Error(`unknown asm token ${token}`);
  }
}

export interface Instance {
  /** Arkade Script bytes per operator-enforced function. */
  arkade: Record<string, Uint8Array>;
  /** Tapleaf script bytes by leaf name, and the taproot tree built from them in artifact order. */
  leafScripts: Record<string, Uint8Array>;
  tree: VtxoScript;
  /** The tapleaf to spend a leaf by name (looked up by script: `tree.leaves` is in DFS order). */
  leaf(name: string): TapLeafScript;
  address(prefix: string, operatorKey: Uint8Array): string;
  /** Arkade witness for `fn`, bottom to top, from values in its declared input order. */
  witness(fn: string, values: Record<string, Uint8Array>): Uint8Array[];
}

export function instantiate(artifact: Artifact, args: Args, operator: Operator): Instance {
  const values = flatten(artifact, args);
  const arkadeScripts: Record<string, Uint8Array> = {};
  for (const f of artifact.functions) {
    if (!f.arkade) continue;
    arkadeScripts[f.name] = arkade.ArkadeScript.encode(ops(f.arkade.asm, p => {
      const v = values.get(p);
      if (v === undefined) throw new Error(`${f.name}: unresolved placeholder <${p}>`);
      return v;
    }) as any);
  }
  const leafScripts: Record<string, Uint8Array> = {};
  const order: Uint8Array[] = [];
  for (const f of artifact.functions) {
    for (const l of f.leaves) {
      const script = Script.encode(ops(l.asm, p => {
        if (p === 'OPERATOR_KEY') return operator.key;
        if (p.startsWith('OPERATOR_KEY:')) {
          const fn = arkadeScripts[p.slice('OPERATOR_KEY:'.length)];
          if (!fn) throw new Error(`${l.name}: <${p}> names no Arkade Script function`);
          return arkade.computeArkadeScriptPublicKey(operator.key, fn);
        }
        if (p === 'OPERATOR_EXIT_DELAY') return bip68Seconds(operator.exitDelaySeconds);
        const v = values.get(p);
        if (v === undefined) throw new Error(`${l.name}: unresolved placeholder <${p}>`);
        return v;
      }) as any);
      if (leafScripts[l.name]) throw new Error(`duplicate leaf name ${l.name}`);
      leafScripts[l.name] = script;
      order.push(script);
    }
  }
  const tree = new VtxoScript(order);
  return {
    arkade: arkadeScripts,
    leafScripts,
    tree,
    leaf: name => {
      const s = leafScripts[name];
      if (!s) throw new Error(`no leaf ${name}`);
      return tree.findLeaf(Buffer.from(s).toString('hex'));
    },
    address: (prefix, operatorKey) => tree.address(prefix, operatorKey).encode(),
    witness: (fn, given) => {
      const f = artifact.functions.find(x => x.name === fn && x.arkade);
      if (!f?.arkade) throw new Error(`no Arkade Script function ${fn}`);
      // ABI: inputs are pushed in reverse, so the first declared input ends up on top.
      return f.arkade.inputs.map(i => {
        const v = given[i.name];
        if (!v) throw new Error(`${fn}: missing witness value "${i.name}"`);
        return v;
      }).reverse();
    },
  };
}
