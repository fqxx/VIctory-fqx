// Builds a small PE64 holding only the given functions of game_scarlett_master.exe,
// each at its original virtual address, so a decompiler can analyse them quickly.
// Function bounds come from the exe's .pdata. Calls and data references that
// leave the copied pages stay unresolved.
// Usage: node mini-pe.js <exe> <out.exe> <rva-hex> [<rva-hex> ...]
const fs = require('fs');
const [exePath, outPath, ...rvaArgs] = process.argv.slice(2);
const b = fs.readFileSync(exePath);
const textVa = 0x1000, textRaw = 0x400, textEnd = 0x5f40966;
const pdata = 0x6e03a00, pdataCount = 0x36cbac / 12;
const PAGE = 0x1000, FILE_ALIGN = 0x200;

function bounds(rva) {
  let lo = 0, hi = pdataCount - 1;
  while (lo <= hi) {
    const m = (lo + hi) >> 1, s = b.readUInt32LE(pdata + m * 12), e = b.readUInt32LE(pdata + m * 12 + 4);
    if (s > rva) hi = m - 1; else if (e <= rva) lo = m + 1; else return [s, e];
  }
  return [rva, rva + 0x40]; // leaf without unwind data: a short guess
}

// --depth N: also copy the functions the given ones call (direct call/jmp rel32), N levels deep.
let depth = 0;
if (rvaArgs[0] === '--depth') {
  depth = parseInt(rvaArgs[1], 10);
  rvaArgs.splice(0, 2);
}
const rvas = rvaArgs.map((a) => parseInt(a, 16));
{
  let frontier = [...rvas];
  const seen = new Set(rvas);
  for (let d = 0; d < depth; d++) {
    const next = [];
    for (const f of frontier) {
      const [s, e] = bounds(f);
      for (let p = s - textVa + textRaw; p < e - textVa + textRaw - 4; p++) {
        if (b[p] !== 0xe8 && b[p] !== 0xe9) continue;
        const t = (p - textRaw + textVa) + 5 + b.readInt32LE(p + 1);
        if (t < textVa || t >= textEnd || seen.has(t)) continue;
        // Only real function starts (a .pdata entry begins there).
        const bt = bounds(t);
        if (bt[0] !== t) continue;
        seen.add(t);
        next.push(t);
      }
    }
    rvas.push(...next);
    frontier = next;
  }
}
const ranges = rvas
  .map(bounds)
  .map(([s, e]) => [Math.floor(s / PAGE) * PAGE, Math.ceil(e / PAGE) * PAGE])
  .filter(([s, e]) => s >= textVa && e <= Math.ceil(textEnd / PAGE) * PAGE)
  .sort((x, y) => x[0] - y[0]);
const merged = [];
for (const r of ranges) {
  const last = merged[merged.length - 1];
  if (last && r[0] <= last[1]) last[1] = Math.max(last[1], r[1]);
  else merged.push([...r]);
}

const headerSize = 0x400;
const sections = [];
let raw = headerSize;
for (const [s, e] of merged) {
  const size = e - s;
  sections.push({ va: s, size, raw, rawSize: Math.ceil(size / FILE_ALIGN) * FILE_ALIGN });
  raw += sections[sections.length - 1].rawSize;
}

// An export table naming every function (f_<rva>), so the decompiler makes a
// function at each one even though nothing in the copied pages calls it.
const funcs = [...new Set(rvas)].sort((x, y) => x - y);
const names = funcs.map((r) => `f_${r.toString(16)}`);
const edataVa = sections[sections.length - 1].va + Math.ceil(sections[sections.length - 1].size / PAGE) * PAGE;
const dllName = 'mini.exe\0';
const n = funcs.length;
const dirSize = 40, eatOff = dirSize, enptOff = eatOff + 4 * n, eotOff = enptOff + 4 * n, strOff = eotOff + 2 * n;
let strings = dllName;
const nameOffsets = names.map((nm) => { const o = strOff + strings.length; strings += nm + '\0'; return o; });
const edata = Buffer.alloc(strOff + strings.length);
edata.writeUInt32LE(edataVa + strOff, 12); // Name
edata.writeUInt32LE(1, 16); // Base
edata.writeUInt32LE(n, 20);
edata.writeUInt32LE(n, 24);
edata.writeUInt32LE(edataVa + eatOff, 28);
edata.writeUInt32LE(edataVa + enptOff, 32);
edata.writeUInt32LE(edataVa + eotOff, 36);
funcs.forEach((r, i) => {
  edata.writeUInt32LE(r, eatOff + 4 * i);
  edata.writeUInt32LE(edataVa + nameOffsets[i], enptOff + 4 * i);
  edata.writeUInt16LE(i, eotOff + 2 * i);
});
edata.write(strings, strOff, 'latin1');
const edataSection = { va: edataVa, size: edata.length, raw, rawSize: Math.ceil(edata.length / FILE_ALIGN) * FILE_ALIGN, data: edata };
raw += edataSection.rawSize;

