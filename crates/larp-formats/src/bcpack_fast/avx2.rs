//! The lanes on AVX2 (where the processor has them): the same schedule as
//! [`super::lanes`], with the lanes' state held in bit masks, rounds in
//! which no lane can reach a fragment's end run without its checks, the
//! round's input bytes scattered to the lanes with one shuffle and the
//! symbols written with one blend, and each model's decode tables in one
//! block. Ported from readmet3xt-lab/foxhound (Texbirds' 2262afb,
//! `lanes_slice_avx2`), GPL-3.0. Its output is the scalar lanes' byte for
//! byte (the tests in `super::tests` check it on every layout). Ported to
//! larp from DropItLikeItsHot e4d8ad75c (`dilih-formats` `bcpack/avx2.rs`).

use super::{BUCKETS, Error, LOW, MODELS, ROUND_BYTES, Tables};
use std::arch::x86_64::*;

/// A bucket's rANS parameters; bucket 0 has `start` 1 and `freq - 1`
/// folded in, so a symbol's decode needs no branch for it.
#[derive(Clone, Copy, Default)]
#[repr(C, align(16))]
struct Bucket {
    start: u16,
    freq: u16,
    base: u16,
    _pad: u16,
    recip: u64,
}

/// One model's decode tables together: a lane loads one pointer a symbol.
#[derive(Clone, Copy)]
pub(super) struct ModelTable {
    /// The bucket of each 256-slot window's first slot; bit 7 set when a
    /// later bucket starts inside the window.
    win: [u8; 256],
    buckets: [Bucket; BUCKETS],
    start: [u32; BUCKETS + 1],
}

/// The decode tables of every model, from the parsed frequencies and starts.
pub(super) fn models(
    freq: &[[u32; BUCKETS]; MODELS],
    start: &[[u32; BUCKETS + 1]; MODELS],
) -> Box<[ModelTable; MODELS]> {
    let none = ModelTable {
        win: [0; 256],
        buckets: [Bucket::default(); BUCKETS],
        start: [0; BUCKETS + 1],
    };
    let mut models = Box::new([none; MODELS]);
    for (m, mt) in models.iter_mut().enumerate() {
        let used = m / 16 + 2;
        for b in 0..used {
            mt.buckets[b] = if b == 0 {
                Bucket {
                    start: 1,
                    freq: (freq[m][0] - 1) as u16,
                    ..Default::default()
                }
            } else {
                Bucket {
                    start: start[m][b] as u16,
                    freq: freq[m][b] as u16,
                    base: 1 << (b - 1),
                    _pad: 0,
                    recip: (1u64 << 32).div_ceil(u64::from(freq[m][b])),
                }
            };
        }
        mt.start = start[m];
        for (window, w) in mt.win.iter_mut().enumerate() {
            let first = (window as u32) << 8;
            let idx = start[m][1..].iter().filter(|&&s| s <= first).count();
            let crosses = start[m][idx + 1] <= first + 255;
            *w = idx as u8 | if crosses { 0x80 } else { 0 };
        }
    }
    models
}

/// One rANS symbol of model `mt` from state `x`: `(symbol, next state)`.
#[inline(always)]
fn decode_symbol_model(mt: &ModelTable, x: u32) -> (u8, u32) {
    let slot = x & 0xffff;
    let entry = mt.win[(slot >> 8) as usize];
    let b = if entry & 0x80 == 0 {
        usize::from(entry)
    } else {
        let mut b = usize::from(entry & 0x7f);
        while mt.start[b + 1] <= slot {
            b += 1;
        }
        b
    };
    let bk = &mt.buckets[b];
    let offset = slot.wrapping_sub(u32::from(bk.start));
    let q = ((u64::from(offset) * bk.recip) >> 32) as u32;
    let f = u32::from(bk.freq);
    let sym = (u32::from(bk.base) + q) as u8;
    (
        sym,
        (x >> 16)
            .wrapping_sub(q)
            .wrapping_mul(f)
            .wrapping_add(offset),
    )
}

/// Whether the AVX2 lanes run, read once: where the CPU has AVX2, unless
/// `LARP_BCPACK_SCALAR=1` forces the scalar lanes.
pub(super) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::is_x86_feature_detected!("avx2")
    })
}

/// The lanes of one of the six layouts, on AVX2. Only call where the CPU has it ([`on`]).
pub(super) fn lanes(
    t: &Tables,
    widths: &[u8],
    per: usize,
    blocks: usize,
    src: &[u8],
    records: &mut [u8],
) -> Result<(), Error> {
    // SAFETY: the callers check the CPU has AVX2 (`on`, the tests).
    unsafe {
        match (widths.len(), per) {
            (12, 1) => {
                lanes_slice_avx2::<12, 1>(t, widths.try_into().unwrap(), blocks, src, records)
            }
            (12, 2) => {
                lanes_slice_avx2::<12, 2>(t, widths.try_into().unwrap(), blocks, src, records)
            }
            (16, 2) => {
                lanes_slice_avx2::<16, 2>(t, widths.try_into().unwrap(), blocks, src, records)
            }
            _ => unreachable!("no BCPack layout has {} lanes x {per}", widths.len()),
        }
    }
}

