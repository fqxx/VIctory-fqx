//! Opt-in Lua scripting for victory.
//!
//! Built as its own DLL (`victory_lua.dll`) outside the main workspace, so
//! the workspace's `Cargo.lock` -- part of the shader translation cache key
//! -- does not change. The host loads it only when `VICTORY_LUA=<folder>`
//! is set, and talks to it through the C ABI below.
//!
//! Scripts run in a reduced standard library (no `io`, `os`, `package`,
//! `debug`): they cannot open files, start processes or load native code.
//! Each `*.lua` file gets its own environment, so several files may each
//! define `on_frame`. A runaway script is stopped by an instruction budget
//! and every error goes to the log; nothing a script does unwinds into the
//! host.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Instant, SystemTime};

use mlua::{Function, HookTriggers, IntoLuaMulti, Lua, LuaOptions, MultiValue, StdLib, Table, Value};

pub mod ui;
mod overlay;
use std::cell::RefCell;
use std::collections::VecDeque;

/// Bumped whenever `HostApi`, `FrameStats` or an export changes shape.
pub const ABI_VERSION: u32 = 3;

/// Argument slots a native call may take.
pub const MAX_ARGS: usize = 32;
/// Return slots (8 bytes each; a vector takes three).
pub const RET_SLOTS: usize = 4;

pub const LOG_INFO: u32 = 0;
pub const LOG_WARN: u32 = 1;
pub const LOG_ERROR: u32 = 2;

/// What the host lends the scripts. Every call returns 0 on success.
#[repr(C)]
pub struct HostApi {
    pub abi: u32,
    pub size: u32,
    pub log: extern "C" fn(level: u32, msg: *const u8, len: usize),
    /// Copies `len` bytes of title memory at `addr` into `buf`.
    pub read: extern "C" fn(addr: u64, buf: *mut u8, len: usize) -> i32,
    /// Copies `len` bytes from `buf` into title memory at `addr`.
    pub write: extern "C" fn(addr: u64, buf: *const u8, len: usize) -> i32,
    /// Reads a live tuning knob by name.
    pub knob_get: extern "C" fn(name: *const u8, len: usize, out: *mut i64) -> i32,
    /// Sets a live tuning knob by name.
    pub knob_set: extern "C" fn(name: *const u8, len: usize, value: i64) -> i32,
    /// Writes the knob names, one per line, into `buf`; returns the length
    /// it needed (call again with a bigger buffer if that exceeds `cap`).
    pub knob_list: extern "C" fn(buf: *mut u8, cap: usize) -> usize,
    /// ABI 2: calls the title's native handler at image RVA `rva` with
    /// `nargs` 8-byte argument slots; the handler's return slots land in
    /// `ret` (`RET_SLOTS` of them). 0 on success; nonzero when the host
    /// refused (no image, not executable code, too many arguments) or the
    /// handler reported an error.
    pub call_native: extern "C" fn(rva: u64, args: *const u64, nargs: usize, ret: *mut u64) -> i32,
}

/// Per-frame figures the host hands to `on_frame`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FrameStats {
    pub frame: u64,
    pub fps: f64,
    pub ms: f64,
    pub draws: u64,
}

/// Instructions one callback may run before it is stopped.
const BUDGET: u32 = 20_000_000;
/// How often (in instructions) the budget is checked.
const STEP: u32 = 10_000;
/// How often (in frames) the folder is checked for changed files.
const POLL_FRAMES: u64 = 30;

struct Script {
    env: Table,
    /// Set once `on_frame` failed; cleared by a reload of the file.
    broken: bool,
}

pub struct Runtime {
    host: &'static HostApi,
    dir: PathBuf,
    lua: Lua,
    scripts: BTreeMap<PathBuf, Script>,
    stamps: BTreeMap<PathBuf, SystemTime>,
    stats: FrameStats,
    start: Instant,
    /// Instructions run by the current callback, in `STEP`s; zeroed
    /// before each (`arm`).
    used: Arc<AtomicU32>,
    /// `natives.tsv`, hash to handler RVA.
    natives: Rc<HashMap<u64, u64>>,
    /// `native_names.tsv`: names of the natives.
    names: Rc<Names>,
    /// The in-game panel, made when first shown.
    panel: Option<ui::Panel>,
    /// The panel's output pane.
    out: ui::Output,
    /// The panel's own environment: its globals last between runs.
    console: Option<Table>,
    /// The trainer menu scripts show this frame (`menu_show`); cleared
    /// before each frame's `on_frame`.
    menu: Rc<RefCell<Option<overlay::Menu>>>,
    /// The menu's last picture.
    overlay: overlay::Cache,
}

fn host_log(host: &HostApi, level: u32, msg: &str) {
    (host.log)(level, msg.as_ptr(), msg.len());
}

fn lua_files(dir: &Path) -> BTreeMap<PathBuf, SystemTime> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lua")) {
            let stamp = entry.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
            out.insert(path, stamp);
        }
    }
    out
}

fn mem_err(addr: u64, len: usize, what: &str) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{what} of {len} bytes at {addr:#x} refused (not mapped title memory)"))
}

fn to_addr(v: Value) -> mlua::Result<u64> {
    match v {
        Value::Integer(i) => Ok(i as u64),
        Value::Number(n) if n >= 0.0 && n.fract() == 0.0 => Ok(n as u64),
        Value::String(s) => {
            let s = s.to_str()?;
            let t = s.trim();
            let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
            u64::from_str_radix(t, 16).map_err(|_| mlua::Error::RuntimeError(format!("bad address {s:?}")))
        }
        other => Err(mlua::Error::RuntimeError(format!("bad address of type {}", other.type_name()))),
    }
}

/// `natives.tsv` beside the scripts: `<hash hex>\t<handler RVA hex>` per
/// line, `#` comments. Empty when absent.
/// Argument count and return kind per hash, when natives.tsv has them.
static LABELS: std::sync::OnceLock<HashMap<u64, (i64, String)>> = std::sync::OnceLock::new();

fn labels() -> &'static HashMap<u64, (i64, String)> {
    LABELS.get_or_init(HashMap::new)
}

/// One named native from `native_names.tsv`.
#[derive(Clone, Debug)]
struct NativeName {
    name: String,
    namespace: String,
    /// How the name was established upstream (`verified-high`,
    /// `corroborated`, `guide`, ...).
    confidence: String,
    /// Parameter cell types, comma separated (`-` for none).
    params: String,
    ret: String,
    deny: bool,
    /// Argument slots the handler reads (entity and vector3 take two),
    /// when known.
    cells: Option<usize>,
}