// The entry: a stub that calls every requested function (not the callees added by
// --depth), so the decompiler reaches all of them from one entry point.
const roots = rvaArgs.map((a) => parseInt(a, 16));
const stubVa = edataSection.va + Math.ceil(edataSection.size / PAGE) * PAGE;
const stub = Buffer.alloc(roots.length * 5 + 1);
roots.forEach((r, i) => {
  stub[i * 5] = 0xe8;
  stub.writeInt32LE(r - (stubVa + i * 5 + 5), i * 5 + 1);
});
stub[roots.length * 5] = 0xc3;
const stubSection = { va: stubVa, size: stub.length, raw, rawSize: Math.ceil(stub.length / FILE_ALIGN) * FILE_ALIGN, data: stub };
raw += stubSection.rawSize;

const out = Buffer.alloc(raw);
out.write('MZ', 0);
out.writeUInt32LE(0x40, 0x3c);
const pe = 0x40;
out.write('PE\0\0', pe, 'latin1');
out.writeUInt16LE(0x8664, pe + 4);
out.writeUInt16LE(sections.length + 2, pe + 6);
out.writeUInt16LE(0xf0, pe + 20);
out.writeUInt16LE(0x22, pe + 22);
const opt = pe + 24;
out.writeUInt16LE(0x20b, opt);
out.writeUInt32LE(sections.reduce((n, s) => n + s.size, 0), opt + 4);
out.writeUInt32LE(stubSection.va, opt + 16); // entry: the stub calling every requested function
out.writeUInt32LE(sections[0].va, opt + 20);
out.writeBigUInt64LE(0x140000000n, opt + 24);
out.writeUInt32LE(PAGE, opt + 32);
out.writeUInt32LE(FILE_ALIGN, opt + 36);
out.writeUInt16LE(6, opt + 40);
out.writeUInt16LE(6, opt + 48);
out.writeUInt32LE(stubSection.va + Math.ceil(stubSection.size / PAGE) * PAGE, opt + 56);
out.writeUInt32LE(headerSize, opt + 60);
out.writeUInt16LE(3, opt + 68);
out.writeUInt16LE(0x8160, opt + 70);
out.writeBigUInt64LE(0x100000n, opt + 72);
out.writeBigUInt64LE(0x1000n, opt + 80);
out.writeBigUInt64LE(0x100000n, opt + 88);
out.writeBigUInt64LE(0x1000n, opt + 96);
out.writeUInt32LE(16, opt + 108);
out.writeUInt32LE(edataSection.va, opt + 112); // export directory
out.writeUInt32LE(edataSection.size, opt + 116);
let sh = opt + 0xf0;
sections.forEach((s, i) => {
  out.write(('.t' + i).padEnd(8, '\0'), sh, 'latin1');
  out.writeUInt32LE(s.size, sh + 8);
  out.writeUInt32LE(s.va, sh + 12);
  out.writeUInt32LE(s.rawSize, sh + 16);
  out.writeUInt32LE(s.raw, sh + 20);
  out.writeUInt32LE(0x60000020, sh + 36);
  b.copy(out, s.raw, s.va - textVa + textRaw, s.va - textVa + textRaw + s.size);
  sh += 40;
});
out.write('.edata\0\0', sh, 'latin1');
out.writeUInt32LE(edataSection.size, sh + 8);
out.writeUInt32LE(edataSection.va, sh + 12);
out.writeUInt32LE(edataSection.rawSize, sh + 16);
out.writeUInt32LE(edataSection.raw, sh + 20);
out.writeUInt32LE(0x40000040, sh + 36);
edataSection.data.copy(out, edataSection.raw);
sh += 40;
out.write('.stub'.padEnd(8, String.fromCharCode(0)), sh, 'latin1');
out.writeUInt32LE(stubSection.size, sh + 8);
out.writeUInt32LE(stubSection.va, sh + 12);
out.writeUInt32LE(stubSection.rawSize, sh + 16);
out.writeUInt32LE(stubSection.raw, sh + 20);
out.writeUInt32LE(0x60000020, sh + 36);
stubSection.data.copy(out, stubSection.raw);
fs.writeFileSync(outPath, out);
console.error(`${sections.length} sections, ${out.length} bytes -> ${outPath}`);
