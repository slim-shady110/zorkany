//! Small card-local UAV hash buffers packed into shared 4 MiB chunks
//! (`LARP_PACK_SMALL`, auto ON under `LARP_AUTO_4GB`, OFF on >= 8 GB cards;
//! `0`/`off` disables, `1` forces on).
//!
//! Each `Shadow`'s `Card::before` hash buffer is only 16 bytes per 64 KiB piece
//! (~256 B to 32 KiB), but a standalone committed buffer takes at least 64 KiB.
//! Packing them into shared 4 MiB UAV chunks (accessed strictly via root UAV
//! `GetGPUVirtualAddress() + offset`) eliminates 64 KiB alignment waste, and
//! freed slots are returned through `crate::host::retire_release` after in-flight
//! GPU submissions complete.

use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

/// Minimum slot size (256 bytes keeps each 16-byte hash aligned to cache lines).
pub(crate) const LEAST: u64 = 256;
/// Maximum packed slot size; larger hash buffers stay standalone.
pub(crate) const MOST: u64 = 32 << 10;
const CLASSES: usize = (MOST / LEAST).trailing_zeros() as usize + 1;
/// Shared chunk size (4 MiB).
pub(crate) const CHUNK: u64 = 4 << 20;

pub(crate) fn parse_on(value: Option<&str>, _auto_4gb: bool) -> bool {
    match value.map(str::trim) {
        Some(v) if !v.is_empty() => {
            v != "0"
                && !v.eq_ignore_ascii_case("off")
                && !v.eq_ignore_ascii_case("false")
                && !v.eq_ignore_ascii_case("no")
        }
        _ => false,
    }
}

/// Whether `Card::before` hash buffers are packed into shared 4 MiB chunks.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_on(
            std::env::var("LARP_PACK_SMALL").ok().as_deref(),
            crate::host::auto_4gb(),
        );
        if on {
            tracing::info!(
                chunk_mb = CHUNK >> 20,
                least = LEAST,
                most = MOST,
                "pack: small Card::before hash buffers packed into shared 4 MiB UAV chunks (LARP_PACK_SMALL=0 disables)"
            );
        }
        on
    })
}

pub(crate) fn class_of(bytes: u64) -> Option<usize> {
    if bytes == 0 || bytes > MOST {
        return None;
    }
    Some((bytes.max(LEAST).next_power_of_two() / LEAST).trailing_zeros() as usize)
}

pub(crate) const fn class_bytes(class: usize) -> u64 {
    LEAST << class
}

struct Slab {
    chunks: u32,
    bump: u64,
    free: [Vec<(u32, u64)>; CLASSES],
}

impl Default for Slab {
    fn default() -> Self {
        Self {
            chunks: 0,
            bump: 0,
            free: std::array::from_fn(|_| Vec::new()),
        }
    }
}

impl Slab {
    fn take(&mut self, class: usize) -> Option<(u32, u64)> {
        if let Some(slot) = self.free[class].pop() {
            return Some(slot);
        }
        if self.chunks == 0 {
            return None;
        }
        let size = class_bytes(class);
        let at = self.bump.next_multiple_of(size);
        if at + size > CHUNK {
            return None;
        }
        self.bump = at + size;
        Some((self.chunks - 1, at))
    }

    fn grow(&mut self) -> u32 {
        let id = self.chunks;
        self.chunks += 1;
        self.bump = 0;
        id
    }

    fn give(&mut self, class: usize, chunk: u32, offset: u64) {
        self.free[class].push((chunk, offset));
    }
}

struct Pack {
    slab: Slab,
    /// `(resource, base_gpu_va)` per chunk; kept alive for the process lifetime.
    chunks: Vec<(ID3D12Resource, u64)>,
}

// SAFETY: ID3D12Resource is free-threaded.
unsafe impl Send for Pack {}

static BEFORE: Mutex<Option<Pack>> = Mutex::new(None);

