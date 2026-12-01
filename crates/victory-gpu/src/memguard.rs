//! The floors the driver's shader compiles are held to, and what a refused
//! compile is told to its maker.
//!
//! It sits beside the pressure switch of `crate::residency`, which it does not
//! replace: that switch limits optional work (texture prefetch, idle upload
//! storage) from the same system figures; this is the admission of one thing
//! that cannot be undone half way, a compile inside the driver.
//!
//! Why: the card's shader compiler runs inside our process and takes
//! gigabytes for a big program. Where it finds no memory it ends the process
//! (`ptxas fatal: Memory allocation failure`), and an allocation that fails
//! in a driver library cannot be caught, so it has to be kept from
//! happening: before the driver is asked to compile, the commit the PC can
//! still promise is looked at (`crate::compilemem`).
//!
//! Commit is the hard limit: when it is exhausted allocations fail for the
//! whole process (`VICTORY_COMMIT_FLOOR_MB`, default 4096: commit that must
//! remain; `0` turns that check off). Free physical memory is not: Windows
//! trims working sets and pages to the pagefile, and the title itself commits
//! some 17 GB, so on a 31 GB PC what is free sits near 3 GB in every run. It
//! is a soft throttle (`VICTORY_MEMORY_FLOOR_MB`, default 1024; `0` off):
//! under it nothing is refused for that alone, compiles are let start one at
//! a time. A floor of 3072 refused 4,182 compiles in one run.
//!
//! shortcut: the figures are the system's, read when asked, with no
//! reservation: two threads that ask together can both be let through. The
//! floors are large against any one compile, which covers that.

use std::sync::atomic::{AtomicU64, Ordering};

const PHYSICAL_FLOOR_MB: u64 = 1024;
const COMMIT_FLOOR_MB: u64 = 4096;

/// What the system says is free.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Figures {
    /// The PC's physical memory.
    pub(crate) physical: u64,
    /// Physical memory available now.
    pub(crate) free_physical: u64,
    /// Commit that can still be promised right now (the commit limit less the commit).
    pub(crate) free_commit: u64,
    /// Verified active expandable-pagefile growth headroom (`0` if disabled,
    /// fixed-size, or no active volume has free space above its safety reserve).
    pub(crate) commit_growth: u64,
}

/// What must remain free after a compile starts (0: not checked).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Floors {
    pub(crate) physical: u64,
    pub(crate) commit: u64,
}

/// The answer for one compile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allow,
    /// Free physical memory would fall under its (soft) floor: nothing is
    /// refused for that alone ([`Verdict::refuses`]).
    Throttle,
    /// The commit left would fall under its floor.
    Commit,
}

impl Verdict {
    /// Whether the compile is turned down: only for commit.
    pub(crate) fn refuses(self) -> bool {
        self == Verdict::Commit
    }

    fn text(self) -> &'static str {
        match self {
            Verdict::Allow => "allowed",
            Verdict::Throttle => "free physical memory would fall under its soft floor",
            Verdict::Commit => "the commit left would fall under its floor",
        }
    }
}

/// The floors the switches name; a value that is not a number is the default.
pub(crate) fn floors_of(physical_mb: Option<&str>, commit_mb: Option<&str>) -> Floors {
    let mb = |v: Option<&str>, default: u64| {
        v.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default).saturating_mul(1 << 20)
    };
    Floors { physical: mb(physical_mb, PHYSICAL_FLOOR_MB), commit: mb(commit_mb, COMMIT_FLOOR_MB) }
}