/// Natives that crash the title on purpose (upstream `verified-deny`):
/// refused even when `native_names.tsv` is missing.
const DENY: [u64; 2] = [0x8ff0_2ddb_3d89_c6be, 0x2f37_9aa0_f02c_1306];

/// `native_names.tsv` beside the scripts: hash to name, and name (upper
/// case) to hash.
#[derive(Default, Debug)]
struct Names {
    by_hash: HashMap<u64, NativeName>,
    by_name: HashMap<String, u64>,
}

impl Names {
    fn hash_of(&self, name: &str) -> Option<u64> {
        self.by_name.get(&name.trim().to_ascii_uppercase()).copied()
    }

    fn denied(&self, hash: u64) -> bool {
        DENY.contains(&hash) || self.by_hash.get(&hash).is_some_and(|n| n.deny)
    }
}

/// `native_names.tsv`: `<hash>\t<name>\t<namespace>\t<confidence>\t<params>\t<return>\t<deny>[\t<cells>]`
/// per line, `#` comments. Only hashes already in `natives` are kept.
fn load_names(dir: &Path, host: &HostApi, natives: &HashMap<u64, u64>) -> Names {
    let mut by_hash = HashMap::new();
    let mut by_name = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(dir.join("native_names.tsv")) {
        for line in text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')) {
            let f: Vec<&str> = line.trim_end_matches('\r').split('\t').collect();
            if f.len() < 7 {
                continue;
            }
            let Ok(h) = u64::from_str_radix(f[0].trim_start_matches("0x"), 16) else { continue };
            if !natives.contains_key(&h) || f[1].is_empty() {
                continue;
            }
            let n = NativeName {
                name: f[1].to_owned(),
                namespace: f[2].to_owned(),
                confidence: f[3].to_owned(),
                params: f[4].to_owned(),
                ret: f[5].to_owned(),
                deny: f[6] == "deny",
                cells: f.get(7).and_then(|c| c.parse().ok()),
            };
            by_name.insert(n.name.to_ascii_uppercase(), h);
            by_hash.insert(h, n);
        }
    }
    host_log(host, LOG_INFO, &format!("lua: native_names.tsv: {} names", by_hash.len()));
    Names { by_hash, by_name }
}

fn load_natives(dir: &Path, host: &HostApi) -> HashMap<u64, u64> {
    let mut map = HashMap::new();
    let mut labels = HashMap::new();
    let Ok(text) = std::fs::read_to_string(dir.join("natives.tsv")) else {
        return map;
    };
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let mut it = line.split_whitespace();
        let (Some(h), Some(r)) = (it.next(), it.next()) else { continue };
        let strip = |s: &str| s.trim_start_matches("0x").to_owned();
        if let (Ok(h), Ok(r)) = (u64::from_str_radix(&strip(h), 16), u64::from_str_radix(&strip(r), 16)) {
            map.insert(h, r);
            // Optional columns: argument count and return kind.
            if let (Some(args), Some(ret)) = (it.next(), it.next()) {
                if let Ok(args) = args.parse::<i64>() {
                    labels.insert(h, (args, ret.to_owned()));
                }
            }
        }
    }
    host_log(host, LOG_INFO, &format!("lua: natives.tsv: {} natives, {} with shapes", map.len(), labels.len()));
    let _ = LABELS.set(labels);
    map
}

/// A hash from Lua: an integer (its 64 bits), a native's name from
/// `native_names.tsv` (any case), or a hex string.
fn to_hash(v: Value, names: &Names) -> mlua::Result<u64> {
    if let Value::String(s) = &v {
        if let Some(h) = names.hash_of(&s.to_str()?) {
            return Ok(h);
        }
    }
    to_addr(v)
}

/// One argument slot from a Lua value: integers as they are, floats as
/// 32-bit floats (as the title's natives take them), booleans 0/1, strings
/// as a pointer to a NUL-terminated copy kept in `keep` for the call.
fn to_slot(v: &Value, keep: &mut Vec<std::ffi::CString>) -> mlua::Result<u64> {
    Ok(match v {
        Value::Nil => 0,
        Value::Boolean(b) => u64::from(*b),
        Value::Integer(i) => *i as u64,
        Value::Number(n) => u64::from((*n as f32).to_bits()),
        Value::String(s) => {
            let c = std::ffi::CString::new(s.as_bytes().to_vec())
                .map_err(|_| mlua::Error::RuntimeError("string argument holds a NUL".into()))?;
            let p = c.as_ptr() as u64;
            keep.push(c);
            p
        }
        Value::Table(t) => {
            // {f = x}: force a float; {i = x}: force an integer.
            if let Ok(Some(f)) = t.get::<Option<f64>>("f") {
                u64::from((f as f32).to_bits())
            } else if let Ok(Some(i)) = t.get::<Option<i64>>("i") {
                i as u64
            } else {
                return Err(mlua::Error::RuntimeError("table argument needs a field f or i".into()));
            }
        }
        other => return Err(mlua::Error::RuntimeError(format!("cannot pass a {} to a native", other.type_name()))),
    })
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(vk: i32) -> i16;
}

fn key_is_down(vk: i64) -> mlua::Result<bool> {
    if !(1..=254).contains(&vk) {
        return Err(mlua::Error::RuntimeError(format!("bad virtual key {vk}")));
    }
    // SAFETY: a plain query.
    Ok(unsafe { GetAsyncKeyState(vk as i32) } < 0)
}

impl Runtime {
    /// `menu_show{title=, items={"text" or {"text", value}, ...}, selected=1, footer=}`
    /// (call it every frame the menu should be up), `key_down(vk)`,
    /// `key_pressed(vk)` (down now, up at the last `key_pressed(vk)`).
    fn install_menu(&self) -> mlua::Result<()> {
        let lua = &self.lua;
        let g = lua.globals();
        {
            let menu = self.menu.clone();
            g.set(
                "menu_show",
                lua.create_function(move |_, t: Table| {
                    let mut items = Vec::new();
                    for v in t.get::<Table>("items")?.sequence_values::<Value>() {
                        items.push(match v? {
                            Value::Table(r) => (r.get::<Option<String>>(1)?.unwrap_or_default(), r.get::<Option<String>>(2)?.unwrap_or_default()),
                            other => (other.to_string()?, String::new()),
                        });
                    }
                    let selected = t.get::<Option<i64>>("selected")?.unwrap_or(1).max(1) as usize - 1;
                    *menu.borrow_mut() = Some(overlay::Menu {
                        title: t.get::<Option<String>>("title")?.unwrap_or_default(),
                        items,
                        selected,
                        footer: t.get::<Option<String>>("footer")?.unwrap_or_default(),
                    });
                    Ok(())
                })?,
            )?;
        }
        g.set("key_down", lua.create_function(|_, vk: i64| key_is_down(vk))?)?;
        let last = Rc::new(RefCell::new([false; 256]));
        g.set(
            "key_pressed",
            lua.create_function(move |_, vk: i64| {
                let down = key_is_down(vk)?;
                let was = std::mem::replace(&mut last.borrow_mut()[vk as usize], down);
                Ok(down && !was)
            })?,
        )?;
        Ok(())
    }

