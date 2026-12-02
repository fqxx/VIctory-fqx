//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees. Planned:
//! `present` (swap chain).

// A `drop` of a reference drops nothing: a lock meant to be let go there stays held.
#![deny(dropping_references)]

#[cfg(windows)]
mod ahead;
#[cfg(windows)]
mod alias_rt;
mod ambient;
#[cfg(windows)]
mod mirror;
#[cfg(all(windows, feature = "diagnostics"))]
mod capture;
#[cfg(windows)]
mod compose;
pub mod console;
#[cfg(all(windows, feature = "diagnostics"))]
mod copystat;
#[cfg(all(windows, feature = "diagnostics"))]
mod faultbook;
#[cfg(windows)]
mod cores;
pub mod descriptor;
pub mod device;
#[cfg(windows)]
mod draw;
#[cfg(windows)]
pub mod dxr;
pub mod dxgi;
#[cfg(windows)]
mod external;
pub mod fence;
pub mod frame;
#[cfg(all(windows, feature = "diagnostics"))]
mod book;
#[cfg(windows)]
mod gpudetile;
#[cfg(windows)]
mod heap_marks;
#[cfg(windows)]
mod host;
/// The F1 settings menu is shown (`host/menu.rs`): the title gets no keyboard meanwhile
/// (read by the input module).
pub static SETTINGS_MENU_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The Lua panel is shown (`host/lua.rs`, F2 with `VICTORY_LUA`): like the F1 menu,
/// it takes the keyboard and mouse meanwhile.
pub static LUA_PANEL_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether one of our overlays (the F1 menu or the Lua panel) has the input now: the
/// title gets no keys or mouse, and the cursor is free.
pub fn input_taken() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    SETTINGS_MENU_OPEN.load(Relaxed) || LUA_PANEL_OPEN.load(Relaxed)
}

