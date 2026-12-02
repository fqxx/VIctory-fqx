//! Lua scripts, opt-in: `VICTORY_LUA=<folder>` loads `victory_lua.dll`
//! from beside our executable (built from `addons/victory-lua`, outside the
//! workspace so that its lock does not change the shader cache key) and
//! runs the folder's `*.lua` files once per presented frame. Unset, nothing
//! here does anything beyond reading the variable once.
//!
//! What the scripts get from us (`HostApi`): our log, title-memory reads
//! and writes that are checked page by page and go through the kernel (a
//! bad address is an error in the script, never a fault here), and a few
//! live knobs. F11 (F7 and F8 are the texture flushes here), with our window
//! in front, reloads every script; changed
//! files are reloaded by themselves.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LoadLibraryExW,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
    PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BOX, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_SUBRESOURCE_FOOTPRINT, D3D12_TEXTURE_COPY_LOCATION,
    D3D12_TEXTURE_COPY_LOCATION_0, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F2, VK_F11, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// Must match `addons/victory-lua` `ABI_VERSION`.
const ABI_VERSION: u32 = 3;
const DLL: &str = "victory_lua.dll";
/// Lowest and highest address a script may touch: user space, minus the
/// first 64 KiB that are never mapped.
const LOWEST: u64 = 0x1_0000;
const HIGHEST: u64 = 0x7FFF_FFFF_0000;

#[repr(C)]
struct HostApi {
    abi: u32,
    size: u32,
    log: extern "C" fn(u32, *const u8, usize),
    read: extern "C" fn(u64, *mut u8, usize) -> i32,
    write: extern "C" fn(u64, *const u8, usize) -> i32,
    knob_get: extern "C" fn(*const u8, usize, *mut i64) -> i32,
    knob_set: extern "C" fn(*const u8, usize, i64) -> i32,
    knob_list: extern "C" fn(*mut u8, usize) -> usize,
    call_native: extern "C" fn(u64, *const u64, usize, *mut u64) -> i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FrameStats {
    frame: u64,
    fps: f64,
    ms: f64,
    draws: u64,
}

type Start = unsafe extern "C" fn(*const HostApi, *const u8, usize) -> *mut c_void;
type Frame = unsafe extern "C" fn(*mut c_void, *const FrameStats);
type Reload = unsafe extern "C" fn(*mut c_void);
type Abi = unsafe extern "C" fn() -> u32;

struct Loaded {
    ctx: *mut c_void,
    frame: Frame,
    reload: Reload,
    /// The in-game panel (ABI 3), if the DLL has it.
    ui: Option<UiFn>,
    /// The scripts' trainer menu, drawn while the panel is closed, if the
    /// DLL has it.
    overlay: Option<UiFn>,
}

/// Must match `addons/victory-lua/src/ui.rs`.
#[repr(C)]
#[derive(Clone, Copy)]
struct UiEvent {
    kind: u32,
    code: u32,
}

#[repr(C)]
struct UiIn {
    width: u32,
    height: u32,
    mouse_x: f32,
    mouse_y: f32,
    buttons: u32,
    wheel: f32,
    dt: f32,
    nevents: u32,
    events: *const UiEvent,
}

#[repr(C)]
struct UiOut {
    pixels: *const u8,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    stride: u32,
}

type UiFn = unsafe extern "C" fn(*mut c_void, *const UiIn, *mut UiOut) -> i32;

// SAFETY: the context is only used under `RUNTIME`'s lock.
unsafe impl Send for Loaded {}

static HOST: HostApi = HostApi {
    abi: ABI_VERSION,
    size: std::mem::size_of::<HostApi>() as u32,
    log,
    read,
    write,
    knob_get,
    knob_set,
    knob_list,
    call_native,
};

static RUNTIME: Mutex<Option<Loaded>> = Mutex::new(None);
static FRAMES: AtomicU64 = AtomicU64::new(0);
/// The last frame-rate line's figures: fps and ms/frame as f64 bits, draws.
static LAST: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// The folder asked for, read once.
fn folder() -> Option<&'static str> {
    static DIR: OnceLock<Option<String>> = OnceLock::new();
    DIR.get_or_init(|| std::env::var("VICTORY_LUA").ok().filter(|d| !d.trim().is_empty())).as_deref()
}