    fn install_natives(&self, natives: Rc<HashMap<u64, u64>>) -> mlua::Result<()> {
        let lua = &self.lua;
        let g = lua.globals();
        let host = self.host;
        let names = self.names.clone();
        // Calls a native by hash or name: the raw return slots as integers.
        let call = {
            let natives = natives.clone();
            let names = names.clone();
            move |hash: Value, args: MultiValue| -> mlua::Result<[u64; RET_SLOTS]> {
                let hash = to_hash(hash, &names)?;
                let Some(&rva) = natives.get(&hash) else {
                    return Err(mlua::Error::RuntimeError(format!("native {hash:#018x} is not in natives.tsv")));
                };
                if names.denied(hash) {
                    return Err(mlua::Error::RuntimeError(format!("native {hash:#018x} is on the deny list (it crashes the title)")));
                }
                // Too few slots and the handler reads past them: refused.
                if let Some(n) = names.by_hash.get(&hash) {
                    if let Some(cells) = n.cells.filter(|&c| args.len() < c) {
                        return Err(mlua::Error::RuntimeError(format!(
                            "{} reads {cells} argument slots ({}; entity and vector3 take two each), got {}",
                            n.name,
                            n.params,
                            args.len()
                        )));
                    }
                }
                if args.len() > MAX_ARGS {
                    return Err(mlua::Error::RuntimeError(format!("at most {MAX_ARGS} arguments")));
                }
                let mut keep = Vec::new();
                let slots = args.iter().map(|v| to_slot(v, &mut keep)).collect::<mlua::Result<Vec<u64>>>()?;
                let mut ret = [0u64; RET_SLOTS];
                let code = (host.call_native)(rva, slots.as_ptr(), slots.len(), ret.as_mut_ptr());
                drop(keep);
                if code != 0 {
                    return Err(mlua::Error::RuntimeError(format!("native {hash:#018x} (rva {rva:#x}) failed: code {code}")));
                }
                Ok(ret)
            }
        };
        let call = Rc::new(call);
        {
            let call = call.clone();
            g.set("native", lua.create_function(move |_, (h, a): (Value, MultiValue)| Ok(call(h, a)?[0] as i64))?)?;
        }
        {
            let call = call.clone();
            g.set(
                "native_f",
                lua.create_function(move |_, (h, a): (Value, MultiValue)| Ok(f32::from_bits(call(h, a)?[0] as u32) as f64))?,
            )?;
        }
        {
            let call = call.clone();
            g.set(
                "native_v3",
                lua.create_function(move |_, (h, a): (Value, MultiValue)| {
                    let r = call(h, a)?;
                    let f = |i: usize| f32::from_bits(r[i] as u32) as f64;
                    Ok((f(0), f(1), f(2)))
                })?,
            )?;
        }
        {
            let call = call.clone();
            g.set(
                "native_raw",
                lua.create_function(move |_, (h, a): (Value, MultiValue)| {
                    let r = call(h, a)?;
                    Ok(r.iter().map(|&v| v as i64).collect::<Vec<_>>())
                })?,
            )?;
        }
        {
            let natives = natives.clone();
            let names = names.clone();
            g.set(
                "native_rva",
                lua.create_function(move |_, h: Value| Ok(natives.get(&to_hash(h, &names)?).map(|&r| r as i64)))?,
            )?;
        }
        g.set("native_count", natives.len() as i64)?;
        // native_info(hash or name) -> argument count, return kind ("void",
        // "int", "float", "vector"), handler RVA, then from native_names.tsv
        // name, namespace, confidence, parameter types, argument slots
        // (entity and vector3 take two); nothing when the hash is unknown.
        {
            let natives = natives.clone();
            let names = names.clone();
            g.set(
                "native_info",
                lua.create_function(move |lua, h: Value| {
                    let h = to_hash(h, &names)?;
                    let Some(&rva) = natives.get(&h) else { return Ok(MultiValue::new()) };
                    let (args, ret) = labels().get(&h).cloned().map_or((None, None), |(a, r)| (Some(a), Some(r)));
                    let n = names.by_hash.get(&h);
                    let s = |f: fn(&NativeName) -> &String| n.map(|n| f(n).clone());
                    (
                        args,
                        ret,
                        Some(rva as i64),
                        s(|n| &n.name),
                        s(|n| &n.namespace),
                        s(|n| &n.confidence),
                        s(|n| &n.params),
                        n.and_then(|n| n.cells).map(|c| c as i64),
                    )
                        .into_lua_multi(lua)
                })?,
            )?;
        }
        // native_hash(name) -> the hash, nil when the name is unknown.
        {
            let names = names.clone();
            g.set(
                "native_hash",
                lua.create_function(move |_, s: mlua::String| Ok(names.hash_of(&s.to_str()?).map(|h| h as i64)))?,
            )?;
        }
        g.set("native_name_count", names.by_hash.len() as i64)?;
        // Jenkins one-at-a-time over the lowercased name, as RAGE hashes model
        // and other names (GET_HASH_KEY): a 32-bit value.
        g.set(
            "joaat",
            lua.create_function(|_, s: mlua::String| {
                let mut h: u32 = 0;
                for &b in s.as_bytes().iter() {
                    h = h.wrapping_add(u32::from(b.to_ascii_lowercase()));
                    h = h.wrapping_add(h << 10);
                    h ^= h >> 6;
                }
                h = h.wrapping_add(h << 3);
                h ^= h >> 11;
                h = h.wrapping_add(h << 15);
                Ok(i64::from(h))
            })?,
        )?;
        Ok(())
    }

