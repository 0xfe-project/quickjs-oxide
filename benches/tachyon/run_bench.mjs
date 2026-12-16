#!/usr/bin/env node
import { execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { performance } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(__dirname, '../..');
const aotc = resolve(repoRoot, 'target/release/tachyon-aotc');
const qjs = resolve(repoRoot, 'target/release/qjs');
const nodeBin = process.env.NODE_BIN || '/home/lemonhx/.nvm/versions/node/v26.14.0/bin/node';
const bunBin = process.env.BUN_BIN || '/home/lemonhx/.bun/bin/bun';

const benches = [
  { name: 'fib' },
  { name: 'intloop' },
  { name: 'floatloop' },
  { name: 'sieve' },
  { name: 'matmul' },
  { name: 'nbody' },
  { name: 'quicksort' },
  { name: 'arrayops' },
  { name: 'closures' },
  { name: 'shape-objfield' },
  { name: 'strconcat' },
  { name: 'alloc' },
  { name: 'mapfilter' },
];

const tmpDir = '/tmp/tachyon_bench_run';
mkdirSync(tmpDir, { recursive: true });

function runTimed(cmd, args, runs = 3, timeoutMs = 180000) {
  const times = [];
  let stdout = '';
  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    const out = execFileSync(cmd, args, {
      encoding: 'utf8',
      timeout: timeoutMs,
      maxBuffer: 16 * 1024 * 1024,
    });
    const dt = performance.now() - t0;
    times.push(dt);
    stdout = out.trim();
    if (dt > 8000) break;
  }
  times.sort((a, b) => a - b);
  const median = times[Math.floor(times.length / 2)];
  return { ms: Math.round(median * 10) / 10, stdout, runs: times.length };
}

const rows = [];
let allMatched = true;

for (const b of benches) {
  const tsPath = resolve(__dirname, b.name + '.ts');
  const jsPath = resolve(tmpDir, b.name + '.js');
  const bin = resolve(tmpDir, b.name + '_aot');

  execFileSync(aotc, [tsPath, '--release', '--emit-js', jsPath, '-o', bin], { stdio: 'pipe' });

  const aotRes = runTimed(bin, [], 3);
  const qjsRes = runTimed(qjs, [jsPath], 3);
  const nodeRes = runTimed(nodeBin, [tsPath], 3);
  const bunRes = runTimed(bunBin, [tsPath], 3);

  const match =
    aotRes.stdout === qjsRes.stdout &&
    aotRes.stdout === nodeRes.stdout &&
    aotRes.stdout === bunRes.stdout;
  if (!match) allMatched = false;

  const row = {
    name: b.name,
    match,
    aotMs: aotRes.ms,
    qjsMs: qjsRes.ms,
    nodeMs: nodeRes.ms,
    bunMs: bunRes.ms,
    speedupVsQjs: Math.round((qjsRes.ms / aotRes.ms) * 100) / 100,
    output: aotRes.stdout,
  };
  rows.push(row);
  console.error(
    `[${b.name}] match=${match} | AOT=${row.aotMs}ms | qjs=${row.qjsMs}ms (${row.speedupVsQjs}x) | Node=${row.nodeMs}ms | Bun=${row.bunMs}ms`
  );
}

writeFileSync(resolve(__dirname, 'results.json'), JSON.stringify({ allMatched, rows }, null, 2));
console.log(JSON.stringify({ allMatched, rows }, null, 2));
if (!allMatched) process.exit(1);