/// The commit that must remain after a compile that runs alone
/// (`VICTORY_COMMIT_LONE_FLOOR_MB`, default 1536; `0` falls back to the commit
/// floor, as before).
///
/// Why: the commit floor alone, with nothing running, refused even the first
/// compile wherever the PC's free commit sat under 4 GB, so loading could not
/// go on at all. On a laptop RTX 3050 with 24 GB of RAM (a 7.3 GB pagefile on
/// a full system volume, so no growth either) free commit sat at 3.5 to 4.2 GB
/// from the first second of the title: the guard put the same pipelines off
/// 256 times and more, every frame waited 500 ms for one of them, 2.0 fps at
/// one draw a frame for the whole of a 120 s run (2026-11-30, `41adb551`).
/// Alone, a compile is let start when what it is expected to take still leaves
/// this much commit; a second one still needs the full floor, so under
/// pressure compiles go one at a time rather than not at all. The margin is a
/// hard one against the driver's uncatchable abort.
const LONE_COMMIT_FLOOR_MB: u64 = 1536;
/// Hard raw-commit floor (`512 MiB`) required even when an active expandable
/// pagefile has verified free disk headroom, so a lone compile never starts
/// on the brink of an uncatchable allocation abort before Windows extends the
/// pagefile.
const LONE_RAW_COMMIT_FLOOR: u64 = 512 << 20;

fn lone_floor() -> u64 {
    static LONE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LONE.get_or_init(|| {
        std::env::var("VICTORY_COMMIT_LONE_FLOOR_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(LONE_COMMIT_FLOOR_MB)
            .saturating_mul(1 << 20)
    })
}

/// Whether a compile may start with none running, expected to take
/// `expected` bytes: the floors of [`decide`], except that commit is enough
/// when `expected` more still leaves `lone` (`0`: [`decide`] alone), either
/// directly in current raw commit or with verified active pagefile growth
/// while keeping at least [`LONE_RAW_COMMIT_FLOOR`] (`512 MiB`) of raw commit.
pub(crate) fn decide_alone(expected: u64, figures: Option<Figures>, floors: Floors, lone: u64) -> Verdict {
    let verdict = decide(0, figures, floors);
    match (verdict, figures) {
        (Verdict::Commit, Some(f)) if lone > 0 => {
            let raw_ok = f.free_commit.saturating_sub(expected) >= lone;
            let expandable_ok = f.commit_growth > 0
                && f.free_commit >= LONE_RAW_COMMIT_FLOOR
                && f.free_commit.saturating_add(f.commit_growth).saturating_sub(expected) >= lone;
            if raw_ok || expandable_ok {
                decide(0, Some(Figures { free_commit: u64::MAX, ..f }), floors)
            } else {
                verdict
            }
        }
        _ => verdict,
    }
}

/// [`decide_alone`] with this run's lone floor.
pub(crate) fn decide_alone_now(expected: u64, figures: Option<Figures>, floors: Floors) -> Verdict {
    decide_alone(expected, figures, floors, lone_floor())
}

/// Whether `size` more bytes may be taken. Unknown figures (the call failed)
/// let it through: nothing is known to be wrong.
pub(crate) fn decide(size: u64, figures: Option<Figures>, floors: Floors) -> Verdict {
    let Some(f) = figures else {
        return Verdict::Allow;
    };
    if floors.commit > 0 && f.free_commit.saturating_sub(size) < floors.commit {
        return Verdict::Commit;
    }
    if floors.physical > 0 && f.free_physical.saturating_sub(size) < floors.physical {
        return Verdict::Throttle;
    }
    Verdict::Allow
}

/// The system's figures now (`crate::residency`'s own query).
pub(crate) fn figures_now() -> Option<Figures> {
    let m = crate::residency::memory_status()?;
    Some(Figures {
        physical: m.ullTotalPhys,
        free_physical: m.ullAvailPhys,
        free_commit: m.ullAvailPageFile,
        commit_growth: crate::residency::active_commit_growth(&m),
    })
}

/// The floors of this run.
pub(crate) fn floors() -> Floors {
    static FLOORS: std::sync::OnceLock<Floors> = std::sync::OnceLock::new();
    *FLOORS.get_or_init(|| {
        let floors = floors_of(
            std::env::var("VICTORY_MEMORY_FLOOR_MB").ok().as_deref(),
            std::env::var("VICTORY_COMMIT_FLOOR_MB").ok().as_deref(),
        );
        tracing::info!(
            physical_mb = floors.physical >> 20,
            commit_mb = floors.commit >> 20,
            "memory guard: a driver compile starts one at a time while free physical memory is under the first floor, and is put off while it would leave commit under the second (VICTORY_MEMORY_FLOOR_MB, VICTORY_COMMIT_FLOOR_MB; 0 turns a check off)"
        );
        floors
    })
}

/// Compiles refused (put off), since the start.
static REFUSED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Set when a compile on this thread was refused for the PC's memory
    /// ([`take_deferred`]).
    static DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A compile the gate (`crate::compilemem`) did not let start: counted, said
/// in the log (the first, and every power of two after), and told to the
/// pipeline's maker, which makes the pipeline again later.
pub(crate) fn refuse_compile(what: &str, verdict: Verdict, figures: Option<Figures>) {
    let n = REFUSED.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_power_of_two() {
        tracing::warn!(
            what,
            so_far = n,
            free_physical_mb = figures.map_or(0, |f| f.free_physical >> 20),
            free_commit_mb = figures.map_or(0, |f| f.free_commit >> 20),
            commit_growth_mb = figures.map_or(0, |f| f.commit_growth >> 20),
            reason = verdict.text(),
            "memory guard: a compile is put off (it is made again later; the process goes on)"
        );
    }
    DEFERRED.set(true);
}

/// Whether a compile on this thread was refused by the guard since the last
/// call. A pipeline whose compile was refused so is not refused for good: it
/// is made again later (`pipeline::make`).
pub(crate) fn take_deferred() -> bool {
    DEFERRED.replace(false)
}

/// Whether a compile on this thread was refused since [`take_deferred`]
/// (looked at, not taken).
pub(crate) fn deferred() -> bool {
    DEFERRED.get()
}

/// The error a refused compile gives: what the driver itself gives when it
/// finds no memory.
pub(crate) fn refusal() -> windows::core::Error {
    windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY)
}