/// For each 8-bit mask `m`, `SCATTER_SHUF[m][j]` is the byte index `0..popcnt(m)`
/// for bit `j` if set, or `0x80` (zero in `pshufb`) if clear.
const SCATTER_SHUF: [[u8; 8]; 256] = {
    let mut table = [[0x80u8; 8]; 256];
    let mut m = 0usize;
    while m < 256 {
        let mut idx = 0u8;
        let mut bit = 0usize;
        while bit < 8 {
            if (m >> bit) & 1 != 0 {
                table[m][bit] = idx;
                idx += 1;
            }
            bit += 1;
        }
        m += 1;
    }
    table
};

/// For `k in 0..=8` and 8-bit mask `m`, keeps only the lowest `k` set bits of `m`.
const KEEP_LOW_BITS: [[u8; 256]; 9] = {
    let mut table = [[0u8; 256]; 9];
    let mut k = 0usize;
    while k <= 8 {
        let mut m = 0usize;
        while m < 256 {
            let mut rem = m as u8;
            let mut keep = 0u8;
            let mut i = 0usize;
            while i < k && rem != 0 {
                let lsb = rem & rem.wrapping_neg();
                keep |= lsb;
                rem ^= lsb;
                i += 1;
            }
            table[k][m] = keep;
            m += 1;
        }
        k += 1;
    }
    table
};

#[target_feature(enable = "avx2")]
#[inline]
unsafe fn mask16_to_epi8(m: u32) -> __m128i {
    let shuf = _mm_setr_epi8(0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1);
    let v = _mm_shuffle_epi8(_mm_cvtsi32_si128(m as i32), shuf);
    let bits = _mm_setr_epi8(1, 2, 4, 8, 16, 32, 64, -128, 1, 2, 4, 8, 16, 32, 64, -128);
    _mm_cmpeq_epi8(_mm_and_si128(v, bits), bits)
}

