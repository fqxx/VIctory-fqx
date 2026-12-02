// Builds scripts/lua/native_names.tsv from the ScriptHook VI NativeDB
// (https://github.com/modpapi/scripthook-vi, nativedb/db/1794606036/native_table_full.json,
// CC BY 4.0). Every entry is checked against our own natives.tsv: the hash must
// be there and point at the same handler RVA, or the name is dropped.
//
// usage: node native-names.js <native_table_full.json> <natives.tsv> <out.tsv>
const fs = require("fs");
const [db, ours, out] = process.argv.slice(2);
if (!out) {
  console.error("usage: node native-names.js <native_table_full.json> <natives.tsv> <out.tsv>");
  process.exit(2);
}
const j = JSON.parse(fs.readFileSync(db, "utf8"));
const rvaOf = new Map();
for (const line of fs.readFileSync(ours, "utf8").split(/\r?\n/)) {
  if (!line || line.startsWith("#")) continue;
  const [h, r] = line.split("\t");
  rvaOf.set(BigInt("0x" + h), BigInt("0x" + r));
}
const rows = [];
let missing = 0, mismatch = 0, unnamed = 0;
for (const [name, e] of Object.entries(j.natives)) {
  const h = BigInt(e.id), r = BigInt(e.rva);
  if (!rvaOf.has(h)) { missing++; continue; }
  if (rvaOf.get(h) !== r) { mismatch++; console.error(`rva mismatch ${name} ${e.id}: db ${e.rva}, ours 0x${rvaOf.get(h).toString(16)}`); continue; }
  if (e.confidence === "unnamed") { unnamed++; continue; }
  const params = (e.params || []).join(",") || "-";
  const ret = e.ret == null ? "void" : String(e.ret);
  // args = VM cells: entity and vector3 parameters take two cells each.
  rows.push([h.toString(16).padStart(16, "0"), name, e.namespace || "-", e.confidence, params, ret, e.deny ? "deny" : "-", String(e.args)].join("\t"));
}
rows.sort();
const b = j.build || {};
const head = [
  `# hash<TAB>name<TAB>namespace<TAB>confidence<TAB>params<TAB>return<TAB>deny<TAB>cells. ${b.exe} ${b.version} (PE timestamp ${b.pe_timestamp}).`,
  "# cells = argument slots the handler reads: entity and vector3 parameters take two slots each.",
  "# Names: GTA VI NativeDB from ScriptHook VI (https://github.com/modpapi/scripthook-vi), licensed under CC BY 4.0",
  "# (https://creativecommons.org/licenses/by/4.0/). Changed: only named entries whose hash and handler RVA match our",
  "# natives.tsv are kept, reduced to these columns. Only verified-* names were checked against behaviour upstream;",
  "# guide / inferred-* names are unchecked, guide-order-conflict names contradict the code layout.",
];
fs.writeFileSync(out, head.concat(rows).join("\n") + "\n");
console.log(`db ${Object.keys(j.natives).length}, ours ${rvaOf.size}, written ${rows.length}, unnamed ${unnamed}, not in ours ${missing}, rva mismatch ${mismatch}`);
