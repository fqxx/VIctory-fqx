// Writes one .c file per native from an expanded REA batch_decompile result.
// Usage: node decomp-write.js <expanded.json> <natives.tsv> <out-dir>
// The handler and its implementation (natives.tsv column 5) go into
// <out-dir>/<hash>.c; other functions are appended to the native that called them
// when known, else to _other.c.
const fs = require('fs');
const path = require('path');
const [inp, tsv, outDir] = process.argv.slice(2);
const s = fs.readFileSync(inp, 'utf8');
const j = JSON.parse(s.slice(s.indexOf('{')));
const items = (j.normalized_result && j.normalized_result.items) || [];
const byHandler = new Map(), byImpl = new Map();
for (const l of fs.readFileSync(tsv, 'utf8').split('\n')) {
  if (!l || l[0] === '#') continue;
  const [hash, rva, args, ret, impl] = l.split('\t');
  const row = { hash, rva, args, ret, impl };
  byHandler.set(parseInt(rva, 16), row);
  if (impl && impl !== '-') byImpl.set(parseInt(impl, 16), row);
}
fs.mkdirSync(outDir, { recursive: true });
const files = new Map();
for (const it of items) {
  const rva = parseInt(it.address, 16) - 0x140000000;
  const row = byHandler.get(rva) || byImpl.get(rva);
  const role = byHandler.has(rva) ? 'native handler' : byImpl.has(rva) ? 'implementation' : 'callee';
  const name = row ? row.hash : '_other';
  if (!files.has(name)) {
    const head = row
      ? `// Native 0x${row.hash}: handler rva 0x${row.rva}, ${row.args} args (lower bound) -> ${row.ret}\n` +
        '// Decompiled with REA (Ghidra) from a mini PE of game_scarlett_master.exe 1.0.2.1 (lua-tools/mini-pe.js).\n' +
        '// Pseudocode, not original source.\n'
      : '// Functions not mapped to a native.\n';
    files.set(name, [head]);
  }
  const code = it.pseudocode ? String(it.pseudocode).replace(/\r/g, '') : `/* ${it.status}: ${JSON.stringify(it.error || it.procedure || {}).slice(0, 200)} */\n`;
  files.get(name).push(`\n// ===== ${it.address}  ${role} =====\n${code}`);
}
let written = 0;
for (const [name, parts] of files) {
  const file = path.join(outDir, `${name}.c`);
  // A later batch may add the implementation to a handler written earlier.
  if (fs.existsSync(file)) fs.appendFileSync(file, parts.slice(1).join(''));
  else fs.writeFileSync(file, parts.join(''));
  written++;
}
const ok = items.filter((i) => i.pseudocode).length;
console.error(`${items.length} functions (${ok} decompiled) -> ${written} files in ${outDir}`);