/// A packed slot inside a shared `BEFORE` chunk.
#[derive(Clone, Copy)]
pub(crate) struct Slot {
    class: usize,
    chunk: u32,
    offset: u64,
    gpu: u64,
}

impl Slot {
    pub(crate) fn gpu(&self) -> u64 {
        self.gpu
    }
}

/// Deferred return token: when dropped inside `crate::host::retire_release`,
/// returns the slot back to `BEFORE`'s free list.
pub(crate) struct ReturnSlot(Slot);

impl Drop for ReturnSlot {
    fn drop(&mut self) {
        let mut guard = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pack) = guard.as_mut() {
            pack.slab.give(self.0.class, self.0.chunk, self.0.offset);
        }
    }
}

/// Retires a packed slot through Larp's fence-deferred reaper so in-flight GPU
/// submissions finish before the slot is reused.
pub(crate) fn retire_slot(slot: Slot) {
    crate::host::retire_release(0, ReturnSlot(slot));
}

/// Allocates a packed slot for `bytes` of `Card::before` hash data, growing by
/// one 4 MiB chunk via `make_chunk` when needed. Returns `None` if `LARP_PACK_SMALL`
/// is off, `bytes > MOST`, or chunk allocation fails.
pub(crate) fn take_before(bytes: u64, make_chunk: impl FnOnce(u64) -> Option<ID3D12Resource>) -> Option<Slot> {
    if !on() {
        return None;
    }
    let class = class_of(bytes)?;
    {
        let mut guard = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pack) = guard.as_mut()
            && let Some((chunk, offset)) = pack.slab.take(class)
        {
            let gpu = pack.chunks[chunk as usize].1 + offset;
            return Some(Slot { class, chunk, offset, gpu });
        }
    }
    // Allocate a new 4 MiB chunk outside the lock.
    let res = make_chunk(CHUNK)?;
    // SAFETY: live D3D12 buffer resource.
    let base_gpu = unsafe { res.GetGPUVirtualAddress() };
    let mut guard = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
    let pack = guard.get_or_insert_with(|| Pack { slab: Slab::default(), chunks: Vec::new() });
    let id = pack.slab.grow();
    debug_assert_eq!(id as usize, pack.chunks.len());
    pack.chunks.push((res, base_gpu));
    let (chunk, offset) = pack.slab.take(class)?;
    let gpu = pack.chunks[chunk as usize].1 + offset;
    Some(Slot { class, chunk, offset, gpu })
}

#[cfg(test)]
mod tests {
    use super::{CHUNK, LEAST, MOST, Slab, class_bytes, class_of, parse_on};

    #[test]
    fn parse_on_defaults_off_and_honors_overrides() {
        assert!(!parse_on(None, true));
        assert!(!parse_on(None, false));
        assert!(!parse_on(Some("0"), true));
        assert!(!parse_on(Some("off"), true));
        assert!(parse_on(Some("1"), false));
        assert!(parse_on(Some("1"), true));
    }

    #[test]
    fn slab_packs_reuses_and_grows_non_overlapping_slots() {
        assert_eq!(class_of(0), None);
        assert_eq!(class_of(MOST + 1), None);
        assert_eq!(class_bytes(class_of(48).unwrap()), LEAST);
        assert_eq!(class_bytes(class_of(512).unwrap()), 512);

        let mut s = Slab::default();
        assert_eq!(s.take(0), None);
        assert_eq!(s.grow(), 0);
        let a = s.take(0).unwrap();
        let b = s.take(0).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.0, 0);
        assert_eq!(b.1 - a.1, LEAST);
        s.give(0, a.0, a.1);
        assert_eq!(s.take(0), Some(a));
        // Fill chunk with MOST slots to force growth.
        let big = class_of(MOST).unwrap();
        let mut count = 0;
        while s.take(big).is_some() {
            count += 1;
        }
        assert!(count > 0 && count <= (CHUNK / MOST) as usize);
        assert_eq!(s.grow(), 1);
        assert_eq!(s.take(big), Some((1, 0)));
    }
}