extern "C" fn log(level: u32, msg: *const u8, len: usize) {
    // SAFETY: the DLL hands a valid byte range.
    let text = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(msg, len) });
    match level {
        0 => tracing::info!(target: "victory_lua", "{text}"),
        1 => tracing::warn!(target: "victory_lua", "{text}"),
        _ => tracing::error!(target: "victory_lua", "{text}"),
    }
}

/// Whether every page of `[addr, addr + len)` is committed and allows the
/// access (`write`: writable without a change of protection).
fn allowed(addr: u64, len: usize, write: bool) -> bool {
    let Some(end) = addr.checked_add(len as u64) else { return false };
    if addr < LOWEST || end > HIGHEST || len == 0 {
        return false;
    }
    let readable = PAGE_READONLY | PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE
        | PAGE_EXECUTE_WRITECOPY;
    let writable = PAGE_READWRITE | PAGE_EXECUTE_READWRITE;
    let mut at = addr;
    while at < end {
        // SAFETY: zeroed is a valid MEMORY_BASIC_INFORMATION.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query of our own address space, room for the answer.
        let got = unsafe { VirtualQuery(at as *const c_void, &mut info, std::mem::size_of_val(&info)) };
        if got == 0 || info.State != MEM_COMMIT {
            return false;
        }
        let protect = info.Protect;
        if protect & (PAGE_GUARD | PAGE_NOACCESS) != 0 || protect & (if write { writable } else { readable }) == 0 {
            return false;
        }
        at = info.BaseAddress as u64 + info.RegionSize as u64;
    }
    true
}

extern "C" fn read(addr: u64, buf: *mut u8, len: usize) -> i32 {
    if !allowed(addr, len, false) {
        return 1;
    }
    let mut done = 0;
    // SAFETY: the kernel copies and fails rather than faults on a page that
    // went away since the check; `buf` has room for `len` bytes.
    let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), addr as *const c_void, buf.cast(), len, &mut done) };
    if ok != 0 && done == len { 0 } else { 1 }
}

extern "C" fn write(addr: u64, buf: *const u8, len: usize) -> i32 {
    if !allowed(addr, len, true) {
        return 1;
    }
    let mut done = 0;
    // SAFETY: as in `read`; the range was writable as it is, so no
    // protection is changed on the way.
    let ok = unsafe { WriteProcessMemory(GetCurrentProcess(), addr as *const c_void, buf.cast(), len, &mut done) };
    if ok != 0 && done == len { 0 } else { 1 }
}

/// The knobs, by name: what reads one and what sets it.
fn knobs() -> &'static [(&'static str, fn() -> Option<i64>, fn(i64) -> bool)] {
    &[
        // The F3 numbers panel, shown or not.
        ("panel", || Some(i64::from(super::panel::shown().load(Ordering::Relaxed))), |v| {
            super::panel::shown().store(v != 0, Ordering::Relaxed);
            true
        }),
        // Where the title's image is mapped (read only): scripts add image
        // offsets to it.
        ("image_base", || image_base().map(|b| b as i64), |_| false),
        ("image_size", || image_module().map(|(_, s)| s as i64), |_| false),
    ]
}

/// The title's image module: `victory-image-<hash>[-p<n>].dll`, as
/// `victory-loader` names it. Base and size, once found.
fn image_module() -> Option<(u64, u64)> {
    static FOUND: OnceLock<(u64, u64)> = OnceLock::new();
    if let Some(&m) = FOUND.get() {
        return Some(m);
    }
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
    let found = found?;
    Some(*FOUND.get_or_init(|| found))
}

fn image_base() -> Option<u64> {
    image_module().map(|(b, _)| b)
}