    fn new(host: &'static HostApi, dir: PathBuf) -> mlua::Result<Self> {
        let libs = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE;
        let lua = Lua::new_with(libs, LuaOptions::default())?;
        let natives = Rc::new(load_natives(&dir, host));
        let names = Rc::new(load_names(&dir, host, &natives));
        let rt = Self {
            host,
            dir,
            lua,
            scripts: BTreeMap::new(),
            stamps: BTreeMap::new(),
            stats: FrameStats::default(),
            start: Instant::now(),
            used: Arc::new(AtomicU32::new(0)),
            natives: natives.clone(),
            names,
            panel: None,
            out: Rc::new(RefCell::new(VecDeque::new())),
            console: None,
            menu: Rc::new(RefCell::new(None)),
            overlay: overlay::Cache::default(),
        };
        rt.install_api()?;
        rt.install_natives(natives)?;
        rt.install_menu()?;
        // The base library still reads files (`dofile`, `loadfile`) and
        // loads precompiled chunks, which can break out of the sandbox:
        // gone, and `load` takes source text only.
        rt.lua
            .load(
                r##"
                dofile, loadfile = nil, nil
                local raw_load = load
                load = function(chunk, name, _, ...)
                  if select("#", ...) > 0 then return raw_load(chunk, name, "t", ...) end
                  return raw_load(chunk, name, "t")
                end
                string.dump = nil
                "##,
            )
            .set_name("=sandbox")
            .exec()?;
        // A global hook, so that coroutines (which inherit it) are counted
        // too; the count is per callback, not per run.
        let used = rt.used.clone();
        rt.lua.set_global_hook(HookTriggers::new().every_nth_instruction(STEP), move |_, _| {
            if used.fetch_add(1, Ordering::Relaxed) + 1 > BUDGET / STEP {
                return Err(mlua::Error::RuntimeError(format!(
                    "script ran over its budget of {BUDGET} instructions"
                )));
            }
            Ok(mlua::VmState::Continue)
        })?;
        Ok(rt)
    }

    fn install_api(&self) -> mlua::Result<()> {
        let lua = &self.lua;
        let g = lua.globals();
        let host = self.host;

        g.set(
            "log",
            lua.create_function(move |_, args: MultiValue| {
                let text: Vec<String> = args.iter().map(|v| v.to_string().unwrap_or_else(|_| "?".into())).collect();
                host_log(host, LOG_INFO, &text.join("\t"));
                Ok(())
            })?,
        )?;
        // `print` goes to the same place.
        g.set("print", g.get::<Function>("log")?)?;

        macro_rules! reader {
            ($name:literal, $ty:ty, $conv:expr) => {
                g.set(
                    $name,
                    lua.create_function(move |lua, addr: Value| {
                        let addr = to_addr(addr)?;
                        let mut buf = [0u8; std::mem::size_of::<$ty>()];
                        if (host.read)(addr, buf.as_mut_ptr(), buf.len()) != 0 {
                            return Err(mem_err(addr, buf.len(), "read"));
                        }
                        let v = <$ty>::from_le_bytes(buf);
                        #[allow(clippy::redundant_closure_call)]
                        ($conv)(lua, v)
                    })?,
                )?;
            };
        }
        macro_rules! writer {
            ($name:literal, $ty:ty, $from:ty) => {
                g.set(
                    $name,
                    lua.create_function(move |_, (addr, v): (Value, $from)| {
                        let addr = to_addr(addr)?;
                        let buf = (v as $ty).to_le_bytes();
                        if (host.write)(addr, buf.as_ptr(), buf.len()) != 0 {
                            return Err(mem_err(addr, buf.len(), "write"));
                        }
                        Ok(())
                    })?,
                )?;
            };
        }
        reader!("read_u8", u8, |_, v: u8| Ok(Value::Integer(v as i64)));
        reader!("read_u16", u16, |_, v: u16| Ok(Value::Integer(v as i64)));
        reader!("read_u32", u32, |_, v: u32| Ok(Value::Integer(v as i64)));
        reader!("read_i32", i32, |_, v: i32| Ok(Value::Integer(v as i64)));
        reader!("read_u64", u64, |_, v: u64| Ok(Value::Integer(v as i64)));
        reader!("read_f32", f32, |_, v: f32| Ok(Value::Number(v as f64)));
        reader!("read_f64", f64, |_, v: f64| Ok(Value::Number(v)));
        writer!("write_u8", u8, i64);
        writer!("write_u16", u16, i64);
        writer!("write_u32", u32, i64);
        writer!("write_i32", i32, i64);
        writer!("write_u64", u64, i64);
        writer!("write_f32", f32, f64);
        writer!("write_f64", f64, f64);

        g.set(
            "read_bytes",
            lua.create_function(move |lua, (addr, len): (Value, usize)| {
                let addr = to_addr(addr)?;
                if len > 1 << 20 {
                    return Err(mlua::Error::RuntimeError("read_bytes: at most 1 MiB at a time".into()));
                }
                let mut buf = vec![0u8; len];
                if len > 0 && (host.read)(addr, buf.as_mut_ptr(), len) != 0 {
                    return Err(mem_err(addr, len, "read"));
                }
                lua.create_string(&buf)
            })?,
        )?;
        g.set(
            "write_bytes",
            lua.create_function(move |_, (addr, data): (Value, mlua::String)| {
                let addr = to_addr(addr)?;
                let data = data.as_bytes();
                if !data.is_empty() && (host.write)(addr, data.as_ptr(), data.len()) != 0 {
                    return Err(mem_err(addr, data.len(), "write"));
                }
                Ok(())
            })?,
        )?;

        g.set(
            "knob",
            lua.create_function(move |_, name: String| {
                let mut v = 0i64;
                Ok(((host.knob_get)(name.as_ptr(), name.len(), &mut v) == 0).then_some(v))
            })?,
        )?;
        g.set(
            "set_knob",
            lua.create_function(move |_, (name, v): (String, i64)| {
                Ok((host.knob_set)(name.as_ptr(), name.len(), v) == 0)
            })?,
        )?;
        g.set(
            "knobs",
            lua.create_function(move |_, ()| {
                let mut buf = vec![0u8; 4096];
                let mut need = (host.knob_list)(buf.as_mut_ptr(), buf.len());
                if need > buf.len() {
                    buf.resize(need, 0);
                    need = (host.knob_list)(buf.as_mut_ptr(), buf.len()).min(buf.len());
                }
                let text = String::from_utf8_lossy(&buf[..need]).into_owned();
                Ok(text.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect::<Vec<_>>())
            })?,
        )?;
        Ok(())
    }

    fn log(&self, level: u32, msg: &str) {
        host_log(self.host, level, msg);
    }

