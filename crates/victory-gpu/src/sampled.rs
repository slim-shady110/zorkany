//! `VICTORY_SAMPLED_MARKS=1` (off by default): which view heap slots
//! shaders read textures through. Translated shaders set a slot's bit in a
//! device-local VRAM buffer (`victory_shader::emit::SLOT_SAMPLED`) when they
//! read or sample a texture picked from the heap (once per wave for uniform
//! indices via `WaveIsFirstLane`). Every [`SWEEP_EVERY`] frames, `present`
//! copies the bitmask to a cached `READBACK` buffer and clears the VRAM buffer
//! from a zero `UPLOAD` buffer on the GPU, avoiding PCIe/BAR contention on
//! GPUs without full-VRAM Resizable BAR. Slot eviction cannot tell otherwise
//! whether a texture picked by index is used (`crate::resource::slot_evict`).
//! The marks alone only count how many such textures it could let go; with
//! `VICTORY_SAMPLED_EVICT=1` it lets them go ([`evict_on`]).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use victory_shader::emit::SAMPLED_MARKS;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RANGE, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_STATE_COMMON,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_RESOURCE_STATES, D3D12_RESOURCE_TRANSITION_BARRIER,
    ID3D12GraphicsCommandList, ID3D12Resource,
};

struct Marks {
    /// Device-local (`D3D12_HEAP_TYPE_DEFAULT`) UAV bitmask written by shaders.
    buffer: ID3D12Resource,
    /// Cached system-RAM `READBACK` buffer populated every [`SWEEP_EVERY`] frames.
    readback: ID3D12Resource,
    /// Permanent CPU mapping of `readback` ([`SAMPLED_MARKS`] dwords).
    readback_ptr: *const u32,
    /// Zero-filled `UPLOAD` buffer used to clear `buffer` on the GPU.
    zero: ID3D12Resource,
    gpu: u64,
    history: ReadbackHistory,
    /// Fence value of the in-flight GPU->readback copy (`0` when idle).
    pending_fence: AtomicU64,
    /// Frame number when the in-flight readback was recorded.
    pending_frame: AtomicU64,
    /// Last frame on which a readback copy was scheduled.
    last_copy_frame: AtomicU64,
}

// SAFETY: the buffers and mapping live as long as the process; `readback_ptr`
// is only read after `pending_fence` completes on the GPU.
unsafe impl Send for Marks {}
// SAFETY: as above.
unsafe impl Sync for Marks {}

static MARKS: std::sync::OnceLock<Option<Marks>> = std::sync::OnceLock::new();

/// Readback cadence in frames when no texture slots are held back
/// (~0.5–1.5 s, well inside slot eviction's idle window of ~300 frames).
const SWEEP_EVERY: u64 = 30;

/// Faster readback cadence when texture slots are held back for VRAM room so
/// newly visible missing textures wake and upload within a few frames instead
/// of staying black for up to [`SWEEP_EVERY`] frames.
const HELD_SWEEP_EVERY: u64 = 4;

/// Fastest readback cadence while `VICTORY_SAMPLED_EVICT=1` has bindless slots
/// put back to neutral stand-ins (`EVICTED_ANY`): at ~6 fps on a 4 GB card,
/// [`SWEEP_EVERY`] (30 frames) kept newly-visible evicted textures flashing
/// neutral for ~5 full seconds before waking them (Runs 35–37). Reading back
/// the ~128–256 KiB bitmask every 2 frames wakes hit slots within ~0.25–0.3 s
/// and keeps `ReadbackHistory` timestamps fresh.
const EVICTED_SWEEP_EVERY: u64 = 2;

const fn sweep_cadence(any_held: bool, any_evicted: bool, evict_active: bool) -> u64 {
    if any_evicted {
        EVICTED_SWEEP_EVERY
    } else if any_held || evict_active {
        HELD_SWEEP_EVERY
    } else {
        SWEEP_EVERY
    }
}

/// Last time the 5-second telemetry summary was logged (ms).
static LAST_LOG_MS: AtomicU64 = AtomicU64::new(0);

