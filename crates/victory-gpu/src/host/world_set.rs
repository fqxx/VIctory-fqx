//! The title's clock and weather held for measurements, opt-in:
//! `VICTORY_WORLD_CLOCK=HH:MM` and/or `VICTORY_WORLD_WEATHER=<name or 0xHASH>`.
//!
//! Why: idle A/B runs compare launches minutes apart; the title's clock and
//! weather move between them (light, shadows, rain), which changes the GPU
//! and CPU work more than the switches measured. With these set, once the
//! world is drawn (1,500 draws a frame or more for three frame lines in a
//! row) the clock is set every 5 seconds and the weather every 60, by
//! calling the title's own native handlers on the presenting thread, as the
//! Lua layer of the `neo-lua` worktree does (`host/lua.rs`, `call_native`).
//!
//! Only `game_scarlett_master.exe` 1.0.2.1 (PE timestamp 1794606036): the
//! handlers' places come from GTA VI NativeDB (ScriptHook VI,
//! https://github.com/modpapi/scripthook-vi, CC BY 4.0), where
//! `SET_CLOCK_TIME`, `GET_CLOCK_HOURS`, `GET_CLOCK_MINUTES` and
//! `SET_WEATHER_TYPE` are behaviour-checked. With another image nothing is
//! called. `SET_WEATHER_TYPE`'s flags are the form shipped scripts use most,
//! the one ScriptHook VI's trainer found working: (hash, 1, 1, 0, 0.0, 0, 1).
//! Weather names are hashed as the title does (joaat of the lower-cased
//! name); "sunny" is 0x614A1F91.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::OnceLock;

use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Memory::{
    MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// The image the handlers' places were found in.
const PE_TIMESTAMP: u32 = 1_794_606_036;
const SET_CLOCK_TIME: u64 = 0x3CD_69A0;
const GET_CLOCK_HOURS: u64 = 0x3CD_0E10;
const GET_CLOCK_MINUTES: u64 = 0x3CD_0E60;
const SET_WEATHER_TYPE: u64 = 0x3E9_20D0;
/// (Corroborated, not behaviour-checked: read only, for the log.)
const GET_PREV_WEATHER_TYPE_HASH_NAME: u64 = 0x3E8_6EC0;
const GET_NEXT_WEATHER_TYPE_HASH_NAME: u64 = 0x3E8_6810;

/// What is asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Wanted {
    clock: Option<(u32, u32)>,
    weather: Option<u32>,
}

fn parse_clock(v: &str) -> Option<(u32, u32)> {
    let (h, m) = v.trim().split_once(':').unwrap_or((v.trim(), "0"));
    let (h, m) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

/// joaat of the lower-cased name, as the title hashes weather names.
fn joaat(name: &str) -> u32 {
    let mut h: u32 = 0;
    for b in name.bytes() {
        h = h.wrapping_add(u32::from(b.to_ascii_lowercase()));
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

fn parse_weather(v: &str) -> Option<u32> {
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    match v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => Some(joaat(v)),
    }
}

fn wanted() -> Option<Wanted> {
    static W: OnceLock<Option<Wanted>> = OnceLock::new();
    *W.get_or_init(|| {
        let clock = std::env::var("VICTORY_WORLD_CLOCK").ok().and_then(|v| parse_clock(&v));
        let weather = std::env::var("VICTORY_WORLD_WEATHER").ok().and_then(|v| parse_weather(&v));
        let w = Wanted { clock, weather };
        (clock.is_some() || weather.is_some()).then(|| {
            tracing::info!(?clock, weather = ?weather.map(|h| format!("{h:#010x}")), "the title's clock and weather are held once the world is drawn (VICTORY_WORLD_CLOCK, VICTORY_WORLD_WEATHER)");
            w
        })
    })
}

/// The title's image (base, size), if it is the one the places are for.
fn image() -> Option<(u64, u64)> {
    static FOUND: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    *FOUND.get_or_init(|| {
        let found = find_image()?;
        let lfanew = read_u32(found.0 + 0x3C)?;
        let stamp = read_u32(found.0 + u64::from(lfanew) + 8)?;
        if stamp != PE_TIMESTAMP {
            tracing::warn!(stamp, "VICTORY_WORLD_*: not the image the native places are for; nothing is called");
            return None;
        }
        Some(found)
    })
}

fn find_image() -> Option<(u64, u64)> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE,
    };
    // SAFETY: a snapshot of our own process's modules.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: zeroed is a valid MODULEENTRY32W; its size set before use.
    let mut entry: MODULEENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
    let mut found = None;
    // SAFETY: the snapshot handle, room for one entry.
    let mut more = unsafe { Module32FirstW(snap, &mut entry) } != 0;
    while more {
        let len = entry.szModule.iter().position(|&c| c == 0).unwrap_or(entry.szModule.len());
        let name = String::from_utf16_lossy(&entry.szModule[..len]).to_ascii_lowercase();
        if name.starts_with("victory-image-") && name.ends_with(".dll") {
            found = Some((entry.modBaseAddr as u64, u64::from(entry.modBaseSize)));
            break;
        }
        // SAFETY: as above.
        more = unsafe { Module32NextW(snap, &mut entry) } != 0;
    }
    // SAFETY: the snapshot handle, closed once.
    unsafe { CloseHandle(snap) };
    found
}

fn read(addr: u64, buf: &mut [u8]) -> bool {
    let mut done = 0;
    // SAFETY: the kernel copies and fails rather than faults; `buf` has room.
    let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), addr as *const c_void, buf.as_mut_ptr().cast(), buf.len(), &mut done) };
    ok != 0 && done == buf.len()
}