#[cfg(test)]
mod tests {
    use super::{Figures, Floors, Verdict, decide, floors_of};

    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;

    fn figures(free_physical: u64, free_commit: u64) -> Option<Figures> {
        Some(Figures { physical: 31 * GB, free_physical, free_commit, commit_growth: 0 })
    }

    fn figures_with_growth(free_physical: u64, free_commit: u64, commit_growth: u64) -> Option<Figures> {
        Some(Figures { physical: 31 * GB, free_physical, free_commit, commit_growth })
    }

    fn floors() -> Floors {
        floors_of(None, None)
    }

    #[test]
    fn the_defaults_are_one_gb_of_memory_and_four_of_commit() {
        assert_eq!(floors(), Floors { physical: GB, commit: 4 * GB });
        assert_eq!(floors_of(Some(" 1024 "), Some("0")), Floors { physical: GB, commit: 0 });
        assert_eq!(floors_of(Some("many"), Some("")), floors(), "what is not a number is the default");
    }

    #[test]
    fn plenty_of_room_lets_a_compile_through() {
        assert_eq!(decide(GB, figures(20 * GB, 40 * GB), floors()), Verdict::Allow);
        // Just on the floors: what remains is the floor, which is allowed.
        assert_eq!(decide(GB, figures(2 * GB, 5 * GB), floors()), Verdict::Allow);
    }

    #[test]
    fn free_memory_under_its_floor_throttles_and_refuses_nothing() {
        assert_eq!(decide(0, figures(GB - 1, 40 * GB), floors()), Verdict::Throttle);
        assert_eq!(decide(64 * MB, figures(GB + 63 * MB, 40 * GB), floors()), Verdict::Throttle);
        assert_eq!(decide(64 * MB, figures(GB + 64 * MB, 40 * GB), floors()), Verdict::Allow);
        // More than is free: throttled, not wrapped around, and not refused.
        let v = decide(40 * GB, figures(2 * GB, 400 * GB), floors());
        assert_eq!(v, Verdict::Throttle);
        assert!(!v.refuses());
        // Commit comes first: with both short the answer is the hard one.
        assert_eq!(decide(0, figures(0, 0), floors()), Verdict::Commit);
        assert!(Verdict::Commit.refuses() && !Verdict::Allow.refuses());
    }