#[target_feature(enable = "avx2")]
unsafe fn lanes_slice_avx2<const N: usize, const PER: usize>(
    t: &Tables,
    widths: &[u8; N],
    blocks: usize,
    src: &[u8],
    records: &mut [u8],
) -> Result<(), Error> {
    let stride = N * PER;
    let total_pos = blocks * PER;
    debug_assert!(N <= 16);
    debug_assert!(records.len() >= blocks * stride);

    let full = (1u32 << N) - 1;
    let mut xs = [0u32; 16];
    let mut lefts = [0u32; 16];
    let mut latches = [0u8; 16];
    let mut outs = [0u8; 16];
    let mut phases = [0u8; 16];
    let mut flags = [0u8; 16];
    let mut cur_model: [&ModelTable; 16] = [&t.models[0]; 16];

    let mut need_mask = full;
    let mut latch_mask = 0u32;
    let mut out_mask = 0u32;
    let mut stalled_mask = 0u32;
    let mut fast_mask = 0u32;
    let mut safe_rounds = 0u32;

    let mut src_pos = 0usize;
    let mut pos = 0usize;
    let mut done = 0u32;
    let mut idle = 0u32;

    while pos < total_pos {
        let active_mask = full & !stalled_mask;
        if fast_mask == full {
            if safe_rounds == 0 {
                let mut min_left = u32::MAX;
                for j in 0..N {
                    if lefts[j] < min_left {
                        min_left = lefts[j];
                    }
                }
                safe_rounds = min_left.saturating_sub(1);
            }
            if safe_rounds > 0 {
                safe_rounds -= 1;
                let mut active = active_mask;
                let mut refilled = 0u32;
                let mut decoded = 0u32;
                while active != 0 {
                    let j0 = active.trailing_zeros() as usize;
                    let bit0 = 1u32 << j0;
                    active &= active - 1;

                    let mut x0 = xs[j0];
                    let rf0 = (x0 < LOW) & ((latch_mask & bit0) != 0);
                    let r0 = u32::from(rf0);
                    lefts[j0] -= r0;
                    x0 = if rf0 {
                        (x0 << 8) | u32::from(latches[j0])
                    } else {
                        x0
                    };
                    refilled |= r0 << j0;

                    if active != 0 {
                        let j1 = active.trailing_zeros() as usize;
                        let bit1 = 1u32 << j1;
                        active &= active - 1;

                        let mut x1 = xs[j1];
                        let rf1 = (x1 < LOW) & ((latch_mask & bit1) != 0);
                        let r1 = u32::from(rf1);
                        lefts[j1] -= r1;
                        x1 = if rf1 {
                            (x1 << 8) | u32::from(latches[j1])
                        } else {
                            x1
                        };
                        refilled |= r1 << j1;

                        if x0 > LOW {
                            let (s0, nx0) = decode_symbol_model(cur_model[j0], x0);
                            xs[j0] = nx0;
                            outs[j0] = s0;
                            decoded |= bit0;
                        } else {
                            xs[j0] = x0;
                        }
                        if x1 > LOW {
                            let (s1, nx1) = decode_symbol_model(cur_model[j1], x1);
                            xs[j1] = nx1;
                            outs[j1] = s1;
                            decoded |= bit1;
                        } else {
                            xs[j1] = x1;
                        }
                    } else if x0 > LOW {
                        let (s0, nx0) = decode_symbol_model(cur_model[j0], x0);
                        xs[j0] = nx0;
                        outs[j0] = s0;
                        decoded |= bit0;
                    } else {
                        xs[j0] = x0;
                    }
                }
                latch_mask &= !refilled;
                out_mask |= decoded;
                need_mask = (need_mask & stalled_mask) | (active_mask & !latch_mask);
                if safe_rounds == 0 {
                    for j in 0..N {
                        if lefts[j] <= 1 {
                            fast_mask &= !(1u32 << j);
                        }
                    }
                }
            } else {
                for j in 0..N {
                    if lefts[j] <= 1 {
                        fast_mask &= !(1u32 << j);
                    }
                }
                continue;
            }
        } else {
            safe_rounds = 0;
            let mut active = active_mask;
            while active != 0 {
                let j = active.trailing_zeros() as usize;
                let bit = 1u32 << j;
                active &= active - 1;
                if phases[j] != 3 {
                    if latch_mask & bit != 0 {
                        let b = latches[j];
                        latch_mask &= !bit;
                        need_mask |= bit;
                        match phases[j] {
                            0 => {
                                let group = widths[j] - (b >> 6);
                                let m = usize::from(group * 16 + (b & 15));
                                cur_model[j] = &t.models[m];
                                flags[j] = u8::from(b & 0x20 != 0) | (u8::from(b & 0x10 != 0) << 1);
                                lefts[j] = 0;
                                phases[j] = 1;
                            }
                            1 if flags[j] & 1 != 0 => {
                                lefts[j] = u32::from(b);
                                phases[j] = 2;
                            }
                            1 => {
                                lefts[j] = u32::from(b) + 1;
                                phases[j] = 3;
                                if lefts[j] > 1 {
                                    fast_mask |= bit;
                                }
                            }
                            _ => {
                                lefts[j] = (u32::from(b) << 8 | lefts[j]) + 257;
                                phases[j] = 3;
                                fast_mask |= bit;
                            }
                        }
                    }
                    continue;
                }
                let mut x = xs[j];
                if x < LOW && latch_mask & bit != 0 {
                    lefts[j] = lefts[j].wrapping_sub(1);
                    x = (x << 8) | u32::from(latches[j]);
                    latch_mask &= !bit;
                }
                if lefts[j] != 0 && latch_mask & bit == 0 {
                    need_mask |= bit;
                } else {
                    need_mask &= !bit;
                }
                if x > LOW {
                    let (sym, next_x) = decode_symbol_model(cur_model[j], x);
                    xs[j] = next_x;
                    outs[j] = sym;
                    out_mask |= bit;
                    if lefts[j] > 1 {
                        fast_mask |= bit;
                    } else {
                        fast_mask &= !bit;
                    }
                } else if lefts[j] != 0 {
                    xs[j] = x;
                    if lefts[j] > 1 {
                        fast_mask |= bit;
                    } else {
                        fast_mask &= !bit;
                    }
                } else {
                    phases[j] = 0;
                    fast_mask &= !bit;
                    if latch_mask & bit == 0 {
                        need_mask |= bit;
                    } else {
                        need_mask &= !bit;
                    }
                    if flags[j] & 2 != 0 {
                        xs[j] = 0;
                    }
                }
            }
        }

        // Phase B: branchless PSHUFB scatter for up to 8 input bytes.
        let waiting_mask = out_mask & done;
        let want_mask = need_mask & !waiting_mask;
        let avail = src.len() - src_pos;
        let take_n: usize;
        if want_mask == 0 || avail == 0 {
            take_n = 0;
            stalled_mask = waiting_mask;
        } else if avail >= ROUND_BYTES {
            let lo = (want_mask & 0xff) as usize;
            let cnt_lo = lo.count_ones() as usize;
            let hi = ((want_mask >> 8) & 0xff) as usize;
            let rem_budget = ROUND_BYTES - cnt_lo;
            let hi_take = usize::from(KEEP_LOW_BITS[rem_budget][hi]);
            let cnt_hi = hi_take.count_ones() as usize;
            take_n = cnt_lo + cnt_hi;
            let taken_mask = (lo as u32) | ((hi_take as u32) << 8);

            let src_u64 =
                unsafe { u64::from_le_bytes(*(src.as_ptr().add(src_pos) as *const [u8; 8])) };
            src_pos += take_n;
            let src_lo_v = _mm_cvtsi64_si128(src_u64 as i64);
            let src_hi_v = if cnt_lo < 8 {
                _mm_cvtsi64_si128((src_u64 >> (cnt_lo * 8)) as i64)
            } else {
                _mm_setzero_si128()
            };
            let shuf_lo = unsafe { _mm_loadl_epi64(SCATTER_SHUF[lo].as_ptr() as *const __m128i) };
            let shuf_hi =
                unsafe { _mm_loadl_epi64(SCATTER_SHUF[hi_take].as_ptr() as *const __m128i) };
            let new_lo = _mm_shuffle_epi8(src_lo_v, shuf_lo);
            let new_hi = _mm_shuffle_epi8(src_hi_v, shuf_hi);
            let new_latches = _mm_unpacklo_epi64(new_lo, new_hi);
            let take_mask_v = unsafe { mask16_to_epi8(taken_mask) };
            let old_latches = unsafe { _mm_loadu_si128(latches.as_ptr() as *const __m128i) };
            let merged_latches = _mm_blendv_epi8(old_latches, new_latches, take_mask_v);
            unsafe { _mm_storeu_si128(latches.as_mut_ptr() as *mut __m128i, merged_latches) };
            latch_mask |= taken_mask;

            let rem_want = want_mask & !taken_mask;
            stalled_mask = waiting_mask | if take_n == ROUND_BYTES { rem_want } else { 0 };
        } else {
            let mut wm = want_mask;
            take_n = (wm.count_ones() as usize).min(ROUND_BYTES).min(avail);
            let mut taken_mask = 0u32;
            for &b in &src[src_pos..src_pos + take_n] {
                let j = wm.trailing_zeros() as usize;
                wm &= wm - 1;
                taken_mask |= 1u32 << j;
                latches[j] = b;
            }
            src_pos += take_n;
            latch_mask |= taken_mask;
            stalled_mask = waiting_mask | if take_n == ROUND_BYTES { wm } else { 0 };
        }

        // Phase B2: SIMD masked emit into records.
        let emit_mask = out_mask & !stalled_mask;
        if emit_mask != 0 {
            let block_base = (pos / PER) * stride;
            let sub = pos % PER;
            let outs_v = unsafe { _mm_loadu_si128(outs.as_ptr() as *const __m128i) };
            if PER == 1 {
                if block_base + 16 <= records.len() {
                    let ptr = unsafe { records.as_mut_ptr().add(block_base) as *mut __m128i };
                    let old = unsafe { _mm_loadu_si128(ptr) };
                    let em_v = unsafe { mask16_to_epi8(emit_mask) };
                    let merged = _mm_blendv_epi8(old, outs_v, em_v);
                    unsafe { _mm_storeu_si128(ptr, merged) };
                } else {
                    let rec = &mut records[block_base..block_base + stride];
                    let mut em = emit_mask;
                    while em != 0 {
                        let j = em.trailing_zeros() as usize;
                        em &= em - 1;
                        rec[j] = outs[j];
                    }
                }
            } else if block_base + 32 <= records.len() {
                let ptr = unsafe { records.as_mut_ptr().add(block_base) as *mut __m256i };
                let old = unsafe { _mm256_loadu_si256(ptr) };
                let mut vals = _mm256_cvtepu8_epi16(outs_v);
                let mut em_v = _mm256_cvtepu8_epi16(unsafe { mask16_to_epi8(emit_mask) });
                if sub != 0 {
                    vals = _mm256_slli_epi16(vals, 8);
                    em_v = _mm256_slli_epi16(em_v, 8);
                }
                let merged = _mm256_blendv_epi8(old, vals, em_v);
                unsafe { _mm256_storeu_si256(ptr, merged) };
            } else {
                let rec = &mut records[block_base..block_base + stride];
                let mut em = emit_mask;
                while em != 0 {
                    let j = em.trailing_zeros() as usize;
                    em &= em - 1;
                    rec[j * PER + sub] = outs[j];
                }
            }
            out_mask &= !emit_mask;
            done |= emit_mask;
        }

        let mut moved = emit_mask != 0;
        if done == full {
            pos += 1;
            done = 0;
            moved = true;
        }
        idle = if take_n > 0 || moved { 0 } else { idle + 1 };
        if idle > 3 {
            return Err(Error("the stream ends early or is corrupt"));
        }
    }
    Ok(())
}
