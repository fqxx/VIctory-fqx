// Splits natives into decompile batches: for each batch, a mini PE
// (mini-pe.js --depth 2) and the addresses (handler + implementation) to pass to
// REA batch_decompile. The implementation is the handler's first call that is
// not the native lock's enter/leave. Also writes map.tsv (hash, rva, args, ret,
// impl) for decomp-write.js.
// Usage: node decomp-batches.js <exe> <natives.tsv> <out-dir> [--filter args=0,ret!=void]
//        [--skip <dir-of-.c-files>]... [--per-batch 150]
const fs = require('fs');
const path = require('path');
const { execFileSync } = require('child_process');
const [exe, tsv, outDir, ...opts] = process.argv.slice(2);
let filter = '', perBatch = 150;
const skipDirs = [];
for (let i = 0; i < opts.length; i += 2) {
  if (opts[i] === '--filter') filter = opts[i + 1];
  else if (opts[i] === '--skip') skipDirs.push(opts[i + 1]);
  else if (opts[i] === '--per-batch') perBatch = parseInt(opts[i + 1], 10);
  else throw new Error('unknown option ' + opts[i]);
}
const tests = filter ? filter.split(',').map((t) => {
  const m = t.match(/^(args|ret)(!=|=)(.+)$/);
  if (!m) throw new Error('bad filter ' + t);
  const col = m[1] === 'args' ? 2 : 3;
  return (row) => (m[2] === '=' ? row[col] === m[3] : row[col] !== m[3]);
}) : [];
const skip = new Set();
for (const d of skipDirs) for (const f of fs.readdirSync(d)) if (f.endsWith('.c')) skip.add(f.slice(0, -2));

const b = fs.readFileSync(exe);
const textVa = 0x1000, textRaw = 0x400, textEnd = 0x5f40966;
const pdata = 0x6e03a00, pdataCount = 0x36cbac / 12;
const LOCK = new Set([0x4b40, 0x4d9dab0]);
function bounds(rva) {
  let lo = 0, hi = pdataCount - 1;
  while (lo <= hi) {
    const m = (lo + hi) >> 1, s = b.readUInt32LE(pdata + m * 12), e = b.readUInt32LE(pdata + m * 12 + 4);
    if (s > rva) hi = m - 1; else if (e <= rva) lo = m + 1; else return [s, e];
  }
  return null;
}
function impl(rva) {
  const bd = bounds(rva);
  if (!bd) return -1;
  for (let p = bd[0] - textVa + textRaw; p < bd[1] - textVa + textRaw - 4; p++) {
    if (b[p] !== 0xe8) continue;
    const t = (p - textRaw + textVa) + 5 + b.readInt32LE(p + 1);
    if (t < textVa || t >= textEnd || LOCK.has(t)) continue;
    return t;
  }
  return -1;
}

const rows = fs.readFileSync(tsv, 'utf8').split('\n').filter((l) => l && l[0] !== '#').map((l) => l.split('\t'))
  .filter((row) => !skip.has(row[0]) && tests.every((t) => t(row)));
for (const r of rows) {
  const i = impl(parseInt(r[1], 16));
  r[4] = i >= 0 ? i.toString(16) : '-';
}
const implCount = new Map();
for (const r of rows) if (r[4] !== '-') implCount.set(r[4], (implCount.get(r[4]) || 0) + 1);
fs.mkdirSync(outDir, { recursive: true });
fs.writeFileSync(path.join(outDir, 'map.tsv'), '# hash\trva\targs\tret\timpl\n' + rows.map((r) => r.slice(0, 5).join('\t')).join('\n') + '\n');
const hex = (r) => '0x' + (0x140000000 + parseInt(r, 16)).toString(16);
const plan = [];
for (let n = 0; n * perBatch < rows.length; n++) {
  const part = rows.slice(n * perBatch, (n + 1) * perBatch);
  const pe = path.join(outDir, `batch${n + 1}.exe`);
  execFileSync(process.execPath, [path.join(__dirname, 'mini-pe.js'), exe, pe, '--depth', '2', ...part.map((r) => r[1])], { stdio: 'ignore' });
  const addrs = new Set();
  for (const r of part) {
    addrs.add(hex(r[1]));
    // Implementations shared by several natives (generic helpers) are left out.
    if (r[4] !== '-' && implCount.get(r[4]) === 1) addrs.add(hex(r[4]));
  }
  plan.push({ pe, natives: part.length, addresses: [...addrs] });
}
fs.writeFileSync(path.join(outDir, 'plan.json'), JSON.stringify(plan));
console.error(`${rows.length} natives (skipped ${skip.size}) -> ${plan.length} batches; plan.json, map.tsv in ${outDir}`);