    /// Loads (or reloads) one file into a fresh environment.
    fn load(&mut self, path: &Path) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let source = match std::fs::read(path) {
            Ok(s) => s,
            Err(e) => {
                self.log(LOG_ERROR, &format!("lua: cannot read {name}: {e}"));
                return;
            }
        };
        let result = (|| -> mlua::Result<Table> {
            let env = self.lua.create_table()?;
            let meta = self.lua.create_table()?;
            meta.set("__index", self.lua.globals())?;
            env.set_metatable(Some(meta))?;
            self.used.store(0, Ordering::Relaxed);
            self.lua.load(source).set_name(format!("@{name}")).set_environment(env.clone()).exec()?;
            Ok(env)
        })();
        match result {
            Ok(env) => {
                if let Ok(Some(f)) = env.raw_get::<Option<Function>>("on_load") {
                    self.used.store(0, Ordering::Relaxed);
                    if let Err(e) = f.call::<()>(()) {
                        self.log(LOG_ERROR, &format!("lua: {name}: on_load: {e}"));
                    }
                }
                self.log(LOG_INFO, &format!("lua: loaded {name}"));
                self.scripts.insert(path.to_path_buf(), Script { env, broken: false });
            }
            Err(e) => {
                self.log(LOG_ERROR, &format!("lua: {name}: {e}"));
                self.scripts.remove(path);
            }
        }
    }

    fn unload(&mut self, path: &Path) {
        if let Some(script) = self.scripts.remove(path) {
            if let Ok(Some(f)) = script.env.raw_get::<Option<Function>>("on_unload") {
                self.used.store(0, Ordering::Relaxed);
                let _ = f.call::<()>(());
            }
        }
    }

    /// Reloads every file whose stamp changed; drops deleted ones.
    fn refresh(&mut self, all: bool) {
        let now = lua_files(&self.dir);
        let gone: Vec<PathBuf> = self.stamps.keys().filter(|p| !now.contains_key(*p)).cloned().collect();
        for path in gone {
            self.log(LOG_INFO, &format!("lua: unloaded {}", path.display()));
            self.unload(&path);
        }
        for (path, stamp) in &now {
            if all || self.stamps.get(path) != Some(stamp) {
                self.unload(path);
                self.load(path);
            }
        }
        self.stamps = now;
    }

    fn set_stats(&self) -> mlua::Result<()> {
        let s = self.stats;
        let t = self.lua.create_table()?;
        t.set("frame", s.frame as i64)?;
        t.set("fps", s.fps)?;
        t.set("ms", s.ms)?;
        t.set("draws", s.draws as i64)?;
        t.set("clock", self.start.elapsed().as_secs_f64())?;
        self.lua.globals().set("stats", t)
    }

    fn frame(&mut self, stats: FrameStats) {
        self.stats = stats;
        // Immediate mode: a menu stays up only while a script shows it.
        *self.menu.borrow_mut() = None;
        if stats.frame % POLL_FRAMES == 0 {
            self.refresh(false);
        }
        if let Err(e) = self.set_stats() {
            self.log(LOG_ERROR, &format!("lua: stats: {e}"));
        }
        let mut failed = Vec::new();
        for (path, script) in &self.scripts {
            if script.broken {
                continue;
            }
            let Ok(Some(f)) = script.env.raw_get::<Option<Function>>("on_frame") else { continue };
            self.used.store(0, Ordering::Relaxed);
            if let Err(e) = f.call::<()>(stats.frame as i64) {
                failed.push((path.clone(), e.to_string()));
            }
        }
        for (path, e) in failed {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            self.log(LOG_ERROR, &format!("lua: {name}: on_frame stopped until the file changes: {e}"));
            if let Some(s) = self.scripts.get_mut(&path) {
                s.broken = true;
            }
        }
    }
}

fn guard<T>(host: Option<&HostApi>, what: &str, f: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(_) => {
            if let Some(h) = host {
                host_log(h, LOG_ERROR, &format!("lua: internal panic in {what}; scripting continues"));
            }
            None
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn victory_lua_abi() -> u32 {
    ABI_VERSION
}

/// Starts the runtime over the scripts in `dir` (UTF-8). Returns null on
/// failure (already logged).
///
/// # Safety
/// `host` must point to a `HostApi` that lives as long as the process, and
/// `dir`/`len` must be a valid UTF-8 byte range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_lua_start(host: *const HostApi, dir: *const u8, len: usize) -> *mut c_void {
    if host.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the host promises a 'static table.
    let host: &'static HostApi = unsafe { &*host };
    if host.abi != ABI_VERSION || (host.size as usize) < std::mem::size_of::<HostApi>() {
        host_log(host, LOG_ERROR, &format!("lua: host ABI {} != {}", host.abi, ABI_VERSION));
        return std::ptr::null_mut();
    }
    // SAFETY: the caller hands a valid byte range.
    let dir = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(dir, len) }).into_owned();
    guard(Some(host), "start", || match Runtime::new(host, PathBuf::from(&dir)) {
        Ok(mut rt) => {
            host_log(host, LOG_INFO, &format!("lua: scripting on, folder {dir}"));
            rt.refresh(true);
            Box::into_raw(Box::new(rt)) as *mut c_void
        }
        Err(e) => {
            host_log(host, LOG_ERROR, &format!("lua: start failed: {e}"));
            std::ptr::null_mut()
        }
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Runs every script's `on_frame`.
///
/// # Safety
/// `ctx` is what `victory_lua_start` returned, used from one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_lua_frame(ctx: *mut c_void, stats: *const FrameStats) {
    if ctx.is_null() || stats.is_null() {
        return;
    }
    // SAFETY: see above.
    let rt = unsafe { &mut *(ctx as *mut Runtime) };
    let stats = unsafe { *stats };
    let host = rt.host;
    guard(Some(host), "frame", || rt.frame(stats));
}

impl Runtime {
    /// The panel's environment: globals fall through to ours; `print` and
    /// `log` also write into the output pane.
    fn console_env(&mut self) -> mlua::Result<Table> {
        if let Some(env) = &self.console {
            return Ok(env.clone());
        }
        let env = self.lua.create_table()?;
        let meta = self.lua.create_table()?;
        meta.set("__index", self.lua.globals())?;
        env.set_metatable(Some(meta))?;
        let out = self.out.clone();
        let host = self.host;
        let print = self.lua.create_function(move |_, args: MultiValue| {
            let text: Vec<String> = args.iter().map(|v| v.to_string().unwrap_or_else(|_| "?".into())).collect();
            let line = text.join("\t");
            host_log(host, LOG_INFO, &format!("console: {line}"));
            ui::push(&out, line);
            Ok(())
        })?;
        env.set("print", print.clone())?;
        env.set("log", print)?;
        self.console = Some(env.clone());
        Ok(env)
    }

    /// Runs the panel's code once in its environment.
    fn run_console(&mut self, code: &str) {
        let first = code.lines().find(|l| !l.trim().is_empty() && !l.trim_start().starts_with("--")).unwrap_or("");
        ui::push(&self.out, format!("> {first}{}", if code.lines().count() > 1 { " ..." } else { "" }));
        let result = self.console_env().and_then(|env| {
            self.used.store(0, Ordering::Relaxed);
            self.lua.load(code).set_name("=panel").set_environment(env).eval::<MultiValue>()
        });
        match result {
            Ok(vals) if !vals.is_empty() => {
                let text: Vec<String> = vals.iter().map(|v| v.to_string().unwrap_or_else(|_| "?".into())).collect();
                ui::push(&self.out, format!("= {}", text.join("\t")));
            }
            Ok(_) => {}
            Err(e) => {
                let e = e.to_string();
                self.log(LOG_ERROR, &format!("lua: panel: {e}"));
                ui::push(&self.out, format!("ERROR: {e}"));
            }
        }
    }

    fn ui(&mut self, input: &ui::UiIn) -> ui::UiOut {
        if self.panel.is_none() {
            let mut list: Vec<(u64, u64, String)> = self
                .natives
                .iter()
                .map(|(&h, &r)| {
                    let shape = labels().get(&h).map_or_else(String::new, |(a, k)| format!("{a} args -> {k}"));
                    let label = match self.names.by_hash.get(&h) {
                        Some(n) => {
                            let cells = n.cells.map_or_else(|| shape.clone(), |c| format!("{c} slots"));
                            format!("{}   [{}, {}]   ({}) -> {}   {cells}", n.name, n.namespace, n.confidence, n.params, n.ret)
                        }
                        None => shape,
                    };
                    (h, r, label)
                })
                .collect();
            list.sort_unstable();
            self.panel = Some(ui::Panel::new(input.height, self.out.clone(), Rc::new(list)));
        }
        let panel = self.panel.as_mut().expect("made above");
        let (out, actions) = panel.frame(input);
        if let Some(code) = actions.run {
            self.run_console(&code);
        }
        out
    }
}

/// One frame of the in-game panel (ABI 3): fills `out` with the picture to
/// copy onto the frame. 0 on success.
///
/// # Safety
/// As for `victory_lua_frame`; `input` and `out` valid for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_lua_ui(ctx: *mut c_void, input: *const ui::UiIn, out: *mut ui::UiOut) -> i32 {
    if ctx.is_null() || input.is_null() || out.is_null() {
        return 1;
    }
    // SAFETY: see above.
    let rt = unsafe { &mut *(ctx as *mut Runtime) };
    let host = rt.host;
    match guard(Some(host), "ui", || rt.ui(unsafe { &*input })) {
        Some(o) => {
            unsafe { *out = o };
            0
        }
        None => 1,
    }
}

