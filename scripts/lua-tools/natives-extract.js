// Extracts natives.tsv (hash<TAB>handler RVA) from game_scarlett_master.exe.
// A native handler (one per .pdata function) starts with
// "cmp dword [rcx+10h], 0" followed within a few bytes by js/jl, and its error
// path stores its 64-bit hash: "mov r64, imm64 ; mov [rax], r64".
// Usage: node natives-extract.js <exe> > natives.tsv
const fs = require('fs');
const b = fs.readFileSync(process.argv[2] || 'D:/gta6-dump/GTA6/game_scarlett_master.exe');
const textVa = 0x1000, textRaw = 0x400, textEnd = 0x5f40966;
const pdata = 0x6e03a00, pdataCount = 0x36cbac / 12;
const off = (rva) => rva - textVa + textRaw;
const found = [];
let shaped = 0;
for (let i = 0; i < pdataCount; i++) {
  const s = b.readUInt32LE(pdata + i * 12), e = b.readUInt32LE(pdata + i * 12 + 4);
  if (s < textVa || e > textEnd || e - s > 0x4000) continue;
  let ok = false;
  for (let k = 0; k < 24 && !ok; k++) {
    const p = off(s) + k;
    if (b[p] === 0x83 && b[p + 1] === 0x79 && b[p + 2] === 0x10 && b[p + 3] === 0x00) {
      for (let j = 4; j < 12; j++) if (b[p + j] === 0x78 || (b[p + j] === 0x0f && b[p + j + 1] === 0x88)) { ok = true; break; }
    }
  }
  if (!ok) continue;
  shaped++;
  const hashes = [];
  for (let p = off(s); p < off(e) - 12; p++) {
    if ((b[p] === 0x48 || b[p] === 0x49) && b[p + 1] >= 0xB8 && b[p + 1] <= 0xBF) {
      const reg = b[p + 1] - 0xB8, high = b[p] === 0x49;
      // mov [rax], reg
      if (b[p + 10] === (high ? 0x4C : 0x48) && b[p + 11] === 0x89 && b[p + 12] === (reg << 3)) {
        hashes.push(b.readBigUInt64LE(p + 2).toString(16).padStart(16, '0'));
      }
    }
  }
  if (hashes.length === 1) found.push([hashes[0], s]);
}
console.error(`handler-shaped ${shaped}, with one hash ${found.length}, unique ${new Set(found.map(f => f[0])).size}`);
found.sort((x, y) => (x[0] < y[0] ? -1 : 1));
for (const [h, rva] of found) console.log(h + '\t' + rva.toString(16));
