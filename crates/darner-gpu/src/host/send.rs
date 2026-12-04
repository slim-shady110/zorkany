//! What goes up to copies in the card's memory goes up as it was when its
//! submission was prepared (`DARNER_SEND_OWN`, on by default; `0`: as
//! before).
//!
//! The sends were copies out of the copies' CPU sides, which the card makes
//! when it comes to the submission. By then later submissions are prepared
//! (two frames of them with `DARNER_RELAY`), and their refreshes have
//! written the same CPU sides: the earlier submission's shaders then read a
//! later one's bytes. For what the title's CPU writes that is as on the
//! console (it does not write what the card still reads). But the title's
//! own buffer copies are commands in its lists, and those are done by us
//! when a submission is prepared: "a value to a buffer, a draw that reads
//! it" in one submission and the same with another value in the next is
//! ordinary, and both draws read the second value.
//!
//! So each submission's bytes are taken out of the CPU sides into memory of
//! the submission's own when they are taken from the dirty lists, and the
//! card copies them from there. Runs of a few words, which a refresh that
//! sends only what changed makes many of, go as pairs of offset and value,
//! stored by one dispatch per copy; the others as a copy each.

use super::*;
use crate::shadow::Shadow;

mod onepass;

pub(crate) fn own() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_SEND_OWN").is_none_or(|v| v != "0"))
}

/// Runs up to this many bytes go as pairs.
const SHORT: usize = 256;

/// Whether a run of `len` bytes at offset `at` of a copy goes as pairs.
fn short(at: usize, len: usize) -> bool {
    len <= SHORT && at.is_multiple_of(4) && len.is_multiple_of(4)
}

/// Whether a run of `len` bytes at offset `at` of a copy in the card's memory
/// is no copy command of its own, but pairs of one dispatch.
pub(crate) fn goes_as_words(at: usize, len: usize) -> bool {
    own() && short(at, len)
}

/// Whether the title's bytes that go in under flights' writes
/// (`Shadow::merge_under_writes`) go in by whole words
/// (`DARNER_UNDER_WORDS=0`: by the bytes that changed, as before).
///
/// By bytes nearly every run (a float's three low bytes) was a copy command
/// of its own, and a submission with more than 4,096 of them stood until the
/// flights had landed: 4 to 14 ms of a steady frame (session play-1125-0203:
/// "more changed runs than a submission sends up"), for some 20 KB. Whole
/// words are pairs of one dispatch, and are not counted.
///
/// A word is taken to be the title's or the shaders', not shared: where the
/// title changed a byte of a word of which a flight's shader writes another
/// byte, that byte is as it was before the flight. The landing rests on the
/// same ([`crate::shadow::exact_back`]).
pub(crate) fn words_under() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| own() && std::env::var_os("DARNER_UNDER_WORDS").is_none_or(|v| v != "0"))
}

const SCATTER: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)"
cbuffer Part : register(b0) { uint at; uint count; };
ByteAddressBuffer pairs : register(t0);
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint2 p = pairs.Load2(at + id.x * 8u);
    card.Store(p.x, p.y);
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

/// Whether the submitting thread leaves the pass to a thread of its own
/// (`DARNER_SEND_PASS_AWAY=1`, or `DARNER_SEND_PASS_ASIDE=1`, which asks
/// for the same; off by default): until it is made, the changed words go up
/// as copies, as with `DARNER_SEND_OWN=0`.
///
/// Made by the submitting thread at its first use, the create can wait in
/// the driver for its shader cache while pipeline workers compile, longer
/// than 30 s in a run with an empty cache. The title's present waits on
/// the submitting thread (`Lane::wait_presents`), so its watchdog ends the
/// run.
fn away() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        ["DARNER_SEND_PASS_AWAY", "DARNER_SEND_PASS_ASIDE"].iter().any(|name| std::env::var_os(name).is_some_and(|v| v == "1"))
    })
}

fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    if !away() {
        return PASS.get_or_init(|| make_pass(&host.device)).as_ref();
    }
    if let Some(made) = PASS.get() {
        return made.as_ref();
    }
    static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !ASKED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let device = host.device.clone();
        let began = std::time::Instant::now();
        let spawned = std::thread::Builder::new()
            .name("darner-send-pass".into())
            .spawn(move || {
                PASS.get_or_init(|| make_pass(&device));
                tracing::info!(
                    ms = began.elapsed().as_millis() as u64,
                    "the pass for changed words is made (DARNER_SEND_PASS_AWAY)"
                );
            });
        if spawned.is_err() {
            return PASS.get_or_init(|| make_pass(&host.device)).as_ref();
        }
    }
    None
}

fn make_pass(device: &ID3D12Device) -> Option<Pass> {
    let code = compile(
        SCATTER,
        windows::core::s!("main"),
        windows::core::s!("cs_5_1"),
    )
    .ok()?;
    // SAFETY: the code lives through the calls; the root signature is
    // inside it.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code).ok()?;
        let pso: ID3D12PipelineState = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })
            .ok()?;
        name(&pso, || "darner: changed words sent to the card".into());
        Some(Pass { root, pso })
    }
}

/// Memory a submission's sends come from, mapped.
pub(super) struct Memory {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
    /// While a submission has it, not the spares: the bytes its request
    /// needed, at the size made for it ([`IN_USE`]).
    lent: Option<u64>,
}

// SAFETY: a D3D12 object (free-threaded) and its mapping, with one owner.
unsafe impl Send for Memory {}

impl Drop for Memory {
    fn drop(&mut self) {
        // A submission's that is let go without coming back (a plan given
        // up) is not in use any more either.
        if let Some(need) = self.lent {
            IN_USE.back(self.size, need);
        }
    }
}

/// What submissions that have run gave back.
static SPARE: Mutex<Vec<Memory>> = Mutex::new(Vec::new());

/// The least send memory made ([`made_for`]).
const LEAST: u64 = 8 << 20;

/// Send memory is made by doubles from [`LEAST`] up to this, and past it in
/// steps of it up to [`BIG`] ([`made_for`]).
const STEP: u64 = 64 << 20;

/// Send memory past this is made at its own size and let go as soon as its
/// submission has run, never kept ([`give_back`]): at world load one
/// submission sends 2 GB and more, which no frame of play sends again, and
/// kept, those buffers held the PC's memory for nothing (one sweep of a
/// walk made 640 MiB at once in two buffers, which then stayed).
const BIG: u64 = 256 << 20;

/// Size classes of send memory, by doubles from [`LEAST`]: 8 MiB up to
/// 2 GiB, and the last for every one larger.
const CLASSES: usize = 10;

/// The class of `size` bytes of send memory: one not a double (made in
/// [`STEP`]s, or at its own size) is of the double below it.
fn class(size: u64) -> usize {
    ((size.max(LEAST).ilog2() - LEAST.ilog2()) as usize).min(CLASSES - 1)
}

/// What submissions have of send memory now, and the most they had at once
/// since the sweep before ([`InUse::roll`]): of each class, how many; and
/// the bytes their requests needed, at the sizes made for them. Memory past
/// [`BIG`] is not counted: it is never kept.
struct InUse {
    now: [AtomicU32; CLASSES],
    most: [AtomicU32; CLASSES],
    need_now: std::sync::atomic::AtomicU64,
    need_most: std::sync::atomic::AtomicU64,
}

impl InUse {
    const fn new() -> Self {
        Self {
            now: [const { AtomicU32::new(0) }; CLASSES],
            most: [const { AtomicU32::new(0) }; CLASSES],
            need_now: std::sync::atomic::AtomicU64::new(0),
            need_most: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// A submission took memory of `size` bytes for a request that needed
    /// `need` ([`made_for`]; less than `size` when a bigger spare was free).
    fn lend(&self, size: u64, need: u64) {
        let class = class(size);
        let now = self.now[class].fetch_add(1, Ordering::Relaxed) + 1;
        self.most[class].fetch_max(now, Ordering::Relaxed);
        let need = self.need_now.fetch_add(need, Ordering::Relaxed) + need;
        self.need_most.fetch_max(need, Ordering::Relaxed);
    }

    /// Memory [`InUse::lend`] counted came back (or was let go).
    fn back(&self, size: u64, need: u64) {
        let _ = self.now[class(size)].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        let _ = self.need_now.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_sub(need)));
    }

    /// The most in use at once since the last call, and what is in use now;
    /// the next count starts from that.
    fn roll(&self) -> Sweep {
        let out = self.need_now.load(Ordering::Relaxed);
        Sweep {
            most: std::array::from_fn(|class| self.most[class].swap(self.now[class].load(Ordering::Relaxed), Ordering::Relaxed)),
            need: self.need_most.swap(out, Ordering::Relaxed),
            out,
        }
    }
}

static IN_USE: InUse = InUse::new();

/// One sweep's [`InUse::roll`]: of each class the most in use at once, the
/// most bytes needed at once, and the bytes in use at the sweep.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sweep {
    most: [u32; CLASSES],
    need: u64,
    out: u64,
}

/// The last sweeps ([`tick`]), the newest last.
static SEEN: Mutex<std::collections::VecDeque<Sweep>> = Mutex::new(std::collections::VecDeque::new());

/// For how many sweeps (once a second) send memory in use is remembered
/// (`DARNER_SEND_KEEP_SECONDS`, 10 by default): under pressure the spares
/// keep, of each class, as many as were in use at once in that time
/// ([`trim_line`]). `0`: none is, and they go down to the hot floor, as
/// before.
///
/// Ten is a choice, not a measurement: long enough that the busiest frames
/// of a walk or a drive, which do not come every second, find their memory
/// again, and short enough that what a scene left behind goes within
/// seconds.
fn keep_sweeps() -> usize {
    static SWEEPS: OnceLock<usize> = OnceLock::new();
    *SWEEPS.get_or_init(|| {
        std::env::var("DARNER_SEND_KEEP_SECONDS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(10).min(600)
    })
}

/// Since the last sweep: send memory made, its bytes; let go, its bytes.
static CHURN: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Once a sweep, under pressure or not: what submissions had in use at once
/// since the sweep before is remembered for [`trim`]; what was made and let
/// go meanwhile is said.
pub(super) fn tick() {
    let sweep = IN_USE.roll();
    remember(&mut SEEN.lock().unwrap_or_else(|e| e.into_inner()), sweep, keep_sweeps());
    let [submissions, pieces, bytes, waited, largest] = std::array::from_fn(|i| PIECES[i].swap(0, Ordering::Relaxed));
    if submissions > 0 {
        tracing::info!(
            submissions,
            pieces,
            sent_mib = bytes >> 20,
            buffer_mib = largest >> 20,
            waited_ms = waited / 1000,
            "submission sends in pieces through one buffer since the last sweep (DARNER_SEND_MOST_MB)"
        );
    }
    let [made, made_bytes, gone, gone_bytes] = std::array::from_fn(|i| CHURN[i].swap(0, Ordering::Relaxed));
    if made + gone > 0 {
        let spare: u64 = SPARE.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|m| m.size).sum();
        tracing::info!(
            made,
            made_mib = made_bytes >> 20,
            let_go = gone,
            let_go_mib = gone_bytes >> 20,
            spare_mib = spare >> 20,
            needed_at_once_mib = sweep.need >> 20,
            "submission send memory since the last sweep (DARNER_SEND_OWN)"
        );
    }
}

/// [`tick`]'s window: `sweep` joins `seen`, which keeps the last `sweeps`.
fn remember(seen: &mut std::collections::VecDeque<Sweep>, sweep: Sweep, sweeps: usize) {
    seen.push_back(sweep);
    while seen.len() > sweeps {
        seen.pop_front();
    }
}

/// Of each class, the most in use at once in any sweep of `seen`.
fn wanted(seen: &std::collections::VecDeque<Sweep>) -> [u32; CLASSES] {
    seen.iter().fold([0; CLASSES], |most, sweep| std::array::from_fn(|class| most[class].max(sweep.most[class])))
}

/// The bytes of spares that stay under pressure whatever was in use lately,
/// the smallest ([`staying`]): 158d3177's hot floor.
const HOT_FLOOR: u64 = 16 << 20;

/// Free RAM from which the whole of [`kept`] may stay beyond what the
/// window used ([`room`]); the copy sources' spares keep theirs from the
/// same line (`keeps_under_pressure` in `host.rs`).
const ROOMY: u64 = 8 << 30;

/// The bytes of spares that may stay under pressure beyond what the window
/// used: `cap` (what [`kept`] allows) by the share of [`ROOMY`] that is
/// `free`.
fn room(cap: u64, free: u64) -> u64 {
    (u128::from(cap) * u128::from(free.min(ROOMY)) / u128::from(ROOMY)) as u64
}

/// At most this much is kept (of the card's memory, with [`on_card`]); a
/// fraction of it on a small host: these sit in L0, and with under 24 GiB of
/// RAM the L0 caches of ours add up past the 8 GiB Windows gives the card
/// (issue #1520).
fn kept() -> u64 {
    match (on_card(), crate::residency::small_host_ram()) {
        (true, true) => 64 << 20,
        (true, false) => 256 << 20,
        (false, true) => 128 << 20,
        (false, false) => 768 << 20,
    }
}