/// What the title's native handlers take (found in
/// `game_scarlett_master.exe` 1.0.2.1): the argument slots at +0, the
/// return slots at +8, a status at +0x10 that the handler checks first
/// (negative: it fails and writes its hash into the first slot).
#[repr(C)]
struct NativeContext {
    args: *mut u64,
    ret: *mut u64,
    status: i32,
    pad: u32,
    /// Room beyond what the handlers were seen to read.
    spare: [u64; 8],
}

const MAX_ARGS: usize = 32;
const RET_SLOTS: usize = 4;

/// Whether the code at `addr` looks like a native handler's start:
/// `cmp dword [rcx+0x10], 0` within its first 24 bytes, executable.
fn handler_like(addr: u64) -> bool {
    let mut head = [0u8; 28];
    if read(addr, head.as_mut_ptr(), head.len()) != 0 {
        return false;
    }
    // SAFETY: zeroed is a valid MEMORY_BASIC_INFORMATION.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a query of our own address space.
    let got = unsafe { VirtualQuery(addr as *const c_void, &mut info, std::mem::size_of_val(&info)) };
    let exec = PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
    if got == 0 || info.Protect & exec == 0 {
        return false;
    }
    head.windows(4).take(24).any(|w| w == [0x83, 0x79, 0x10, 0x00])
}

/// ABI 2: one native call, on the thread that runs the scripts (the
/// presenting thread). The handlers take the title's own native lock.
extern "C" fn call_native(rva: u64, args: *const u64, nargs: usize, ret: *mut u64) -> i32 {
    let Some((base, size)) = image_module() else { return 10 };
    if rva >= size || nargs > MAX_ARGS {
        return 11;
    }
    let addr = base + rva;
    if !handler_like(addr) {
        tracing::warn!(target: "victory_lua", rva = format_args!("{rva:#x}"), "not a native handler; not called");
        return 12;
    }
    let mut slots = [0u64; MAX_ARGS];
    // SAFETY: the DLL hands `nargs` slots.
    slots[..nargs].copy_from_slice(unsafe { std::slice::from_raw_parts(args, nargs) });
    let mut out = [0u64; RET_SLOTS + 4];
    let mut ctx = NativeContext { args: slots.as_mut_ptr(), ret: out.as_mut_ptr(), status: 0, pad: 0, spare: [0; 8] };
    // SAFETY: a handler of the title's (checked above) with the context it
    // expects; what it does is the title's.
    unsafe {
        let handler: extern "C" fn(*mut NativeContext) = std::mem::transmute(addr as usize);
        handler(&mut ctx);
        std::ptr::copy_nonoverlapping(out.as_ptr(), ret, RET_SLOTS);
    }
    if ctx.status < 0 { 13 } else { 0 }
}

fn name<'a>(ptr: *const u8, len: usize) -> &'a str {
    // SAFETY: the DLL hands a valid byte range.
    std::str::from_utf8(unsafe { std::slice::from_raw_parts(ptr, len) }).unwrap_or("")
}

extern "C" fn knob_get(ptr: *const u8, len: usize, out: *mut i64) -> i32 {
    let wanted = name(ptr, len);
    match knobs().iter().find(|k| k.0 == wanted).and_then(|k| (k.1)()) {
        Some(v) => {
            // SAFETY: the DLL hands room for one value.
            unsafe { *out = v };
            0
        }
        None => 1,
    }
}

extern "C" fn knob_set(ptr: *const u8, len: usize, value: i64) -> i32 {
    let wanted = name(ptr, len);
    match knobs().iter().find(|k| k.0 == wanted) {
        Some(k) if (k.2)(value) => {
            tracing::info!(target: "victory_lua", knob = wanted, value, "knob set by a script");
            0
        }
        _ => 1,
    }
}

extern "C" fn knob_list(buf: *mut u8, cap: usize) -> usize {
    let text: String = knobs().iter().map(|k| format!("{}\n", k.0)).collect();
    if text.len() <= cap {
        // SAFETY: room for `cap` bytes.
        unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), buf, text.len()) };
    }
    text.len()
}

