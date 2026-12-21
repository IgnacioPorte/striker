// Byte encodings without Node's `Buffer`, so the SDK runs in browsers as well.
export { bytesToHex as hex, hexToBytes as unhex } from '@noble/hashes/utils.js';

export function base64(bytes: Uint8Array): string {
  let binary = '';
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary);
}

export const unbase64 = (s: string): Uint8Array => Uint8Array.from(atob(s), c => c.charCodeAt(0));