/// Under host memory pressure the spares go down to what submissions used
/// lately ([`trim_line`]), whatever RAM is free, and beyond that to what the
/// free RAM allows ([`room`]); all of them go when commit is critical (as the
/// copy sources' spares do, `spare_trim_to` in `host.rs`). The sweep calls
/// this with the others, and those let go are released on a thread of their
/// own ([`let_go`]).
///
/// Down to the hot floor alone (158d3177), a 32 GB PC lost them every
/// second: with the title at ~31 GB private, the free RAM stays under 5 GB
/// and the pressure never clears, and a frame sends ~46 MB, so the next
/// frames made them again. Walking (RTX 5080, Series X, 1440p) the trim took
/// ~71 ms of the sweep each second, single sweeps 79-98 ms of the submitting
/// thread; the card copies went from 3.4 to 6.6 ms a frame with the fresh
/// buffers counted there, and pages came in 2-4 times as often. What was in
/// use lately is made again within frames when it goes, so letting it go
/// saves nothing at the frame's peak, however little RAM is free: what goes
/// now is what no frame of the window used, as a scene's leftovers; on a
/// small host the spares stay within [`kept`] as before.
pub(super) fn trim() {
    let critical = crate::residency::critical_commit();
    let free = if critical { 0 } else { crate::residency::physical_free() };
    let line = trim_line(critical, &SEEN.lock().unwrap_or_else(|e| e.into_inner()), free, kept());
    let going: Vec<Memory> = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let sizes: Vec<u64> = spare.iter().map(|m| m.size).collect();
        let (stay, going): (Vec<_>, Vec<_>) =
            std::mem::take(&mut *spare).into_iter().zip(staying(&sizes, &line)).partition(|(_, stays)| *stays);
        *spare = stay.into_iter().map(|(m, _)| m).collect();
        going.into_iter().map(|(m, _)| m).collect()
    };
    let_go(going);
    if critical {
        SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// What a trim keeps ([`staying`]).
#[derive(Debug, PartialEq)]
struct Line {
    /// Of each class, this many, whatever RAM is free.
    wanted: [u32; CLASSES],
    /// Then the smallest others until the spares are at least these bytes,
    need: u64,
    /// or within these.
    floor: u64,
    /// Then the smallest others while those are within these bytes.
    room: u64,
}

/// [`trim`]'s line from the last sweeps `seen`, with `free` bytes of RAM
/// free and [`kept`]'s `cap`; nothing at all when commit is `critical`, the
/// hot floor alone with no window (`DARNER_SEND_KEEP_SECONDS=0`).
///
/// Whatever RAM is free, of each class as many spares stay as were in use at
/// once in the window, so a class shrinks only when it went unused for all
/// of it; and the spares are at least what the window's busiest moment needed
/// at once (each request at the size made for it, not a bigger spare it
/// happened to take), less what is in use at the sweep. Only spares beyond
/// that are held to [`room`]. Holding all spares to a line scaled by the free
/// RAM, which is 0.1-0.8 GB in play on a 32 GB PC, brought the churn back:
/// 524 buffers made and 522 let go in 300 s of a walk (19.5 GiB each way),
/// against 7 and 6 with what the window used kept.
fn trim_line(critical: bool, seen: &std::collections::VecDeque<Sweep>, free: u64, cap: u64) -> Line {
    if critical {
        return Line { wanted: [0; CLASSES], need: 0, floor: 0, room: 0 };
    }
    let Some(last) = seen.back() else {
        return Line { wanted: [0; CLASSES], need: 0, floor: HOT_FLOOR, room: 0 };
    };
    let busiest = seen.iter().map(|sweep| sweep.need).max().unwrap_or(0);
    Line { wanted: wanted(seen), need: busiest.saturating_sub(last.out), floor: HOT_FLOOR, room: room(cap, free) }
}

/// [`trim`]'s rule over the spares' `sizes`: which stay. Of each class the
/// `wanted` many, the biggest of a class first; then the smallest of the
/// others while the spares are under `need` bytes or within `floor`; then
/// the smallest of the rest while those are within `room`.
fn staying(sizes: &[u64], line: &Line) -> Vec<bool> {
    let mut stay = vec![false; sizes.len()];
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&i| (class(sizes[i]), std::cmp::Reverse(sizes[i])));
    let mut left = line.wanted;
    let mut kept = 0u64;
    for &i in &order {
        let class = class(sizes[i]);
        if left[class] > 0 {
            left[class] -= 1;
            stay[i] = true;
            kept += sizes[i];
        }
    }
    order.sort_by_key(|&i| sizes[i]);
    for &i in &order {
        if !stay[i] && (kept < line.need || kept + sizes[i] <= line.floor) {
            stay[i] = true;
            kept += sizes[i];
        }
    }
    let mut beyond = 0u64;
    for &i in &order {
        if !stay[i] && beyond + sizes[i] <= line.room {
            stay[i] = true;
            beyond += sizes[i];
        }
    }
    stay
}

/// Lets spares go on a thread of their own, so that the submitting thread
/// (the sweep's, and the one giving memory back) does not wait while the
/// driver unmaps and frees each buffer; here if that thread cannot be had.
fn let_go(going: Vec<Memory>) {
    if going.is_empty() {
        return;
    }
    CHURN[2].fetch_add(going.len() as u64, Ordering::Relaxed);
    CHURN[3].fetch_add(going.iter().map(|m| m.size).sum(), Ordering::Relaxed);
    static FREE: OnceLock<Option<std::sync::mpsc::Sender<Vec<Memory>>>> = OnceLock::new();
    let free = FREE.get_or_init(|| {
        let (send, gone) = std::sync::mpsc::channel::<Vec<Memory>>();
        std::thread::Builder::new()
            .name("darner-send-free".into())
            .spawn(move || {
                for going in gone {
                    drop(going);
                }
            })
            .ok()
            .map(|_| send)
    });
    match free {
        Some(send) => {
            if let Err(back) = send.send(going) {
                drop(back.0);
            }
        }
        None => drop(going),
    }
}

/// Whether the memory lies in the card's memory, written by the CPU through
/// the bus (`DARNER_SEND_BAR=1`): the copies on the card's drawing queue, which
/// nothing overlaps, then cross no bus. In a captured frame they took 5.4 ms of
/// the card's 30 (342 copies), and take 0.4 this way; but filling it takes the
/// submitting thread 8-9 ms a frame instead of 3 (73-93 MB, run card-3 against
/// card-1), so it is a loss while the card waits for that thread: off by
/// default.
fn on_card() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    // Unset: off, also when the shared budget is small. On a 16 GB PC the
    // automatic setting cost 7-8% (issue 3965): filling card memory through
    // the bus holds the submitting thread, which the card waits for.
    *ON.get_or_init(|| std::env::var_os("DARNER_SEND_BAR").is_some_and(|v| v == "1"))
}

/// Whether submission send buffers use CPU write-back (`L0`) memory instead of
/// write-combined upload memory (`DARNER_SEND_WB=1`; off by default). Large
/// send buffers (16–64 MiB) can evict hotter CPU working sets from L3 when
/// write-back cached, so write-combined upload memory remains the default.
fn writeback() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_SEND_WB").is_some_and(|v| v == "1"))
}

/// The spare of `sizes` a submission of `size` bytes takes: the least that
/// holds it.
fn fit(sizes: impl Iterator<Item = u64>, size: u64) -> Option<usize> {
    sizes.enumerate().filter(|&(_, s)| s >= size).min_by_key(|&(_, s)| s).map(|(i, _)| i)
}

/// The size send memory for `size` bytes is made at: by doubles up to
/// [`STEP`], so that the next of about this size finds it (what submissions
/// send differs from frame to frame), in steps of it up to [`BIG`], and past
/// that at its own size (in 64 KiB steps), since it is not kept. By doubles
/// a request just past 256 MiB was made at 512, and one of 2112 MiB at load
/// at 4 GiB, which one upload buffer may not be.
///
/// shortcut: a submission's sends stay in one buffer. Split over buffers of
/// a step each they would never take more than a step past what they need,
/// but [`Own::record`], its scatter pass and the copy queue's copy of
/// [`Own::source`] (`upq`) each address one buffer. (With [`most`] a big
/// submission's sends go in pieces through one buffer, one after the other.)
fn made_for(size: u64) -> u64 {
    let size = size.max(LEAST);
    if size <= STEP {
        size.next_power_of_two()
    } else if size <= BIG {
        size.next_multiple_of(STEP)
    } else {
        size.next_multiple_of(64 << 10)
    }
}

/// The most send memory one buffer of a submission's sends is made at
/// (`DARNER_SEND_MOST_MB`, in MiB, at least 8; unset or `0`: no most, one
/// buffer of whatever size, as before), as the bytes a piece may plan
/// ([`budget`]).
///
/// At world load one submission's sends took 1.2 to 2.2 GB of upload memory
/// in one buffer (`made_mib=1231` and `made_mib=2174` in the sweep's line, in
/// runs of VIctory with this same take), made while the PC had about 0.1 GB
/// of RAM free. With a most, a submission whose sends plan more is cut
/// ([`cut`]): every byte of each copy's dirty ranges in one piece, in their
/// order. The pieces go through one buffer, one after the other
/// ([`Own::in_pieces`]): each but the last on a list of its own, sent at
/// once and waited for until the card has copied it out; the last stays in
/// the buffer for the submission's own list, as the whole did. Peak send
/// memory: the most, not the submission's bytes (a VIctory run with this
/// change at 256: 3.4 GB sent in 14 pieces, 272 ms waited, free RAM never
/// under 538 MB). What it costs is the card's time to reach each piece: the
/// thread that takes waits for the queue's work ahead and the copying, once
/// per piece but the last. Where it does not cut: [`may_cut`]. The one-pass
/// take (`DARNER_SEND_ONEPASS`, [`onepass`]) is not cut, its memory being
/// had before the refreshes write into it; where it falls back to
/// [`take_two`], that is.
///
/// Unset, a 4 GB card has a most of [`SMALL_CARD_MOST_MIB`] ([`most_for`]).
/// Before the host is made the card is not known: the switch alone decides,
/// and nothing is kept.
fn most() -> Option<u64> {
    static MOST: OnceLock<Option<u64>> = OnceLock::new();
    if let Some(most) = MOST.get() {
        return *most;
    }
    let raw = std::env::var("DARNER_SEND_MOST_MB").ok();
    let Some(small_card) = super::small_card_4gb_known() else {
        return most_from(raw.as_deref());
    };
    *MOST.get_or_init(|| {
        let most = most_for(raw.as_deref(), small_card);
        if let Some(budget) = most {
            tracing::info!(
                budget_mib = budget >> 20,
                made_mib = made_for(budget) >> 20,
                "a submission's sends go in pieces through one buffer of at most this (DARNER_SEND_MOST_MB)"
            );
        }
        most
    })
}

/// The most of a 4 GB card when `DARNER_SEND_MOST_MB` is unset.
///
/// Why: on an RTX 3050 Laptop (4 GB) with 24 GB of RAM the PC's commit charge
/// stood at 37.6-40.1 GB of a 42.3 GB limit in the world. At 256 (with
/// `DARNER_TEXTURE_SUPERSEDED`), frame generation off, 11.5 min in the world:
/// 11.2 fps average against 9.9 without, 49.8 ms preparing against 61.9, the
/// game's committed memory 16.5 GB against 17.7 (logs 183323 and 181334,
/// 2026-12-04).
const SMALL_CARD_MOST_MIB: u64 = 256;

/// [`most`] from the switch's value and the card: set, as [`most_from`] reads
/// it (`0`: no most); unset, [`SMALL_CARD_MOST_MIB`] on a 4 GB card
/// (`small_card`) and no most on the others, as before.
fn most_for(value: Option<&str>, small_card: bool) -> Option<u64> {
    match value {
        Some(v) if !v.trim().is_empty() => most_from(Some(v)),
        _ if small_card => most_from(Some(&SMALL_CARD_MOST_MIB.to_string())),
        _ => None,
    }
}

/// [`most`] from the switch's value: the MiB count (at least [`LEAST`]'s),
/// as a [`budget`]; `None` when unset, `0` or unreadable.
fn most_from(value: Option<&str>) -> Option<u64> {
    let mib: u64 = value?.trim().parse().ok()?;
    if mib == 0 {
        return None;
    }
    Some(budget(mib.saturating_mul(1 << 20).max(LEAST)))
}

/// The bytes a piece may plan so that the memory made for it
/// ([`made_for`]) is at most `most` bytes: a double up to [`STEP`], whole
/// steps up to [`BIG`], whole 64 KiB past it. `most` is at least [`LEAST`].
fn budget(most: u64) -> u64 {
    let most = most.max(LEAST);
    if most <= STEP {
        1 << most.ilog2()
    } else if most <= BIG {
        most / STEP * STEP
    } else {
        most / (64 << 10) * (64 << 10)
    }
}

/// Whether a submission's sends may go in pieces ([`most`]), and once they
/// may, [`Ahead`] is there. Not:
/// - with `DARNER_UPCOPY_CHECK`, which looks at the sends from the list it
///   records;
/// - with `DARNER_SPLIT_CHECK=1`, whose seal and compare ([`Own::seal`],
///   [`Own::changed_since`]) read the one memory as the take left it: cut,
///   that is the last piece alone, and the check would see less of the send
///   than it sees of a whole one;
/// - with `DARNER_PAGE_BUFFERS`, whose tiles get (or change) their memory on
///   the queue right before the send's own list (`Host::card_record`): a
///   piece sent ahead of that would write tiles before their mapping;
/// - while the relay's landings may take the queue's order, which the caller
///   holds while this waits for the card: `DARNER_RELAY_COPY=1` with no copy
///   queue, where fills made beside (`DARNER_TEAM_FAST=1`), which the card
///   waits for, wait for landings, whose fetches then go to the drawing
///   queue under that order.
fn may_cut(host: &Host) -> bool {
    !upcheck::on()
        && !split2::check()
        && !crate::pagebuf::on()
        && !(relay() && relay_copy() && host.relay_copying().is_none())
        && ahead_ready(host)
}

/// A long run is cut where a piece is full only if both parts are at least
/// this long (so that both stay copies, and no piece ends in crumbs);
/// otherwise the run starts the next piece.
const CUT_LEAST: usize = 64 << 10;

/// One piece of a submission's sends ([`cut`]): of each copy (in the order
/// of the dirty list), the ranges this piece sends.
#[derive(Debug, Default, PartialEq)]
struct Piece {
    ranges: Vec<(usize, usize)>,
    /// Copy `i`'s ranges end at `ends[i]` in `ranges` (and begin where copy
    /// `i - 1`'s end). One for each copy.
    ends: Vec<usize>,
    /// The send memory its plan uses ([`plan_dirty_ranges`]).
    used: u64,
}

impl Piece {
    /// Copy `i`'s ranges in this piece.
    fn of(&self, i: usize) -> &[(usize, usize)] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.ranges[start..self.ends[i]]
    }

    /// Each copy's ranges in this piece, for [`plan_dirty_ranges`].
    fn copies(&self) -> impl ExactSizeIterator<Item = &[(usize, usize)]> {
        (0..self.ends.len()).map(|i| self.of(i))
    }

    /// Copy `i`'s ranges come next: those before it end where the ranges do.
    fn reach(&mut self, i: usize) {
        if self.ends.len() < i {
            self.ends.resize(i, self.ranges.len());
        }
    }

    /// The piece is full (or the last): every copy has its end.
    fn close(mut self, copies: usize, used: u64) -> Self {
        self.reach(copies);
        self.used = used;
        self
    }
}