/// Of slot eviction's last pass: textures it may not take as a slot
/// shaders pick by index shows them, of them those no shader marked within
/// the idle time, and their bytes.
pub(crate) static COLD: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn marks() -> Option<&'static Marks> {
    MARKS
        .get_or_init(|| {
            if !victory_shader::emit::sampled_marks_on() {
                return None;
            }
            let host = crate::host::host()?;
            let bytes = u64::from(SAMPLED_MARKS) * 4;
            let buffer = host.uav_buffer(bytes)?;
            let readback = host.read_back_buffer(bytes)?;
            let (zero, zero_ptr) = host.upload_buffer(bytes)?;
            crate::host::name(&buffer, || "texture slots shaders sampled (VRAM)".into());
            crate::host::name(&readback, || "texture slots shaders sampled (readback)".into());
            crate::host::name(&zero, || "texture slots shaders sampled (zero clear)".into());
            let mut readback_raw: *mut std::ffi::c_void = std::ptr::null_mut();
            let range = D3D12_RANGE { Begin: 0, End: bytes as usize };
            // SAFETY: fresh readback buffer of `bytes`, upload buffer of `bytes`.
            let gpu = unsafe {
                std::ptr::write_bytes(zero_ptr, 0, bytes as usize);
                if let Err(e) = readback.Map(0, Some(&range), Some(&mut readback_raw)) {
                    tracing::warn!(error = %e, "could not map sampled marks readback buffer");
                    return None;
                }
                buffer.GetGPUVirtualAddress()
            };
            tracing::info!(
                sweep_every = SWEEP_EVERY,
                "texture slots shaders sample are marked in VRAM DEFAULT heap (VICTORY_SAMPLED_MARKS=1)"
            );
            Some(Marks {
                buffer,
                readback,
                readback_ptr: readback_raw.cast(),
                zero,
                gpu,
                history: ReadbackHistory::new(SAMPLED_MARKS as usize * 32),
                pending_fence: AtomicU64::new(0),
                pending_frame: AtomicU64::new(0),
                last_copy_frame: AtomicU64::new(0),
            })
        })
        .as_ref()
}

/// The marks' GPU address, for a draw whose shaders mark (`u<SLOT_SAMPLED>`).
pub(crate) fn gpu() -> Option<u64> {
    Some(marks()?.gpu)
}

/// Alignment granularity for [`used_words_for`].
const PARTS: usize = 8;

/// The dwords [`consume_readback`] scans: those of the slots a view heap has.
fn used_words() -> usize {
    used_words_for(victory_shader::emit::view_heap_limit())
}

/// [`used_words`] for a heap whose null slot is `null` (0: no limit).
fn used_words_for(null: u32) -> usize {
    let slots = match null {
        0 => SAMPLED_MARKS as usize * 32,
        null => null as usize + 1,
    };
    slots.div_ceil(32).next_multiple_of(4 * PARTS).min(SAMPLED_MARKS as usize)
}

/// Pure policy for [`evict_on`]: explicit `VICTORY_SAMPLED_EVICT` (`"1"` /
/// `"0"`) always wins; unset defaults on for 4 GB cards ([`crate::resource::small_card`])
/// when sampled marks are enabled, and off on larger cards.
fn evict_on_for(marks_on: bool, explicit: Option<&str>, small_card: bool) -> bool {
    if !marks_on {
        return false;
    }
    match explicit.map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        Some(_) => false,
        None => small_card,
    }
}

/// With `VICTORY_SAMPLED_EVICT=1` (and the marks), or by default on 4 GB
/// cards when the switch is unset: slot eviction lets go of textures picked by
/// index that no shader marked within its idle time
/// (`crate::descriptor::evictable_slots`), and a slot of theirs a shader
/// reads again is queued as a title write (see [`evicted`]).
pub(crate) fn evict_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let explicit = std::env::var("VICTORY_SAMPLED_EVICT").ok();
        let small = if explicit.is_none() { crate::resource::small_card_now() } else { false };
        evict_on_for(victory_shader::emit::sampled_marks_on(), explicit.as_deref(), small)
    })
}

