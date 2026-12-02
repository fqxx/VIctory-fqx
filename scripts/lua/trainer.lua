-- Classic trainer menu (story mode, offline).
-- F4 opens/closes. Arrows Up/Down move, Enter select, Left/Right change,
-- Backspace back (NumPad 8/2/5/4/6/0 work too).
-- Only natives marked verified-* upstream are used. While the menu is
-- closed a frame costs one key query plus the active toggles' timers.

local VK = { F4 = 0x73, N0 = 0x60, N2 = 0x62, N4 = 0x64, N5 = 0x65, N6 = 0x66, N8 = 0x68,
             UP = 0x26, DOWN = 0x28, LEFT = 0x25, RIGHT = 0x27, ENTER = 0x0D, BACK = 0x08 }
-- Arrows/Enter/Backspace (for keyboards without a NumPad). The game may
-- also see them while the menu is open.
local USE_ARROWS = true

-- While the menu is open these game controls are disabled every frame
-- (DISABLE_CONTROL_ACTION, verified-high; control = joaat of the name).
-- Which ones the arrows/Enter/Backspace drive in GTA VI is a guess.
local BLOCK = {}
for _, n in ipairs({ "INPUT_FRONTEND_UP", "INPUT_FRONTEND_DOWN", "INPUT_FRONTEND_LEFT", "INPUT_FRONTEND_RIGHT",
                     "INPUT_FRONTEND_ACCEPT", "INPUT_FRONTEND_CANCEL", "INPUT_PHONE", "INPUT_CELLPHONE_UP",
                     "INPUT_CELLPHONE_DOWN", "INPUT_CELLPHONE_LEFT", "INPUT_CELLPHONE_RIGHT", "INPUT_CELLPHONE_SELECT",
                     "INPUT_CELLPHONE_CANCEL", "INPUT_SELECT_WEAPON", "INPUT_VEH_RADIO_WHEEL",
                     "INPUT_VEH_NEXT_RADIO", "INPUT_VEH_PREV_RADIO" }) do
  BLOCK[#BLOCK + 1] = joaat(n)
end
local block_ok = true -- off after the first failure

local open = false
local status = ""
local frame = 0
local toggles = { god = false, wanted = false, freeze = false }
local frozen = nil -- {h, m} while time is frozen
local shown = { health = "", clock = "" } -- refreshed twice a second while open

local function call(f, ...)
  local ok, a, b, c = pcall(f, ...)
  if not ok then
    status = "error: " .. tostring(a):sub(1, 60)
    log("trainer: " .. tostring(a))
    return nil
  end
  return a, b, c
end

-- The player's ped: an entity is two slots.
local function ped()
  local r = call(native_raw, "PLAYER_PED_ID")
  if r then return r[1], r[2] end
end

local function god(on)
  local p1, p2 = ped()
  if p1 then call(native, "SET_ENTITY_INVINCIBLE", p1, p2, on) end
end

local function heal()
  local p1, p2 = ped()
  if not p1 then return end
  local max = call(native, "GET_ENTITY_MAX_HEALTH", p1, p2, false)
  -- ped, health, source entity (none: two zero slots), two flags
  if max then call(native, "SET_ENTITY_HEALTH", p1, p2, max, 0, 0, false, false); status = "healed" end
end

local function wanted(on)
  call(native, "SET_MAX_WANTED_LEVEL", on and 0 or 5)
end

local function clock()
  local h = call(native, "GET_CLOCK_HOURS")
  local m = call(native, "GET_CLOCK_MINUTES")
  return h, m
end

local function set_time(h, m)
  h = (h % 24 + 24) % 24
  call(native, "SET_CLOCK_TIME", h, m or 0, 0, false)
  if frozen then frozen = { h, m or 0 } end
  status = string.format("time %02d:%02d", h, m or 0)
end

local function onoff(b) return b and "ON" or "OFF" end

-- Menus: each item has text, and optional value(), act(), left(), right().
local menus = {}
menus.main = { title = "TRAINER", items = {
  { text = "Player", sub = "player" },
  { text = "World", sub = "world" },
}}
menus.player = { title = "PLAYER", items = {
  { text = "God mode", value = function() return onoff(toggles.god) end,
    act = function() toggles.god = not toggles.god; god(toggles.god) end },
  { text = "Heal", act = heal },
  { text = "Never wanted", value = function() return onoff(toggles.wanted) end,
    act = function() toggles.wanted = not toggles.wanted; wanted(toggles.wanted) end },
  { text = "Health", value = function() return shown.health end },
}}
menus.world = { title = "WORLD", items = {
  { text = "Time", value = function() return shown.clock end,
    left = function() local h, m = clock(); if h then set_time(h - 1, m) end end,
    right = function() local h, m = clock(); if h then set_time(h + 1, m) end end },
  { text = "Morning (08:00)", act = function() set_time(8, 0) end },
  { text = "Noon (12:00)", act = function() set_time(12, 0) end },
  { text = "Evening (19:00)", act = function() set_time(19, 0) end },
  { text = "Midnight (00:00)", act = function() set_time(0, 0) end },
  { text = "Freeze time", value = function() return onoff(toggles.freeze) end,
    act = function()
      toggles.freeze = not toggles.freeze
      if toggles.freeze then local h, m = clock(); frozen = h and { h, m } or nil else frozen = nil end
    end },
}}

local stack = { { menu = "main", sel = 1 } }

local function pressed(n, arrow)
  return key_pressed(n) or (USE_ARROWS and arrow and key_pressed(arrow))
end

local function refresh()
  if menus[stack[#stack].menu] == menus.player then
    local p1, p2 = ped()
    local hp = p1 and call(native, "GET_ENTITY_HEALTH", p1, p2)
    shown.health = hp and tostring(hp) or "?"
  elseif menus[stack[#stack].menu] == menus.world then
    local h, m = clock()
    shown.clock = h and string.format("< %02d:%02d >", h, m) or "?"
  end
end

local function handle_keys()
  local top = stack[#stack]
  local items = menus[top.menu].items
  if pressed(VK.N8, VK.UP) then top.sel = (top.sel - 2) % #items + 1 end
  if pressed(VK.N2, VK.DOWN) then top.sel = top.sel % #items + 1 end
  local it = items[top.sel]
  if pressed(VK.N5, VK.ENTER) then
    status = ""
    if it.sub then stack[#stack + 1] = { menu = it.sub, sel = 1 }; refresh()
    elseif it.act then it.act(); refresh() end
  end
  if pressed(VK.N4, VK.LEFT) and it.left then it.left(); refresh() end
  if pressed(VK.N6, VK.RIGHT) and it.right then it.right(); refresh() end
  if pressed(VK.N0, VK.BACK) then
    if #stack > 1 then stack[#stack] = nil; refresh() else open = false end
  end
end

local function show()
  local top = stack[#stack]
  local m = menus[top.menu]
  local rows = {}
  for i, it in ipairs(m.items) do
    rows[i] = { it.sub and (it.text .. "  >") or it.text, it.value and it.value() or "" }
  end
  menu_show { title = m.title, items = rows, selected = top.sel, footer = status ~= "" and status or nil }
end

function on_frame(s)
  frame = frame + 1
  if key_pressed(VK.F4) then
    open = not open
    if open then refresh() end
  end
  -- Toggles that the game may undo: applied again now and then.
  if frame % 120 == 0 then
    if toggles.god then god(true) end
    if toggles.wanted then wanted(true) end
  end
  if frozen and frame % 60 == 0 then call(native, "SET_CLOCK_TIME", frozen[1], frozen[2], 0, false) end
  if not open then return end
  if block_ok then
    for _, c in ipairs(BLOCK) do
      if not call(native, "DISABLE_CONTROL_ACTION", 0, c, true) then block_ok = false; break end
    end
  end
  handle_keys()
  if not open then return end
  if frame % 30 == 0 then refresh() end
  show()
end

log("trainer: loaded (F4)")