/// Cuts what copies send (each one's ranges, in order and apart, as the
/// dirty list holds them) into pieces whose plans ([`plan_dirty_ranges`])
/// use at most `budget` bytes of send memory each. Each copy's ranges keep
/// their order, from piece to piece; a long run that does not fit is cut
/// where the piece is full if both parts are at least [`CUT_LEAST`] long,
/// and otherwise starts the next piece; a short one (pairs) is never cut.
/// Every byte is in exactly one piece. `budget` is a [`budget`], so at least
/// [`LEAST`]: whatever is left of a run fits a piece of its own, or is cut.
fn cut<'a>(dirty: impl ExactSizeIterator<Item = &'a [(usize, usize)]>, budget: u64) -> Vec<Piece> {
    let copies = dirty.len();
    let mut pieces = Vec::new();
    let mut piece = Piece::default();
    // Of the piece: what the copies before this one use, what this one's
    // long runs use, and its pairs' words (as `plan_dirty_ranges` lays them
    // out: each long run at 16 bytes, then the copy's pairs at 16 bytes).
    let (mut done, mut runs, mut words) = (0u64, 0u64, 0u64);
    let pairs = |words: u64| (words * 8).next_multiple_of(16);
    for (i, ranges) in dirty.enumerate() {
        for &(a, b) in ranges {
            let mut a = a;
            while a < b {
                let len = b - a;
                let used = done + runs + pairs(words);
                // (A piece with nothing yet takes whatever comes: all of a
                // short run, or a long run's first `budget` bytes.)
                let empty = piece.ranges.is_empty();
                let take = if short(a, len) {
                    let w = (len / 4) as u64;
                    (done + runs + pairs(words + w) <= budget || empty).then(|| {
                        words += w;
                        len
                    })
                } else {
                    let need = (len as u64).next_multiple_of(16);
                    let room = budget.saturating_sub(used);
                    if need <= room {
                        runs += need;
                        Some(len)
                    } else if (room as usize >= CUT_LEAST && len - room as usize >= CUT_LEAST) || empty {
                        // (`room` is a multiple of 16: so is all of the above.)
                        let part = (room as usize).min(len);
                        runs += (part as u64).next_multiple_of(16);
                        Some(part)
                    } else {
                        None
                    }
                };
                match take {
                    Some(n) => {
                        piece.reach(i);
                        piece.ranges.push((a, a + n));
                        a += n;
                    }
                    None => {
                        // Full: the rest of this copy goes on in the next.
                        pieces.push(std::mem::take(&mut piece).close(copies, used));
                        (done, runs, words) = (0, 0, 0);
                    }
                }
            }
        }
        done += runs + pairs(words);
        (runs, words) = (0, 0);
    }
    if !piece.ranges.is_empty() || pieces.is_empty() {
        pieces.push(piece.close(copies, done));
    }
    pieces
}

/// Since the last sweep, of submissions whose sends went in pieces
/// ([`most`]): submissions, pieces, bytes planned, microseconds the thread
/// that takes waited for the card, the largest buffer's bytes.
static PIECES: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// The list and fence the pieces that go ahead are sent with
/// ([`Own::in_pieces`]): one piece at a time, each waited for.
struct Ahead {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    value: u64,
}

// SAFETY: free-threaded D3D12 objects, used by one thread at a time (under
// [`AHEAD`]'s lock).
unsafe impl Send for Ahead {}

/// [`Ahead`], made at the first submission cut ([`ahead_ready`]); `Some(None)`
/// if it could not be made, and then no submission is.
static AHEAD: Mutex<Option<Option<Ahead>>> = Mutex::new(None);

/// Whether [`Ahead`] is there (made now if not tried yet).
fn ahead_ready(host: &Host) -> bool {
    let mut ahead = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
    ahead
        .get_or_insert_with(|| {
            // SAFETY: plain object creation.
            let made = unsafe {
                (|| -> windows::core::Result<Ahead> {
                    let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                    let list: ID3D12GraphicsCommandList =
                        host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                    list.Close()?;
                    let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                    Ok(Ahead { allocator, list, fence, value: 0 })
                })()
            };
            match made {
                Ok(ahead) => {
                    name(&ahead.list, || "darner: pieces of a submission's sends (DARNER_SEND_MOST_MB)".into());
                    Some(ahead)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "no list for pieces of a submission's sends: they stay whole (DARNER_SEND_MOST_MB)");
                    None
                }
            }
        })
        .is_some()
}

fn memory(host: &Host, size: u64) -> Option<Memory> {
    let need = made_for(size);
    let taken = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        fit(spare.iter().map(|m| m.size), size).map(|i| spare.swap_remove(i))
    };
    let mut memory = match taken {
        Some(memory) => memory,
        None => {
            let size = need;
            let mapped = if on_card() { host.mapped_card_buffer(size, false) } else { None };
            let (buffer, data) = match mapped {
                Some(made) => made,
                None => {
                    let (b, d, _) = host.upload_buffer_maybe_wb(size, writeback())?;
                    (b, d)
                }
            };
            name(&buffer, || "bytes a submission sends up".into());
            CHURN[0].fetch_add(1, Ordering::Relaxed);
            CHURN[1].fetch_add(size, Ordering::Relaxed);
            Memory {
                buffer,
                data: data as usize,
                size,
                lent: None,
            }
        }
    };
    if memory.size <= BIG {
        IN_USE.lend(memory.size, need);
        memory.lent = Some(need);
    }
    Some(memory)
}

/// The submission has run.
pub(super) fn give_back(mut memory: Memory) {
    if let Some(need) = memory.lent.take() {
        IN_USE.back(memory.size, need);
    }
    if memory.size > BIG {
        let_go(vec![memory]);
        return;
    }
    let most = kept();
    let mut going = Vec::new();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        spare.push(memory);
        spare.sort_by_key(|m| std::cmp::Reverse(m.size));
        let mut bytes: u64 = spare.iter().map(|m| m.size).sum();
        while bytes > most && !spare.is_empty() {
            let gone = spare.remove(0);
            bytes -= gone.size;
            going.push(gone);
        }
    }
    let_go(going);
}

/// Since the last frame-rate line: bytes copied, runs copied, words stored,
/// microseconds of taking them out of the CPU sides.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// One copy's sends: slice bounds in [`PlanBuffers::runs`] (offset in the
/// copy, in the memory, bytes), and its pairs (where in the memory, how many).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Copy {
    runs_start: usize,
    runs_len: usize,
    pairs: (u64, u32),
    /// More pairs, slice bounds in [`PlanBuffers::extra`]: those the
    /// refreshes wrote (`DARNER_SEND_ONEPASS`; none without it).
    extra: (u32, u32),
}

impl Copy {
    /// Whether it has pairs to store.
    fn has_pairs(&self) -> bool {
        self.pairs.1 > 0 || self.extra.1 > 0
    }
}

const MAX_SPARE_PLANS: usize = 4;
const MAX_SPARE_COPIES: usize = 4096;
const MAX_SPARE_RUNS: usize = 16_384;
const MAX_SCRATCH_CAP: usize = 16_384;
const MAX_BARRIER_SCRATCH_CAP: usize = 4096;

/// Recycled flattened plan buffers (`copies` + contiguous `runs`).
static SPARE_PLANS: Mutex<Vec<(Vec<Copy>, Vec<(usize, u64, usize)>)>> = Mutex::new(Vec::new());

/// Flattened per-submission send plan (`copies` indexing into one contiguous
/// `runs` buffer), recycled into [`SPARE_PLANS`] on drop.
#[derive(Default)]
struct PlanBuffers {
    copies: Vec<Copy>,
    runs: Vec<(usize, u64, usize)>,
    /// Of [`Copy::extra`]: where in the memory, how many pairs.
    extra: Vec<(u64, u32)>,
}

impl PlanBuffers {
    fn take() -> Self {
        let (mut copies, mut runs) = SPARE_PLANS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_default();
        copies.clear();
        runs.clear();
        Self { copies, runs, extra: Vec::new() }
    }

    #[inline]
    fn copy_runs(&self, copy: &Copy) -> &[(usize, u64, usize)] {
        &self.runs[copy.runs_start..copy.runs_start + copy.runs_len]
    }
}

impl Drop for PlanBuffers {
    fn drop(&mut self) {
        if self.copies.capacity() == 0 && self.runs.capacity() == 0 {
            return;
        }
        self.copies.clear();
        self.runs.clear();
        if self.copies.capacity() > MAX_SPARE_COPIES {
            self.copies = Vec::new();
        }
        if self.runs.capacity() > MAX_SPARE_RUNS {
            self.runs = Vec::new();
        }
        if self.copies.capacity() == 0 && self.runs.capacity() == 0 {
            return;
        }
        let mut spare = SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner());
        if spare.len() < MAX_SPARE_PLANS {
            spare.push((std::mem::take(&mut self.copies), std::mem::take(&mut self.runs)));
        }
    }
}

/// Reusable thread-local scratch buffers for [`take`].
#[derive(Default)]
struct TakeScratch {
    chunk_plans: Vec<(usize, usize, usize, u64)>,
    moves: Vec<(usize, usize, usize)>,
    copy_pieces: Vec<(usize, usize, usize)>,
    copy_tasks: Vec<(usize, usize)>,
}

impl TakeScratch {
    fn reset(&mut self) {
        self.chunk_plans.clear();
        self.moves.clear();
        self.copy_pieces.clear();
        self.copy_tasks.clear();
        if self.chunk_plans.capacity() > MAX_SCRATCH_CAP {
            self.chunk_plans = Vec::new();
        }
        if self.moves.capacity() > MAX_SCRATCH_CAP {
            self.moves = Vec::new();
        }
        if self.copy_pieces.capacity() > MAX_SCRATCH_CAP {
            self.copy_pieces = Vec::new();
        }
        if self.copy_tasks.capacity() > MAX_SCRATCH_CAP {
            self.copy_tasks = Vec::new();
        }
    }
}

thread_local! {
    static TAKE_SCRATCH: std::cell::Cell<Option<TakeScratch>> = const { std::cell::Cell::new(None) };
}

struct TakeScratchGuard(TakeScratch);

impl TakeScratchGuard {
    fn take() -> Self {
        let mut s = TAKE_SCRATCH.with(|c| c.take()).unwrap_or_default();
        s.chunk_plans.clear();
        s.moves.clear();
        s.copy_pieces.clear();
        s.copy_tasks.clear();
        Self(s)
    }
}

impl Drop for TakeScratchGuard {
    fn drop(&mut self) {
        self.0.reset();
        TAKE_SCRATCH.with(|c| c.set(Some(std::mem::take(&mut self.0))));
    }
}

/// Reusable thread-local barrier scratch for [`Own::record`].
#[derive(Default)]
struct RecordScratch {
    first: Vec<D3D12_RESOURCE_BARRIER>,
    last: Vec<D3D12_RESOURCE_BARRIER>,
}

impl RecordScratch {
    fn reset(&mut self) {
        self.first.clear();
        self.last.clear();
        if self.first.capacity() > MAX_BARRIER_SCRATCH_CAP {
            self.first = Vec::new();
        }
        if self.last.capacity() > MAX_BARRIER_SCRATCH_CAP {
            self.last = Vec::new();
        }
    }
}

thread_local! {
    static RECORD_SCRATCH: std::cell::Cell<Option<RecordScratch>> = const { std::cell::Cell::new(None) };
}

struct RecordScratchGuard(RecordScratch);

impl RecordScratchGuard {
    fn take() -> Self {
        let mut s = RECORD_SCRATCH.with(|c| c.take()).unwrap_or_default();
        s.first.clear();
        s.last.clear();
        Self(s)
    }
}

impl Drop for RecordScratchGuard {
    fn drop(&mut self) {
        self.0.reset();
        RECORD_SCRATCH.with(|c| c.set(Some(std::mem::take(&mut self.0))));
    }
}

/// Where a submission's bytes are taken to.
pub(super) struct Own {
    memory: Memory,
    plan: PlanBuffers,
    used: u64,
    /// The long runs, still being copied on the kept threads
    /// ([`beside`]); [`Own::copied`] waits for them.
    copying: std::sync::Mutex<Option<crate::shadow::Beside>>,
}

/// Whether a submission's long runs are copied into its memory on the kept
/// threads while the submitting thread records the list that sends them,
/// and waited for before that list is handed to the card or the memory is
/// read (`DARNER_SEND_BESIDE=1`; off by default: copied before the list is
/// recorded).
fn beside() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_SEND_BESIDE"))
}

/// Runs whose pairs are one piece of work.
const RUNS_AT_A_TIME: usize = 4096;

/// Target byte size per parallel copy task into upload memory.
const COPY_TASK_BYTES: usize = 128 << 10;
/// Minimum total long-run copy bytes to parallelize when there is no scatter work.
const PARALLEL_COPY_MIN_BYTES: u64 = 256 << 10;
/// Minimum number of long runs to parallelize even when each is small.
const PARALLEL_COPY_MIN_RUNS: usize = 64;
/// Minimum bytes for the many-small-runs path to create at least two tasks.
const PARALLEL_COPY_SMALL_BYTES: u64 = COPY_TASK_BYTES as u64 + 1;

fn parallel_copy_work(beside: bool, moves: usize, total_run_bytes: u64, scatter: bool) -> bool {
    !beside
        && moves > 0
        && (scatter
            || total_run_bytes >= PARALLEL_COPY_MIN_BYTES
            || (moves >= PARALLEL_COPY_MIN_RUNS && total_run_bytes >= PARALLEL_COPY_SMALL_BYTES))
}

/// Slices large copy runs into [`COPY_TASK_BYTES`] pieces and packs smaller runs
/// into contiguous task ranges `(piece_start, piece_end)` of ~[`COPY_TASK_BYTES`]
/// so parallel workers fill upload memory concurrently without fine-grained
/// claiming overhead.
fn pack_copy_tasks_into(
    moves: &[(usize, usize, usize)],
    pieces: &mut Vec<(usize, usize, usize)>,
    tasks: &mut Vec<(usize, usize)>,
) {
    pieces.clear();
    tasks.clear();
    pieces.reserve(moves.len());
    let mut task_start = 0usize;
    let mut task_bytes = 0usize;
    for &(mut from, mut to, mut len) in moves {
        while len > COPY_TASK_BYTES {
            if task_bytes > 0 {
                tasks.push((task_start, pieces.len()));
                task_start = pieces.len();
                task_bytes = 0;
            }
            pieces.push((from, to, COPY_TASK_BYTES));
            tasks.push((task_start, pieces.len()));
            task_start = pieces.len();
            from += COPY_TASK_BYTES;
            to += COPY_TASK_BYTES;
            len -= COPY_TASK_BYTES;
        }
        if len > 0 {
            if task_bytes > 0 && task_bytes + len > COPY_TASK_BYTES {
                tasks.push((task_start, pieces.len()));
                task_start = pieces.len();
                task_bytes = 0;
            }
            pieces.push((from, to, len));
            task_bytes += len;
        }
    }
    if task_start < pieces.len() {
        tasks.push((task_start, pieces.len()));
    }
}

