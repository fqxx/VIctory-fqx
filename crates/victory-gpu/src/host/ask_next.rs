//! `VICTORY_ASK_NEXT=1` (off by default; with `VICTORY_ASK_ONCE`, on by
//! default): the next submission's one asking of the write watch is begun on
//! the thread kept for it (`crate::watch::ask_first`) as soon as this
//! submission's lists' steps are done, beside the rest of its preparing (the
//! snapshots, the copies in the card's memory, the sending).
//!
//! Why: with the line of submissions (`VICTORY_ASYNC_SUBMIT`) the submitting
//! thread is the frame's (29.5 of 30-33 ms a frame working, 14.5 submissions
//! waiting in the line on average; release run of 2026-12-02 04:37). Its
//! asking is the kernel resetting the pages found written: 3.0-3.2 ms a
//! frame, about one kernel call of 30-70 microseconds per submission, so it
//! cannot be cut within a submission; `VICTORY_ASK_FIRST` hides at most the
//! planning of steps done on the card (1.7 ms) behind it. The rest of a
//! submission after its steps is 7-8 ms a frame.
//!
//! What is asked: the refreshes of the oldest entry of the line, if it is a
//! submission whose lists are known. Its asking is taken by the next
//! submission only if that is the same entry, everything taken along with
//! it was in the line when the asking began (the title wrote what they read
//! before it submitted them), and no flights were settled or waited for
//! since (what they landed is title memory written: as `VICTORY_ASK_FIRST`,
//! the asking is then made again, whole). Else it is waited for (one asking
//! at a time) and the submission asks as before. What the asking taken does
//! not hold (the list of steps done on the card, made later) is asked where
//! the submission asks (`crate::watch::ask_more`).
//!
//! What changes: memory the title's other threads write between this asking
//! and the submission is seen by the next asking, as with
//! `VICTORY_ASK_FIRST`, over a longer time (the rest of the submission before).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::Batch;

/// Whether the switch is on.
pub(super) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::watch::once() && crate::switch::on("VICTORY_ASK_NEXT");
        if on {
            tracing::info!(
                "the next submission's asking of the write watch is begun as this one's steps are done (VICTORY_ASK_NEXT)"
            );
        }
        on
    })
}

/// An asking begun for an entry of the line.
struct Pending {
    asked: crate::watch::AskedFirst,
    /// The entry's number, and the newest number in the line then.
    number: u64,
    newest: u64,
    /// [`SETTLES`] when it began.
    settles: u64,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

/// Settles of flights and waits for them begun or ended, and those going on.
static SETTLES: AtomicU64 = AtomicU64::new(0);
static SETTLING: AtomicU64 = AtomicU64::new(0);

/// Since the last frame line: askings begun, taken, dropped (another entry
/// ran, or one taken along came later), dropped after a settle, none begun
/// (no submission at the line's head, or its lock was held), nanoseconds
/// waited for one taken, nanoseconds waited for one dropped.
static STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const BEGUN: usize = 0;
const TAKEN: usize = 1;
const OTHER: usize = 2;
const SETTLED: usize = 3;
const NONE: usize = 4;
const DROP_WAIT: usize = 6;

/// A settle of flights or a wait for them, for as long as it lives.
pub(super) struct Settling;

impl Settling {
    pub(super) fn new() -> Settling {
        if on() {
            SETTLING.fetch_add(1, Relaxed);
            SETTLES.fetch_add(1, Relaxed);
        }
        Settling
    }
}

impl Drop for Settling {
    fn drop(&mut self) {
        if on() {
            SETTLES.fetch_add(1, Relaxed);
            SETTLING.fetch_sub(1, Relaxed);
        }
    }
}

/// The ranges [`crate::watch::ask_once`] is given for `runs` (as the
/// submission makes them).
fn ranges_of(runs: &[&super::HostList]) -> Vec<(usize, usize)> {
    let mut batch = Batch::default();
    batch.copy_spans(runs);
    batch.spans.iter().filter(|s| s.0.asked_ahead()).map(|s| (s.1, s.2)).collect()
}

/// Begins the asking of the line's oldest entry, if it is a submission.
/// Called by the submitting thread, holding the submission lock, after its
/// submission's asking ended.
pub(super) fn begin() {
    if SETTLING.load(Relaxed) != 0 {
        STATS[NONE].fetch_add(1, Relaxed);
        return;
    }
    let settles = SETTLES.load(Relaxed);
    let Some((ranges, number, newest)) =
        crate::queue::behind::peek_next(|runs, number, newest| (ranges_of(runs), number, newest))
    else {
        STATS[NONE].fetch_add(1, Relaxed);
        return;
    };
    if ranges.is_empty() {
        STATS[NONE].fetch_add(1, Relaxed);
        return;
    }
    let asked = crate::watch::ask_first(ranges);
    STATS[BEGUN].fetch_add(1, Relaxed);
    let old = PENDING.lock().unwrap_or_else(|e| e.into_inner()).replace(Pending { asked, number, newest, settles });
    // (Not left by a submission: one at a time.)
    if let Some(old) = old {
        STATS[OTHER].fetch_add(1, Relaxed);
        old.asked.wait();
    }
}

/// At a submission's start, holding the submission lock: the asking begun
/// for it, if it stands for it (`fits`: the submission is sent ahead and
/// asks as the switch has it). One that does not is waited for and dropped.
pub(super) fn take(fits: bool) -> Option<crate::watch::AskedFirst> {
    if !on() {
        return None;
    }
    let pending = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take()?;
    let same = fits && crate::queue::behind::running().is_some_and(|(n, newest)| n == pending.number && newest <= pending.newest);
    let quiet = SETTLES.load(Relaxed) == pending.settles && SETTLING.load(Relaxed) == 0;
    if same && quiet {
        STATS[TAKEN].fetch_add(1, Relaxed);
        return Some(pending.asked);
    }
    STATS[if same { SETTLED } else { OTHER }].fetch_add(1, Relaxed);
    let waiting = std::time::Instant::now();
    pending.asked.wait();
    STATS[DROP_WAIT].fetch_add(waiting.elapsed().as_nanos() as u64, Relaxed);
    None
}

/// For the frame line.
pub(super) fn line(frames: f64) {
    let n: [f64; 7] = std::array::from_fn(|i| STATS[i].swap(0, Relaxed) as f64 / frames);
    if n[BEGUN] + n[NONE] <= 0.0 {
        return;
    }
    tracing::info!(
        "the next submission's asking begun beside this one's rest, per frame (VICTORY_ASK_NEXT=1): {:.1} begun, {:.1} taken, \
         {:.1} dropped for another entry, {:.1} dropped after a settle, {:.1} times none begun; {:.2} ms waited for those \
         dropped (the waits for those taken are on the line of askings begun beside the first steps)",
        n[BEGUN],
        n[TAKEN],
        n[OTHER],
        n[SETTLED],
        n[NONE],
        n[DROP_WAIT] / 1e6,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settling_counts_while_it_lives() {
        // (Without the switch nothing is counted.)
        let before = (SETTLES.load(Relaxed), SETTLING.load(Relaxed));
        let s = Settling::new();
        if on() {
            assert_eq!(SETTLING.load(Relaxed), before.1 + 1);
        }
        drop(s);
        assert_eq!(SETTLING.load(Relaxed), before.1);
        assert!(SETTLES.load(Relaxed) >= before.0);
    }

    #[test]
    fn nothing_taken_without_a_pending_asking() {
        assert!(take(true).is_none());
        assert!(take(false).is_none());
    }
}
