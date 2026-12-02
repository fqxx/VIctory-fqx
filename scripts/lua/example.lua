-- Example victory Lua script. Run with VICTORY_LUA=<folder holding this file>.
-- Every *.lua in the folder gets its own environment; edit and save to
-- reload it, or press F11 (victory window in front) to reload all.
--
-- Host API:
--   log(...) / print(...)          -> victory's log (target victory_lua)
--   stats.frame/fps/ms/draws/clock -> refreshed before each on_frame
--   knob(name) / set_knob(name, v) / knobs()
--     panel       F3 numbers panel shown (0/1), settable
--     image_base  where the title image is mapped (read only)
--     image_size  its size in bytes (read only)
--   read_u8/u16/u32/i32/u64/f32/f64(addr), write_*(addr, v)
--   read_bytes(addr, n), write_bytes(addr, s)
--   Addresses: integers or hex strings ("0x7ff6...").
-- Bad addresses raise a Lua error (catch with pcall); an uncaught error in
-- on_frame stops that file until it is saved again.

local function peek_image()
  local base = knob("image_base")
  if not base then
    log("example.lua: title image not mapped yet")
    return false
  end
  -- The image is a mapped PE: "MZ" at its start, e_lfanew at +0x3C.
  local ok, mz = pcall(read_u16, base)
  if not ok then
    log("example.lua: read failed:", mz)
    return true
  end
  local lfanew = read_u32(base + 0x3C)
  log(string.format("example.lua: image at 0x%x (%d bytes): MZ=0x%04x PE at +0x%x sig=0x%08x",
    base, knob("image_size") or 0, mz, lfanew, read_u32(base + lfanew)))
  return true
end

local peeked = false

function on_load()
  log("example.lua loaded; knobs:", table.concat(knobs(), ", "))
  peeked = peek_image()
end

function on_frame(n)
  if not peeked and n % 60 == 0 then peeked = peek_image() end
  if n % 600 == 0 then
    log(string.format("frame %d  %.1f fps  %.2f ms  %d draws/frame",
      stats.frame, stats.fps, stats.ms, stats.draws))
  end
end