#[cfg(test)]
fn pack_copy_tasks(moves: &[(usize, usize, usize)]) -> (Vec<(usize, usize, usize)>, Vec<(usize, usize)>) {
    let mut pieces = Vec::new();
    let mut tasks = Vec::new();
    pack_copy_tasks_into(moves, &mut pieces, &mut tasks);
    (pieces, tasks)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlanSummary {
    used: u64,
    total_run_bytes: u64,
    total_pair_words: u64,
}

/// Plans flattened long runs and short-word scatter chunks across dirty copies
/// into reusable buffers without per-copy `Vec` allocations.
fn plan_dirty_ranges<'a>(
    dirty_ranges: impl ExactSizeIterator<Item = &'a [(usize, usize)]>,
    plan: &mut PlanBuffers,
    chunk_plans: &mut Vec<(usize, usize, usize, u64)>,
) -> PlanSummary {
    plan.copies.clear();
    plan.runs.clear();
    chunk_plans.clear();
    plan.copies.reserve(dirty_ranges.len());
    let mut at = 0u64;
    let mut total_run_bytes = 0u64;
    let mut total_pair_words = 0u64;
    for (dirty_idx, ranges) in dirty_ranges.enumerate() {
        let runs_start = plan.runs.len();
        let mut words = 0usize;
        let mut chunk_start = 0usize;
        let mut chunk_words = 0usize;
        let mut chunk_rel_words = 0usize;
        for (idx, &(a, b)) in ranges.iter().enumerate() {
            let len = b - a;
            if short(a, len) {
                let w = len / 4;
                words += w;
                chunk_words += w;
            } else {
                plan.runs.push((a, at, len));
                at += (len as u64).next_multiple_of(16);
                total_run_bytes += len as u64;
            }
            if idx + 1 - chunk_start == RUNS_AT_A_TIME || idx + 1 == ranges.len() {
                if chunk_words > 0 {
                    chunk_plans.push((dirty_idx, chunk_start, idx + 1, (chunk_rel_words * 8) as u64));
                    chunk_rel_words += chunk_words;
                    chunk_words = 0;
                }
                chunk_start = idx + 1;
            }
        }
        let runs_len = plan.runs.len() - runs_start;
        total_pair_words += words as u64;
        plan.copies.push(Copy { runs_start, runs_len, pairs: (at, words as u32), extra: (0, 0) });
        at += (words as u64 * 8).next_multiple_of(16);
    }
    PlanSummary {
        used: at,
        total_run_bytes,
        total_pair_words,
    }
}

/// `DARNER_SEND_ONEPASS`: before the submission's refreshes (after its
/// write-watch asking), the send memory they write into.
pub(super) fn onepass_open(host: &Host) {
    onepass::open(host);
}

/// Takes what `dirty` sends up out of the CPU sides (with
/// `DARNER_SEND_ONEPASS`, what the refreshes did not write into the send
/// memory already: [`onepass::take`]).
pub(super) fn take(host: &Host, dirty: &[(std::sync::Arc<Shadow>, crate::shadow::DirtyRanges)]) -> Option<Own> {
    match crate::shadow::onepass::mode() {
        crate::shadow::onepass::Mode::Off => take_two(host, dirty),
        mode => onepass::take(host, dirty, mode),
    }
}

/// [`take`] as before: out of the CPU sides, all of it.
fn take_two(host: &Host, dirty: &[(std::sync::Arc<Shadow>, crate::shadow::DirtyRanges)]) -> Option<Own> {
    let began = std::time::Instant::now();
    pass(host)?;
    let mut scratch = TakeScratchGuard::take();
    let mut plan = PlanBuffers::take();
    // Runs of whole words of the copy: only those are pairs. (A byte beside
    // them in a word may be the card's.)
    let summary = plan_dirty_ranges(dirty.iter().map(|(_, ranges)| ranges.as_slice()), &mut plan, &mut scratch.0.chunk_plans);
    if summary.used == 0 {
        return None;
    }
    // Past the most: in pieces, through memory of the largest one's size.
    let pieces = match most() {
        Some(budget) if summary.used > budget && may_cut(host) => cut(dirty.iter().map(|(_, ranges)| ranges.as_slice()), budget),
        _ => Vec::new(),
    };
    if pieces.len() > 1 {
        let size = pieces.iter().map(|p| p.used).max().unwrap_or(summary.used);
        let memory = memory(host, size)?;
        let mut own = Own { memory, plan, used: 0, copying: std::sync::Mutex::new(None) };
        let waited = own.in_pieces(host, dirty, &pieces, &mut scratch.0);
        // (The card's time is said apart, in the sweep's line.)
        STATS[3].fetch_add(began.elapsed().saturating_sub(waited).as_micros() as u64, Ordering::Relaxed);
        return Some(own);
    }
    let memory = memory(host, summary.used)?;
    // SAFETY: the memory has room for the plan, which is of `dirty`'s
    // ranges, inside their copies.
    let copying = unsafe {
        fill(&plan, summary, &mut scratch.0, &|i| dirty[i].1.as_slice(), &|i| side(&dirty[i].0), memory.data, beside())
    };
    STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    Some(Own { memory, plan, used: summary.used, copying: std::sync::Mutex::new(copying) })
}

/// Where [`fill`] takes a copy's bytes from: its CPU side's address, and the
/// copy itself if it keeps no mirror (`crate::shadow::no_mirror`), whose
/// bytes are then read out of title memory.
fn side(shadow: &Shadow) -> (usize, Option<&Shadow>) {
    (shadow.card_data() as usize, shadow.mirrorless().then_some(shadow))
}