/// Loads the DLL from beside our executable, and nowhere else.
fn load(dir: &str) -> Option<Loaded> {
    let mut exe = vec![0u16; 1024];
    // SAFETY: room for the name.
    let n = unsafe { GetModuleFileNameW(std::ptr::null_mut(), exe.as_mut_ptr(), exe.len() as u32) } as usize;
    let exe = std::path::PathBuf::from(String::from_utf16_lossy(&exe[..n]));
    let path = exe.with_file_name(DLL);
    if !path.is_file() {
        tracing::error!(target: "victory_lua", path = %path.display(), "VICTORY_LUA is set but the Lua DLL is not beside the executable");
        return None;
    }
    let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated full path; dependencies only from its own
    // folder and the system's.
    let module: HMODULE = unsafe {
        LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)
    };
    if module.is_null() {
        tracing::error!(target: "victory_lua", path = %path.display(), "the Lua DLL did not load");
        return None;
    }
    let symbol = |name: &[u8]| {
        // SAFETY: NUL-terminated names of the DLL's exports.
        unsafe { GetProcAddress(module, name.as_ptr()) }
    };
    let (Some(abi), Some(start), Some(frame), Some(reload)) = (
        symbol(b"victory_lua_abi\0"),
        symbol(b"victory_lua_start\0"),
        symbol(b"victory_lua_frame\0"),
        symbol(b"victory_lua_reload\0"),
    ) else {
        tracing::error!(target: "victory_lua", "the Lua DLL lacks an export");
        return None;
    };
    // SAFETY: the exports have these signatures (`addons/victory-lua`), the
    // ABI version checked before any other is called.
    unsafe {
        let abi: Abi = std::mem::transmute(abi);
        if abi() != ABI_VERSION {
            tracing::error!(target: "victory_lua", dll = abi(), host = ABI_VERSION, "the Lua DLL is of another ABI");
            return None;
        }
        let start: Start = std::mem::transmute(start);
        let ctx = start(&HOST, dir.as_ptr(), dir.len());
        if ctx.is_null() {
            return None;
        }
        let ui = symbol(b"victory_lua_ui\0").map(|f| std::mem::transmute::<_, UiFn>(f));
        Some(Loaded {
            ctx,
            frame: std::mem::transmute::<_, Frame>(frame),
            reload: std::mem::transmute::<_, Reload>(reload),
            ui,
            overlay: symbol(b"victory_lua_overlay\0").map(|f| std::mem::transmute::<_, UiFn>(f)),
        })
    }
}

/// F11 was pressed since the last call, with one of our windows in front.
fn reload_pressed() -> bool {
    static DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: a plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F11)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

static PANEL_KEY: AtomicBool = AtomicBool::new(false);

/// `vk` went down since the last call, with one of our windows in front.
fn key_pressed(vk: u16, was: &AtomicBool) -> bool {
    // SAFETY: a plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
    if was.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

/// Upload buffers for the panel's picture, in the frame's format.
struct PanelBuffers {
    format: DXGI_FORMAT,
    w: u32,
    h: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    turn: usize,
}

// SAFETY: free-threaded resources; memory written only under `PANEL`'s lock.
unsafe impl Send for PanelBuffers {}

static PANEL: Mutex<Option<PanelBuffers>> = Mutex::new(None);
/// The trainer menu's own buffers, apart from the panel's.
static OVERLAY: Mutex<Option<PanelBuffers>> = Mutex::new(None);
const PANEL_UPLOADS: usize = 4;

/// Bytes a pixel takes in `format`, for the formats the frame comes in.
fn pixel_bytes(format: DXGI_FORMAT) -> Option<u32> {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R10G10B10A2_UNORM => Some(4),
        DXGI_FORMAT_R16G16B16A16_FLOAT => Some(8),
        _ => None,
    }
}

/// A 32-bit float as a half's bits (values 0..1 here).
fn half(v: f32) -> u16 {
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
    if v <= 0.0 || exp <= 0 {
        return 0;
    }
    ((exp as u16) << 10) | ((bits >> 13) & 0x3FF) as u16
}