    #[test]
    fn commit_under_its_floor_refuses_even_with_free_memory() {
        assert_eq!(decide(0, figures(20 * GB, 4 * GB - 1), floors()), Verdict::Commit);
        assert_eq!(decide(GB, figures(20 * GB, 4 * GB + GB - 1), floors()), Verdict::Commit);
        assert_eq!(decide(GB, figures(20 * GB, 5 * GB), floors()), Verdict::Allow);
    }

    #[test]
    fn a_floor_of_zero_is_not_checked_and_unknown_figures_let_it_through() {
        let off = floors_of(Some("0"), Some("0"));
        assert_eq!(decide(40 * GB, figures(0, 0), off), Verdict::Allow);
        assert_eq!(decide(40 * GB, None, floors()), Verdict::Allow);
        let commit_only = floors_of(Some("0"), None);
        assert_eq!(decide(0, figures(0, 40 * GB), commit_only), Verdict::Allow);
        assert_eq!(decide(0, figures(40 * GB, 0), commit_only), Verdict::Commit);
    }

    #[test]
    fn a_lone_compile_starts_under_the_commit_floor_while_its_margin_holds() {
        let lone = 1536 * MB;
        // The 3050 laptop: 3.5 GB of commit left, a 1 GB compile, nothing running.
        assert_eq!(decide(0, figures(8 * GB, 3584 * MB), floors()), Verdict::Commit);
        assert_eq!(super::decide_alone(GB, figures(8 * GB, 3584 * MB), floors(), lone), Verdict::Allow);
        // Its expected cost would leave less than the margin: still put off.
        assert_eq!(super::decide_alone(2 * GB + MB, figures(8 * GB, 3584 * MB), floors(), lone), Verdict::Commit);
        // A lone floor of 0 is the old rule.
        assert_eq!(super::decide_alone(GB, figures(8 * GB, 3584 * MB), floors(), 0), Verdict::Commit);
        // Physical memory short as well: let through to the soft throttle, not allowed outright.
        assert_eq!(super::decide_alone(GB, figures(GB / 2, 3584 * MB), floors(), lone), Verdict::Throttle);
        // Above the floor nothing changes.
        assert_eq!(super::decide_alone(GB, figures(8 * GB, 20 * GB), floors(), lone), Verdict::Allow);
        assert_eq!(super::decide_alone(GB, None, floors(), lone), Verdict::Allow);
    }

    #[test]
    fn active_pagefile_growth_admits_a_serialized_lone_compile_above_hard_raw_floor() {
        let lone = 1536 * MB;
        // 1.7 GB raw free commit (transient new-area exploration), 1 GB expected compile:
        // without active pagefile growth it is refused; with verified active growth it is admitted.
        assert_eq!(super::decide_alone(GB, figures(8 * GB, 1740 * MB), floors(), lone), Verdict::Commit);
        assert_eq!(
            super::decide_alone(GB, figures_with_growth(8 * GB, 1740 * MB, 8 * GB), floors(), lone),
            Verdict::Allow
        );
        // Hard 512 MiB raw-commit floor still blocks even with large active pagefile growth.
        assert_eq!(
            super::decide_alone(GB, figures_with_growth(8 * GB, 511 * MB, 16 * GB), floors(), lone),
            Verdict::Commit
        );
        assert_eq!(
            super::decide_alone(GB, figures_with_growth(8 * GB, 512 * MB, 4 * GB), floors(), lone),
            Verdict::Allow
        );
        // Parallel compiles (`decide`) never spend pagefile growth — they stay strictly serialized under 4 GB raw commit.
        assert_eq!(decide(GB, figures_with_growth(8 * GB, 1740 * MB, 16 * GB), floors()), Verdict::Commit);
    }

    #[test]
    fn a_compile_refused_for_memory_is_told_to_its_maker_once() {
        super::take_deferred();
        assert!(!super::deferred());
        super::refuse_compile("a test", Verdict::Commit, figures(GB, 2 * GB));
        assert!(super::deferred(), "looking does not take it");
        assert!(super::take_deferred(), "refused: told");
        assert!(!super::take_deferred(), "and taken");
    }
}