// A child process that reports one JSON event per stdout line ({ "event": name, ... }). Taker A
// and the system under test both speak this; anything else on stdout is ignored, stderr is kept
// for failure messages.
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';

export type Event = { event: string; at: number; [k: string]: any };

export function jsonProcess(command: string, args: string[], opts: { cwd?: string; label: string }) {
  const child = spawn(command, args, { cwd: opts.cwd, stdio: ['pipe', 'pipe', 'pipe'] });
  const seen: Event[] = [];
  const waiters: { match: (e: Event) => boolean; resolve: (e: Event) => void; reject: (e: Error) => void }[] = [];
  let stderr = '';
  let exitCode: number | null | undefined;
  const tail = () => (stderr ? `\n${opts.label} stderr:\n${stderr.slice(-3000)}` : '');
  child.stderr.on('data', d => {
    stderr += d;
  });
  createInterface({ input: child.stdout }).on('line', line => {
    let e: Event;
    try {
      e = { ...JSON.parse(line), at: performance.now() };
    } catch {
      return;
    }
    if (typeof e.event !== 'string') return;
    seen.push(e);
    for (const w of waiters.splice(0)) {
      if (w.match(e)) w.resolve(e);
      else if (e.event === 'error') w.reject(new Error(`${opts.label} ${e.name ?? 'error'}: ${e.message}`));
      else waiters.push(w);
    }
  });
  const exited = new Promise<number | null>(resolve => child.on('exit', code => {
    exitCode = code;
    for (const w of waiters.splice(0)) w.reject(new Error(`${opts.label} exited (${code}) while waiting${tail()}`));
    resolve(code);
  }));
  return {
    seen,
    exited,
    stderr: () => stderr,
    /** Writes one line to the child's stdin. */
    send(line: string) {
      child.stdin.write(`${line}\n`);
    },
    /** The first event named `name` (and matching `where`), past or future. An `error` event fails it. */
    next(name: string, where: (e: Event) => boolean = () => true, ms = 120_000): Promise<Event> {
      const match = (e: Event) => e.event === name && where(e);
      const hit = seen.find(match);
      if (hit) return Promise.resolve(hit);
      const err = seen.find(e => e.event === 'error');
      if (err && name !== 'error') {
        return Promise.reject(new Error(`${opts.label} ${err.name ?? 'error'}: ${err.message}`));
      }
      if (exitCode !== undefined) {
        return Promise.reject(new Error(`${opts.label} already exited (${exitCode})${tail()}`));
      }
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`${opts.label}: no "${name}" in ${ms} ms${tail()}`)), ms);
        waiters.push({
          match,
          resolve: e => {
            clearTimeout(timer);
            resolve(e);
          },
          reject: e => {
            clearTimeout(timer);
            reject(e);
          },
        });
      });
    },
    async stop() {
      if (exitCode !== undefined) return;
      child.kill('SIGTERM');
      const timer = setTimeout(() => child.kill('SIGKILL'), 10_000);
      await exited;
      clearTimeout(timer);
    },
  };
}
export type JsonProcess = ReturnType<typeof jsonProcess>;