/// One RGBA8 pixel in `format`.
fn convert(px: &[u8], format: DXGI_FORMAT, out: &mut [u8]) {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM => out[..4].copy_from_slice(&[px[0], px[1], px[2], 255]),
        DXGI_FORMAT_B8G8R8A8_UNORM => out[..4].copy_from_slice(&[px[2], px[1], px[0], 255]),
        DXGI_FORMAT_R10G10B10A2_UNORM => {
            let c = |v: u8| u32::from(v) * 1023 / 255;
            let packed = c(px[0]) | c(px[1]) << 10 | c(px[2]) << 20 | 3 << 30;
            out[..4].copy_from_slice(&packed.to_le_bytes());
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT => {
            // Linear light: the sRGB value squared and a bit, roughly.
            let l = |v: u8| half((f32::from(v) / 255.0).powf(2.2));
            for (i, h) in [l(px[0]), l(px[1]), l(px[2]), half(1.0)].into_iter().enumerate() {
                out[i * 2..i * 2 + 2].copy_from_slice(&h.to_le_bytes());
            }
        }
        _ => {}
    }
}

/// The Lua panel onto the frame, while it is shown: the DLL draws it, this
/// copies the picture onto the back buffer (in the copy-destination state,
/// as for the F1 menu).
pub(super) fn draw(host: &super::Host, list: &super::HostList, back: &ID3D12Resource, (width, height): (u32, u32), format: DXGI_FORMAT, hwnd: HWND) {
    if !crate::LUA_PANEL_OPEN.load(Ordering::Relaxed) {
        draw_overlay(host, list, back, (width, height), format);
        return;
    }
    let Some(bytes) = pixel_bytes(format) else { return };
    let runtime = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
    let Some(loaded) = runtime.as_ref() else { return };
    let Some(ui) = loaded.ui else { return };

    // The cursor in frame pixels.
    let (mut mx, mut my) = (-1.0f32, -1.0f32);
    // SAFETY: plain queries about our own window; room for the answers.
    unsafe {
        use windows::Win32::Foundation::{POINT, RECT};
        use windows::Win32::Graphics::Gdi::ScreenToClient;
        use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos};
        let mut p = POINT { x: 0, y: 0 };
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if GetCursorPos(&mut p).is_ok() && ScreenToClient(hwnd, &mut p).as_bool() && GetClientRect(hwnd, &mut r).is_ok() {
            let (cw, ch) = ((r.right - r.left).max(1) as f32, (r.bottom - r.top).max(1) as f32);
            mx = p.x as f32 * width as f32 / cw;
            my = p.y as f32 * height as f32 / ch;
        }
    }
    let down = |vk: u16| {
        // SAFETY: a plain query.
        unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
    };
    let buttons = u32::from(down(VK_LBUTTON)) | u32::from(down(VK_RBUTTON)) << 1 | u32::from(down(VK_MBUTTON)) << 2;
    let events: Vec<UiEvent> = std::mem::take(&mut *crate::LUA_UI_EVENTS.lock().unwrap_or_else(|e| e.into_inner()))
        .into_iter()
        .map(|(kind, code)| UiEvent { kind, code })
        .collect();
    let wheel = crate::LUA_UI_WHEEL.swap(0, Ordering::Relaxed) as f32 / 120.0;
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let dt = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        let dt = last.map_or(1.0 / 60.0, |l| (now - l).as_secs_f32());
        *last = Some(now);
        dt
    };
    let input = UiIn {
        width,
        height,
        mouse_x: mx,
        mouse_y: my,
        buttons,
        wheel,
        dt,
        nevents: events.len() as u32,
        events: events.as_ptr(),
    };
    let mut out = UiOut { pixels: std::ptr::null(), x: 0, y: 0, w: 0, h: 0, stride: 0 };
    // SAFETY: the context `start` returned, under the lock; both structs live for the call.
    if unsafe { ui(loaded.ctx, &input, &mut out) } != 0 {
        return;
    }
    drop(runtime);
    blit(host, list, back, &PANEL, (width, height), format, bytes, &out, true);
}

