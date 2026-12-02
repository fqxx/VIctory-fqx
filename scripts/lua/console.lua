-- File-based native executor (the F2 panel does the same live).
-- Edit CALLS and save: they run once on the next frame; results go to the
-- victory log ("console:"). F11 (game window in front) reloads every script,
-- which runs them again.
--
--   native(hash, ...)      -> first return slot, integer
--   native_f(hash, ...)    -> first return slot, float
--   native_v3(hash, ...)   -> x, y, z (vector return)
--   native_raw(hash, ...)  -> all 4 return slots, table of integers
--   native_rva(hash)       -> handler RVA (nil when not in natives.tsv)
--   joaat(name)            -> RAGE name hash (models etc.), 32-bit
-- Arguments: integer -> int, decimal (1.0) -> float, true/false, "text",
--            {f = 1} forces a float, {i = 1.0} forces an integer.
-- Hash: a 0x... integer or a "0x..." string. Known example (set clock,
-- h, m, s): 0x1772f4e2fe7b8af5.
--
-- WARNING: calls run on the presenting thread, not the game's script thread.
-- Handlers take the game's native lock, yet some natives may crash the game,
-- as may a wrong argument count or type.

local CALLS = {
  -- { hash, arg1, arg2, ... },
  -- { 0x1772f4e2fe7b8af5, 12, 0, 0 },   -- set the clock to 12:00
}

local done = false

local function hex(v) return string.format("0x%016x", v) end

function on_load()
  log(string.format("console: %d natives mapped, %d calls queued", native_count or 0, #CALLS))
end

function on_frame()
  if done then return end
  done = true
  for i, c in ipairs(CALLS) do
    local hash = c[1]
    local ok, r = pcall(native_raw, hash, table.unpack(c, 2))
    if ok then
      log(string.format("console: [%d] %s -> %s %s %s %s  (float %.4f)", i, hex(hash),
        hex(r[1]), hex(r[2]), hex(r[3]), hex(r[4]),
        string.unpack("<f", string.pack("<I4", r[1] & 0xffffffff))))
    else
      log(string.format("console: [%d] %s ERROR: %s", i, hex(hash), r))
    end
  end
end
