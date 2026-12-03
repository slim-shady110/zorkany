//! The heap buffer pass's refreshes put in the order lists are submitted,
//! not the order they were translated (`DARNER_THIN_HEAP_ORDER`, on unless `0`, with thin
//! lists, `crate::list::thin`).
//!
//! The pass over the heap's buffer views (`crate::draw::State::heap_buffers`)
//! runs once a frame, in the first list translated that frame with a shader
//! that picks buffers by index. It records refreshes of the host copies the
//! heap's buffer views show as steps of that list; their bytes are taken from
//! title memory when that list is submitted (`HostList::run_deferred`, the
//! submission's batch). Lists translated after it in the same frame skip the
//! pass and record none of their own. With thin lists such a list can be
//! submitted before the pass's list: it runs on host copies the pass has not
//! brought up to date (last frame's bytes, or none for a copy first made by
//! the pass), e.g. a material palette read by index, all characters black.
//!
//! So the refreshes a pass finds are also queued here, and each submission
//! first claims what is queued, as steps in front of its first list's
//! ([`take_into`]). The same guard as the texture pass's uploads
//! (`crate::texture::hoist`): a pass opens it before it marks the frame's
//! pass done and holds it until its refreshes are queued (on the thread that
//! does the pass aside, `crate::host::aside`); a list can only skip the pass
//! after that mark, and is translated whole before it is submitted, so its
//! submission waits for the pass (at most `DARNER_THIN_UPLOAD_WAIT_US`) and
//! claims its refreshes ahead of it. The pass's own list keeps its steps:
//! claimed by an earlier submission, they run twice (only pages written
//! since are copied again where memory is write-watched).

use super::*;
use crate::texture::hoist::{Hoist, Open};
use std::sync::atomic::AtomicU64;

/// The refreshes one pass found.
pub(crate) struct Pass {
    refreshes: Vec<aside::Refresh>,
}

static QUEUED: Hoist<Pass> = Hoist::new();

/// Whether `DARNER_THIN_HEAP_ORDER` is on (unless `0`; thin lists or not).
fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_THIN_HEAP_ORDER").is_none_or(|v| v != "0"))
}

/// Whether the heap buffer pass's refreshes are claimed by the next
/// submission: asked, and lists are thin.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = wanted() && crate::list::thin::on();
        if on {
            tracing::info!(
                limit_us = crate::texture::hoist::wait_limit().as_micros() as u64,
                "thin lists: the heap buffer pass's refreshes are claimed by the next submission, ahead of its lists \
                 (DARNER_THIN_HEAP_ORDER)"
            );
        }
        on
    })
}

/// Taken before the pass marks the frame's pass done; held until its
/// refreshes are queued ([`push`]), on whatever thread does the pass.
pub(crate) fn open() -> Open<'static, Pass> {
    QUEUED.open_detached()
}

/// Counts since the last five-second line: passes queued, their ranges,
/// passes claimed, ranges claimed, bytes of them, takes that waited, wait
/// µs, longest wait µs, timeouts.
static STATS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

/// What a pass found, queued for the next submission; `open` ends after.
pub(crate) fn push(open: Open<'static, Pass>, refreshes: &[aside::Refresh]) {
    if !refreshes.is_empty() {
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(refreshes.len() as u64, Ordering::Relaxed);
        QUEUED.push(Pass { refreshes: refreshes.to_vec() });
    }
    drop(open);
}

/// The steps of what `passes` found, in the order found, and their bytes.
fn steps(passes: &[Pass]) -> (Vec<Step>, u64) {
    let mut bytes = 0;
    let steps = passes
        .iter()
        .flat_map(|p| &p.refreshes)
        .filter(|(_, from, to)| to > from)
        .map(|(shadow, from, to)| {
            bytes += to - from;
            Step::Refresh(shadow.clone(), *from as usize, (to - from) as usize)
        })
        .collect();
    (steps, bytes)
}

/// At a submission, under its lock, before anything looks at its steps:
/// what passes queued goes in front of `first`'s steps. Only when one of its
/// lists `skipped` the frame's pass does it wait for the passes still open;
/// else it takes what is queued, and the open passes stay for the next
/// take. Every submission waited: pmfwiw's RTX 4070 Ti, .03 against the
/// release, 63 ms a second, 3.2 ms a frame under the submission lock, the
/// title 4.8 ms a frame longer at presents, five times as many frames over
/// 50 ms ("feels heavy" at the same frame rate).
pub(crate) fn take_into(first: &HostList, skipped: bool) {
    let taken = if skipped { QUEUED.take(crate::texture::hoist::wait_limit()) } else { QUEUED.take_queued() };
    let us = taken.waited.as_micros() as u64;
    if us > 0 {
        STATS[5].fetch_add(1, Ordering::Relaxed);
        STATS[6].fetch_add(us, Ordering::Relaxed);
        STATS[7].fetch_max(us, Ordering::Relaxed);
    }
    STATS[8].fetch_add(u64::from(taken.timed_out), Ordering::Relaxed);
    if taken.items.is_empty() {
        return;
    }
    let (steps, bytes) = steps(&taken.items);
    STATS[2].fetch_add(taken.items.len() as u64, Ordering::Relaxed);
    STATS[3].fetch_add(steps.len() as u64, Ordering::Relaxed);
    STATS[4].fetch_add(bytes, Ordering::Relaxed);
    first.deferred().copies.splice(0..0, steps);
}

/// The five-second line (when on).
pub(crate) fn line() {
    if !on() {
        return;
    }
    let [passes, ranges, claimed, moved, bytes, waits, wait_us, longest, timeouts] =
        STATS.each_ref().map(|s| s.swap(0, Ordering::Relaxed));
    tracing::info!(
        "thin heap order: {passes} heap buffer passes queued ({ranges} ranges), {claimed} claimed ahead by a submission: \
         {moved} ranges, {:.1} MB; waited for passes {waits} times, {wait_us} us in all, longest {longest} us, {timeouts} \
         timeouts",
        bytes as f64 / 1e6
    );
}