/// Window messages the Lua panel took while shown: (kind, code), kind 0 a
/// character, 1 key down, 2 key up; and the wheel, in notches times 120.
pub(crate) static LUA_UI_EVENTS: std::sync::Mutex<Vec<(u32, u32)>> = std::sync::Mutex::new(Vec::new());
pub(crate) static LUA_UI_WHEEL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// A message for the title's window: true when the Lua panel took it (the
/// window procedure then returns 0 without passing it on).
pub fn ui_message(message: u32, wparam: usize, _lparam: isize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_KEYUP: u32 = 0x0101;
    const WM_CHAR: u32 = 0x0102;
    const WM_SYSKEYDOWN: u32 = 0x0104;
    const WM_SYSKEYUP: u32 = 0x0105;
    const WM_MOUSEWHEEL: u32 = 0x020A;
    if !LUA_PANEL_OPEN.load(Relaxed) {
        return false;
    }
    // A window whose loop does not translate keys gets no WM_CHAR: until one
    // is seen, characters are made from the key downs here.
    static SAW_CHAR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static MADE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let event = match message {
        WM_CHAR => {
            let c = wparam as u32 & 0xFFFF;
            if !SAW_CHAR.swap(true, Relaxed) && MADE.load(Relaxed) == c {
                // The first real one doubles the one just made.
                return true;
            }
            (0, c)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN if !SAW_CHAR.load(Relaxed) => {
            let mut q = LUA_UI_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
            q.push((1, wparam as u32));
            #[cfg(windows)]
            {
                use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, ToUnicode};
                let mut state = [0u8; 256];
                let mut text = [0u16; 4];
                // SAFETY: room for the state and the text.
                let n = unsafe {
                    GetKeyboardState(state.as_mut_ptr());
                    ToUnicode(wparam as u32, ((_lparam >> 16) & 0xFF) as u32, state.as_ptr(), text.as_mut_ptr(), 4, 0)
                };
                if n == 1 && text[0] >= 0x20 {
                    MADE.store(u32::from(text[0]), Relaxed);
                    q.push((0, u32::from(text[0])));
                }
            }
            return true;
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => (1, wparam as u32),
        WM_KEYUP | WM_SYSKEYUP => (2, wparam as u32),
        WM_MOUSEWHEEL => {
            LUA_UI_WHEEL.fetch_add(i32::from((wparam >> 16) as u16 as i16), Relaxed);
            return true;
        }
        _ => return false,
    };
    let mut q = LUA_UI_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() < 4096 {
        q.push(event);
    }
    true
}
/// Counts the times F1's KEY BINDINGS wrote the mouse and keyboard bindings file: the input
/// module reads the file again when it changes.
pub static MNK_BINDINGS_CHANGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
#[cfg(windows)]
mod indirect;
#[cfg(windows)]
mod hlsl;
mod mesh_rest;
#[cfg(windows)]
mod inplace;
#[cfg(windows)]
mod port;
#[cfg(windows)]
mod heap_twin;

/// The graphics heap of the build that runs (`victory-game`'s
/// `GraphicsHeap`), given before the title runs: with `VICTORY_HEAP_TWIN=1`
/// the heap the title asks for with allocation type `kind` and `total` bytes
/// becomes private memory, and its bytes after `prefix` get a twin in the
/// card's memory (`heap_twin`). Without this, the switch does nothing.
#[cfg(windows)]
pub fn heap_twin_layout(total: usize, prefix: usize, kind: u32) {
    heap_twin::set_layout(heap_twin::Layout { total, prefix, kind });
}

/// With `VICTORY_HEAP_TWIN=1` and the build's heap known: the allocation type
/// and size of the reservation `xmem` makes private memory (`None`: the
/// heap is reserved as always).
#[cfg(windows)]
pub fn heap_twin_wanted() -> Option<(u32, usize)> {
    heap_twin::wanted().map(|l| (l.kind, l.total))
}

/// The title's graphics heap is private memory the kernel watches at
/// `[at, at + len)` (`xmem`, [`heap_twin_wanted`]): its twin is made.
#[cfg(windows)]
pub fn title_heap_private(at: usize, len: usize) {
    heap_twin::heap_private(at, len);
}
mod heat;
#[cfg(windows)]
mod land;
pub mod list;
pub mod object;
pub mod pipeline;
#[cfg(windows)]
mod picked;
#[cfg(windows)]
mod pool;
#[cfg(all(windows, feature = "diagnostics"))]
mod popwatch;
#[cfg(windows)]
mod primitive;
pub mod query;
pub mod queue;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod replay;
#[cfg(windows)]
mod residency;
pub mod resource;
pub mod save_share;
pub mod root;
#[cfg(windows)]
mod safecopy;
#[cfg(windows)]
mod sampler;
#[cfg(windows)]
mod sampled;
#[cfg(windows)]
pub mod shader_cache;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
mod shadow;
#[cfg(windows)]
mod tiles;
pub mod signature;
#[cfg(windows)]
pub mod streamline;
mod switch;
#[cfg(all(windows, feature = "diagnostics"))]
mod ab;
#[cfg(windows)]
mod tdr;
#[cfg(windows)]
mod texture;
pub mod timeline;
#[cfg(windows)]
pub mod titlewrite;
#[cfg(windows)]
mod upload;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
mod texback;

#[cfg(windows)]
pub use host::on_failure;
pub use host::log_defrag_counters;
/// Reserves the address space for memory shaders read by address; call it
/// first thing, before the process's other allocations can fill [4 GiB, 2^37).
#[cfg(windows)]
pub use upload::reserve_space as reserve_upload_space;

/// Whether `switch` is on now, if it is one of those `VICTORY_AB` turns on and
/// off while the title runs (`ab`).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn switched(switch: &str) -> Option<bool> {
    ab::pick(switch)
}

/// What the frame is at (`copystat::phase`), for the sampling profiler.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn frame_phase() -> u32 {
    copystat::phase()
}

/// For a run of the title, not for the tools: the process on the cores with the larger
/// last-level cache, where a processor has them on one half (`VICTORY_CACHE_CORES`).
#[cfg(windows)]
pub fn place_process() {
    cores::place_process();
}

/// For a thread of another crate below the frame's in priority (DirectStorage's): on the
/// half the process was not placed on ([`place_process`]); nothing where it was not.
#[cfg(windows)]
pub fn keep_off_the_frames_cores(what: &str) {
    cores::keep_off_the_frames_cores(what);
}

/// The logical processors [`keep_off_the_frames_cores`] leaves a thread on.
pub fn off_the_frames_cores() -> usize {
    #[cfg(windows)]
    {
        cores::off_the_frames_cores()
    }
    #[cfg(not(windows))]
    {
        std::thread::available_parallelism().map_or(4, |n| n.get())
    }
}

/// Frames the title has begun (its frame waits that ended), for logs.
pub fn frames_begun() -> u64 {
    frame::current()
}
#[cfg(windows)]
pub use inplace::{title_memory_freeing, title_memory_section, title_memory_section_gone, title_memory_view};
#[cfg(windows)]
pub use shadow::{
    title_memory_gpu_readonly, title_memory_gpu_writable, title_memory_write_combined,
};
#[cfg(windows)]
pub use watch::{
    SoftViews, kernel_writing, soft_view_guards, title_memory_allocated, title_memory_freed, title_memory_made_real,
    title_memory_reading, title_memory_remapped, title_memory_remapping, title_memory_splitting, title_memory_unmapping,
    title_memory_written, use_lazy_views, use_soft_views, writing as kernel_will_write,
};
