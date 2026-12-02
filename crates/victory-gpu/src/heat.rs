//! Heat map of title memory (`VICTORY_HEAT=1`, off by default): per
//! 64 KiB block of the whole address space, the bytes the card was asked
//! to read (refreshes of host copies: what draws and dispatches bind), the
//! bytes our CPU copied up for it, the bytes shaders were declared to
//! write, and the bytes compared for copying back what they wrote. It is
//! to choose, block by block, what stays a copy in the card's memory (read
//! often, written seldom) and what could be used in place (written every
//! frame, read little): a hybrid of renderer port #1.
//!
//! Counts only; nothing is changed. The totals since the start go to
//! `VICTORY_HEAT_FILE` (default `heat.csv` in the working directory) at
//! every log line, one row per block ever touched.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const BLOCK_SHIFT: u32 = 16;
const SHARDS: usize = 64;
/// Read asked, copied up, written declared, compared for the copy back.
const KINDS: usize = 4;
const READ: usize = 0;
const COPIED: usize = 1;
const WRITTEN: usize = 2;
const BACK: usize = 3;

type Table = [Mutex<HashMap<u64, [u64; KINDS]>>; SHARDS];

fn table() -> Option<&'static Table> {
    static T: OnceLock<Option<Table>> = OnceLock::new();
    T.get_or_init(|| {
        let on = std::env::var("VICTORY_HEAT").is_ok_and(|v| v.trim() == "1");
        on.then(|| std::array::from_fn(|_| Mutex::new(HashMap::new())))
    })
    .as_ref()
}

/// Adds the bytes of `[at, at + len)` to `kind` of each block they cover.
fn add(t: &Table, kind: usize, at: u64, len: u64) {
    let end = at.saturating_add(len);
    let mut p = at;
    while p < end {
        let block = p >> BLOCK_SHIFT;
        let next = ((block + 1) << BLOCK_SHIFT).min(end);
        let mut shard = t[(block as usize) % SHARDS].lock().unwrap_or_else(|e| e.into_inner());
        shard.entry(block).or_default()[kind] += next - p;
        p = next;
    }
}

fn note(kind: usize, at: usize, len: usize) {
    if let Some(t) = table() {
        add(t, kind, at as u64, len as u64);
    }
}

/// The card is to read `[at, at + len)` of title memory (a refresh).
pub(crate) fn read(at: usize, len: usize) {
    note(READ, at, len);
}

/// Our CPU copied `len` bytes of title memory at `src` up to a host copy.
pub(crate) fn copied(src: usize, len: usize) {
    note(COPIED, src, len);
}

/// Shaders write `[at, at + len)`: copied back once the list has run.
pub(crate) fn written(at: usize, len: usize) {
    note(WRITTEN, at, len);
}

/// `[at, at + len)` of a host copy differs from its snapshot and is compared with title memory to copy back.
pub(crate) fn back(at: usize, len: usize) {
    note(BACK, at, len);
}

/// At each log line: the totals since the start, and how many frames they cover, to the file.
pub(crate) fn log(frames: f64) {
    let Some(t) = table() else {
        return;
    };
    static FRAMES: AtomicU64 = AtomicU64::new(0);
    let add_frames = frames.max(0.0) as u64;
    let total = FRAMES.fetch_add(add_frames, Ordering::Relaxed) + add_frames;
    let mut rows: Vec<(u64, [u64; KINDS])> = Vec::new();
    for shard in t {
        let shard = shard.lock().unwrap_or_else(|e| e.into_inner());
        rows.extend(shard.iter().map(|(b, c)| (*b, *c)));
    }
    rows.sort_unstable_by_key(|r| r.0);
    let mut sums = [0u64; KINDS];
    let mut out = String::with_capacity(64 * rows.len() + 64);
    out.push_str(&format!("# frames {total}\nblock,address,read,copied,written,back\n"));
    for (block, c) in &rows {
        for k in 0..KINDS {
            sums[k] += c[k];
        }
        out.push_str(&format!("{block},{:#x},{},{},{},{}\n", block << BLOCK_SHIFT, c[READ], c[COPIED], c[WRITTEN], c[BACK]));
    }
    let path = std::env::var("VICTORY_HEAT_FILE").unwrap_or_else(|_| "heat.csv".to_owned());
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    let per = |b: u64| b as f64 / total.max(1) as f64 / (1 << 20) as f64;
    tracing::info!(
        frames = total,
        blocks = rows.len(),
        "heat (VICTORY_HEAT=1): title memory per frame since the start: {:.1} MB asked read by the card, {:.1} MB copied up, {:.1} MB declared written by shaders, {:.1} MB compared to copy back",
        per(sums[READ]),
        per(sums[COPIED]),
        per(sums[WRITTEN]),
        per(sums[BACK]),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> Table {
        std::array::from_fn(|_| Mutex::new(HashMap::new()))
    }

    fn get(t: &Table, block: u64, kind: usize) -> u64 {
        t[(block as usize) % SHARDS].lock().unwrap().get(&block).map_or(0, |c| c[kind])
    }

    #[test]
    fn spans_split_on_block_edges() {
        let t = fresh();
        // 0x1_fff0 .. 0x3_0010: 0x10 in block 1, all of block 2, 0x10 in block 3.
        add(&t, COPIED, 0x1_fff0, 0x1_0020);
        assert_eq!(get(&t, 1, COPIED), 0x10);
        assert_eq!(get(&t, 2, COPIED), 0x1_0000);
        assert_eq!(get(&t, 3, COPIED), 0x10);
        assert_eq!(get(&t, 2, READ), 0);
    }

    #[test]
    fn above_four_gib_is_counted() {
        let t = fresh();
        let at = 0x7_ff00_0000u64;
        add(&t, BACK, at - 0x10, 0x20);
        assert_eq!(get(&t, (at >> BLOCK_SHIFT) - 1, BACK), 0x10);
        assert_eq!(get(&t, at >> BLOCK_SHIFT, BACK), 0x10);
        add(&t, READ, 0x5000, 0);
        assert_eq!(get(&t, 0, READ), 0);
    }
}