fn read_u32(addr: u64) -> Option<u32> {
    let mut b = [0u8; 4];
    read(addr, &mut b).then(|| u32::from_le_bytes(b))
}

/// Whether the code at `addr` looks like a native handler's start:
/// `cmp dword [rcx+0x10], 0` within its first 24 bytes, executable.
fn handler_like(addr: u64) -> bool {
    let mut head = [0u8; 28];
    if !read(addr, &mut head) {
        return false;
    }
    // SAFETY: zeroed is a valid MEMORY_BASIC_INFORMATION.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a query of our own address space.
    let got = unsafe { VirtualQuery(addr as *const c_void, &mut info, std::mem::size_of_val(&info)) };
    let exec = PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
    got != 0 && info.Protect & exec != 0 && head.windows(4).take(24).any(|w| w == [0x83, 0x79, 0x10, 0x00])
}

/// What the title's native handlers take: the argument slots at +0, the
/// return slots at +8, a status at +0x10 the handler checks first.
#[repr(C)]
struct NativeContext {
    args: *mut u64,
    ret: *mut u64,
    status: i32,
    pad: u32,
    spare: [u64; 8],
}

/// One native call; its first return slot, or why not.
fn call(rva: u64, args: &[u64]) -> Result<u64, &'static str> {
    let (base, size) = image().ok_or("no image")?;
    if rva >= size || args.len() > 16 {
        return Err("out of the image");
    }
    let addr = base + rva;
    if !handler_like(addr) {
        return Err("not a native handler");
    }
    let mut slots = [0u64; 16];
    slots[..args.len()].copy_from_slice(args);
    let mut out = [0u64; 8];
    let mut ctx = NativeContext { args: slots.as_mut_ptr(), ret: out.as_mut_ptr(), status: 0, pad: 0, spare: [0; 8] };
    // SAFETY: a handler of the title's (its image and start checked above)
    // with the context it expects; what it does is the title's.
    unsafe {
        let handler: extern "C" fn(*mut NativeContext) = std::mem::transmute(addr as usize);
        handler(&mut ctx);
    }
    if ctx.status < 0 { Err("the handler failed") } else { Ok(out[0]) }
}

struct State {
    drawn_lines: u32,
    lines: u64,
    clocks: u64,
    weathers: u64,
    broken: bool,
}

static STATE: Mutex<State> = Mutex::new(State { drawn_lines: 0, lines: 0, clocks: 0, weathers: 0, broken: false });

/// At each frame line (about a second), on the presenting thread.
pub(super) fn line(draws: f64) {
    let Some(w) = wanted() else { return };
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if s.broken {
        return;
    }
    if s.drawn_lines < 3 {
        s.drawn_lines = if draws >= 1500.0 { s.drawn_lines + 1 } else { 0 };
        return;
    }
    s.lines += 1;
    let mut failed = None;
    if let Some((h, m)) = w.clock
        && (s.lines - 1) % 5 == 0
    {
        match call(SET_CLOCK_TIME, &[u64::from(h), u64::from(m), 0, 0]) {
            Ok(_) => {
                s.clocks += 1;
                if s.clocks == 1 {
                    let got = (call(GET_CLOCK_HOURS, &[]), call(GET_CLOCK_MINUTES, &[]));
                    tracing::info!(?got, "VICTORY_WORLD_CLOCK: the clock set to {h:02}:{m:02} (read back: hours, minutes)");
                }
            }
            Err(e) => failed = Some(("SET_CLOCK_TIME", e)),
        }
    }
    if let Some(hash) = w.weather
        && (s.lines - 1) % 60 == 0
    {
        match call(SET_WEATHER_TYPE, &[u64::from(hash), 1, 1, 0, 0, 0, 1]) {
            Ok(_) => {
                s.weathers += 1;
                if s.weathers == 1 {
                    let got = [GET_PREV_WEATHER_TYPE_HASH_NAME, GET_NEXT_WEATHER_TYPE_HASH_NAME]
                        .map(|rva| call(rva, &[]).map(|v| format!("{:#010x}", v as u32)));
                    tracing::info!(?got, "VICTORY_WORLD_WEATHER: the weather set to {hash:#010x} (read back: previous, next)");
                }
            }
            Err(e) => failed = Some(("SET_WEATHER_TYPE", e)),
        }
    }
    if let Some((native, e)) = failed {
        s.broken = true;
        tracing::warn!(native, error = e, "VICTORY_WORLD_*: a native call did not go; nothing more is called");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weather_names_hash_as_the_title_does() {
        // From ScriptHook VI's trainer data: joaat("SUNNY") is the literal
        // shipped scripts pass; the same for "FOG", "OVERCAST".
        assert_eq!(parse_weather("sunny"), Some(0x614A_1F91));
        assert_eq!(parse_weather("SUNNY"), Some(0x614A_1F91));
        assert_eq!(parse_weather("FOG"), Some(0xD61B_DE01));
        assert_eq!(parse_weather("Overcast"), Some(0xBB89_8D2D));
        assert_eq!(parse_weather("0x614A1F91"), Some(0x614A_1F91));
        assert_eq!(parse_weather(" "), None);
    }

    #[test]
    fn clocks_parse() {
        assert_eq!(parse_clock("12:00"), Some((12, 0)));
        assert_eq!(parse_clock("7"), Some((7, 0)));
        assert_eq!(parse_clock("23:59"), Some((23, 59)));
        assert_eq!(parse_clock("24:00"), None);
        assert_eq!(parse_clock("12:60"), None);
        assert_eq!(parse_clock("x"), None);
    }

    #[test]
    fn nothing_is_called_without_the_image() {
        // (No title image in a test process.)
        assert!(call(SET_CLOCK_TIME, &[12, 0, 0, 0]).is_err());
    }
}