/// The scripts' trainer menu (`victory_lua_overlay`): no input is taken,
/// and an unchanged picture is copied again without converting it.
fn draw_overlay(host: &super::Host, list: &super::HostList, back: &ID3D12Resource, (width, height): (u32, u32), format: DXGI_FORMAT) {
    let Some(bytes) = pixel_bytes(format) else { return };
    let runtime = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
    let Some(overlay) = runtime.as_ref().and_then(|l| l.overlay.map(|f| (f, l.ctx))) else { return };
    let input = UiIn { width, height, mouse_x: -1.0, mouse_y: -1.0, buttons: 0, wheel: 0.0, dt: 0.0, nevents: 0, events: std::ptr::null() };
    let mut out = UiOut { pixels: std::ptr::null(), x: 0, y: 0, w: 0, h: 0, stride: 0 };
    // SAFETY: the context `start` returned, under the lock; both structs live for the call.
    let code = unsafe { (overlay.0)(overlay.1, &input, &mut out) };
    if code != 0 && code != 2 {
        return;
    }
    blit(host, list, back, &OVERLAY, (width, height), format, bytes, &out, code == 0);
    drop(runtime);
}

/// Copies the DLL's RGBA picture `out` onto the frame through `store`'s
/// upload buffers. With `fresh` false and buffers of the same size, the
/// last converted copy is used again.
#[allow(clippy::too_many_arguments)]
fn blit(
    host: &super::Host,
    list: &super::HostList,
    back: &ID3D12Resource,
    store: &Mutex<Option<PanelBuffers>>,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
    bytes: u32,
    out: &UiOut,
    fresh: bool,
) {
    if out.pixels.is_null() || out.w == 0 || out.h == 0 {
        return;
    }
    let (w, h) = (out.w.min(width.saturating_sub(out.x)), out.h.min(height.saturating_sub(out.y)));
    if w == 0 || h == 0 {
        return;
    }

    let mut panel = store.lock().unwrap_or_else(|e| e.into_inner());
    let same = panel.as_ref().is_some_and(|b| (b.format, b.w, b.h) == (format, out.w, out.h));
    let fresh = fresh || !same;
    if !same {
        // The GPU may still read the old ones: they are left, not freed.
        std::mem::forget(panel.take());
        let pitch = (out.w * bytes).next_multiple_of(256);
        let size = u64::from(pitch) * u64::from(out.h);
        let Some(uploads) = (0..PANEL_UPLOADS).map(|_| host.upload_buffer(size)).collect::<Option<Vec<_>>>() else { return };
        *panel = Some(PanelBuffers { format, w: out.w, h: out.h, pitch, uploads, turn: 0 });
    }
    let Some(b) = panel.as_mut() else { return };
    if fresh {
        b.turn = (b.turn + 1) % PANEL_UPLOADS;
    }
    let (upload, mapped) = (&b.uploads[b.turn].0, b.uploads[b.turn].1);
    // SAFETY: the DLL's picture is `stride * h` bytes; the mapped buffer `pitch * h`,
    // read by the GPU frames ago (four turns). An unchanged picture is only read again.
    if fresh { unsafe {
        let src = std::slice::from_raw_parts(out.pixels, out.stride as usize * out.h as usize);
        let dst = std::slice::from_raw_parts_mut(mapped, b.pitch as usize * b.h as usize);
        for y in 0..h as usize {
            let s = &src[y * out.stride as usize..];
            let d = &mut dst[y * b.pitch as usize..];
            for x in 0..w as usize {
                convert(&s[x * 4..x * 4 + 4], format, &mut d[x * bytes as usize..]);
            }
        }
    } }
    #[cfg(feature = "diagnostics")]
    let _ours = crate::replay::record::unrecorded();
    let list = &list.list;
    // SAFETY: an open list, live resources; the copy lies within both.
    unsafe {
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(upload),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: b.w, Height: b.h, Depth: 1, RowPitch: b.pitch },
                },
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(back),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let part = D3D12_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        list.CopyTextureRegion(&to, out.x, out.y, 0, &from, Some(&part));
    }
}