/// Slots picked by index that slot eviction put back to null, by index,
/// with the heaps (addresses) they are of.
static EVICTED: std::sync::Mutex<std::collections::BTreeMap<u32, Vec<usize>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
static EVICTED_ANY: AtomicBool = AtomicBool::new(false);

/// Slots woken during [`consume_readback`], drained by [`wake_pending`] after
/// `Host::present_planes` releases `self.presenter`'s lock.
static PENDING_AGAIN: std::sync::Mutex<Vec<(usize, u32)>> = std::sync::Mutex::new(Vec::new());
static PENDING_AGAIN_ANY: AtomicBool = AtomicBool::new(false);

/// Slots of [`EVICTED`] noted, and queued again when a shader read them.
pub(crate) static AGAIN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Slot `index` of heap `heap`, picked by index, was put back to null by
/// slot eviction: the next mark of it queues it again.
pub(crate) fn evicted(heap: usize, index: u32) {
    let mut e = EVICTED.lock().unwrap_or_else(|e| e.into_inner());
    let heaps = e.entry(index).or_default();
    if !heaps.contains(&heap) {
        heaps.push(heap);
        EVICTED_ANY.store(true, Relaxed);
        AGAIN[0].fetch_add(1, Relaxed);
    }
}

/// Re-queues slots woken by the last readback, called after `Host::presenter`
/// lock is released so `crate::descriptor::sampled_again` never nests under it.
pub(crate) fn wake_pending() {
    if !PENDING_AGAIN_ANY.swap(false, Relaxed) {
        return;
    }
    let pending = std::mem::take(&mut *PENDING_AGAIN.lock().unwrap_or_else(|e| e.into_inner()));
    for (heap, index) in pending {
        crate::descriptor::sampled_again(heap, index);
        AGAIN[1].fetch_add(1, Relaxed);
    }
}

