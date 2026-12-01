//! Host-memory admission for speculative texture work and reusable upload storage.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
static PRESSURED: AtomicBool = AtomicBool::new(false);
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);

pub(crate) fn memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: the API initializes the fields of a correctly sized structure.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
    // The free RAM the memory bench tells (`crate::host::FREE_RAM_SAID`).
    #[cfg(test)]
    if let Some(said) = crate::host::FREE_RAM_SAID
        .load(Ordering::Relaxed)
        .checked_sub(1)
    {
        status.ullAvailPhys = said;
    }
    ok.then_some(status)
}

/// What is left to commit, as the layer's decisions count it: what is left
/// under the system's commit limit now, plus what its active pagefiles may
/// still grow by ([`commit_growth`]).
fn available_commit(status: &MEMORYSTATUSEX) -> u64 {
    status.ullAvailPageFile.saturating_add(commit_growth(status))
}

/// Verified active expandable-pagefile growth headroom, capped to actual free
/// disk space on active pagefile volumes less an 8 GiB safety reserve.
/// Returns `0` when `VICTORY_COMMIT_GROWTH=0` or no active pagefile is mounted.
pub(crate) fn active_commit_growth(status: &MEMORYSTATUSEX) -> u64 {
    commit_growth(status)
}

/// Minimum free disk space left untouched on each active pagefile volume.
const PAGEFILE_DISK_RESERVE: u64 = 8 * GIB;