/// Whether `VICTORY_LUA` asks for scripts at all.
pub(super) fn on() -> bool {
    folder().is_some()
}

/// The frame-rate line's figures, as the meter computes them once a second.
pub(super) fn line(fps: f64, ms: f64, draws: f64) {
    if folder().is_none() {
        return;
    }
    LAST[0].store(fps.to_bits(), Ordering::Relaxed);
    LAST[1].store(ms.to_bits(), Ordering::Relaxed);
    LAST[2].store(draws as u64, Ordering::Relaxed);
}

/// A frame was presented: the scripts' `on_frame` runs.
pub(super) fn frame() {
    let Some(dir) = folder() else { return };
    static TRIED: AtomicBool = AtomicBool::new(false);
    let mut runtime = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
    if runtime.is_none() {
        if TRIED.swap(true, Ordering::Relaxed) {
            return;
        }
        *runtime = load(dir);
    }
    let Some(loaded) = runtime.as_ref() else { return };
    if loaded.ui.is_some() && key_pressed(VK_F2, &PANEL_KEY) {
        let open = !crate::LUA_PANEL_OPEN.load(Ordering::Relaxed);
        crate::LUA_PANEL_OPEN.store(open, Ordering::Relaxed);
        crate::LUA_UI_EVENTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        crate::LUA_UI_WHEEL.store(0, Ordering::Relaxed);
        tracing::info!(target: "victory_lua", open, "Lua panel");
    }
    if reload_pressed() {
        // SAFETY: the context `start` returned, under the lock.
        unsafe { (loaded.reload)(loaded.ctx) };
    }
    let stats = FrameStats {
        frame: FRAMES.fetch_add(1, Ordering::Relaxed) + 1,
        fps: f64::from_bits(LAST[0].load(Ordering::Relaxed)),
        ms: f64::from_bits(LAST[1].load(Ordering::Relaxed)),
        draws: LAST[2].load(Ordering::Relaxed),
    };
    // SAFETY: as above.
    unsafe { (loaded.frame)(loaded.ctx, &stats) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_addresses_are_refused() {
        let mut b = [0u8; 4];
        assert_eq!(read(0, b.as_mut_ptr(), 4), 1);
        assert_eq!(read(0x10, b.as_mut_ptr(), 4), 1);
        assert_eq!(read(u64::MAX - 1, b.as_mut_ptr(), 4), 1);
        assert_eq!(write(0, b.as_ptr(), 4), 1);
        let x: u32 = 0x1234_5678;
        assert_eq!(read(&x as *const u32 as u64, b.as_mut_ptr(), 4), 0);
        assert_eq!(u32::from_le_bytes(b), 0x1234_5678);
        // Code is readable, not writable.
        let code = bad_addresses_are_refused as usize as u64;
        assert_eq!(read(code, b.as_mut_ptr(), 4), 0);
        assert_eq!(write(code, b.as_ptr(), 4), 1);
        let mut y: u32 = 0;
        let v = 7u32.to_le_bytes();
        assert_eq!(write(&mut y as *mut u32 as u64, v.as_ptr(), 4), 0);
        assert_eq!(y, 7);
    }

    #[test]
    fn knobs_answer_by_name() {
        let mut v = -1i64;
        let get = |n: &str, v: &mut i64| knob_get(n.as_ptr(), n.len(), v);
        assert_eq!(get("panel", &mut v), 0);
        assert!(v == 0 || v == 1);
        // No title image in a test process; and it is never settable.
        assert_eq!(get("image_base", &mut v), 1);
        assert_eq!(knob_set("image_base".as_ptr(), 10, 5), 1);
        assert_eq!(get("nope", &mut v), 1);
        // No title image: a native call is refused, nothing is called.
        let mut ret = [0u64; RET_SLOTS];
        assert_eq!(call_native(0x1000, [1u64].as_ptr(), 1, ret.as_mut_ptr()), 10);
        let mut buf = [0u8; 256];
        let n = knob_list(buf.as_mut_ptr(), buf.len());
        assert_eq!(&buf[..n], b"panel\nimage_base\nimage_size\n");
    }
}