/// The trainer menu's picture for this frame, while the panel is closed:
/// 0 = new pixels in `out`, 2 = the same pixels as last time (`out` still
/// filled; the host may reuse its copy), 1 = no menu shown.
///
/// # Safety
/// As for `victory_lua_ui`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_lua_overlay(ctx: *mut c_void, input: *const ui::UiIn, out: *mut ui::UiOut) -> i32 {
    if ctx.is_null() || input.is_null() || out.is_null() {
        return 1;
    }
    // SAFETY: see above.
    let rt = unsafe { &mut *(ctx as *mut Runtime) };
    let host = rt.host;
    let result = guard(Some(host), "overlay", || {
        let menu = rt.menu.borrow();
        rt.overlay.frame(menu.as_ref(), unsafe { &*input })
    });
    match result.flatten() {
        Some((o, fresh)) => {
            unsafe { *out = o };
            if fresh { 0 } else { 2 }
        }
        None => 1,
    }
}

/// Reloads every script (the reload hotkey).
///
/// # Safety
/// As for `victory_lua_frame`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_lua_reload(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: see above.
    let rt = unsafe { &mut *(ctx as *mut Runtime) };
    let host = rt.host;
    guard(Some(host), "reload", || {
        rt.log(LOG_INFO, "lua: reloading all scripts");
        rt.refresh(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static MEM: Mutex<[u8; 64]> = Mutex::new([0; 64]);
    const BASE: u64 = 0x1000;

    extern "C" fn log(_: u32, m: *const u8, n: usize) {
        let s = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(m, n) }).into_owned();
        LOG.lock().unwrap().push(s);
    }
    extern "C" fn read(a: u64, b: *mut u8, n: usize) -> i32 {
        let m = MEM.lock().unwrap();
        if a < BASE || a + n as u64 > BASE + 64 {
            return 1;
        }
        let o = (a - BASE) as usize;
        unsafe { std::ptr::copy_nonoverlapping(m[o..].as_ptr(), b, n) };
        0
    }
    extern "C" fn write(a: u64, b: *const u8, n: usize) -> i32 {
        let mut m = MEM.lock().unwrap();
        if a < BASE || a + n as u64 > BASE + 64 {
            return 1;
        }
        let o = (a - BASE) as usize;
        unsafe { std::ptr::copy_nonoverlapping(b, m[o..].as_mut_ptr(), n) };
        0
    }
    extern "C" fn kget(p: *const u8, n: usize, out: *mut i64) -> i32 {
        let name = unsafe { std::slice::from_raw_parts(p, n) };
        let v = match name {
            b"image_base" => BASE as i64,
            b"image_size" => 64,
            _ => 7,
        };
        unsafe { *out = v };
        0
    }
    extern "C" fn kset(_: *const u8, _: usize, _: i64) -> i32 {
        0
    }
    extern "C" fn klist(b: *mut u8, cap: usize) -> usize {
        let s = b"A\nB\n";
        if cap >= s.len() {
            unsafe { std::ptr::copy_nonoverlapping(s.as_ptr(), b, s.len()) };
        }
        s.len()
    }
    static HOST: HostApi = HostApi {
        abi: ABI_VERSION,
        size: std::mem::size_of::<HostApi>() as u32,
        log,
        read,
        write,
        knob_get: kget,
        knob_set: kset,
        knob_list: klist,
        call_native: cnative,
    };

    /// Mock native: rva 0x1234 sums its integer args into ret[0], puts the
    /// second arg's float bits back as ret[1], the string's length as
    /// ret[2]; rva 0x99 fails.
    extern "C" fn cnative(rva: u64, a: *const u64, n: usize, ret: *mut u64) -> i32 {
        let a = unsafe { std::slice::from_raw_parts(a, n) };
        let r = unsafe { std::slice::from_raw_parts_mut(ret, RET_SLOTS) };
        match rva {
            0x1234 => {
                r[0] = a[0] + a[2];
                r[1] = a[1];
                r[2] = unsafe { std::ffi::CStr::from_ptr(a[3] as *const std::ffi::c_char) }.to_bytes().len() as u64;
                0
            }
            _ => 1,
        }
    }

    #[test]
    fn natives_by_hash() {
        let dir = std::env::temp_dir().join(format!("victory-lua-natives-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("natives.tsv"), "# test\nabc\t1234\n0xdef\t99\n").unwrap();
        std::fs::write(
            dir.join("n.lua"),
            r#"
            local ok = native(0xabc, 5, 1.5, true, "hello")
            local raw = native_raw("0xabc", 5, {f = 2}, 1, "hey")
            local _, f = native_raw(0xabc, 1, 1.5, 0, "")
            log("nat", ok, raw[2] == string.unpack("<I4", string.pack("<f", 2)), raw[3], native_rva(0xabc), native_count)
            log("joaat", string.format("%08x", joaat("ADDER")), string.format("%08x", joaat("prop_bin_01a")))
            log("bad", select(2, pcall(native, 0xdef)))
            log("bad", select(2, pcall(native, 0x777)))
            "#,
        )
        .unwrap();
        let d = dir.to_string_lossy().into_owned();
        let ctx = unsafe { victory_lua_start(&HOST, d.as_ptr(), d.len()) };
        assert!(!ctx.is_null());
        let log = LOG.lock().unwrap().join("\n");
        assert!(log.contains("natives.tsv: 2 natives"), "{log}");
        assert!(log.contains("joaat\tb779a091"), "{log}");
        assert!(log.contains("nat\t6\ttrue\t3\t4660\t2"), "{log}");
        assert!(log.contains("failed: code 1") && log.contains("not in natives.tsv"), "{log}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn overlay_menu_redraws_only_on_change() {
        let dir = std::env::temp_dir().join(format!("victory-lua-menu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("menu.lua"),
            r#"
            local n = 0
            function on_frame(s)
              n = n + 1
              if n == 3 then return end -- frame 3: no menu
              menu_show { title = "T", items = { "God mode", { "Time", n >= 4 and "12:00" or "11:00" } }, selected = 2 }
            end
            log("keys", type(key_down(0x73)), type(key_pressed(0x73)), pcall(key_down, 999))
            "#,
        )
        .unwrap();
        let d = dir.to_string_lossy().into_owned();
        let ctx = unsafe { victory_lua_start(&HOST, d.as_ptr(), d.len()) };
        assert!(!ctx.is_null());
        let input = ui::UiIn { width: 1920, height: 1080, mouse_x: -1.0, mouse_y: -1.0, buttons: 0, wheel: 0.0, dt: 0.0, nevents: 0, events: std::ptr::null() };
        let mut out = ui::UiOut { pixels: std::ptr::null(), x: 0, y: 0, w: 0, h: 0, stride: 0 };
        let step = |out: &mut ui::UiOut| unsafe {
            victory_lua_frame(ctx, &FrameStats::default());
            victory_lua_overlay(ctx, &input, out)
        };
        assert_eq!(step(&mut out), 0, "first picture is new");
        assert!(out.w > 100 && out.h > 50 && !out.pixels.is_null());
        let px = unsafe { std::slice::from_raw_parts(out.pixels, (out.stride * out.h) as usize) };
        assert!(px.chunks_exact(4).all(|p| p[3] == 255), "opaque");
        let header = &px[(4 * out.w as usize + 4) * 4..][..4];
        assert_eq!(&header[..3], &[120, 40, 160], "header colour, RGBA");
        assert!(px.chunks_exact(4).any(|p| p[0] > 200 && p[1] > 200 && p[2] > 200 && p[0] != 235), "text drawn");
        assert_eq!(step(&mut out), 2, "same menu, same pixels");
        assert_eq!(step(&mut out), 1, "no menu this frame");
        assert_eq!(step(&mut out), 0, "value changed");
        assert_eq!(step(&mut out), 2);
        let log = LOG.lock().unwrap().join("\n");
        assert!(log.contains("keys\tboolean\tboolean\tfalse"), "{log}");
        // The shipped trainer at least compiles.
        let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/lua/trainer.lua")).unwrap();
        Lua::new().load(&src).into_function().expect("trainer.lua compiles");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn natives_by_name() {
        let dir = std::env::temp_dir().join(format!("victory-lua-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("natives.tsv"), "abc\t1234\t3\tvoid\n8ff02ddb3d89c6be\t1234\n5a5a\t1234\n").unwrap();
        // ADD_THING is valid hex-looking text only in part; DEAD must win as
        // a name over the hex value 0xdead. GONE is not in natives.tsv.
        std::fs::write(
            dir.join("native_names.tsv"),
            "# names\n\
             0000000000000abc\tADD_THING\tTEST\tverified-high\tint,float,int,any\tvoid\t-\t4\n\
             0000000000005a5a\tDEAD\tTEST\tguide\t-\tvoid\t-\n\
             8ff02ddb3d89c6be\tVI_CRASH_NOW_INT\tDEBUG\tverified-deny\tint\tvoid\tdeny\n\
             0000000000000777\tGONE\tTEST\tguide\t-\tvoid\t-\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("m.lua"),
            r#"
            log("byname", native("add_thing", 1, 2, 3, "x"), native(" ADD_THING ", 4, 0, 2, ""), native_rva("DEAD"), native_hash("GONE"))
            local a, r, rva, name, ns, conf, params, cells = native_info("ADD_THING")
            log("info", a, r, rva, name, ns, conf, params, cells, native_name_count)
            log("short", select(2, pcall(native, "ADD_THING", 1, 2, 3)))
            log("hex", native_rva("0xabc"), native_hash("add_thing"))
            log("deny", select(2, pcall(native, "VI_CRASH_NOW_INT", 1)))
            log("deny", select(2, pcall(native, 0x8ff02ddb3d89c6be, 1)))
            "#,
        )
        .unwrap();
        let d = dir.to_string_lossy().into_owned();
        let ctx = unsafe { victory_lua_start(&HOST, d.as_ptr(), d.len()) };
        assert!(!ctx.is_null());
        let log = LOG.lock().unwrap().join("\n");
        assert!(log.contains("native_names.tsv: 3 names"), "{log}");
        assert!(log.contains("byname\t4\t6\t4660\tnil"), "{log}");
        assert!(log.contains("info\t3\tvoid\t4660\tADD_THING\tTEST\tverified-high\tint,float,int,any\t4\t3"), "{log}");
        assert!(log.contains("ADD_THING reads 4 argument slots (int,float,int,any; entity and vector3 take two each), got 3"), "{log}");
        assert!(log.contains("hex\t4660\t2748"), "{log}");
        assert_eq!(log.matches("on the deny list").count(), 2, "{log}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scripts_run_guarded() {
        let dir = std::env::temp_dir().join(format!("victory-lua-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.lua"),
            r#"
            local n = 0
            function on_frame(f)
              n = n + 1
              write_u32(0x1004, f + 0xdead0000)
              log("frame", f, read_u32(0x1004), knob("X"), #knobs(), stats.draws)
              if f == 2 then read_u32(0x99999999) end
            end
            "#,
        )
        .unwrap();
        std::fs::write(dir.join("b.lua"), "function on_frame() while true do end end").unwrap();
        // The budget is per callback: ~8M instructions a frame never trips it.
        std::fs::write(dir.join("f.lua"), "function on_frame(f) local s = 0 for i = 1, 4000000 do s = s + i end log('steady', f) end").unwrap();
        // The budget holds inside coroutines too.
        std::fs::write(dir.join("e.lua"), "function on_frame() coroutine.wrap(function() while true do end end)() end").unwrap();
        std::fs::write(dir.join("c.lua"), "this is not lua").unwrap();
        // os / io must be absent.
        std::fs::write(
            dir.join("d.lua"),
            r#"
            assert(os == nil and io == nil and package == nil and debug == nil)
            assert(dofile == nil and loadfile == nil and string.dump == nil and require == nil)
            assert(load("return 1")() == 1)
            assert(load("\27Lua", "x", "b") == nil)
            local env = {}
            load("y = 2", "e", "b", env)()
            assert(env.y == 2 and y == nil)
            log('sandbox ok')
            "#,
        )
        .unwrap();

        let d = dir.to_string_lossy().into_owned();
        let ctx = unsafe { victory_lua_start(&HOST, d.as_ptr(), d.len()) };
        assert!(!ctx.is_null());
        for f in 1..=3u64 {
            let s = FrameStats { frame: f, fps: 60.0, ms: 16.6, draws: 1234 };
            unsafe { victory_lua_frame(ctx, &s) };
        }
        let log = LOG.lock().unwrap().join("\n");
        assert!(log.contains("frame\t1\t3735879681\t7\t2\t1234"), "{log}");
        assert!(log.contains("sandbox ok"), "{log}");
        assert!(log.contains("budget"), "{log}");
        assert!(log.contains("steady\t3"), "{log}");
        assert!(log.lines().any(|l| l.contains("e.lua") && l.contains("budget")), "{log}");
        assert!(log.contains("c.lua"), "{log}");
        assert!(log.contains("refused"), "{log}");
        // a.lua stopped after its error on frame 2: no "frame 3" line.
        assert!(!log.contains("frame\t3\t"), "{log}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The shipped `scripts/lua/example.lua` reads the image header it is
    /// pointed at and logs it.
    #[test]
    fn example_reads_memory() {
        {
            let mut m = MEM.lock().unwrap();
            m[0..2].copy_from_slice(b"MZ");
            m[0x3C..0x40].copy_from_slice(&0x20u32.to_le_bytes());
            m[0x20..0x24].copy_from_slice(b"PE\0\0");
        }
        let dir = std::env::temp_dir().join(format!("victory-lua-example-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/lua/example.lua");
        std::fs::copy(&example, dir.join("example.lua")).unwrap();
        let d = dir.to_string_lossy().into_owned();
        let ctx = unsafe { victory_lua_start(&HOST, d.as_ptr(), d.len()) };
        assert!(!ctx.is_null());
        let s = FrameStats { frame: 600, fps: 60.0, ms: 16.6, draws: 9 };
        unsafe { victory_lua_frame(ctx, &s) };
        let log = LOG.lock().unwrap().join("\n");
        assert!(
            log.contains("example.lua: image at 0x1000 (64 bytes): MZ=0x5a4d PE at +0x20 sig=0x00004550"),
            "{log}"
        );
        assert!(log.contains("frame 600  60.0 fps"), "{log}");
        assert!(!log.contains("example.lua: on_"), "{log}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The panel draws a picture with something on it, and its console runs
    /// code in a lasting environment, printing into the output pane.
    #[test]
    fn panel_draws_and_runs() {
        let dir = std::env::temp_dir().join(format!("victory-lua-panel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().into_owned();
        let ctx = unsafe { victory_lua_start(&HOST, d.as_ptr(), d.len()) };
        assert!(!ctx.is_null());
        let typed = [ui::UiEvent { kind: 0, code: 'x' as u32 }];
        let input = ui::UiIn {
            width: 1920,
            height: 1080,
            mouse_x: 300.0,
            mouse_y: 300.0,
            buttons: 0,
            wheel: 0.0,
            dt: 1.0 / 60.0,
            nevents: 1,
            events: typed.as_ptr(),
        };
        let mut out = ui::UiOut { pixels: std::ptr::null(), x: 0, y: 0, w: 0, h: 0, stride: 0 };
        for _ in 0..3 {
            assert_eq!(unsafe { victory_lua_ui(ctx, &input, &mut out) }, 0);
        }
        assert!(out.w > 500 && out.h > 500 && out.x + out.w <= 1920 && out.y + out.h <= 1080);
        let px = unsafe { std::slice::from_raw_parts(out.pixels, out.stride as usize * out.h as usize) };
        let distinct: std::collections::HashSet<[u8; 4]> =
            px.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect();
        assert!(distinct.len() > 8, "only {} colours", distinct.len());
        assert!(px.chunks_exact(4).all(|c| c[3] == 255));
        if let Ok(path) = std::env::var("VICTORY_LUA_DUMP") {
            let mut ppm = format!("P6 {} {} 255
", out.w, out.h).into_bytes();
            for c in px.chunks_exact(4) { ppm.extend_from_slice(&c[..3]); }
            std::fs::write(path, ppm).unwrap();
        }
        let rt = unsafe { &mut *(ctx as *mut Runtime) };
        rt.run_console("x = 41");
        rt.run_console("print('hello', x + 1) return x * 2");
        rt.run_console("error('broken')");
        let lines: Vec<String> = rt.out.borrow().iter().cloned().collect();
        let all = lines.join("\n");
        assert!(all.contains("hello\t42") && all.contains("= 82") && all.contains("ERROR:") && all.contains("broken"), "{all}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