/// Fills send memory at `into` with what `plan` sends (`summary`, its
/// summary; `scratch.chunk_plans`, its pieces of pair work): copy `i`'s long
/// runs, and its short runs among `ranges(i)` (the ranges the plan was made
/// from) as pairs, out of its CPU side (`side(i)`, [`side`]). With `beside`,
/// the long runs are left to the kept threads, and what comes back waits
/// for them.
///
/// # Safety
/// `into` has room for `summary.used` bytes; each copy's ranges lie inside
/// it, and its CPU side (or title memory) is mapped for them.
unsafe fn fill<'r>(
    plan: &PlanBuffers,
    summary: PlanSummary,
    scratch: &mut TakeScratch,
    ranges: &(dyn Fn(usize) -> &'r [(usize, usize)] + Sync),
    side: &(dyn Fn(usize) -> (usize, Option<&'r Shadow>) + Sync),
    into: usize,
    beside: bool,
) -> Option<crate::shadow::Beside> {
    let TakeScratch { chunk_plans, moves, copy_pieces, copy_tasks } = scratch;
    // (Empty from `take_two`'s guard; not after a piece, `Own::in_pieces`.)
    moves.clear();
    moves.reserve(plan.runs.len());
    // Runs of copies that keep no mirror (`crate::shadow::no_mirror`): taken
    // out of title memory, here and now, as the mirror's would have been.
    let mut from_title = 0u64;
    for (i, copy) in plan.copies.iter().enumerate() {
        let copy_runs = plan.copy_runs(copy);
        if !copy_runs.is_empty() {
            let (from, title) = side(i);
            if let Some(shadow) = title {
                for &(a, to, n) in copy_runs {
                    // SAFETY: the run lies inside the copy, and the memory has
                    // room for every run.
                    unsafe { shadow.read_side(a, (into + to as usize) as *mut u8, n) };
                    from_title += n as u64;
                }
                continue;
            }
            moves.extend(copy_runs.iter().map(|&(a, to, n)| (from + a, into + to as usize, n)));
        }
    }
    if from_title != 0 {
        crate::shadow::sent_from_title(from_title);
    }
    let chunk_plans = &*chunk_plans;
    let copies = &plan.copies;
    let run_scatter = |i: usize| {
        let (dirty_idx, start, end, rel_bytes) = chunk_plans[i];
        let (from, title) = side(dirty_idx);
        let to = into + copies[dirty_idx].pairs.0 as usize + rel_bytes as usize;
        let mut to = to as *mut [u32; 2];
        for &(a, b) in ranges(dirty_idx)[start..end].iter().filter(|&&(a, b)| short(a, b - a)) {
            if let Some(shadow) = title {
                // Out of title memory (`crate::shadow::no_mirror`).
                let mut words = [0u8; SHORT];
                // SAFETY: the run lies inside the copy and is at most `SHORT` bytes.
                unsafe { shadow.read_side(a, words.as_mut_ptr(), b - a) };
                for offset in (a..b).step_by(4) {
                    let k = offset - a;
                    let word = u32::from_le_bytes([words[k], words[k + 1], words[k + 2], words[k + 3]]);
                    // SAFETY: inside the memory, which has room for every pair.
                    unsafe {
                        to.write([offset as u32, word]);
                        to = to.add(1);
                    }
                }
                continue;
            }
            for offset in (a..b).step_by(4) {
                // SAFETY: inside the copy's mapping (its CPU side, which
                // the thread that asked, and waits, alone writes in these
                // ranges) and inside the memory, which has room for every
                // pair, a piece of work's behind the last one's.
                unsafe {
                    let word = ((from + offset) as *const u32).read_unaligned();
                    to.write([offset as u32, word]);
                    to = to.add(1);
                }
            }
        }
    };
    STATS[0].fetch_add(summary.total_run_bytes, Ordering::Relaxed);
    STATS[1].fetch_add(moves.len() as u64, Ordering::Relaxed);
    let parallelize_copies = parallel_copy_work(beside, moves.len(), summary.total_run_bytes, !chunk_plans.is_empty());
    let mut copying = None;
    if parallelize_copies {
        pack_copy_tasks_into(moves, copy_pieces, copy_tasks);
        let copy_pieces = &*copy_pieces;
        let copy_tasks = &*copy_tasks;
        let n_scatter = chunk_plans.len();
        let total_tasks = n_scatter + copy_tasks.len();
        let one = |i: usize| {
            if i < n_scatter {
                run_scatter(i);
            } else {
                let (lo, hi) = copy_tasks[i - n_scatter];
                for &(from, to, len) in &copy_pieces[lo..hi] {
                    // SAFETY: disjoint non-overlapping destination slices in
                    // the memory at `into` and read-only CPU-side source mappings.
                    unsafe { std::ptr::copy_nonoverlapping(from as *const u8, to as *mut u8, len) };
                }
            }
        };
        if total_tasks > 1 {
            crate::land::each_under(total_tasks, &one);
        } else if total_tasks == 1 {
            one(0);
        }
    } else {
        if !chunk_plans.is_empty() {
            if chunk_plans.len() > 1 {
                crate::land::each_under(chunk_plans.len(), &run_scatter);
            } else {
                run_scatter(0);
            }
        }
        if beside {
            copying = Some(crate::shadow::copy_beside(std::mem::take(moves)));
        } else {
            for &(from, to, len) in moves.iter() {
                // SAFETY: inside the CPU-side mapping and the memory at `into`.
                unsafe { std::ptr::copy_nonoverlapping(from as *const u8, to as *mut u8, len) };
            }
        }
    }
    STATS[2].fetch_add(summary.total_pair_words, Ordering::Relaxed);
    copying
}

impl Own {
    /// Used extent, including the packed scatter pairs, for the copy queue
    /// (the long runs copied first, [`Own::copied`]).
    pub(super) fn source(&self) -> (&ID3D12Resource, u64) {
        self.copied();
        (&self.memory.buffer, self.used)
    }

    /// Waits for the long runs still being copied into the memory; its time
    /// is counted with taking them.
    pub(super) fn copied(&self) {
        let copying = self.copying.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(copying) = copying {
            let began = std::time::Instant::now();
            copying.join();
            STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }

    /// With [`most`], what `take_two` does for a submission cut into `pieces`
    /// (more than one): each in turn is taken into the memory; each but the
    /// last goes to the queue on [`Ahead`]'s list at once, and the card is
    /// waited for until it has copied it out; the last is left in the memory
    /// for the list the caller records later ([`Own::record`], from
    /// `Host::card_record`), as the whole would have been.
    ///
    /// Order. The pieces are disjoint (each byte of each copy's dirty ranges
    /// is in one), so their order among themselves does not matter, and all
    /// go to the queue ahead of the last piece's list, so ahead of the hash
    /// passes it records and of the submission's own lists. What must be on
    /// the queue before them is what was before the whole: every submission
    /// prepared earlier. One thread prepares, holding the submission lock;
    /// with `DARNER_SUBMIT_SPLIT` (or `DARNER_PRESENT_SENT`) those prepared
    /// earlier may still be waiting for the thread that sends, so they are
    /// sent first ([`wait_sent`], under that lock, as for a submission not
    /// published); without it every one is on the queue already. Nothing else
    /// that writes these copies goes to the queue meanwhile: other submissions
    /// wait for the lock, the relay's fetches go to the copy queue (or wait
    /// for the queue's order, which the caller holds with the relay).
    ///
    /// Hashes. With `DARNER_SUBMIT_SPLIT=2` the last piece's list is recorded
    /// later by the thread that sends, with the hashes the take saw
    /// (`split2`, case 4), as the whole's was. That list hashes again every
    /// range of `dirty` whose copy has hashes, the earlier pieces' too, behind
    /// them on the queue; a copy whose ranges all went in earlier pieces is in
    /// the common state at its start, as one with nothing sent is. The
    /// pieces' own lists make no hashes and leave nothing in a read state
    /// (`hashed` is false): no compare follows on them, and buffers are in
    /// the common state again behind each.
    ///
    /// Bytes. All are taken here, on the thread that takes, before it writes
    /// a CPU side again, as the whole was; those of a copy that keeps no
    /// mirror out of title memory, piece by piece, at the same point of the
    /// preparing (after this submission's refreshes, before the next one's).
    /// The landing thread's merges (`Shadow::card_merge_relay`) leave alone
    /// what sends numbered after their fetch took, which is all of this one's
    /// (one number for every piece, noted at `shadow::card_dirty`).
    ///
    /// Waits. The card has nothing queued that waits on what this thread
    /// holds: of the drawing queue's waits, residency's fence (`before_send`)
    /// is Windows', the late fills' thread waits for the card alone, the copy
    /// queue's copies (`upq`) for nothing of ours, and the fills made beside
    /// wait for landings, which with `DARNER_RELAY_COPY=1` (which they need)
    /// and its copy queue take no lock of the caller's ([`may_cut`]); the
    /// thread that sends takes neither the submission lock nor the queue's
    /// order.
    ///
    /// Returns the time this thread waited for the card.
    fn in_pieces(
        &mut self,
        host: &Host,
        dirty: &[(std::sync::Arc<Shadow>, crate::shadow::DirtyRanges)],
        pieces: &[Piece],
        scratch: &mut TakeScratch,
    ) -> std::time::Duration {
        wait_sent();
        let mut guard = AHEAD.lock().unwrap_or_else(|e| e.into_inner());
        let Some(Some(ahead)) = guard.as_mut() else {
            fail(format_args!("a submission's sends in pieces with no list to send them (DARNER_SEND_MOST_MB)"));
        };
        let mut waited = std::time::Duration::ZERO;
        for (n, piece) in pieces.iter().enumerate() {
            let summary = plan_dirty_ranges(piece.copies(), &mut self.plan, &mut scratch.chunk_plans);
            // SAFETY: the memory was made for the largest piece; the piece's
            // ranges are some of `dirty`'s, inside their copies.
            let left = unsafe {
                fill(&self.plan, summary, scratch, &|i| piece.of(i), &|i| side(&dirty[i].0), self.memory.data, false)
            };
            if let Some(left) = left {
                left.join();
            }
            self.used = summary.used;
            if n + 1 == pieces.len() {
                break;
            }
            // SAFETY: our list, whose last run finished (each is waited
            // for); the memory holds this piece, and the buffers are the
            // caller's (live, ranges inside them).
            let sent = unsafe {
                (|| -> windows::core::Result<()> {
                    ahead.allocator.Reset()?;
                    ahead.list.Reset(&ahead.allocator, None)?;
                    self.record(host, &ahead.list, dirty, |_| false, None, |_| false);
                    ahead.list.Close()?;
                    before_send(&host.queue);
                    host.queue.ExecuteCommandLists(&[Some(ahead.list.cast()?)]);
                    ahead.value += 1;
                    host.queue.Signal(&ahead.fence, ahead.value)?;
                    let waiting = std::time::Instant::now();
                    // (No event: returns once the card is there.)
                    ahead.fence.SetEventOnCompletion(ahead.value, HANDLE::default())?;
                    waited += waiting.elapsed();
                    Ok(())
                })()
            };
            if let Err(e) = sent {
                fail(format_args!("a piece of a submission's sends could not go to the card ({e}) (DARNER_SEND_MOST_MB)"));
            }
        }
        PIECES[0].fetch_add(1, Ordering::Relaxed);
        PIECES[1].fetch_add(pieces.len() as u64, Ordering::Relaxed);
        PIECES[2].fetch_add(pieces.iter().map(|p| p.used).sum(), Ordering::Relaxed);
        PIECES[3].fetch_add(waited.as_micros() as u64, Ordering::Relaxed);
        PIECES[4].fetch_max(self.memory.size, Ordering::Relaxed);
        waited
    }

    /// Records the sends into `list`; the copies that `looked` says are in
    /// `COPY_DEST`, the others in the common state. Those with a "before" are
    /// left readable by compute shaders.
    ///
    /// # Safety
    /// An open list of ours, whose compute state is set anew behind this.
    pub(super) unsafe fn record(
        &self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, crate::shadow::DirtyRanges)],
        looked: impl Fn(&Shadow) -> bool,
        from: Option<&ID3D12Resource>,
        hashed: impl Fn(&Shadow) -> bool,
    ) {
        let source = from.unwrap_or(&self.memory.buffer);
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let write = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        let mut scratch = RecordScratchGuard::take();
        let (first, last) = (&mut scratch.0.first, &mut scratch.0.last);
        for ((shadow, _), copy) in dirty.iter().zip(&self.plan.copies) {
            let copy_runs = self.plan.copy_runs(copy);
            for &(a, from, n) in copy_runs {
                // SAFETY: the caller's; live buffers, ranges inside them.
                { let _m = crate::marks::copy(list, "ours: send, buffer refresh"); unsafe { list.CopyBufferRegion(&shadow.buffer, a as u64, source, from, n as u64) }; }
            }
            let mut state = (looked(shadow) || !copy_runs.is_empty()).then_some(dest);
            if copy.has_pairs() {
                if let Some(was) = state {
                    first.push(transition(&shadow.buffer, was, write));
                }
                state = Some(write);
            }
            // (`hashed`: whether the copy's hashes are made, as the caller
            // was told when the sends were taken: `crate::host::split2`.)
            let hashed = hashed(shadow);
            if let Some(was) = state
                && hashed
                && (!copy_runs.is_empty() || copy.has_pairs())
            {
                last.push(transition(&shadow.buffer, was, read));
            }
        }
        // SAFETY: the caller's; live objects.
        unsafe {
            if !first.is_empty() {
                crate::barstat::rb(list, first);
            }
            if let Some(pass) = pass(host)
                && self.plan.copies.iter().any(Copy::has_pairs)
            {
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                list.SetComputeRootShaderResourceView(1, source.GetGPUVirtualAddress());
                for ((shadow, _), copy) in dirty.iter().zip(&self.plan.copies).filter(|(_, c)| c.has_pairs()) {
                    list.SetComputeRootUnorderedAccessView(2, shadow.buffer_gpu());
                    const MOST: u32 = 64 * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
                    let (first, more) = (copy.extra.0 as usize, copy.extra.1 as usize);
                    // (The refreshes' pairs touch none of the others' words.)
                    for &(at, words) in std::iter::once(&copy.pairs).chain(&self.plan.extra[first..first + more]) {
                        let mut done = 0;
                        while done < words {
                            let n = (words - done).min(MOST);
                            let constants = [at as u32 + done * 8, n];
                            list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                            list.Dispatch(n.div_ceil(64), 1, 1);
                            done += n;
                        }
                    }
                }
            }
            if !last.is_empty() {
                crate::barstat::rb(list, last);
            }
        }
    }

    /// `DARNER_SPLIT_CHECK=1` ([`super::split2::check`]): the bytes this
    /// submission sends, as they are now (when it is prepared), to be
    /// compared with what the card is given ([`Own::changed_since`]). Up to
    /// 64 MiB; a bigger send is not checked.
    pub(super) fn seal(&self) -> Option<Vec<u8>> {
        self.copied();
        let used = usize::try_from(self.used).ok().filter(|&n| n <= 64 << 20)?;
        // SAFETY: the memory's mapping, `used` bytes of it written by the take.
        Some(unsafe { std::slice::from_raw_parts(self.memory.data as *const u8, used) }.to_vec())
    }

    /// Of [`Own::seal`]'s bytes: the first that is no longer as it was, as
    /// the copy of `dirty` it goes to (its index) and the offset in that copy
    /// (for a pair: the word it stores); and how many bytes differ.
    pub(super) fn changed_since(
        &self,
        sealed: &[u8],
        dirty: &[(std::sync::Arc<Shadow>, crate::shadow::DirtyRanges)],
    ) -> Option<(Option<(usize, usize)>, usize)> {
        // SAFETY: as in `seal`; the memory is the submission's until it has run.
        let now = unsafe { std::slice::from_raw_parts(self.memory.data as *const u8, sealed.len()) };
        let differ = super::split2::differing(sealed, now)?;
        let first = differ.0 as u64;
        let mut at = None;
        for (i, copy) in self.plan.copies.iter().enumerate().take(dirty.len()) {
            if let Some(&(a, from, _)) = self.plan.copy_runs(copy).iter().find(|&&(_, from, n)| (from..from + n as u64).contains(&first)) {
                at = Some((i, a + (first - from) as usize));
                break;
            }
            let pairs = std::iter::once(&copy.pairs).chain(&self.plan.extra[copy.extra.0 as usize..(copy.extra.0 + copy.extra.1) as usize]);
            for &(p, words) in pairs {
                if (p..p + u64::from(words) * 8).contains(&first) {
                    let pair = ((first - p) / 8 * 8 + p) as usize;
                    let word = sealed.get(pair..pair + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                    at = Some((i, word as usize));
                }
            }
            if at.is_some() {
                break;
            }
        }
        Some((at, differ.1))
    }

    /// The memory, to be kept until the submission has run.
    pub(super) fn memory(self) -> Memory {
        self.copied();
        self.memory
    }
}

#[cfg(test)]
mod tests {
    use super::{
        COPY_TASK_BYTES, PARALLEL_COPY_MIN_BYTES, PARALLEL_COPY_MIN_RUNS, PARALLEL_COPY_SMALL_BYTES,
        pack_copy_tasks, parallel_copy_work,
    };

    #[test]
    fn parallel_copy_threshold_requires_multiple_tasks() {
        assert!(!parallel_copy_work(
            false,
            PARALLEL_COPY_MIN_RUNS,
            COPY_TASK_BYTES as u64,
            false
        ));
        assert!(parallel_copy_work(
            false,
            PARALLEL_COPY_MIN_RUNS,
            PARALLEL_COPY_SMALL_BYTES,
            false
        ));
        assert!(!parallel_copy_work(
            false,
            PARALLEL_COPY_MIN_RUNS - 1,
            PARALLEL_COPY_SMALL_BYTES,
            false
        ));
        assert!(parallel_copy_work(false, 1, PARALLEL_COPY_MIN_BYTES, false));
        assert!(parallel_copy_work(false, 1, 0, true));
        assert!(!parallel_copy_work(true, PARALLEL_COPY_MIN_RUNS, u64::MAX, true));
    }

    #[test]
    fn pack_copy_tasks_splits_large_and_groups_small() {
        let moves = vec![
            (0x1000, 0x2000, 4096),
            (0x3000, 0x4000, 8192),
            (0x10_0000, 0x20_0000, COPY_TASK_BYTES * 2 + 5000),
            (0x90_0000, 0xa0_0000, 1024),
        ];
        let (pieces, tasks) = pack_copy_tasks(&moves);
        assert!(tasks.len() >= 3);
        let mut covered = 0usize;
        let mut reconstructed = Vec::new();
        for &(lo, hi) in &tasks {
            assert!(lo < hi);
            assert_eq!(lo, covered);
            covered = hi;
            for &p in &pieces[lo..hi] {
                reconstructed.push(p);
            }
        }
        assert_eq!(covered, pieces.len());
        let expected_bytes: usize = moves.iter().map(|m| m.2).sum();
        let actual_bytes: usize = reconstructed.iter().map(|m| m.2).sum();
        assert_eq!(actual_bytes, expected_bytes);
        // Verify contiguous reconstruction of the large split move
        assert_eq!(reconstructed[2], (0x10_0000, 0x20_0000, COPY_TASK_BYTES));
        assert_eq!(reconstructed[3], (0x10_0000 + COPY_TASK_BYTES, 0x20_0000 + COPY_TASK_BYTES, COPY_TASK_BYTES));
        assert_eq!(reconstructed[4], (0x10_0000 + COPY_TASK_BYTES * 2, 0x20_0000 + COPY_TASK_BYTES * 2, 5000));
    }

    #[test]
    fn pack_copy_tasks_handles_empty_exact_and_zero_length() {
        let (pieces, tasks) = pack_copy_tasks(&[]);
        assert!(pieces.is_empty());
        assert!(tasks.is_empty());

        let (pieces, tasks) = pack_copy_tasks(&[(0x1000, 0x2000, 0), (0x3000, 0x4000, 0)]);
        assert!(pieces.is_empty());
        assert!(tasks.is_empty());

        let (pieces, tasks) = pack_copy_tasks(&[
            (0x1000, 0x2000, 0),
            (0x10_0000, 0x20_0000, COPY_TASK_BYTES),
            (0x30_0000, 0x40_0000, 0),
        ]);
        assert_eq!(pieces, vec![(0x10_0000, 0x20_0000, COPY_TASK_BYTES)]);
        assert_eq!(tasks, vec![(0, 1)]);
    }

    use super::*;
    use std::collections::VecDeque;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    /// What [`kept`] allows on a large host.
    const CAP: u64 = 768 * MIB;

    /// A line that keeps `wanted` and the hot floor, with `need` and `room`.
    fn line(wanted: [u32; CLASSES], need: u64, room: u64) -> Line {
        Line { wanted, need, floor: HOT_FLOOR, room }
    }

    /// The spares' sizes `line` leaves, as [`trim`] decides it.
    fn trimmed(spare: Vec<u64>, line: &Line) -> Vec<u64> {
        let stay = staying(&spare, line);
        spare.into_iter().zip(stay).filter(|&(_, stays)| stays).map(|(size, _)| size).collect()
    }

    /// A sweep that needed `need` bytes at once, had `out` in use at the
    /// sweep, and of the classes of `most` as many.
    fn sweep(need: u64, out: u64, most: &[(u64, u32)]) -> Sweep {
        let mut sweep = Sweep { need, out, ..Sweep::default() };
        for &(size, n) in most {
            sweep.most[class(size)] = n;
        }
        sweep
    }

    /// Of the classes of `sizes`, one each.
    fn one_of_each(sizes: &[u64]) -> [u32; CLASSES] {
        let mut wanted = [0; CLASSES];
        for &size in sizes {
            wanted[class(size)] = 1;
        }
        wanted
    }

    #[test]
    fn send_memory_classes_are_doubles_from_8_mib() {
        assert_eq!(class(0), 0);
        assert_eq!(class(LEAST), 0);
        assert_eq!(class(16 * MIB - 1), 0);
        assert_eq!(class(16 * MIB), 1);
        assert_eq!(class(64 * MIB), 3);
        // One made in steps is of the double below it.
        assert_eq!(class(192 * MIB), class(128 * MIB));
        assert_eq!(class(2 * GIB), CLASSES - 2);
        assert_eq!(class(4 * GIB), CLASSES - 1);
        assert_eq!(class(u64::MAX), CLASSES - 1);
        // Which spare `memory` takes.
        assert_eq!(fit([64 * MIB, 16 * MIB, 32 * MIB].into_iter(), 12 * MIB), Some(1));
        assert_eq!(fit([8 * MIB].into_iter(), 12 * MIB), None);
    }

    #[test]
    fn send_memory_is_made_by_doubles_then_in_steps_then_at_its_own_size() {
        assert_eq!(made_for(1), LEAST);
        assert_eq!(made_for(30 * MIB), 32 * MIB);
        assert_eq!(made_for(STEP), STEP);
        assert_eq!(made_for(STEP + 1), 2 * STEP);
        assert_eq!(made_for(100 * MIB), 128 * MIB);
        assert_eq!(made_for(BIG), BIG);
        // Past `BIG` (never kept): its own size, in 64 KiB steps; by doubles
        // these were 512 MiB and 4 GiB.
        assert_eq!(made_for(257 * MIB), 257 * MIB);
        assert_eq!(made_for(257 * MIB + 1), 257 * MIB + (64 << 10));
        assert_eq!(made_for(2112 * MIB), 2112 * MIB);
        assert!(made_for(2 * GIB + 1) < 4 * GIB);
        // Up to `BIG`, less than a step more than asked for from the step on.
        for size in [65 * MIB, 200 * MIB + 1, BIG - 1] {
            assert!(made_for(size) >= size && made_for(size) - size < STEP, "{size}");
        }
    }

    #[test]
    fn in_use_counts_the_most_at_once_between_sweeps() {
        let used = InUse::new();
        used.lend(32 * MIB, 32 * MIB);
        used.lend(32 * MIB, 32 * MIB);
        // A small request in a big spare: of the spare's class, its own need.
        used.lend(128 * MIB, 8 * MIB);
        used.back(32 * MIB, 32 * MIB);
        used.back(32 * MIB, 32 * MIB);
        used.lend(32 * MIB, 32 * MIB);
        assert_eq!(used.roll(), sweep(72 * MIB, 40 * MIB, &[(32 * MIB, 2), (128 * MIB, 1)]));
        // Still in use at the sweep: counted in the next one too.
        assert_eq!(used.roll(), sweep(40 * MIB, 40 * MIB, &[(32 * MIB, 1), (128 * MIB, 1)]));
        used.back(32 * MIB, 32 * MIB);
        used.back(128 * MIB, 8 * MIB);
        // More given back than lent does not wrap.
        used.back(128 * MIB, 8 * MIB);
        assert_eq!(used.roll(), sweep(40 * MIB, 0, &[(32 * MIB, 1), (128 * MIB, 1)]));
        assert_eq!(used.roll(), Sweep::default());
    }

    #[test]
    fn the_window_wants_the_most_of_each_class_in_its_sweeps() {
        let mut seen = VecDeque::new();
        let a = sweep(0, 0, &[(8 * MIB, 3), (32 * MIB, 1)]);
        let b = sweep(0, 0, &[(8 * MIB, 1), (64 * MIB, 2)]);
        remember(&mut seen, a, 2);
        remember(&mut seen, b, 2);
        let w = wanted(&seen);
        assert_eq!((w[0], w[2], w[3]), (3, 1, 2));
        // The oldest sweep falls out.
        remember(&mut seen, Sweep::default(), 2);
        let w = wanted(&seen);
        assert_eq!((w[0], w[2], w[3]), (1, 0, 2));
        // No window (`DARNER_SEND_KEEP_SECONDS=0`): nothing is wanted.
        let mut none = VecDeque::new();
        remember(&mut none, a, 0);
        assert_eq!(wanted(&none), [0; CLASSES]);
        assert_eq!(wanted(&VecDeque::new()), [0; CLASSES]);
    }

    #[test]
    fn the_trim_line_keeps_what_the_window_used_and_scales_only_the_rest_by_free_ram() {
        assert_eq!(room(CAP, 8 * GIB), CAP);
        assert_eq!(room(CAP, 32 * GIB), CAP);
        assert_eq!(room(CAP, 2 * GIB), 192 * MIB);
        assert_eq!(room(CAP, 0), 0);
        let walk = [(32 * MIB, 2), (16 * MIB, 2), (8 * MIB, 2)];
        let seen: VecDeque<_> =
            [sweep(112 * MIB, 56 * MIB, &walk), sweep(560 * MIB, 0, &[(128 * MIB, 1)]), sweep(112 * MIB, 56 * MIB, &walk)]
                .into_iter()
                .collect();
        let mut wanted = [0; CLASSES];
        for (size, n) in walk {
            wanted[class(size)] = n;
        }
        wanted[class(128 * MIB)] = 1;
        // The window's busiest moment less what is in use at the sweep, and of
        // each class the most at once: the same whatever RAM is free.
        assert_eq!(trim_line(false, &seen, 2 * GIB, CAP), line(wanted, 504 * MIB, 192 * MIB));
        assert_eq!(trim_line(false, &seen, 0, CAP), line(wanted, 504 * MIB, 0));
        assert_eq!(trim_line(false, &seen, 16 * GIB, 128 * MIB), line(wanted, 504 * MIB, 128 * MIB));
        // Nothing seen: the hot floor alone. Critical commit: nothing.
        assert_eq!(trim_line(false, &VecDeque::new(), 16 * GIB, CAP), line([0; CLASSES], 0, 0));
        assert_eq!(trim_line(true, &seen, 16 * GIB, CAP), Line { wanted: [0; CLASSES], need: 0, floor: 0, room: 0 });
    }

    #[test]
    fn a_trim_keeps_what_was_in_use_lately_whatever_ram_is_free() {
        let mut wanted = [0; CLASSES];
        wanted[class(64 * MIB)] = 1;
        wanted[class(32 * MIB)] = 1;
        wanted[class(8 * MIB)] = 1;
        // One of each wanted (104 MiB, past the floor), with no room: nothing
        // more.
        let sizes = [32 * MIB, 64 * MIB, 8 * MIB, 32 * MIB, 16 * MIB, 8 * MIB];
        assert_eq!(staying(&sizes, &line(wanted, 0, 0)), [true, true, true, false, false, false]);
        // What was wanted is under the floor: the smallest others fill it.
        let small = one_of_each(&[8 * MIB]);
        assert_eq!(staying(&[16 * MIB, 8 * MIB, 8 * MIB], &line(small, 0, 0)), [false, true, true]);
        // More wanted than there are: all stay.
        let mut many = [0; CLASSES];
        many[class(32 * MIB)] = 5;
        assert_eq!(staying(&[32 * MIB, 32 * MIB], &line(many, 0, 0)), [true, true]);
        // Of one class the biggest stays first (one made in steps is of the
        // class below it).
        assert_eq!(staying(&[128 * MIB, 192 * MIB], &line(one_of_each(&[128 * MIB]), 0, 0)), [false, true]);
        // Short of what the window needed at once: the smallest others until
        // the spares are at least that.
        let sizes = [64 * MIB, 32 * MIB, 16 * MIB, 8 * MIB];
        assert_eq!(staying(&sizes, &line(small, 40 * MIB, 0)), [false, true, true, true]);
        // Beyond that, the smallest others within the room the free RAM gives.
        assert_eq!(staying(&sizes, &line(small, 0, 40 * MIB)), [false, false, true, true]);
        assert_eq!(staying(&sizes, &line(small, 0, CAP)), [true; 4]);
    }

    #[test]
    fn with_nothing_in_use_lately_a_trim_is_the_hot_floor_of_158d3177() {
        // The rule before: the biggest go while more than the floor is kept.
        fn before(mut spare: Vec<u64>, floor: u64) -> Vec<u64> {
            spare.sort_by_key(|&s| std::cmp::Reverse(s));
            while spare.iter().sum::<u64>() > floor && !spare.is_empty() {
                spare.remove(0);
            }
            spare
        }
        let nothing = trim_line(false, &VecDeque::new(), 16 * GIB, CAP);
        for spare in [vec![64 * MIB, 32 * MIB, 16 * MIB, 8 * MIB], vec![8 * MIB; 5], vec![16 * MIB, 8 * MIB], vec![32 * MIB], vec![]] {
            let mut now = trimmed(spare.clone(), &nothing);
            now.sort_by_key(|&s| std::cmp::Reverse(s));
            assert_eq!(now, before(spare, HOT_FLOOR));
        }
    }

    #[test]
    fn critical_commit_lets_every_spare_go_and_free_ram_governs_only_the_rest() {
        let seen: VecDeque<_> = [sweep(32 * MIB, 0, &[(32 * MIB, 1)])].into_iter().collect();
        assert!(trimmed(vec![32 * MIB, 8 * MIB], &trim_line(true, &seen, 16 * GIB, CAP)).is_empty());
        // Not critical: the one in use lately stays whatever RAM is free; the
        // other only with room for it.
        assert_eq!(trimmed(vec![32 * MIB, 8 * MIB], &trim_line(false, &seen, 0, CAP)), [32 * MIB]);
        assert_eq!(trimmed(vec![32 * MIB, 8 * MIB], &trim_line(false, &seen, 16 * GIB, CAP)), [32 * MIB, 8 * MIB]);
    }

    /// A walk's frames: 30, 12 and 4 MB, the same every frame.
    const STEADY: &[&[u64]] = &[&[30 * MIB, 12 * MIB, 4 * MIB]];

    /// A walk's frames as they come: what each submission sends moves across
    /// the sizes made from frame to frame (a 34 MB send takes 64 MiB, a 9 MB
    /// one 16), and one frame in five sends 66 MB more (128 MiB).
    const JITTER: &[&[u64]] = &[
        &[34 * MIB, 12 * MIB, 4 * MIB],
        &[30 * MIB, 18 * MIB, 4 * MIB],
        &[30 * MIB, 12 * MIB, 6 * MIB, 66 * MIB],
        &[28 * MIB, 14 * MIB, 9 * MIB],
        &[33 * MIB, 12 * MIB, 4 * MIB],
    ];

    /// Seven seconds of a walk under pressure that never clears, as
    /// `memory`, `give_back` and the sweep's `tick` and `trim` do it, with
    /// `free` bytes of RAM free: 20 frames a second sending `frames` in turn,
    /// each frame's memory given back once `in_air` frames have taken theirs;
    /// the first frame of second 1 also sends `burst`. For each second: the
    /// send memories made, and the MiB of spares after its sweep.
    fn walk(sweeps: usize, in_air: usize, free: u64, frames: &[&[u64]], burst: &[u64]) -> (Vec<usize>, Vec<u64>) {
        let used = InUse::new();
        let mut seen = VecDeque::new();
        let mut spare: Vec<u64> = Vec::new();
        let mut air: VecDeque<Vec<(u64, u64)>> = VecDeque::new();
        let (mut made, mut kept) = (Vec::new(), Vec::new());
        for second in 0..7 {
            remember(&mut seen, used.roll(), sweeps);
            spare = trimmed(spare, &trim_line(false, &seen, free, CAP));
            kept.push(spare.iter().sum::<u64>() / MIB);
            let mut n = 0;
            for frame in 0..20 {
                let mut sends = frames[frame % frames.len()].to_vec();
                if second == 1 && frame == 0 {
                    sends.extend_from_slice(burst);
                }
                let mut taken = Vec::new();
                for size in sends {
                    let need = made_for(size);
                    let memory = match fit(spare.iter().copied(), size) {
                        Some(i) => spare.swap_remove(i),
                        None => {
                            n += 1;
                            need
                        }
                    };
                    if memory <= BIG {
                        used.lend(memory, need);
                    }
                    taken.push((memory, need));
                }
                air.push_back(taken);
                while air.len() >= in_air {
                    for (memory, need) in air.pop_front().unwrap_or_default() {
                        if memory > BIG {
                            continue;
                        }
                        used.back(memory, need);
                        spare.push(memory);
                        spare.sort_by_key(|&s| std::cmp::Reverse(s));
                        while spare.iter().sum::<u64>() > CAP {
                            spare.remove(0);
                        }
                    }
                }
            }
            made.push(n);
        }
        (made, kept)
    }

    #[test]
    fn under_pressure_that_never_clears_a_steady_frame_makes_nothing_again() {
        assert_eq!(walk(10, 1, 16 * GIB, STEADY, &[]), (vec![3, 0, 0, 0, 0, 0, 0], vec![0, 56, 56, 56, 56, 56, 56]));
        // Two frames in the air: twice as many, then nothing, with RAM free
        // or none.
        for free in [16 * GIB, 0] {
            assert_eq!(walk(10, 2, free, STEADY, &[]), (vec![6, 0, 0, 0, 0, 0, 0], vec![0, 56, 56, 56, 56, 56, 56]));
        }
        // `DARNER_SEND_KEEP_SECONDS=0`, the hot floor alone (158d3177): the
        // 32 and 16 MiB ones are made again every second.
        assert_eq!(walk(0, 1, 16 * GIB, STEADY, &[]).0, [3, 2, 2, 2, 2, 2, 2]);
        assert_eq!(walk(0, 2, 16 * GIB, STEADY, &[]).0, [6, 2, 2, 2, 2, 2, 2]);
    }

    /// The bench's case: 0.1-0.8 GB of RAM free in play, sends that move
    /// across sizes, three frames in the air. A line of bytes scaled by the
    /// free RAM made buffers again every second (524 in 300 s); what the
    /// window used, kept whatever RAM is free, makes nothing after the first
    /// second.
    #[test]
    fn with_no_ram_free_a_walk_whose_sends_move_makes_nothing_after_its_first_second() {
        for free in [0, 512 * MIB, 16 * GIB] {
            assert_eq!(walk(10, 3, free, JITTER, &[]), (vec![13, 0, 0, 0, 0, 0, 0], vec![0, 352, 352, 352, 352, 352, 352]));
        }
        // The hot floor alone: 4 made again every second.
        assert_eq!(walk(0, 3, 0, JITTER, &[]).0, [13, 4, 4, 4, 4, 4, 4]);
    }

    #[test]
    fn a_bursts_buffers_go_with_the_window_or_at_once_past_256_mib() {
        // 300 and 100 MB more in one frame: the 300 MB one at its own size,
        // let go as soon as its submission has run; the 128 MiB one stays
        // while its class was in use in the window (3 sweeps here), then goes
        // with no RAM free, and stays with room for it.
        let burst = [300 * MIB, 100 * MIB];
        assert_eq!(walk(3, 2, 0, STEADY, &burst), (vec![6, 2, 0, 0, 0, 0, 0], vec![0, 56, 184, 184, 184, 56, 56]));
        assert_eq!(walk(3, 2, 16 * GIB, STEADY, &burst), (vec![6, 2, 0, 0, 0, 0, 0], vec![0, 56, 184, 184, 184, 184, 184]));
        // A world load's 2112 MiB: made once, never kept.
        assert_eq!(walk(3, 2, 0, STEADY, &[2112 * MIB]), (vec![6, 1, 0, 0, 0, 0, 0], vec![0, 56, 56, 56, 56, 56, 56]));
    }

    #[test]
    fn what_a_scene_left_behind_goes_once_the_window_has_passed() {
        let used = InUse::new();
        let mut seen = VecDeque::new();
        used.lend(64 * MIB, 64 * MIB);
        used.lend(8 * MIB, 8 * MIB);
        used.back(64 * MIB, 64 * MIB);
        used.back(8 * MIB, 8 * MIB);
        let mut spare = vec![64 * MIB, 8 * MIB];
        let mut left = Vec::new();
        for _sweep in 0..4 {
            remember(&mut seen, used.roll(), 2);
            spare = trimmed(spare, &trim_line(false, &seen, 0, CAP));
            left.push(spare.len());
            // Only small sends from here.
            used.lend(8 * MIB, 8 * MIB);
            used.back(8 * MIB, 8 * MIB);
        }
        assert_eq!(left, [2, 2, 1, 1]);
    }

    type RefPlan = (Vec<(Vec<(usize, u64, usize)>, (u64, u32))>, Vec<(usize, usize, usize, u64)>, PlanSummary);

    fn reference_plan_dirty_ranges(dirty: &[Vec<(usize, usize)>]) -> RefPlan {
        let mut at = 0u64;
        let mut copies = Vec::with_capacity(dirty.len());
        let mut chunk_plans = Vec::new();
        let mut total_run_bytes = 0u64;
        let mut total_pair_words = 0u64;
        for (dirty_idx, ranges) in dirty.iter().enumerate() {
            let mut runs = Vec::new();
            let mut words = 0usize;
            let mut chunk_start = 0usize;
            let mut chunk_words = 0usize;
            let mut chunk_rel_words = 0usize;
            for (idx, &(a, b)) in ranges.iter().enumerate() {
                let len = b - a;
                if short(a, len) {
                    let w = len / 4;
                    words += w;
                    chunk_words += w;
                } else {
                    runs.push((a, at, len));
                    at += (len as u64).next_multiple_of(16);
                    total_run_bytes += len as u64;
                }
                if idx + 1 - chunk_start == RUNS_AT_A_TIME || idx + 1 == ranges.len() {
                    if chunk_words > 0 {
                        chunk_plans.push((dirty_idx, chunk_start, idx + 1, (chunk_rel_words * 8) as u64));
                        chunk_rel_words += chunk_words;
                        chunk_words = 0;
                    }
                    chunk_start = idx + 1;
                }
            }
            total_pair_words += words as u64;
            copies.push((runs, (at, words as u32)));
            at += (words as u64 * 8).next_multiple_of(16);
        }
        (copies, chunk_plans, PlanSummary { used: at, total_run_bytes, total_pair_words })
    }

    #[test]
    fn plan_dirty_ranges_matches_reference_across_shapes() {
        let mut plan = PlanBuffers::default();
        let mut chunk_plans = Vec::new();

        let assert_matches = |plan: &mut PlanBuffers, chunk_plans: &mut Vec<(usize, usize, usize, u64)>, dirty: &[Vec<(usize, usize)>]| {
            let summary = plan_dirty_ranges(dirty.iter().map(Vec::as_slice), plan, chunk_plans);
            let (ref_copies, ref_chunks, ref_summary) = reference_plan_dirty_ranges(dirty);
            assert_eq!(summary, ref_summary);
            assert_eq!(chunk_plans.as_slice(), ref_chunks.as_slice());
            assert_eq!(plan.copies.len(), ref_copies.len());
            for (copy, (ref_runs, ref_pairs)) in plan.copies.iter().zip(&ref_copies) {
                assert_eq!(plan.copy_runs(copy), ref_runs.as_slice());
                assert_eq!(copy.pairs, *ref_pairs);
            }
        };

        // Empty
        assert_matches(&mut plan, &mut chunk_plans, &[]);

        // Short-only, long-only, unaligned-short, empty copy, and mixed copies
        let mixed = vec![
            vec![],
            vec![(0, 4), (16, 272), (512, 524)],
            vec![(0, 512), (1024, 2048)],
            vec![(1, 5), (8, 11), (12, 268), (272, 276)],
            vec![(0, 64), (4096, 8192), (8192, 8208), (16384, 32768)],
        ];
        assert_matches(&mut plan, &mut chunk_plans, &mixed);

        // Chunk boundary stress around RUNS_AT_A_TIME
        let many_short: Vec<(usize, usize)> = (0..(RUNS_AT_A_TIME * 2 + 17))
            .map(|i| {
                let off = i * 16;
                if i % 13 == 0 { (off, off + 320) } else { (off, off + 8) }
            })
            .collect();
        let exact_chunk: Vec<(usize, usize)> = (0..RUNS_AT_A_TIME).map(|i| (i * 8, i * 8 + 4)).collect();
        let minus_one: Vec<(usize, usize)> = (0..(RUNS_AT_A_TIME - 1)).map(|i| (i * 8, i * 8 + 4)).collect();
        assert_matches(&mut plan, &mut chunk_plans, &[minus_one, exact_chunk, many_short]);

        // PlanBuffers recycling preserves capacity for normal sizes and caps spikes.
        {
            let mut p = PlanBuffers::take();
            let _ = plan_dirty_ranges(mixed.iter().map(Vec::as_slice), &mut p, &mut chunk_plans);
            assert!(p.copies.capacity() >= mixed.len());
        }
        {
            let p = PlanBuffers::take();
            assert!(p.copies.is_empty() && p.runs.is_empty());
            assert!(p.copies.capacity() >= mixed.len());
            assert!(p.runs.capacity() > 0);
        }
        {
            let mut p = PlanBuffers::take();
            p.runs.reserve(MAX_SPARE_RUNS + 128);
            p.copies.reserve(MAX_SPARE_COPIES + 128);
        }
        // Oversized buffer must not be pinned in SPARE_PLANS.
        {
            let spare = SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner());
            for (c, r) in spare.iter() {
                assert!(c.capacity() <= MAX_SPARE_COPIES);
                assert!(r.capacity() <= MAX_SPARE_RUNS);
            }
        }
    }

    #[test]
    fn the_most_is_read_in_mib_and_no_memory_is_made_past_it() {
        assert_eq!(most_from(None), None);
        assert_eq!(most_from(Some("")), None);
        assert_eq!(most_from(Some("0")), None);
        assert_eq!(most_from(Some("lots")), None);
        assert_eq!(most_from(Some("-5")), None);
        assert_eq!(most_from(Some("256")), Some(256 * MIB));
        assert_eq!(most_from(Some(" 256 ")), Some(256 * MIB));
        // Below the least send memory: the least.
        assert_eq!(most_from(Some("1")), Some(LEAST));
        // 100 MiB: whole steps, so the memory made is 64 MiB, not 128.
        assert_eq!(most_from(Some("100")), Some(64 * MIB));
        assert_eq!(most_from(Some("48")), Some(32 * MIB));
        // Past `BIG`, made at its own size.
        assert_eq!(most_from(Some("300")), Some(300 * MIB));
        assert!(most_from(Some("18446744073709551615")).is_some());
        // Unset: 256 MiB on a 4 GB card, none on the others; set, the value wins.
        assert_eq!(most_for(None, true), Some(256 * MIB));
        assert_eq!(most_for(Some(" "), true), Some(256 * MIB));
        assert_eq!(most_for(None, false), None);
        assert_eq!(most_for(Some("0"), true), None);
        assert_eq!(most_for(Some("100"), true), Some(64 * MIB));
        assert_eq!(most_for(Some("512"), false), Some(512 * MIB));
        let mut most = LEAST;
        while most <= 4 * GIB {
            let budget = budget(most);
            assert!(made_for(budget) <= most, "most {most}: made {}", made_for(budget));
            assert!(budget >= LEAST && budget > most / 2, "most {most}: budget {budget}");
            assert!(budget.is_multiple_of(16));
            most += 3 * MIB + 4097;
        }
    }

    /// A small generator for shapes (xorshift).
    struct Shapes(u64);

    impl Shapes {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> usize {
            (self.next() % n.max(1)) as usize
        }

        /// Copies of `size` bytes and their dirty ranges (in order, apart):
        /// short word runs, unaligned crumbs, long runs, some longer than
        /// `long`, and copies with none.
        fn dirty(&mut self, copies: usize, size: usize, long: usize) -> Vec<Vec<(usize, usize)>> {
            (0..copies)
                .map(|_| {
                    let mut ranges = Vec::new();
                    if self.below(6) == 0 {
                        return ranges;
                    }
                    let mut at = self.below(64) * 4;
                    while at < size {
                        let len = match self.below(10) {
                            0..=3 => (1 + self.below(64)) * 4,
                            4 => 1 + self.below(13),
                            5..=7 => 257 + self.below(64 << 10),
                            8 => self.below(long as u64 * 3),
                            _ => (1 + self.below(4)) * long,
                        }
                        .max(1);
                        let end = (at + len).min(size);
                        ranges.push((at, end));
                        at = end + 1 + self.below(4096);
                    }
                    ranges
                })
                .collect()
        }
    }

    /// The ranges of each copy over all pieces, in piece order, with parts
    /// of a range cut between pieces joined again.
    fn joined_again(pieces: &[Piece], copies: usize) -> Vec<Vec<(usize, usize)>> {
        let mut all: Vec<Vec<(usize, usize)>> = vec![Vec::new(); copies];
        for piece in pieces {
            assert_eq!(piece.ends.len(), copies);
            for (i, ranges) in piece.copies().enumerate() {
                for &(a, b) in ranges {
                    assert!(a < b, "an empty range in a piece");
                    match all[i].last_mut() {
                        Some(last) if last.1 == a => last.1 = b,
                        Some(last) => {
                            assert!(last.1 < a, "copy {i}: ranges out of order across pieces");
                            all[i].push((a, b));
                        }
                        None => all[i].push((a, b)),
                    }
                }
            }
        }
        all
    }

    #[test]
    fn a_cut_sends_every_byte_once_in_order_and_no_piece_past_its_budget() {
        let mut shapes = Shapes(0x9e37_79b9_7f4a_7c15);
        let mut plan = PlanBuffers::default();
        let mut chunk_plans = Vec::new();
        let mut cut_any = 0;
        for round in 0..60 {
            let budget = [LEAST, 16 * MIB, 64 * MIB, MIB, 256 << 10][round % 5];
            let copies = 1 + shapes.below(40);
            let size = 64 + shapes.below(24 << 20);
            let dirty = shapes.dirty(copies, size, (budget as usize) / 3);
            let whole = plan_dirty_ranges(dirty.iter().map(Vec::as_slice), &mut plan, &mut chunk_plans);
            let pieces = cut(dirty.iter().map(Vec::as_slice), budget);
            assert!(!pieces.is_empty());
            if whole.used <= budget {
                assert_eq!(pieces.len(), 1, "round {round}: {} bytes fit {budget}", whole.used);
                assert_eq!(pieces[0].used, whole.used);
            } else {
                assert!(pieces.len() > 1, "round {round}");
                cut_any += 1;
            }
            let mut sent_bytes = 0;
            for (n, piece) in pieces.iter().enumerate() {
                // What the piece says it uses is what its plan uses, within the budget.
                let planned = plan_dirty_ranges(piece.copies(), &mut plan, &mut chunk_plans);
                assert_eq!(planned.used, piece.used, "round {round} piece {n}");
                assert!(piece.used <= budget, "round {round} piece {n}: {} past {budget}", piece.used);
                assert!(!piece.ranges.is_empty() || dirty.iter().all(Vec::is_empty), "round {round}: an empty piece");
                sent_bytes += planned.total_run_bytes + planned.total_pair_words * 4;
            }
            // Every byte once, in order; short runs whole, in one piece.
            assert_eq!(joined_again(&pieces, copies), dirty, "round {round}");
            let dirty_bytes: u64 = dirty.iter().flatten().map(|&(a, b)| (b - a) as u64).sum();
            assert_eq!(sent_bytes, dirty_bytes, "round {round}");
            for (i, ranges) in dirty.iter().enumerate() {
                for &(a, b) in ranges.iter().filter(|&&(a, b)| short(a, b - a)) {
                    let homes = pieces.iter().filter(|p| p.of(i).contains(&(a, b))).count();
                    assert_eq!(homes, 1, "round {round}: copy {i}'s short run {a}..{b}");
                }
            }
        }
        assert!(cut_any > 10, "the shapes cut too rarely ({cut_any})");
    }

    #[test]
    fn a_run_longer_than_a_piece_is_cut_into_full_pieces() {
        let budget = LEAST;
        let len = 3 * LEAST as usize + 12_345;
        let pieces = cut([&[(4096usize, 4096 + len)][..]].into_iter(), budget);
        assert_eq!(pieces.len(), 4);
        for piece in &pieces[..3] {
            assert_eq!(piece.used, budget);
            assert_eq!(piece.ranges.len(), 1);
        }
        assert_eq!(pieces[3].ranges, vec![(4096 + 3 * LEAST as usize, 4096 + len)]);
        assert_eq!(pieces[3].used, 12_345u64.next_multiple_of(16));
        // A copy with nothing to send has an end in every piece.
        let pieces = cut([&[][..], &[(0usize, len)][..], &[][..]].into_iter(), budget);
        assert!(pieces.iter().all(|p| p.ends.len() == 3 && p.of(0).is_empty() && p.of(2).is_empty()));
        // Nothing at all: one empty piece of nothing.
        let pieces = cut([&[][..]].into_iter(), budget);
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].used, 0);
    }

    /// What the card does with a plan's memory (`Own::record`): each long run
    /// copied from the memory into copy `i`'s card side, then each pair's
    /// word stored.
    fn land(plan: &PlanBuffers, memory: &[u8], card: &mut [Vec<u8>]) {
        for (i, copy) in plan.copies.iter().enumerate() {
            for &(a, at, n) in plan.copy_runs(copy) {
                card[i][a..a + n].copy_from_slice(&memory[at as usize..at as usize + n]);
            }
            let (at, words) = copy.pairs;
            for w in 0..words as usize {
                let pair = &memory[at as usize + w * 8..at as usize + w * 8 + 8];
                let offset = u32::from_le_bytes(pair[..4].try_into().unwrap()) as usize;
                card[i][offset..offset + 4].copy_from_slice(&pair[4..]);
            }
        }
    }

    /// Plans `ranges` (each copy's) into `plan` and fills `memory` as
    /// `take_two` and `Own::in_pieces` do (the same scratch and memory, piece
    /// after piece), out of the CPU sides `cpu`, and lands it. Bytes past the
    /// plan are a guard.
    fn fill_and_land(
        plan: &mut PlanBuffers,
        scratch: &mut TakeScratch,
        memory: &mut [u8],
        cpu: &[Vec<u8>],
        ranges: &[Vec<(usize, usize)>],
        card: &mut [Vec<u8>],
    ) -> u64 {
        let summary = plan_dirty_ranges(ranges.iter().map(Vec::as_slice), plan, &mut scratch.chunk_plans);
        assert!(summary.used as usize <= memory.len());
        memory.fill(0xa5);
        let into = memory.as_mut_ptr() as usize;
        // SAFETY: `memory` has room for the plan (looked at above), and the
        // ranges lie inside `cpu`'s sides.
        let left = unsafe { fill(plan, summary, scratch, &|i| ranges[i].as_slice(), &|i| (cpu[i].as_ptr() as usize, None), into, false) };
        assert!(left.is_none());
        assert!(memory[summary.used as usize..].iter().all(|&b| b == 0xa5), "the fill wrote past its plan");
        land(plan, &memory[..summary.used as usize], card);
        summary.used
    }

    #[test]
    fn pieces_put_the_same_bytes_on_the_card_as_one_send() {
        let mut shapes = Shapes(0x2545_f491_4f6c_dd1d);
        let mut cut_any = 0;
        for round in 0..12 {
            let budget = [256u64 << 10, MIB, 64 << 10][round % 3];
            let copies = 1 + shapes.below(12);
            let sizes: Vec<usize> = (0..copies).map(|_| 4096 + shapes.below(3 << 19)).collect();
            let cpu: Vec<Vec<u8>> = sizes.iter().map(|&n| (0..n).map(|_| shapes.next() as u8).collect()).collect();
            let before: Vec<Vec<u8>> = sizes.iter().map(|&n| vec![0x11u8; n]).collect();
            let dirty: Vec<Vec<(usize, usize)>> = (0..copies)
                .map(|i| shapes.dirty(1, sizes[i], (budget as usize) / 2).pop().unwrap())
                .collect();
            // One send.
            let mut one = before.clone();
            let mut plan = PlanBuffers::default();
            let mut scratch = TakeScratch::default();
            let mut chunk_plans = Vec::new();
            let whole = plan_dirty_ranges(dirty.iter().map(Vec::as_slice), &mut plan, &mut chunk_plans);
            let mut memory = vec![0u8; whole.used as usize + 64];
            fill_and_land(&mut plan, &mut scratch, &mut memory, &cpu, &dirty, &mut one);
            // In pieces, one after the other through one memory of the
            // largest piece's size, with one scratch, as `Own::in_pieces` does.
            let mut pieced = before.clone();
            let pieces = cut(dirty.iter().map(Vec::as_slice), budget);
            cut_any += usize::from(pieces.len() > 1);
            let size = pieces.iter().map(|p| p.used).max().unwrap() as usize;
            assert!(size as u64 <= budget);
            let mut memory = vec![0u8; size + 64];
            let mut scratch = TakeScratch::default();
            for piece in &pieces {
                let ranges: Vec<Vec<(usize, usize)>> = piece.copies().map(<[_]>::to_vec).collect();
                let used = fill_and_land(&mut plan, &mut scratch, &mut memory[..piece.used as usize + 64], &cpu, &ranges, &mut pieced);
                assert_eq!(used, piece.used);
            }
            // The dirty ranges hold the CPU sides' bytes, everything else what was there.
            let mut expected = before.clone();
            for (i, ranges) in dirty.iter().enumerate() {
                for &(a, b) in ranges {
                    expected[i][a..b].copy_from_slice(&cpu[i][a..b]);
                }
            }
            assert!(one == expected, "round {round}: one send");
            assert!(pieced == expected, "round {round}: {} pieces", pieces.len());
        }
        assert!(cut_any >= 6, "the shapes cut too rarely ({cut_any})");
    }

    #[test]
    fn pack_copy_tasks_into_reuses_buffers_and_matches_reference() {
        let mut pieces = Vec::new();
        let mut tasks = Vec::new();
        let moves_a = vec![
            (0x1000, 0x2000, 4096),
            (0x10_0000, 0x20_0000, COPY_TASK_BYTES * 2 + 5000),
            (0x90_0000, 0xa0_0000, 1024),
        ];
        pack_copy_tasks_into(&moves_a, &mut pieces, &mut tasks);
        let (ref_p, ref_t) = pack_copy_tasks(&moves_a);
        assert_eq!(pieces, ref_p);
        assert_eq!(tasks, ref_t);
        let cap_p = pieces.capacity();
        let cap_t = tasks.capacity();

        let moves_b = vec![(0x4000, 0x8000, 2048), (0x12000, 0x16000, 4096)];
        pack_copy_tasks_into(&moves_b, &mut pieces, &mut tasks);
        let (ref_p, ref_t) = pack_copy_tasks(&moves_b);
        assert_eq!(pieces, ref_p);
        assert_eq!(tasks, ref_t);
        assert_eq!(pieces.capacity(), cap_p);
        assert_eq!(tasks.capacity(), cap_t);
    }

    #[test]
    #[ignore = "synthetic release microbenchmark"]
    fn bench_send_plan_before_vs_after() {
        use std::hint::black_box;
        use std::time::Instant;

        // Synthetic workload: 30 submissions/frame x 100 frames = 3000 submissions.
        // 150 dirty copies/submission with a mix of short word-aligned updates and long runs.
        const SUBS_PER_FRAME: usize = 30;
        const FRAMES: usize = 100;
        const TOTAL_SUBS: usize = SUBS_PER_FRAME * FRAMES;

        let dirty: Vec<(usize, Vec<(usize, usize)>)> = (0..150)
            .map(|c| {
                let base = 0x1000_0000 + c * 0x10_0000;
                let ranges = match c % 5 {
                    0 => vec![(0, 64), (128, 192), (512, 2048), (4096, 4160)],
                    1 => vec![(0, 4096), (8192, 16384)],
                    2 => vec![(0, 16), (32, 48), (64, 80), (96, 112), (256, 272), (512, 528)],
                    3 => vec![(1024, 5120), (16384, 32768), (65536, 196608)],
                    _ => vec![(0, 128), (256, 768)],
                };
                (base, ranges)
            })
            .collect();
        let mem_base = 0x4000_0000usize;

        // BEFORE: fresh per-copy `runs` Vec + fresh `copies`/`chunk_plans`/`moves`/`work`/`copy_pieces`/`copy_tasks`.
        let mut before_sum = 0u64;
        let t0 = Instant::now();
        for _ in 0..TOTAL_SUBS {
            let mut at = 0u64;
            let mut copies: Vec<(Vec<(usize, u64, usize)>, (u64, u32))> = Vec::with_capacity(dirty.len());
            let mut chunk_plans: Vec<(usize, usize, usize, u64)> = Vec::new();
            let mut total_moves = 0usize;
            for (dirty_idx, (_, ranges)) in dirty.iter().enumerate() {
                let mut runs = Vec::new();
                let mut words = 0usize;
                let mut chunk_start = 0usize;
                let mut chunk_words = 0usize;
                let mut chunk_rel_words = 0usize;
                for (idx, &(a, b)) in ranges.iter().enumerate() {
                    let len = b - a;
                    if short(a, len) {
                        let w = len / 4;
                        words += w;
                        chunk_words += w;
                    } else {
                        runs.push((a, at, len));
                        at += (len as u64).next_multiple_of(16);
                    }
                    if idx + 1 - chunk_start == RUNS_AT_A_TIME || idx + 1 == ranges.len() {
                        if chunk_words > 0 {
                            chunk_plans.push((dirty_idx, chunk_start, idx + 1, (chunk_rel_words * 8) as u64));
                            chunk_rel_words += chunk_words;
                            chunk_words = 0;
                        }
                        chunk_start = idx + 1;
                    }
                }
                total_moves += runs.len();
                copies.push((runs, (at, words as u32)));
                at += (words as u64 * 8).next_multiple_of(16);
            }
            let mut moves = Vec::with_capacity(total_moves);
            for ((from, _), (runs, _)) in dirty.iter().zip(&copies) {
                if !runs.is_empty() {
                    moves.extend(runs.iter().map(|&(a, to, n)| (from + a, mem_base + to as usize, n)));
                }
            }
            let work: Vec<(usize, &[(usize, usize)], usize)> = chunk_plans
                .into_iter()
                .map(|(dirty_idx, start, end, rel_bytes)| {
                    let (from, ranges) = &dirty[dirty_idx];
                    let to = mem_base + copies[dirty_idx].1.0 as usize + rel_bytes as usize;
                    (*from, &ranges[start..end], to)
                })
                .collect();
            let (copy_pieces, copy_tasks) = pack_copy_tasks(&moves);
            let acc = at
                ^ (moves.len() as u64)
                ^ (work.len() as u64)
                ^ (copy_pieces.len() as u64)
                ^ (copy_tasks.len() as u64);
            before_sum = before_sum.wrapping_add(black_box(acc));
        }
        let before_ns = t0.elapsed().as_nanos() as f64;

        // AFTER: flattened `PlanBuffers` + `TakeScratch` reuse, no intermediate `work` Vec.
        let mut after_sum = 0u64;
        let t1 = Instant::now();
        for _ in 0..TOTAL_SUBS {
            let mut scratch = TakeScratchGuard::take();
            let mut plan = PlanBuffers::take();
            let summary = plan_dirty_ranges(dirty.iter().map(|(_, r)| r.as_slice()), &mut plan, &mut scratch.0.chunk_plans);
            scratch.0.moves.reserve(plan.runs.len());
            for ((from, _), copy) in dirty.iter().zip(&plan.copies) {
                let copy_runs = plan.copy_runs(copy);
                if !copy_runs.is_empty() {
                    scratch.0.moves.extend(copy_runs.iter().map(|&(a, to, n)| (from + a, mem_base + to as usize, n)));
                }
            }
            pack_copy_tasks_into(&scratch.0.moves, &mut scratch.0.copy_pieces, &mut scratch.0.copy_tasks);
            let acc = summary.used
                ^ (scratch.0.moves.len() as u64)
                ^ (scratch.0.chunk_plans.len() as u64)
                ^ (scratch.0.copy_pieces.len() as u64)
                ^ (scratch.0.copy_tasks.len() as u64);
            after_sum = after_sum.wrapping_add(black_box(acc));
        }
        let after_ns = t1.elapsed().as_nanos() as f64;

        assert_eq!(before_sum, after_sum);
        let before_sub_us = before_ns / TOTAL_SUBS as f64 / 1000.0;
        let after_sub_us = after_ns / TOTAL_SUBS as f64 / 1000.0;
        println!(
            "send::take planning (150 dirty copies, 30 subs/frame): \
             before={before_sub_us:.2} us/sub ({:.1} us/frame), after={after_sub_us:.2} us/sub ({:.1} us/frame), \
             speedup={:.2}x",
            before_sub_us * SUBS_PER_FRAME as f64,
            after_sub_us * SUBS_PER_FRAME as f64,
            before_ns / after_ns,
        );
    }

    /// A compiler that drops the embedded root signature must not silently
    /// turn submission-owned short uploads into missing writes.
    #[test]
    #[ignore = "requires a D3D12 adapter and a working helper-shader compiler"]
    fn scatter_updates_selected_words_and_keeps_the_rest() {
        let host = host().expect("a real D3D12 host is required");
        let pass = pass(host).expect("the submission-owned scatter shader must be available");
        let initial: [u32; 64] = std::array::from_fn(|i| 0x1234_0000 | i as u32);
        let updates = [(3usize, 0xdead_beefu32), (29, 0x0123_4567), (61, 0x89ab_cdef)];
        let mut expected = initial;
        for &(index, value) in &updates {
            expected[index] = value;
        }
        let (upload, data) = host.upload_buffer(296).expect("upload buffer");
        let output = host.uav_buffer(256).expect("scatter destination");
        let readback = host.read_back_buffer(256).expect("readback buffer");
        let commands = host.new_list().expect("command list");
        // SAFETY: all mappings and copies stay inside their owned buffers.
        // Every resource remains alive until the synchronous submission ends.
        let actual = unsafe {
            data.cast::<u32>().copy_from_nonoverlapping(initial.as_ptr(), initial.len());
            data.add(256).write_bytes(0, 40);
            for (i, &(index, value)) in updates.iter().enumerate() {
                let pair = data.add(272 + i * 8).cast::<u32>();
                pair.write((index * 4) as u32);
                pair.add(1).write(value);
            }
            commands.list.ResourceBarrier(&[transition(
                &output, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            commands.list.CopyBufferRegion(&output, 0, &upload, 0, 256);
            commands.list.ResourceBarrier(&[transition(
                &output, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
            commands.list.SetComputeRootSignature(&pass.root);
            commands.list.SetPipelineState(&pass.pso);
            let constants = [16u32, updates.len() as u32];
            commands.list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
            commands.list.SetComputeRootShaderResourceView(1, upload.GetGPUVirtualAddress() + 256);
            commands.list.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress());
            commands.list.Dispatch(1, 1, 1);
            commands.list.ResourceBarrier(&[transition(
                &output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            commands.list.CopyBufferRegion(&readback, 0, &output, 0, 256);
            commands.list.Close().expect("close scatter list");
            host.execute_sync_internal(&commands);
            let mut mapped = std::ptr::null_mut();
            readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 256 }), Some(&mut mapped))
                .expect("map completed readback");
            let words = *mapped.cast::<[u32; 64]>();
            readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            host.device.GetDeviceRemovedReason().expect("device remains healthy");
            words
        };
        assert_eq!(actual, expected, "changed words and untouched neighbors");
    }
}