/// How much more the system's commit limit can grow: Windows grows a
/// system-managed pagefile (the default) when commit reaches the limit, up to
/// three times the RAM (at least 4 GB) and an eighth of its volume, and a
/// custom one up to its maximum. Counting only the limit of the moment, the
/// layer declared "host memory pressure" with 0.9 GB left to commit while 23
/// GB of RAM was free (RTX 5070 Ti PC, 61.6 GB RAM, a 7.9 GB system-managed
/// pagefile that Windows grew to 13 GB in the same run), and then held
/// texture uploads to 16 MB a frame (textures late) and swept
/// every 1.5 s (stutter). What a pagefile can still grow by is also held to
/// the free space of its volume, less 8 GB. Registry entries from `HKLM\SYSTEM\
/// CurrentControlSet\Control\Session Manager\Memory Management\PagingFiles` are
/// cross-checked against currently mounted active pagefiles (`K32EnumPageFilesW`)
/// so stale or unmounted registry entries are never credited; the free space is
/// looked at again every 5 s.
/// `VICTORY_COMMIT_GROWTH=0`: the limit of the moment alone, as before.
fn commit_growth(status: &MEMORYSTATUSEX) -> u64 {
    static OFF: OnceLock<bool> = OnceLock::new();
    if *OFF.get_or_init(|| std::env::var_os("VICTORY_COMMIT_GROWTH").is_some_and(|v| v == "0")) {
        return 0;
    }
    static FILES: OnceLock<Vec<Pagefile>> = OnceLock::new();
    let files = FILES.get_or_init(|| {
        let (files, ignored) = pagefiles();
        let said: Vec<String> = files
            .iter()
            .map(|f| match f.max_mb {
                Some(mb) => format!("{} up to {mb} MB", f.root),
                None => format!("{} system-managed", f.root),
            })
            .collect();
        tracing::info!(
            pagefiles = ?said,
            ignored_inactive = ?ignored,
            commit_limit_mib = status.ullTotalPageFile >> 20,
            "pagefiles: active commit growth verified (VICTORY_COMMIT_GROWTH=0: not counted)"
        );
        files
    });
    if files.is_empty() {
        return 0;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static GROWTH: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    let next = NEXT.load(Ordering::Relaxed);
    if now >= next && NEXT.compare_exchange(next, now.saturating_add(5000), Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        let growth = compute_commit_growth(files, status.ullTotalPhys, status.ullTotalPageFile, volume_space);
        GROWTH.store(growth, Ordering::Relaxed);
    }
    GROWTH.load(Ordering::Relaxed)
}

/// Pure growth calculation over verified active pagefiles, capped conservatively
/// by actual free disk space on each active volume minus [`PAGEFILE_DISK_RESERVE`].
fn compute_commit_growth(
    files: &[Pagefile],
    total_phys: u64,
    total_pagefile: u64,
    space: impl Fn(&str) -> Option<(u64, u64)>,
) -> u64 {
    if files.is_empty() {
        return 0;
    }
    // The pagefiles' size now: the commit limit less the RAM (near enough).
    let size_now = total_pagefile.saturating_sub(total_phys);
    let mut most = 0u64;
    let mut room = 0u64;
    let mut roots: Vec<&str> = Vec::new();
    for file in files {
        let Some((total, free)) = space(&file.root) else { continue };
        most = most.saturating_add(match file.max_mb {
            Some(mb) => mb.saturating_mul(MIB),
            None => total_phys.saturating_mul(3).max(4 * GIB).min(total / 8),
        });
        if !roots.contains(&file.root.as_str()) {
            roots.push(&file.root);
            room = room.saturating_add(free.saturating_sub(PAGEFILE_DISK_RESERVE));
        }
    }
    most.saturating_sub(size_now).min(room)
}

/// A pagefile of the system's: its volume (`C:\`) and its largest size in MB
/// (`None`: system-managed).
#[derive(Debug, PartialEq, Eq)]
struct Pagefile {
    root: String,
    max_mb: Option<u64>,
}

/// Maps DOS drive roots (`C:\`) to their NT device names (`\Device\HarddiskVolume3`).
fn dos_device_drives() -> Vec<(String, String)> {
    use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
    let mut map = Vec::new();
    let mut buf = vec![0u16; 512];
    for letter in b'A'..=b'Z' {
        let name = [u16::from(letter), u16::from(b':'), 0];
        // SAFETY: `name` is NUL-terminated and `buf` holds `buf.len()` UTF-16 code units.
        let n = unsafe { QueryDosDeviceW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if n > 0 {
            let end = buf[..(n as usize).min(buf.len())]
                .iter()
                .position(|&c| c == 0)
                .unwrap_or((n as usize).min(buf.len()));
            let device = String::from_utf16_lossy(&buf[..end]);
            if !device.is_empty() {
                map.push((device, format!(r"{}:\", letter as char)));
            }
        }
    }
    map
}

/// Resolves an active pagefile path returned by `K32EnumPageFilesW` (such as
/// `\??\C:\pagefile.sys`, `C:\pagefile.sys`, or `\Device\HarddiskVolume3\pagefile.sys`)
/// to its uppercase drive root (`C:\`).
fn resolve_active_root(path: &str, device_map: &[(String, String)]) -> Option<String> {
    let trimmed = path.trim();
    if let Some(rest) = trimmed.strip_prefix(r"\??\") {
        let drive = rest.get(..2).filter(|d| d.ends_with(':') && d.as_bytes()[0].is_ascii_alphabetic())?;
        return Some(format!(r"{}\", drive.to_ascii_uppercase()));
    }
    if let Some(drive) = trimmed.get(..2).filter(|d| d.ends_with(':') && d.as_bytes()[0].is_ascii_alphabetic()) {
        return Some(format!(r"{}\", drive.to_ascii_uppercase()));
    }
    let lower = trimmed.to_ascii_lowercase();
    for (device, root) in device_map {
        let dev_lower = device.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix(&dev_lower)
            && (rest.is_empty() || rest.starts_with('\\'))
        {
            return Some(root.to_ascii_uppercase());
        }
    }
    None
}

/// Queries the kernel for currently mounted active pagefile drive roots via
/// `K32EnumPageFilesW`. Never reads the registry; returns empty on failure.
fn active_pagefile_roots() -> Vec<String> {
    use windows_sys::Win32::System::ProcessStatus::{ENUM_PAGE_FILE_INFORMATION, K32EnumPageFilesW};
    unsafe extern "system" fn collect(
        ctx: *mut core::ffi::c_void,
        _info: *mut ENUM_PAGE_FILE_INFORMATION,
        filename: windows_sys::core::PCWSTR,
    ) -> windows_sys::core::BOOL {
        if ctx.is_null() || filename.is_null() {
            return 1;
        }
        // SAFETY: `ctx` points to our local `Vec<String>` for the duration of `K32EnumPageFilesW`.
        let out = unsafe { &mut *ctx.cast::<Vec<String>>() };
        let mut len = 0usize;
        // SAFETY: `filename` is a NUL-terminated UTF-16 string supplied by Windows.
        while len < 4096 && unsafe { *filename.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `filename[..len]` is valid UTF-16.
        let slice = unsafe { std::slice::from_raw_parts(filename, len) };
        out.push(String::from_utf16_lossy(slice));
        1
    }

    let mut raw_paths: Vec<String> = Vec::new();
    // SAFETY: `raw_paths` stays alive and pinned on the stack for the whole call.
    let ok = unsafe { K32EnumPageFilesW(Some(collect), (&raw mut raw_paths).cast()) };
    if ok == 0 || raw_paths.is_empty() {
        return Vec::new();
    }
    let device_map = dos_device_drives();
    let mut roots = Vec::new();
    for raw in &raw_paths {
        if let Some(root) = resolve_active_root(raw, &device_map)
            && !roots.contains(&root)
        {
            roots.push(root);
        }
    }
    roots
}

/// Cross-checks registry `PagingFiles` entries against active mounted pagefile
/// roots. Entries whose volume has no active pagefile are rejected and returned
/// in the second vector for logging. Fail-closed: if `active_roots` is empty,
/// no pagefile is credited.
fn filter_active_pagefiles(
    registry_entries: &[&str],
    active_roots: &[String],
    system_drive: &str,
) -> (Vec<Pagefile>, Vec<String>) {
    if active_roots.is_empty() {
        let ignored = registry_entries
            .iter()
            .filter_map(|e| parse_pagefile(e, system_drive))
            .map(|f| match f.max_mb {
                Some(mb) => format!("{} up to {mb} MB", f.root),
                None => format!("{} system-managed", f.root),
            })
            .collect();
        return (Vec::new(), ignored);
    }
    let active_upper: Vec<String> = active_roots.iter().map(|r| r.to_ascii_uppercase()).collect();
    let mut auto_managed = false;
    let mut active = Vec::new();
    let mut ignored = Vec::new();
    for &entry in registry_entries {
        if entry.trim_start().starts_with("?:") {
            auto_managed = true;
        }
        let Some(parsed) = parse_pagefile(entry, system_drive) else { continue };
        if active_upper.iter().any(|r| r == &parsed.root) {
            if !active.iter().any(|f: &Pagefile| f.root == parsed.root) {
                active.push(parsed);
            }
        } else {
            ignored.push(match parsed.max_mb {
                Some(mb) => format!("{} up to {mb} MB", parsed.root),
                None => format!("{} system-managed", parsed.root),
            });
        }
    }
    if auto_managed {
        for root in &active_upper {
            if !active.iter().any(|f| &f.root == root) {
                active.push(Pagefile { root: root.clone(), max_mb: None });
            }
        }
    }
    (active, ignored)
}

/// The system's currently active pagefiles, cross-checked against the registry
/// (`PagingFiles`). Returns `(active, ignored_inactive)`.
fn pagefiles() -> (Vec<Pagefile>, Vec<String>) {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RegGetValueW};
    let active_roots = active_pagefile_roots();
    if active_roots.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management");
    let value = wide("PagingFiles");
    let mut bytes = 0u32;
    // SAFETY: a size query, then the read into a buffer of that size.
    let sized = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if sized != 0 || bytes == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: as above; the buffer holds `bytes` bytes.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if read != 0 {
        return (Vec::new(), Vec::new());
    }
    let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let len = (bytes as usize / 2).min(buffer.len());
    let decoded = String::from_utf16_lossy(&buffer[..len]);
    let entries: Vec<&str> = decoded.split('\0').filter(|s| !s.is_empty()).collect();
    filter_active_pagefiles(&entries, &active_roots, &system_drive)
}

/// One `PagingFiles` entry: `<path> [<initial MB> <max MB>]`. No sizes, or a
/// maximum of 0: system-managed; `?:\pagefile.sys`: managed automatically,
/// on the system drive.
fn parse_pagefile(entry: &str, system_drive: &str) -> Option<Pagefile> {
    let mut parts = entry.split_whitespace();
    let path = parts.next()?;
    let drive = path.get(..2).filter(|d| d.ends_with(':'))?;
    let drive = if drive.starts_with('?') { system_drive.get(..2)? } else { drive };
    let sizes: Vec<u64> = parts.filter_map(|p| p.parse().ok()).collect();
    let max_mb = match sizes.as_slice() {
        [_, max] if *max > 0 => Some(*max),
        _ => None,
    };
    Some(Pagefile { root: format!(r"{}\", drive.to_ascii_uppercase()), max_mb })
}

/// A volume's size and its free space, in bytes.
fn volume_space(root: &str) -> Option<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
    let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
    // SAFETY: a path and three out-values of ours.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) } != 0;
    ok.then_some((total, free))
}

// The texture sweep may run for seconds inside a single submitted frame.
static NEXT_COMMIT_SAMPLE: AtomicU64 = AtomicU64::new(0);
static AVAILABLE_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
static RETRY_UPLOAD_AT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn allocation_error(error: &windows::core::Error) {
    if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
        RETRY_UPLOAD_AT.fetch_max(crate::host::coarse_ms().saturating_add(500), Ordering::Relaxed);
    }
}

thread_local! {
    static STAGING_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn note_staging_deferred() {
    STAGING_DEFERRED.set(true);
}

pub(crate) fn take_staging_deferred() -> bool {
    STAGING_DEFERRED.replace(false)
}

pub(crate) fn upload_refused() -> bool {
    crate::host::coarse_ms() < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
}

fn sample_commit(now: u64) -> u64 {
    let next = NEXT_COMMIT_SAMPLE.load(Ordering::Relaxed);
    if now >= next
        && NEXT_COMMIT_SAMPLE
            .compare_exchange(next, now.saturating_add(32), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Some(status) = memory_status()
    {
        AVAILABLE_COMMIT.store(available_commit(&status), Ordering::Relaxed);
    }
    AVAILABLE_COMMIT.load(Ordering::Relaxed)
}

/// Whether the shared GPU memory budget is under 10 GiB (7.2 GB on a
/// 16 GB PC) and card memory can be mapped by the CPU. Then windows and sends
/// default to card memory (`VICTORY_WINDOWS_BAR_MB=4096`, `VICTORY_SEND_BAR=1`).
pub(crate) fn shared_is_small() -> bool {
    static SMALL: OnceLock<bool> = OnceLock::new();
    *SMALL.get_or_init(|| {
        let Some(host) = crate::host::host() else { return false };
        let small = host.video_memory().is_some_and(|[_, _, budget, _]| small_budget(budget)) && host.mapped_card_memory();
        if small {
            tracing::info!("small shared GPU memory budget: windows and sends go to card memory (VICTORY_WINDOWS_BAR_MB=0, VICTORY_SEND_BAR=0 to opt out)");
        }
        small
    })
}

fn small_budget(budget: u64) -> bool {
    budget != 0 && budget < 10 * GIB
}

fn has_upload_reserve(commit: u64, bake: bool) -> bool {
    // Keep a protective floor against Rust/game OOM aborts without starving
    // bindless world textures or one-shot ped decoration bakes when steady-state
    // commit headroom sits in the 1-4 GiB range on 32 GiB hosts.
    commit >= if bake { 256 * MIB } else { 512 * MIB }
}

fn has_growth_reserve(commit: u64, bake: bool) -> bool {
    // Growing a fresh 64 MiB upload block for speculative bindless prefetch
    // requires more headroom than reusing slices already committed inside the
    // staging pool.
    commit >= if bake { 256 * MIB } else { 1024 * MIB }
}

/// Leave commit for game allocations and submissions already in flight while
/// still letting bindless textures and one-shot material bakes upload.
pub(crate) fn admit_texture_pass(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_upload_reserve(sample_commit(now), bake)
}

/// Whether the staging allocator may commit a brand-new OS upload buffer
/// (reusing existing free ranges in already-committed pool blocks stays open
/// whenever `admit_texture_pass` is true).
pub(crate) fn allow_staging_growth(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_growth_reserve(sample_commit(now), bake)
}

pub(crate) fn limited_host_ram() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| memory_status().is_some_and(|s| s.ullTotalPhys <= 32 * GIB))
}

/// PCs with under 24 GiB of RAM. Windows lets a card share at most half the
/// RAM, and the L0 caches of ours — the pools of upload and shared buffers,
/// the submission send spares, the buffers made ahead — add up past what is
/// left over for the game there: a 16 GB PC reached the 8 GiB shared cap in
/// ~95 s of world load and died on a host command list (`0x8007000E`,
/// issue #1520; the launcher's auto cap for them, 85a529b, was lost when the
/// script became a shim). Every default sized by this keeps its switch, and
/// an explicit switch decides as before. RAM that cannot be read is not
/// small: nothing is scaled then, as the launcher did before.
pub(crate) fn small_host_ram() -> bool {
    static SMALL: OnceLock<bool> = OnceLock::new();
    *SMALL.get_or_init(|| memory_status().is_some_and(|s| s.ullTotalPhys < 24 * GIB))
}

/// The default of a switch whose size follows [`small_host_ram`]: the value
/// read decides when given, else the small host's value or the large one's.
pub(crate) fn scaled_default(found: Option<u64>, small: u64, large: u64) -> u64 {
    scaled_default_with(small_host_ram(), found, small, large)
}

/// [`scaled_default`] with the host size a parameter, so a test can replay it.
fn scaled_default_with(small_ram: bool, found: Option<u64>, small: u64, large: u64) -> u64 {
    found.unwrap_or(if small_ram { small } else { large })
}

fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    if was {
        physical < 5 * GIB || commit < 6 * GIB
    } else {
        physical <= 3 * GIB || commit <= 4 * GIB
    }
}

/// Called by the once-per-second submission sweep. A failed sample keeps the last good state.
pub(crate) fn refresh() {
    let Some(status) = memory_status() else { return };
    let (physical, commit) = (status.ullAvailPhys, available_commit(&status));
    HEADROOM.store(physical.min(commit), Ordering::Relaxed);
    let was = pressured();
    let pressure = next_pressure(was, physical, commit);
    if pressure != was {
        PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                spare_scratch_mib = crate::host::ALIVE[4].load(Ordering::Relaxed) >> 20,
                game_filled_gpu_texture_mib = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                "host memory pressure: limiting texture prefetch and idle upload storage"
            );
        } else {
            tracing::info!(physical_free_mib = physical >> 20, available_commit_mib = commit >> 20, "host memory pressure cleared");
        }
    }
}

pub(crate) fn headroom() -> Option<u64> {
    let bytes = HEADROOM.load(Ordering::Relaxed);
    (bytes != u64::MAX).then_some(bytes)
}

/// The PC's memory free now, in bytes (0 if Windows does not say).
pub(crate) fn physical_free() -> u64 {
    memory_status().map_or(0, |s| s.ullAvailPhys)
}

pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed)
}

/// How long host copies of placed textures whose title memory is no longer
/// mapped may stay cached, when the PC's own memory is tight: 5 s below a
/// quarter of RAM (at most 16 GiB left), 1 s below 8 GiB. `None`: enough
/// host memory, keep the card's 10-minute rule.
///
/// The card's rule ([`crate::host::vram_keep_below`]) only looks at VRAM;
/// on a 64 GB host with 14 GB left it kept 12.8 GB of host textures, 5.2 GB
/// of them for title memory that was unmapped. Only unmapped copies are
/// taken, so mapped, hot textures keep the full cache.
/// `VICTORY_HOST_TEXTURE_SWEEP=0` restores the card-only rule.
pub(crate) fn host_texture_idle_ms() -> Option<u64> {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_HOST_TEXTURE_SWEEP").is_none_or(|v| v != "0")) {
        return None;
    }
    host_texture_idle_for(headroom()?, total_physical())
}

pub(crate) fn host_room_low() -> bool {
    host_texture_idle_ms().is_some()
}

fn total_physical() -> u64 {
    static TOTAL: OnceLock<u64> = OnceLock::new();
    *TOTAL.get_or_init(|| memory_status().map_or(0, |s| s.ullTotalPhys))
}

fn host_texture_idle_for(head: u64, total: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    let line = (total / 4).min(16 * GIB);
    if head < 8 * GIB {
        Some(1_000)
    } else if head < line {
        Some(5_000)
    } else {
        None
    }
}

/// True when OS commit headroom is critically low (< 1.5 GiB) or an allocation
/// just failed with `E_OUTOFMEMORY`, requiring emergency throttling.
pub(crate) fn critical_commit() -> bool {
    let now = crate::host::coarse_ms();
    now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) || sample_commit(now) < 1536 * MIB
}

/// A soft per-frame admission limit. A single texture can cross it. The
/// queue retains unserved slots so they can be retried on later frames.
pub(crate) fn prefetch_limit(bytes: u64, pressure: bool, critical: bool, limited: bool, staging: u64) -> u64 {
    if critical {
        bytes.min(16 << 20)
    } else if pressure || (limited && staging >= GIB) {
        bytes.min(64 << 20)
    } else {
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagefile_entries_say_their_volume_and_largest_size() {
        let f = parse_pagefile(r"?:\pagefile.sys", "C:").unwrap();
        assert_eq!((f.root.as_str(), f.max_mb), (r"C:\", None));
        let f = parse_pagefile(r"d:\pagefile.sys 0 0", "C:").unwrap();
        assert_eq!((f.root.as_str(), f.max_mb), (r"D:\", None));
        let f = parse_pagefile(r"C:\pagefile.sys 16384 49152", "C:").unwrap();
        assert_eq!((f.root.as_str(), f.max_mb), (r"C:\", Some(49152)));
        assert!(parse_pagefile("", "C:").is_none());
    }

    #[test]
    fn inactive_registry_pagefiles_are_never_credited_and_growth_respects_disk_reserve() {
        let device_map = vec![
            (r"\Device\HarddiskVolume1".to_owned(), r"C:\".to_owned()),
            (r"\Device\HarddiskVolume10".to_owned(), r"E:\".to_owned()),
        ];
        assert_eq!(
            resolve_active_root(r"\Device\HarddiskVolume1\pagefile.sys", &device_map).as_deref(),
            Some(r"C:\")
        );
        assert_eq!(
            resolve_active_root(r"\Device\HarddiskVolume10\pagefile.sys", &device_map).as_deref(),
            Some(r"E:\")
        );
        assert_eq!(resolve_active_root(r"\??\C:\pagefile.sys", &device_map).as_deref(), Some(r"C:\"));
        assert_eq!(resolve_active_root(r"d:\pagefile.sys", &device_map).as_deref(), Some(r"D:\"));

        // Registry lists both C: (active) and E: (inactive, not mounted on disk):
        // ONLY C: is credited; E: is rejected.
        let entries = [r"c:\pagefile.sys 0 0", r"e:\pagefile.sys 16384 32768"];
        let (active, ignored) = filter_active_pagefiles(&entries, &[r"C:\".to_owned()], "C:");
        assert_eq!(active, vec![Pagefile { root: r"C:\".to_owned(), max_mb: None }]);
        assert_eq!(ignored, vec![r"E:\ up to 32768 MB".to_owned()]);

        // Fail-closed: if no active pagefile is mounted, nothing is credited.
        let (none_active, all_ignored) = filter_active_pagefiles(&entries, &[], "C:");
        assert!(none_active.is_empty());
        assert_eq!(all_ignored.len(), 2);

        // Auto-managed (`?:\pagefile.sys`) picks up an active pagefile even if Windows placed it on D:\.
        let (auto, auto_ignored) = filter_active_pagefiles(&[r"?:\pagefile.sys"], &[r"D:\".to_owned()], "C:");
        assert_eq!(auto, vec![Pagefile { root: r"D:\".to_owned(), max_mb: None }]);
        assert_eq!(auto_ignored, vec![r"C:\ system-managed".to_owned()]);

        // Disk-space reserve cap: C: has 200 GiB total (1/8 = 25 GiB max), current pagefile is 10 GiB,
        // so theoretical growth is 15 GiB; with 12 GiB free and 8 GiB reserve, only 4 GiB is credited.
        let phys = 24 * GIB;
        let total_pf = phys + 10 * GIB;
        let growth_tight = compute_commit_growth(&active, phys, total_pf, |_| Some((200 * GIB, 12 * GIB)));
        assert_eq!(growth_tight, 4 * GIB);
        // Under the 8 GiB disk reserve, 0 growth is credited.
        let growth_full = compute_commit_growth(&active, phys, total_pf, |_| Some((200 * GIB, 6 * GIB)));
        assert_eq!(growth_full, 0);
        // With ample free disk space (46 GiB), capped to system-managed max - current = 15 GiB.
        let growth_ample = compute_commit_growth(&active, phys, total_pf, |_| Some((200 * GIB, 46 * GIB)));
        assert_eq!(growth_ample, 15 * GIB);
    }

    #[test]
    fn live_active_pagefiles_return_valid_drive_roots() {
        let roots = active_pagefile_roots();
        for root in &roots {
            assert!(root.len() == 3 && root.ends_with(r":\"), "unexpected active pagefile root: {root}");
        }
        let (active, _ignored) = pagefiles();
        for pf in &active {
            assert!(roots.contains(&pf.root), "credited pagefile {} must be active", pf.root);
        }
    }

    #[test]
    fn bake_and_lookahead_leave_room_for_live_game_allocations() {
        for (commit, bake, lookahead, growth) in [
            (128 * MIB, false, false, false),
            (256 * MIB, true, false, false),
            (512 * MIB, true, true, false),
            (768 * MIB, true, true, false),
            (1024 * MIB, true, true, true),
        ] {
            assert_eq!(has_upload_reserve(commit, true), bake);
            assert_eq!(has_upload_reserve(commit, false), lookahead);
            assert_eq!(has_growth_reserve(commit, false), growth);
        }
    }

    #[test]
    fn a_budget_of_a_16_gb_pc_is_small_and_one_of_32_is_not() {
        assert!(small_budget(7224 * MIB));
        assert!(!small_budget(16 * GIB));
        assert!(!small_budget(0), "no answer is not a small budget");
    }

    #[test]
    fn either_constraint_enters_pressure_and_both_must_recover() {
        assert!(next_pressure(false, 12 * GIB, 4 * GIB));
        assert!(next_pressure(false, 3 * GIB, 16 * GIB));
        assert!(next_pressure(true, 4 * GIB, 7 * GIB));
        assert!(next_pressure(true, 6 * GIB, 5 * GIB));
        assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
        assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
    }

    #[test]
    fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
        assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
        assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
        assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
    }

    #[test]
    fn host_texture_idle_follows_host_commit_not_only_the_card() {
        assert_eq!(host_texture_idle_for(20 * GIB, 64 * GIB), None);
        assert_eq!(host_texture_idle_for(16 * GIB, 64 * GIB), None);
        assert_eq!(host_texture_idle_for(15 * GIB, 64 * GIB), Some(5_000));
        assert_eq!(host_texture_idle_for(8 * GIB, 64 * GIB), Some(5_000));
        assert_eq!(host_texture_idle_for(7 * GIB, 64 * GIB), Some(1_000));
        assert_eq!(host_texture_idle_for(9 * GIB, 32 * GIB), None);
        assert_eq!(host_texture_idle_for(7 * GIB, 32 * GIB), Some(1_000));
        assert_eq!(host_texture_idle_for(GIB, 0), None);
    }

    #[test]
    fn a_scaled_default_takes_the_switch_and_falls_back_by_host_size() {
        // An explicit value decides on any host, 0 included.
        assert_eq!(scaled_default_with(true, Some(0), 128, 1024), 0);
        assert_eq!(scaled_default_with(false, Some(7), 128, 1024), 7);
        // Unset: the small host's value under 24 GiB of RAM, the large one's on
        // bigger machines.
        assert_eq!(scaled_default_with(true, None, 128, 1024), 128);
        assert_eq!(scaled_default_with(false, None, 128, 1024), 1024);
    }
}
