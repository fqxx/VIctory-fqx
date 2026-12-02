-- Read-only scan: looks for known native handler addresses (image_base + RVA)
-- in the title image's .data and logs the bytes around every hit.
-- Writes nothing; stops itself when done.
--
-- Handlers (game_scarlett_master.exe 1.0.2.1, from static analysis):
--   0x3ccd7e0  set clock (h, m, s), error hash 0x1772f4e2fe7b8af5
--   0x3cd69a0  set clock (h, m, s, bool), error hash 0x04d21127c5ad3a60
local TARGETS = { 0x3ccd7e0, 0x3cd69a0 }
local DATA_RVA, DATA_SIZE = 0x67e2000, 0x43ec398
local CHUNK = 0x100000      -- read_bytes takes at most 1 MiB
local PER_FRAME = 4         -- chunks read per frame

local base, pats, at, done, hits, refused = nil, {}, 0, false, 0, 0

local function hex(s)
  return (s:gsub(".", function(c) return string.format("%02x ", c:byte()) end))
end

local function read_chunk(addr, len)
  local ok, s = pcall(read_bytes, addr, len)
  if ok then return s end
  -- retry a refused chunk page by page
  local parts = {}
  for p = 0, len - 1, 0x1000 do
    local ok2, s2 = pcall(read_bytes, addr + p, math.min(0x1000, len - p))
    if ok2 then parts[#parts + 1] = s2 else refused = refused + 1; parts[#parts + 1] = string.rep("\0", math.min(0x1000, len - p)) end
  end
  return table.concat(parts)
end

local function scan_step()
  for _ = 1, PER_FRAME do
    if at >= DATA_SIZE then
      done = true
      log(string.format("native_scan: done; %d hits, %d pages unreadable", hits, refused))
      return
    end
    local len = math.min(CHUNK, DATA_SIZE - at)
    local addr = base + DATA_RVA + at
    local s = read_chunk(addr, len)
    for i, pat in ipairs(pats) do
      local from = 1
      while true do
        local p = string.find(s, pat, from, true)
        if not p then break end
        hits = hits + 1
        local hit = addr + p - 1
        local around = read_chunk(hit - 0x40, 0xC0)
        log(string.format("native_scan: handler 0x%x @ 0x%x (rva 0x%x)", TARGETS[i], hit, hit - base))
        log("  -0x40: " .. hex(around:sub(1, 0x40)))
        log("   0x00: " .. hex(around:sub(0x41, 0x80)))
        log("  +0x40: " .. hex(around:sub(0x81, 0xC0)))
        from = p + 1
      end
    end
    at = at + len
  end
end

function on_load()
  base = knob("image_base")
  if base then
    for i, rva in ipairs(TARGETS) do pats[i] = string.pack("<I8", base + rva) end
    log(string.format("native_scan: image 0x%x, scanning 0x%x bytes of .data", base, DATA_SIZE))
  end
end

function on_frame(n)
  if done then return end
  if not base then on_load(); return end
  -- wait 60 s (~3600 frames) for the title's scripts to load
  if n < 3600 then return end
  scan_step()
end