fn barrier(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// Called inside `Host::present_planes` while the present command list is open.
/// Consumes any completed readback and, every [`SWEEP_EVERY`] frames, records a
/// GPU copy of the VRAM bitmask into `readback` followed by a GPU clear.
/// Returns `true` if a copy was recorded (caller must invoke [`sent`] after
/// executing the command list).
pub(crate) fn on_present(host: &crate::host::Host, list: &ID3D12GraphicsCommandList, frame: u64) -> bool {
    let Some(m) = MARKS.get().and_then(|o| o.as_ref()) else {
        return false;
    };
    let pending = m.pending_fence.load(Acquire);
    if pending != 0 {
        if !host.fence_reached(pending) {
            return false;
        }
        let copy_frame = m.pending_frame.load(Relaxed);
        consume_readback(m, copy_frame);
        m.pending_fence.store(0, Release);
    }
    let cadence = sweep_cadence(
        crate::descriptor::host::any_held_textures(),
        EVICTED_ANY.load(Relaxed),
        evict_on(),
    );
    let last = m.last_copy_frame.load(Relaxed);
    if frame < last.saturating_add(cadence) {
        return false;
    }
    m.last_copy_frame.store(frame, Relaxed);
    // SAFETY: `list` is open on the direct queue; `buffer` starts in COMMON
    // (implicitly promotes to COPY_SOURCE on CopyResource) and returns to
    // COMMON so the next frame's shaders promote it to UNORDERED_ACCESS.
    unsafe {
        list.CopyResource(&m.readback, &m.buffer);
        let to_dest = barrier(&m.buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
        list.ResourceBarrier(&[to_dest]);
        list.CopyResource(&m.buffer, &m.zero);
        let to_common = barrier(&m.buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON);
        list.ResourceBarrier(&[to_common]);
    }
    true
}

/// Called right after `present_planes` submits the command list in which
/// [`on_present`] returned `true`. If `fence == 0`, the list ran synchronously
/// and the readback is consumed immediately.
pub(crate) fn sent(fence: u64, frame: u64) {
    let Some(m) = MARKS.get().and_then(|o| o.as_ref()) else {
        return;
    };
    if fence == 0 {
        consume_readback(m, frame);
    } else {
        m.pending_frame.store(frame, Relaxed);
        m.pending_fence.store(fence, Release);
    }
}

/// Tracks active 3D world vs. low-draw full-screen map/pause-menu periods so
/// opening the map or pause menu for 10-60+ s never evicts the live 3D world
/// behind it or advances world-texture idle frame clocks (Run 57: `marked`
/// dropped from 9,570-10,039 in-world to 472 in the map/pause menu at 30.8 fps).
const MENU_PEAK_MIN_MARKED: u64 = 2_000;
const MENU_RESUME_GRACE_MS: u64 = 4_000;

struct MenuGuard {
    peak_world_marked: u64,
    in_menu: bool,
    last_raw_frame: u64,
    skipped_frames: u64,
    resume_grace_until_ms: u64,
}

impl MenuGuard {
    const fn new() -> Self {
        Self {
            peak_world_marked: 0,
            in_menu: false,
            last_raw_frame: 0,
            skipped_frames: 0,
            resume_grace_until_ms: 0,
        }
    }

    /// Observes one completed readback's `marked` slot count at raw `frame` and
    /// `now_ms`. Returns `(in_menu, world_frame)`.
    fn observe(&mut self, marked: u64, frame: u64, now_ms: u64) -> (bool, u64) {
        let delta = if self.last_raw_frame == 0 {
            0
        } else {
            frame.saturating_sub(self.last_raw_frame)
        };
        self.last_raw_frame = frame;

        if marked > self.peak_world_marked {
            self.peak_world_marked = marked;
        }
        let was_in_menu = self.in_menu;
        if self.peak_world_marked >= MENU_PEAK_MIN_MARKED {
            if !self.in_menu && marked < self.peak_world_marked / 5 {
                self.in_menu = true;
            } else if self.in_menu && marked >= self.peak_world_marked / 3 {
                self.in_menu = false;
                self.resume_grace_until_ms = now_ms.saturating_add(MENU_RESUME_GRACE_MS);
            }
        }
        if self.in_menu || was_in_menu {
            // Freeze world frame clock across menu frames and the transition
            // frame exiting the menu so 3D world slots keep their exact age.
            self.skipped_frames = self.skipped_frames.saturating_add(delta);
        }
        (self.in_menu, frame.saturating_sub(self.skipped_frames))
    }
}

static MENU_GUARD: std::sync::Mutex<MenuGuard> = std::sync::Mutex::new(MenuGuard::new());
static MENU_PAUSED: AtomicBool = AtomicBool::new(false);
static MENU_SKIPPED_FRAMES: AtomicU64 = AtomicU64::new(0);
static MENU_RESUME_GRACE_UNTIL: AtomicU64 = AtomicU64::new(0);

/// Whether `SAMPLED_EVICT` should pause because a full-screen map/pause menu is
/// open or we are within the 4 s resume grace window after closing it.
pub(crate) fn evict_paused(now_ms: u64) -> bool {
    MENU_PAUSED.load(Relaxed) || now_ms < MENU_RESUME_GRACE_UNTIL.load(Relaxed)
}

/// Active-world frame counter with map/pause-menu frames subtracted out.
pub(crate) fn world_frame(raw_frame: u64) -> u64 {
    raw_frame.saturating_sub(MENU_SKIPPED_FRAMES.load(Relaxed))
}

/// Scans the cached system-RAM readback buffer, records `frame` for every
/// marked slot, and queues any evicted slots into [`PENDING_AGAIN`].
fn consume_readback(m: &Marks, frame: u64) {
    let watched = EVICTED_ANY.load(Relaxed);
    let mut again = Vec::new();
    // SAFETY: `readback_ptr` points to `SAMPLED_MARKS` dwords in cached RAM,
    // and the GPU copy fence has already completed.
    let words = unsafe { std::slice::from_raw_parts(m.readback_ptr, used_words()) };
    let now = crate::host::now_ms();
    let raw_marked: u64 = words.iter().map(|w| u64::from(w.count_ones())).sum();
    let (in_menu, w_frame) = {
        let mut guard = MENU_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let res = guard.observe(raw_marked, frame, now);
        MENU_PAUSED.store(res.0, Relaxed);
        MENU_SKIPPED_FRAMES.store(guard.skipped_frames, Relaxed);
        MENU_RESUME_GRACE_UNTIL.store(guard.resume_grace_until_ms, Relaxed);
        res
    };
    // (The frame of the readback consumed before this one; 0: none yet.)
    let prev = m.history.completed.load(Acquire);
    let marked = if in_menu {
        // Map/pause menu open: freeze `m.history.completed` and 3D world slot
        // timestamps, while still waking any UI/map slot that was evicted.
        if watched {
            for (w, &word) in words.iter().enumerate() {
                let mut bits = word;
                while bits != 0 {
                    again.push((w * 32 + bits.trailing_zeros() as usize) as u32);
                    bits &= bits - 1;
                }
            }
        }
        raw_marked
    } else {
        m.history.consume(w_frame, words, |slot| {
            if watched {
                again.push(slot);
            }
        })
    };
    if !again.is_empty() {
        let back: Vec<(u32, Vec<usize>)> = {
            let mut e = EVICTED.lock().unwrap_or_else(|e| e.into_inner());
            let found = again.iter().filter_map(|&i| Some((i, e.remove(&i)?))).collect();
            if e.is_empty() {
                EVICTED_ANY.store(false, Relaxed);
            }
            found
        };
        if !back.is_empty() {
            let mut pending = PENDING_AGAIN.lock().unwrap_or_else(|e| e.into_inner());
            for (index, heaps) in back {
                for heap in heaps {
                    pending.push((heap, index));
                }
            }
            PENDING_AGAIN_ANY.store(true, Relaxed);
        }
    }
    if now >= LAST_LOG_MS.load(Relaxed) + 5000 {
        LAST_LOG_MS.store(now, Relaxed);
        let [blocked, cold, bytes] = COLD.each_ref().map(|c| c.load(Relaxed));
        let [noted, queued] = AGAIN.each_ref().map(|c| c.load(Relaxed));
        let waiting = EVICTED.lock().unwrap_or_else(|e| e.into_inner()).len();
        let span = if prev == 0 { SWEEP_EVERY } else { frame.saturating_sub(prev).max(1) };
        tracing::info!(
            "texture slots shaders sampled (VICTORY_SAMPLED_MARKS=1, VRAM): {marked} marked over the last {span} frames; \
             slot eviction's last pass: of {blocked} textures shown by a slot shaders pick by index, \
             {cold} were marked by no shader within its idle time ({} MB){}",
            bytes >> 20,
            if evict_on() {
                format!(
                    "; let go with them (VICTORY_SAMPLED_EVICT=1), since the start: {noted} slots picked by index put back to null, \
                     {queued} of them queued again as a shader read them, {waiting} null now"
                )
            } else {
                String::new()
            }
        );
    }
}

/// Only a completed GPU copy whose words the CPU has consumed can prove that
/// a slot was not marked. Recording a new copy leaves the previous window valid.
struct ReadbackHistory {
    completed: AtomicU64,
    seen: Box<[AtomicU32]>,
}

impl ReadbackHistory {
    fn new(slots: usize) -> Self {
        Self { completed: AtomicU64::new(0), seen: (0..slots).map(|_| AtomicU32::new(0)).collect() }
    }

    fn consume(&self, frame: u64, words: &[u32], mut on_mark: impl FnMut(u32)) -> u64 {
        let stamp = (frame as u32).max(1);
        let mut marked = 0;
        for (w, &word) in words.iter().enumerate() {
            if word == 0 {
                continue;
            }
            let mut bits = word;
            marked += u64::from(bits.count_ones());
            while bits != 0 {
                let slot = w * 32 + bits.trailing_zeros() as usize;
                self.seen[slot].store(stamp, Relaxed);
                on_mark(slot as u32);
                bits &= bits - 1;
            }
        }
        self.completed.store(frame, Release);
        marked
    }

    fn marked_since(&self, index: u32, cutoff: impl FnOnce(u64) -> u64) -> Option<bool> {
        let completed = self.completed.load(Acquire);
        let cutoff = cutoff(completed);
        if completed == 0 || cutoff > completed {
            return None;
        }
        let stamp = self.seen.get(index as usize)?.load(Relaxed);
        // A concurrent CPU scan may already have written this slot but not yet
        // published the new frame. Readers treat that slot as unknown in the gap.
        if stamp != 0 && (stamp.wrapping_sub((completed as u32).max(1)) as i32) > 0 {
            return None;
        }
        Some(seen_since(stamp, cutoff))
    }
}

/// Whether a shader marked slot `index` in frame `cutoff` or later.
pub(crate) fn sampled_since(index: u32, cutoff: u64) -> Option<bool> {
    MARKS.get()?.as_ref()?.history.marked_since(index, |_| cutoff)
}

/// Whether the slot was marked in the latest completed sample's lookback
/// window. Unknown slots stay eligible during warm-up.
pub(crate) fn sampled_lately(index: u32, frames: u64) -> Option<bool> {
    MARKS.get()?.as_ref()?.history.marked_since(index, |last| last.saturating_sub(frames))
}

/// Whether a `seen` stamp is of frame `cutoff` or later (both by their low
/// 32 bits; 0: never marked).
fn seen_since(stamp: u32, cutoff: u64) -> bool {
    stamp != 0 && stamp.wrapping_sub(cutoff as u32) < 1 << 31
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_used_words_cover_the_heap_in_whole_parts() {
        use super::{PARTS, SAMPLED_MARKS, used_words_for};
        for null in [0, 999_999, (1 << 21) - 1, (1 << 22) - 1, 31] {
            let w = used_words_for(null);
            assert!(w.is_multiple_of(4 * PARTS) && w <= SAMPLED_MARKS as usize, "{null}");
            assert!(null == 0 || w * 32 > null as usize, "{null}");
        }
        assert_eq!(used_words_for(0), SAMPLED_MARKS as usize);
    }

    #[test]
    fn menu_guard_pauses_eviction_and_freezes_world_frame_across_map_open_and_close() {
        use super::{MENU_RESUME_GRACE_MS, MenuGuard};
        let mut g = MenuGuard::new();
        // Active 3D world frames: ~9,500 marked slots.
        assert_eq!(g.observe(9_500, 1000, 10_000), (false, 1000));
        assert_eq!(g.observe(10_000, 1002, 10_300), (false, 1002));
        // Player opens map/pause menu (472 marked slots, FPS jumps to 30+ fps for 30 s).
        assert_eq!(g.observe(472, 1004, 10_400), (true, 1002));
        assert_eq!(g.observe(480, 1904, 40_400), (true, 1002));
        // Player closes map/pause menu (8,200 marked slots): world frame resumes at 1002
        // (900 menu frames skipped!) and a 4 s resume grace window protects world slots.
        assert_eq!(g.observe(8_200, 1906, 40_600), (false, 1002));
        assert_eq!(g.resume_grace_until_ms, 40_600 + MENU_RESUME_GRACE_MS);
        // Subsequent world frames advance smoothly from 1002.
        assert_eq!(g.observe(8_400, 1908, 40_900), (false, 1004));
    }

    #[test]
    fn only_consumed_samples_can_classify_slots() {
        let history = super::ReadbackHistory::new(64);
        let latest = |slot| history.marked_since(slot, |frame| frame.saturating_sub(10));
        assert_eq!(latest(0), None);
        assert_eq!(history.marked_since(0, |_| 0), None);
        // The writer has seen the first word of the first completed GPU copy.
        // Until the whole CPU scan is published, every slot remains unknown.
        assert_eq!(history.consume(30, &[1, 2], |_| {
            assert_eq!(latest(0), None);
            assert_eq!(latest(33), None);
        }), 2);
        assert_eq!(latest(0), Some(true));
        assert_eq!(latest(33), Some(true));
        assert_eq!(latest(4), Some(false));
        assert_eq!(latest(64), None);
        // An asynchronous copy for frame 60 is still outstanding. The last
        // completed window is still frame 30. Absolute queries beyond it wait.
        assert_eq!(history.marked_since(4, |_| 40), None);
        assert_eq!(latest(0), Some(true));
        history.consume(60, &[1 << 4, 0], |_| {
            assert_eq!(latest(0), Some(true));
            assert_eq!(latest(4), None);
        });
        assert_eq!(latest(0), Some(false));
        assert_eq!(latest(4), Some(true));
        assert_eq!(history.marked_since(33, |_| 20), Some(true));
    }

    #[test]
    fn an_empty_completed_sample_is_distinct_from_no_sample() {
        let history = super::ReadbackHistory::new(32);
        assert_eq!(history.consume(30, &[0], |_| unreachable!()), 0);
        assert_eq!(history.marked_since(0, |_| 0), Some(false));
    }

    /// A scheduled readback can spend several presents behind the GPU fence.
    /// Query the real admission/eviction entry points during that interval.
    #[test]
    fn a_scheduled_first_copy_cannot_classify_a_texture_slot() {
        const CHILD: &str = "VICTORY_TEST_PENDING_SAMPLED_COPY";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "sampled::tests::a_scheduled_first_copy_cannot_classify_a_texture_slot"])
                .env(CHILD, "1")
                .env("VICTORY_SAMPLED_MARKS", "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
            return;
        }
        let Some(marks) = super::marks() else { return };
        marks.last_copy_frame.store(30, super::Relaxed);
        super::sent(1, 30);
        assert_eq!(super::sampled_lately(0, 120), None, "upload eligibility before the fence");
        assert_eq!(super::sampled_since(0, 0), None, "eviction eligibility before the fence");
    }

    #[test]
    fn a_stamp_counts_from_the_cutoff_on() {
        use super::seen_since;
        assert!(!seen_since(0, 0));
        assert!(seen_since(10, 10));
        assert!(seen_since(11, 10));
        assert!(!seen_since(9, 10));
        // Across the wrap of the low 32 bits.
        assert!(seen_since(3, u64::from(u32::MAX) - 2));
        assert!(!seen_since(u32::MAX - 3, (1u64 << 32) + 2));
    }

    #[test]
    fn sweep_cadence_accelerates_while_slots_are_held() {
        use super::{EVICTED_SWEEP_EVERY, HELD_SWEEP_EVERY, SWEEP_EVERY, sweep_cadence};
        assert_eq!(sweep_cadence(false, false, false), SWEEP_EVERY);
        assert_eq!(sweep_cadence(true, false, false), HELD_SWEEP_EVERY);
        assert_eq!(sweep_cadence(false, false, true), HELD_SWEEP_EVERY);
        assert_eq!(sweep_cadence(false, true, true), EVICTED_SWEEP_EVERY);
        assert_eq!(sweep_cadence(true, true, true), EVICTED_SWEEP_EVERY);
        assert!(sweep_cadence(false, true, true) < sweep_cadence(true, false, false));
        assert!(sweep_cadence(true, false, false) < sweep_cadence(false, false, false));
    }

    #[test]
    fn sampled_evict_defaults_on_for_small_cards_and_honours_explicit_switch() {
        use super::evict_on_for;
        // Without sampled marks, never on.
        assert!(!evict_on_for(false, Some("1"), true));
        assert!(!evict_on_for(false, None, true));
        // Unset: on for 4 GB cards, off for larger cards.
        assert!(evict_on_for(true, None, true));
        assert!(!evict_on_for(true, None, false));
        // Explicit overrides always win.
        assert!(!evict_on_for(true, Some("0"), true));
        assert!(evict_on_for(true, Some("1"), false));
    }
}
