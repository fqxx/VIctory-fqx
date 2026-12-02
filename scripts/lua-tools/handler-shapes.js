// For every handler in natives.tsv: argument count, return kind and the first
// game function it calls, read from the handlers' regular clang shape:
//   cmp [rcx+10h],0 / js ; mov rsi, rcx ; lea rdi,[lock] ; call lock_enter ;
//   mov rax,[rsi] ; loads from [rax+8*i] ; call impl ; (mov rcx,[rsi+8] ; store) ; leave
// Usage: node handler-shapes.js <exe> <natives.tsv> > shapes.tsv
const fs = require('fs');
const [exePath, tsvPath] = process.argv.slice(2);
const b = fs.readFileSync(exePath);
const textVa = 0x1000, textRaw = 0x400;
const pdata = 0x6e03a00, pdataCount = 0x36cbac / 12;
const off = (rva) => rva - textVa + textRaw;
function bounds(rva) {
  let lo = 0, hi = pdataCount - 1;
  while (lo <= hi) {
    const m = (lo + hi) >> 1, s = b.readUInt32LE(pdata + m * 12), e = b.readUInt32LE(pdata + m * 12 + 4);
    if (s > rva) hi = m - 1; else if (e <= rva) lo = m + 1; else return [s, e];
  }
  return null;
}
const rows = fs.readFileSync(tsvPath, 'utf8').split('\n').filter((l) => l && !l.startsWith('#')).map((l) => l.split('\t'));
const out = ['# hash\trva\targs\tret\tfloat_args\timpl_rva\tsize'];
const callCounts = new Map();
const parsed = [];
for (const [hash, rvaHex] of rows) {
  const rva = parseInt(rvaHex, 16);
  const bd = bounds(rva);
  if (!bd) continue;
  const [s, e] = bd;
  const calls = [];
  for (let p = off(s); p < off(e) - 4; p++) {
    if (b[p] === 0xe8) calls.push([p, (p - textRaw + textVa) + 5 + b.readInt32LE(p + 1)]);
  }
  // "mov rax,[rsi]" (48 8b 06) starts the argument loads; the arguments are
  // the [rax + disp] operands up to the next call.
  let maxSlot = -1, floats = 0;
  const start = b.indexOf(Buffer.from([0x48, 0x8b, 0x06]), off(s));
  const firstCallAfter = start >= 0 && start < off(e) ? calls.find(([p]) => p > start) : null;
  if (start >= 0 && start < off(e)) {
    const end = firstCallAfter ? firstCallAfter[0] : off(e);
    for (let p = start + 3; p < end - 1; p++) {
      const op = b[p], modrm = b[p + 1];
      const isLoad = op === 0x8b || op === 0x10 || op === 0x8a || op === 0xb6 || op === 0xbe || op === 0x63;
      if (!isLoad) continue;
      const mod = modrm >> 6, rm = modrm & 7;
      if (rm !== 0) continue; // base rax
      let disp = -1;
      if (mod === 0) disp = 0;
      else if (mod === 1) disp = b[p + 2];
      if (disp < 0 || disp % 8 !== 0 || disp > 0xf8) continue;
      maxSlot = Math.max(maxSlot, disp / 8);
      if (op === 0x10 && b[p - 1] === 0xfa) floats++; // vmovss xmm, [rax+disp]
    }
  }
  // Return: the result slots at [rsi+8] loaded after the implementation call.
  const after = firstCallAfter ? firstCallAfter[0] : off(s);
  const body = b.subarray(after, off(e));
  let ret = 'void';
  const r8 = body.indexOf(Buffer.from([0x48, 0x8b, 0x4e, 0x08])) >= 0 || body.indexOf(Buffer.from([0x48, 0x8b, 0x46, 0x08])) >= 0;
  if (r8) {
    if (body.indexOf(Buffer.from([0xc5, 0xfa, 0x11, 0x01])) >= 0 || body.indexOf(Buffer.from([0xc5, 0xfa, 0x11, 0x00])) >= 0) ret = 'float';
    else if (body.indexOf(Buffer.from([0xc5, 0xf8, 0x11])) >= 0 || body.indexOf(Buffer.from([0xc5, 0xf9, 0xd6])) >= 0) ret = 'vector';
    else ret = 'int';
  }
  const impl = firstCallAfter ? firstCallAfter[1] : -1;
  callCounts.set(impl, (callCounts.get(impl) || 0) + 1);
  parsed.push([hash, rva, maxSlot + 1, ret, floats, impl, e - s]);
}
for (const [hash, rva, args, ret, floats, impl, size] of parsed) {
  out.push([hash, rva.toString(16), args, ret, floats, impl >= 0 ? impl.toString(16) : '-', size].join('\t'));
}
console.log(out.join('\n'));
const byArgs = new Map(), byRet = new Map();
for (const p of parsed) { byArgs.set(p[2], (byArgs.get(p[2]) || 0) + 1); byRet.set(p[3], (byRet.get(p[3]) || 0) + 1); }
console.error('args:', [...byArgs].sort((x, y) => x[0] - y[0]).map(([k, v]) => `${k}:${v}`).join(' '));
console.error('ret:', [...byRet].map(([k, v]) => `${k}:${v}`).join(' '));
console.error('impl shared by >1 handler:', [...callCounts].filter(([, v]) => v > 1).length);
