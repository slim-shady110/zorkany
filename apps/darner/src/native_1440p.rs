//! A 2560x1440 SDR display for the supported Series X retail image (the game,
//! 1.0.2.1): the title presents at 3840x2160 on Series X, its scene drawn at
//! 2560x1440 and scaled up by its own temporal pass. With 1440p asked for
//! (`DARNER_NATIVE_1440P=1`, or `DARNER_RENDER_1080P=1` for a 1920x1080
//! scene scaled to 1440p), the title's own settings get what Series S's
//! preset gives them, with a 2560x1440 output, and the UI memory pool and the
//! temporal scene scale are patched before the image is mapped. The SDR
//! display mode stays at stock 3840x2160, as Series S keeps it. The title then
//! makes a 1440p output, lays its UI and pause map out on the 3840x2160 size
//! they are authored for, scales them onto the 2560x1440 targets, and runs no
//! 4K pass.
//!
//! Series S's preset sets three video settings: the legacy UI flag (1), the
//! legacy UI size (3840x2160) and the output size (1920x1080). Every reader
//! (the UI layout, the title's screen size `0x92D7924`, the pause map's
//! target size) takes what it needs from them. Series X's preset has the flag
//! at 0 and no legacy size, so with a 1440p output its menus and HUD were laid
//! out on a 2560x1440 stage with their 4K-sized content, 1.5 times too large.
//!
//! Ported from DexNom's fork (DexNom/VIctory, `apps/darner/src/native_1440p.rs`,
//! GPL-3.0-or-later), its native 1440p part only. Every field is checked
//! against the stock bytes first: another build is refused, not patched.

use anyhow::{Context, Result, ensure};
use darner_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
use darner_hle::streamline::Mode;
use darner_loader::PreparedImage;

/// Whether `bytes` are the stock ones whose BLAKE3 hash (hex) is `hash`.
/// The stock bytes of each place patched are kept as their hash only: no
/// bytes of the title are in this repository.
pub(super) fn same(bytes: &[u8], hash: &str) -> bool {
    blake3::hash(bytes).to_hex().as_str() == hash
}

pub(super) const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const ALLOW_MODDED_ENV: &str = "DARNER_ALLOW_MODDED";

fn allow_modded() -> bool {
    std::env::var(ALLOW_MODDED_ENV).as_deref() == Ok("1")
}

/// The output size. `DARNER_NATIVE_SIZE=WxH` asks for one (1280..=7680 by
/// 720..=4320, multiples of 8). Otherwise it follows the shape of the main
/// monitor: 2560x1440 on a 16:9 one (as before), and on a wider one with
/// at least 1440 lines 1440 lines with the width of that shape, so the title
/// draws a picture of the monitor's shape and nothing is stretched or boxed:
/// 3440x1440 on 21:9, 5120x1440 on 32:9. Any other monitor (fewer lines,
/// or taller than 16:9) gets 2560x1440 (see [`for_monitor`]).
pub(super) fn size() -> (u32, u32) {
    static SIZE: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        let asked = std::env::var("DARNER_NATIVE_SIZE").ok().and_then(|v| {
            let (w, h) = v.trim().split_once(['x', 'X'])?;
            Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?))
        });
        match asked {
            Some(size) if usable(size) && starts(size) => size,
            Some(size) if usable(size) && held_to_1440(size).is_some() => {
                let held = held_to_1440(size).unwrap_or(DEFAULT);
                println!(
                    "display        DARNER_NATIVE_SIZE={}x{}: the game does not start with more than 1440 lines in a shape wider than 16:9; {}x{} is used",
                    size.0, size.1, held.0, held.1
                );
                held
            }
            // Fewer than 1440 lines, or taller than 16:9: the title's UI
            // targets are smaller than its pool and it stops at its assert at
            // once (`int3` at `0x247AF2D`; a 1080p monitor with
            // DARNER_NATIVE_SIZE=1920x1080 on Series X, 2026-12-03).
            Some(size) if usable(size) => {
                println!(
                    "display        DARNER_NATIVE_SIZE={}x{} left out: the game stops at start below 1440 lines or taller than 16:9; 2560x1440 is used (the window scales it to the screen)",
                    size.0, size.1
                );
                DEFAULT
            }
            // The monitor's shape only with DARNER_NATIVE_WIDE=1: a wider
            // output (3440x1440) breaks the picture past 2560 columns (the
            // title's upscaler and window stay 2560 wide: a seam at 74.4%,
            // a ghosted half-head; issues 4015 4044 4058 3735 3707 3246).
            _ if std::env::var("DARNER_NATIVE_WIDE").as_deref() == Ok("1") => {
                monitor_size().map_or(DEFAULT, for_monitor)
            }
            _ => DEFAULT,
        }
    })
}

/// The output size before this was settable, and still the one for 16:9.
const DEFAULT: (u32, u32) = (2560, 1440);

/// Whether the title starts with an output of this size: 1440 lines and no
/// taller than 16:9 (see [`for_monitor`]), or more lines in 16:9 exactly
/// (3840x2160). A wider shape with more than 1440 lines does not start
/// (3840x1600 on the release, 2026-12-03): [`held_to_1440`] gives it 1440.
fn starts((w, h): (u32, u32)) -> bool {
    let wide = u64::from(w) * 9 >= u64::from(h) * 16;
    let sixteen_nine = u64::from(w) * 9 == u64::from(h) * 16;
    wide && (h == DEFAULT.1 || (h > DEFAULT.1 && sixteen_nine))
}

/// A shape wider than 16:9 with more than 1440 lines, held to 1440 lines
/// with its width in proportion (a multiple of 8): 3840x1600 gives 3456x1440.
fn held_to_1440((w, h): (u32, u32)) -> Option<(u32, u32)> {
    if h <= DEFAULT.1 || u64::from(w) * 9 <= u64::from(h) * 16 {
        return None;
    }
    let width = (u64::from(DEFAULT.1) * u64::from(w) / u64::from(h)) as u32 / 8 * 8;
    let size = (width, DEFAULT.1);
    (usable(size) && starts(size)).then_some(size)
}

fn usable((w, h): (u32, u32)) -> bool {
    (1280..=7680).contains(&w) && (720..=4320).contains(&h) && w % 8 == 0 && h % 8 == 0
}

/// The output size for a monitor of `w` by `h` pixels (see [`size`]).
fn for_monitor((w, h): (u32, u32)) -> (u32, u32) {
    if w == 0 || h == 0 {
        return DEFAULT;
    }
    // 16:9 within 1%: as before.
    if (u64::from(w) * 9).abs_diff(u64::from(h) * 16) * 100 <= u64::from(h) * 16 {
        return DEFAULT;
    }
    // Only a wider monitor with room for 1440 lines keeps its shape. Below
    // 1440 lines (1920x1200, 2560x1080, 3840x1080, or a scaled ultrawide:
    // 5120x1440 at 125% reads 4096x1152) and on taller shapes (2560x1600),
    // the title makes smaller UI targets than the 2560x1440 ones the UI pool
    // is sized for, leaves more than 0x1FFFFF of it over and stops at its
    // assert (`int3` at `0x247AF2D`, every start). 2560x1440 starts there.
    if h < DEFAULT.1 || u64::from(w) * 9 < u64::from(h) * 16 {
        return DEFAULT;
    }
    let height = h.min(DEFAULT.1) / 8 * 8;
    let width = (u64::from(height) * u64::from(w) / u64::from(h)) as u32 / 8 * 8;
    let size = (width.min(7680), height);
    if usable(size) { size } else { DEFAULT }
}

/// The main monitor's size in pixels.
#[cfg(windows)]
fn monitor_size() -> Option<(u32, u32)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    // SAFETY: plain queries. (The process is not DPI aware yet, so a scaled
    // desktop reports its scaled size; the shape is what counts here.)
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?))
}

#[cfg(not(windows))]
fn monitor_size() -> Option<(u32, u32)> {
    None
}

pub(super) fn width() -> u32 {
    size().0
}
pub(super) fn height() -> u32 {
    size().1
}
const SDR_MODE: u32 = 0x0615_c100;
const STOCK_SDR_MODE: &str = "abfb5438d8153b6a0b8d08f33f4f0066e5383925b55aacc5f669131f3f51d4cf";
const LEGACY_UI_WIDTH: u32 = 3840;
const LEGACY_UI_HEIGHT: u32 = 2160;
/// The UI memory pool's size in the UI setup at `0x247AD10`: `mov ecx,
/// 0x4000000`, the Series X value (Series S: `0x5200000`, picked by
/// `cmovne` on the title's Series S check).
const UI_POOL: u32 = 0x0247_ad4a;
/// The same pool's Series S size, five bytes before: `mov eax, 0x5200000`
/// (82 MiB), which the `cmovne` takes on Series S only. Patched only on
/// Series S, so Series X images stay byte for byte as they were.
const UI_POOL_S: u32 = 0x0247_ad45;
const TEMPORAL_SCALE: u32 = 0x028f_1e7e;
/// The settings collection's copy (`0x1D70750`), which every settings store
/// goes through (the init's apply, the runtime updates, the backups): its
/// last store of the video block and the `vzeroupper` after it (11 bytes).
/// The video settings start at collection `+0x450`, so the legacy UI flag is
/// at `+0x638` (settings `+0x1E8`, byte), the legacy UI size at
/// `+0x63C/+0x640` (`+0x1EC/+0x1F0`) and the output size at `+0x654/+0x658`
/// (`+0x204/+0x208`).
const SETTINGS_COPY: u32 = 0x01d7_0b98;
const STOCK_SETTINGS_COPY: &str = "9d8829e6720f7624fd7004b8905ccfd6e1d9c6610ec186100f8350e091344038";
const SETTINGS_COPY_LEN: usize = 11;
/// Padding (`int3`, 60 bytes from `0x55FF284`) between two functions, inside
/// the mapped code.
const SETTINGS_CAVE: u32 = 0x055f_f285;
const SETTINGS_CAVE_LEN: usize = 59;

/// Our code for the cave: the copy's store (as `vmovdqu`, the same store),
/// then the three settings as Series S has them, with a 2560x1440 output, and
/// the jump back after the patched site.
fn settings_cave_bytes() -> Result<Vec<u8>> {
    settings_cave_bytes_for((width(), height()))
}

/// [`settings_cave_bytes`] with an output of `output`.
fn settings_cave_bytes_for(output: (u32, u32)) -> Result<Vec<u8>> {
    let pair = |w: u32, h: u32| (u64::from(h) << 32 | u64::from(w)).to_le_bytes();
    let mut cave = Vec::with_capacity(SETTINGS_CAVE_LEN);
    cave.extend_from_slice(&[0xc5, 0xfe, 0x7f, 0x86, 0x38, 0x06, 0, 0]); // vmovdqu [rsi+0x638], ymm0
    cave.extend_from_slice(&[0xc6, 0x86, 0x38, 0x06, 0, 0, 0x01]); // mov byte [rsi+0x638], 1
    cave.extend_from_slice(&[0x48, 0xb8]); // mov rax, legacy size
    cave.extend_from_slice(&pair(LEGACY_UI_WIDTH, LEGACY_UI_HEIGHT));
    cave.extend_from_slice(&[0x48, 0x89, 0x86, 0x3c, 0x06, 0, 0]); // mov [rsi+0x63c], rax
    cave.extend_from_slice(&[0x48, 0xb8]); // mov rax, output size
    cave.extend_from_slice(&pair(output.0, output.1));
    cave.extend_from_slice(&[0x48, 0x89, 0x86, 0x54, 0x06, 0, 0]); // mov [rsi+0x654], rax
    cave.extend_from_slice(&[0xc5, 0xf8, 0x77]); // vzeroupper
    let back = i64::from(SETTINGS_COPY) + SETTINGS_COPY_LEN as i64 - (i64::from(SETTINGS_CAVE) + cave.len() as i64 + 5);
    cave.push(0xe9); // jmp back
    cave.extend_from_slice(&i32::try_from(back)?.to_le_bytes());
    ensure!(cave.len() <= SETTINGS_CAVE_LEN, "settings cave code too long");
    Ok(cave)
}

/// `jmp cave` and NOPs over the copy's last store.
fn settings_copy_bytes() -> Result<[u8; SETTINGS_COPY_LEN]> {
    let mut site = [0x90; SETTINGS_COPY_LEN];
    site[0] = 0xe9;
    let to = i64::from(SETTINGS_CAVE) - (i64::from(SETTINGS_COPY) + 5);
    site[1..5].copy_from_slice(&i32::try_from(to)?.to_le_bytes());
    Ok(site)
}

/// Bytes of one 64 KiB-aligned, 64 KiB-tiled RGBA8 UI surface.
fn ui_surface_bytes(width: u32, height: u32) -> Result<u64> {
    let texture = Texture::new(&TextureDesc {
        dimension: Dimension::Tex2d,
        width,
        height,
        depth_or_array: 1,
        mips: 1,
        format: 28,
        samples: 1,
        swizzle: Swizzle::SW_64KB_D_X,
    })
    .map_err(|error| anyhow::anyhow!("UI surface layout ({width}x{height}): {error:?}"))?;
    Ok(texture.size.next_multiple_of(64 * 1024))
}

/// The UI memory pool: two legacy UI surfaces and two UI targets of
/// `targets`' size, rounded to 2 MiB. Series S's stock pool is this with its
/// 1920x1080 targets.
fn ui_pool_bytes(targets: (u32, u32)) -> Result<u32> {
    let bytes = ui_surface_bytes(LEGACY_UI_WIDTH, LEGACY_UI_HEIGHT)? * 2 + ui_surface_bytes(targets.0, targets.1)? * 2;
    Ok(u32::try_from(bytes.next_multiple_of(2 << 20))?)
}

/// The Series S UI pool for `output`: the 2560x1440 targets' size (as on
/// Series X), and at a 3840x2160 output (`DARNER_NATIVE_SIZE=3840x2160`,
/// experimental, with DLSS) room for 3840x2160 targets, 0x8000000 (128 MiB),
/// with which a Series S start reached the world (2026-12-02).
fn ui_pool_s_bytes(output: (u32, u32)) -> Result<u32> {
    ui_pool_bytes(if output == (3840, 2160) { output } else { DEFAULT })
}

/// Patches `image` for a 2560x1440 output; the scene is drawn at 2560x1440,
/// or at 1920x1080 with `render_1080p`. Returns the scene's size. With
/// `series_s` the Series S pool size is grown too: its stock 82 MiB holds
/// two 3840x2160 legacy surfaces and two 1920x1080 targets, not 1440p ones
/// ([`ui_pool_s_bytes`]).
pub(super) fn prepare(image: &mut PreparedImage, render_1080p: bool, series_s: bool) -> Result<(u32, u32)> {
    ensure!(
        allow_modded() || image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "1440p output is only known for the retail build {RETAIL_BUILD} (set {ALLOW_MODDED_ENV}=1 to allow a modded copy)"
    );

    // The SDR mode stays at stock 3840x2160: the pause map's targets and the
    // title's screen size follow the layout size, which stays 4K as on
    // Series S. Only checked here.
    ensure!(same(&field::<16>(image, SDR_MODE)?[..], STOCK_SDR_MODE), "unexpected Series X SDR mode");

    // With the legacy UI flag set, the UI setup makes two 3840x2160 legacy
    // UI surfaces and two 2560x1440 UI targets in one pool, and asserts that
    // no more than 0x1FFFFF of it is left over (`0x247AF25`). Rounded to
    // 2 MiB: 0x5E00000 (94 MiB). The stock Series X 64 MiB had no room for
    // the legacy surfaces (the title's allocator asserted, `int3` at
    // `0x56A2AFD`). The UI targets stay 2560x1440 at every output size: sized
    // for a wider output (3440x1440: 12.25 MiB more), more than 0x1FFFFF was
    // left over and every start stopped at that assert (`int3` at `0x247AF2D`).
    let pool_size = ui_pool_bytes(DEFAULT)?;
    let pool = field::<5>(image, UI_POOL)?;
    ensure!(*pool == [0xb9, 0, 0, 0, 4], "unexpected Series X UI pool size");
    pool[1..].copy_from_slice(&pool_size.to_le_bytes());
    if series_s {
        let pool_s = field::<5>(image, UI_POOL_S)?;
        ensure!(*pool_s == [0xb8, 0, 0, 0x20, 5], "unexpected Series S UI pool size");
        pool_s[1..].copy_from_slice(&ui_pool_s_bytes(size())?.to_le_bytes());
    }

    // The output settings as Series S's preset has them (legacy UI flag 1,
    // legacy UI size 3840x2160), with a 2560x1440 output, written into the
    // title's settings each time they are stored. The rest of the preset
    // stays Series X.
    let site = field::<SETTINGS_COPY_LEN>(image, SETTINGS_COPY)?;
    ensure!(same(&site[..], STOCK_SETTINGS_COPY), "unexpected settings copy");
    let cave = field::<SETTINGS_CAVE_LEN>(image, SETTINGS_CAVE)?;
    ensure!(cave.iter().all(|b| *b == 0xcc), "settings cave is not free padding");
    let code = settings_cave_bytes()?;
    cave[..code.len()].copy_from_slice(&code);
    *field::<SETTINGS_COPY_LEN>(image, SETTINGS_COPY)? = settings_copy_bytes()?;

    let scale = field::<4>(image, TEMPORAL_SCALE)?;
    ensure!(*scale == (2.0f32 / 3.0).to_le_bytes(), "unexpected Series X temporal scene scale");
    let (render_width, render_height) = if render_1080p { (1920, 1080) } else { (width(), height()) };
    *scale = (render_width as f32 / width() as f32).to_le_bytes();
    // The Settings preview panels' viewport (`0x58048D4`) loads the legacy
    // UI size, which is right with the legacy flag set: left stock.
    Ok((render_width, render_height))
}

/// The Series S output of [`prepare_series_s_720p`].
pub(super) const S_720P: (u32, u32) = (1280, 720);

/// `DARNER_SERIES_S_720P=1` (off by default): Series S with a 1280x720 output
/// instead of its 1920x1080 one ([`prepare_series_s_720p`]).
pub(super) fn series_s_720p_asked() -> bool {
    series_s_720p_for(std::env::var("DARNER_SERIES_S_720P").ok().as_deref())
}

/// [`series_s_720p_asked`] for a switch value: only `1` asks.
fn series_s_720p_for(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| v.trim() == "1")
}

/// Patches a Series S `image` for a 1280x720 output ([`S_720P`]): the three
/// video settings as Series S's preset has them (legacy UI flag 1, legacy UI
/// size 3840x2160) with the output 1280x720, written by the cave the 1440p
/// output uses ([`settings_cave_bytes_for`]), and the Series S UI pool sized
/// for two 1280x720 targets ([`ui_pool_bytes`]: 0x4800000, 72 MiB, from the
/// stock 82 MiB for 1920x1080 ones). The pool must leave at most 0x1FFFFF over
/// or the title stops at its assert (`int3` at `0x247AF2D`); the stock pool
/// with 720p targets would leave 10.75 MiB.
///
/// Every place is checked against its stock bytes (their BLAKE3 hashes, or the
/// stock pool instruction) before any is written: on a mismatch nothing is
/// written and the start goes on with the stock 1920x1080 output.
///
/// Why: on a 4 GB card the world's targets alone held 1,040-1,140 MB (RTX 3050
/// Laptop, 2026-12-04), and the output-sized ones, DLSS's output and frame
/// generation's work all scale with the output's pixels (0.44 of 1080p's).
pub(super) fn prepare_series_s_720p(image: &mut PreparedImage) -> Result<()> {
    ensure!(
        allow_modded() || image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "720p output is only known for the retail build {RETAIL_BUILD} (set {ALLOW_MODDED_ENV}=1 to allow a modded copy)"
    );
    let pool_size = ui_pool_bytes(S_720P)?;
    let code = settings_cave_bytes_for(S_720P)?;
    let copy = settings_copy_bytes()?;
    // Checked, all of them, before anything is written.
    ensure!(*field::<5>(image, UI_POOL_S)? == [0xb8, 0, 0, 0x20, 5], "unexpected Series S UI pool size");
    ensure!(same(&field::<SETTINGS_COPY_LEN>(image, SETTINGS_COPY)?[..], STOCK_SETTINGS_COPY), "unexpected settings copy");
    ensure!(field::<SETTINGS_CAVE_LEN>(image, SETTINGS_CAVE)?.iter().all(|b| *b == 0xcc), "settings cave is not free padding");
    field::<5>(image, UI_POOL_S)?[1..].copy_from_slice(&pool_size.to_le_bytes());
    field::<SETTINGS_CAVE_LEN>(image, SETTINGS_CAVE)?[..code.len()].copy_from_slice(&code);
    *field::<SETTINGS_COPY_LEN>(image, SETTINGS_COPY)? = copy;
    Ok(())
}

/// The title's renderer selection: `mov eax, 6; cmovne eax, ecx` (the
/// title's own temporal pass, or on Series S with the upscaler there the
/// FidelityFX path, 7).
const RENDERER_SELECTION: u32 = 0x007e_9421;
const STOCK_RENDERER_SELECTION: &str = "f0633abf37df17124108b1e37be64645bd4b2412b0524c2f89334f22bd948464";
/// The FidelityFX path's render size: the console check's result (Series S)
/// is noted as the FidelityFX quality mode and picks the scaled branch
/// (`movzx eax, al; mov [r14+0x90], eax; test al, al; jne`), whose scale
/// multiplies the output size.
const UPSCALER_SIZING: u32 = 0x028e_f69a;
const STOCK_UPSCALER_SIZING: &str = "2ae2ac102d12ca003cb218413ef018e4dba68fc2003654a30c1743e13a820ffd";
/// The native branch's load of 1.0, and the scaled branch's of the scale.
const NATIVE_LOAD: u32 = 0x028e_f6a8;
const STOCK_NATIVE_LOAD: &str = "2579c24601d173b086a8136edf54ffd82720e6bf186f9139274bb09a45ddadf5";
const SCALED_LOAD: u32 = 0x028e_f6b2;
const STOCK_SCALED_LOAD: &str = "e218882c95d2e16163a409d55b3451519414eb87c4d6220785dc09852d4e14f4";
/// The scale the scaled branch loads (shared with other code: not written).
const UPSCALER_SCALE: u32 = 0x0615_d95c;

/// `DARNER_RENDERER_TEMPORAL=1`: the title's own temporal pass (renderer 6)
/// every time, also where it takes its FidelityFX path without DLSS (Series
/// S): the scene stays at the title's own size (720p for 1080p) and its
/// temporal pass scales it up, in place of the shipping FSR4 network, which
/// took about 3.4 ms of an RTX 3060's frame at 720p to 1080p (the title's
/// temporal resolve, 1.6 ms).
pub(super) fn prepare_temporal(image: &mut PreparedImage) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the renderer selection is only known for the retail build {RETAIL_BUILD}"
    );
    ensure!(same(&field::<8>(image, RENDERER_SELECTION)?[..], STOCK_RENDERER_SELECTION), "unexpected renderer selection");
    *field::<8>(image, RENDERER_SELECTION)? = [0xb8, 6, 0, 0, 0, 0x90, 0x90, 0x90];
    Ok(())
}

/// Makes the title render through its FidelityFX upscaler path (renderer 7,
/// as Series S does) with the scene at `mode`'s scale of the output, so that
/// DLSS can take its upscale dispatches over (`darner_hle::modules::fidelityfx`).
/// On Series X the stock title uses its own temporal pass instead and never
/// loads its upscaler. The FidelityFX quality mode the title notes is
/// `mode`'s; the temporal scene scale (the title's own pass, and
/// `prepare`'s 1440p patch) is set to the same scale, as the stock Series X
/// image pairs them (2/3 each). Every patched instruction is checked against
/// the stock bytes first; nothing is written if one differs.
///
/// From DexNom's fork (DexNom/VIctory, `apps/darner/src/native_1440p.rs`,
/// `prepare_fsr_4k`, GPL-3.0-or-later), there for a 4K output; kept here
/// with the 1440p one.
pub(super) fn prepare_upscaler(image: &mut PreparedImage, mode: Mode) -> Result<()> {
    ensure!(
        allow_modded() || image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the upscaler path is only known for the retail build {RETAIL_BUILD} (set {ALLOW_MODDED_ENV}=1 to allow a modded copy)"
    );
    ensure!(same(&field::<8>(image, RENDERER_SELECTION)?[..], STOCK_RENDERER_SELECTION), "unexpected renderer selection");
    ensure!(same(&field::<14>(image, UPSCALER_SIZING)?[..], STOCK_UPSCALER_SIZING), "unexpected upscaler render size selection");
    ensure!(same(&field::<10>(image, NATIVE_LOAD)?[..], STOCK_NATIVE_LOAD), "unexpected upscaler native scale load");
    ensure!(same(&field::<8>(image, SCALED_LOAD)?[..], STOCK_SCALED_LOAD), "unexpected upscaler scaled load");
    ensure!(*field::<4>(image, UPSCALER_SCALE)? == (2.0f32 / 3.0).to_le_bytes(), "unexpected upscaler scale");
    let temporal = f32::from_le_bytes(*field::<4>(image, TEMPORAL_SCALE)?);
    ensure!(
        temporal == 2.0 / 3.0 || temporal == 1.0,
        "unexpected temporal scene scale {temporal} (stock 2/3, or 1 with the 1440p output)"
    );
    // Renderer 7 every time it is asked (the console check has run).
    *field::<8>(image, RENDERER_SELECTION)? = [0xb8, 7, 0, 0, 0, 0x90, 0x90, 0x90];
    // `mov eax, mode; mov [r14+0x90], eax; jmp scaled`.
    *field::<14>(image, UPSCALER_SIZING)? = [0xb8, mode.ffx_mode(), 0, 0, 0, 0x41, 0x89, 0x86, 0x90, 0, 0, 0, 0xeb, 0x0a];
    if mode != Mode::Quality {
        // The jump leaves the native branch unreached: its load's operand
        // becomes a literal of ours, which the scaled branch loads.
        let literal = NATIVE_LOAD + 4;
        *field::<4>(image, literal)? = mode.scale().to_le_bytes();
        let displacement = literal as i32 - (SCALED_LOAD as i32 + 8);
        *field::<4>(image, SCALED_LOAD + 4)? = displacement.to_le_bytes();
    }
    *field::<4>(image, TEMPORAL_SCALE)? = mode.scale().to_le_bytes();
    Ok(())
}

/// The scene at the output's size with no upscaler (`DARNER_NATIVE_4K=1`
/// on Series X, DLSS off): the stock path is left as it is, its own
/// temporal pass still resolves the picture, and only that pass's scene
/// scale goes from 2/3 (a 2560x1440 scene for the 3840x2160 output) to 1.
/// A scene of that size needs `heap_budget`'s room. Checked against the
/// stock value first.
pub(super) fn prepare_native_scene(image: &mut PreparedImage) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the full-size scene is only known for the retail build {RETAIL_BUILD}"
    );
    let scale = field::<4>(image, TEMPORAL_SCALE)?;
    ensure!(*scale == (2.0f32 / 3.0).to_le_bytes(), "unexpected Series X temporal scene scale");
    *scale = 1.0f32.to_le_bytes();
    Ok(())
}

fn field<const N: usize>(image: &mut PreparedImage, rva: u32) -> Result<&mut [u8; N]> {
    let offset = image.info.rva_to_file_offset(rva).context("display profile field missing")? as usize;
    image
        .bytes
        .get_mut(offset..offset + N)
        .context("incomplete display profile field")?
        .try_into()
        .context("invalid display profile field length")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the retail executable named by `DARNER_DISPLAY_PROFILE_TEST_IMAGE`
    /// (not part of the repository): the four fields hold what a 1440p
    /// output needs, for both scene sizes; without it, nothing is checked.
    #[test]
    fn the_output_follows_the_monitor_shape() {
        assert_eq!(for_monitor((1920, 1080)), (2560, 1440));
        assert_eq!(for_monitor((3840, 2160)), (2560, 1440));
        assert_eq!(for_monitor((3440, 1440)), (3440, 1440));
        assert_eq!(for_monitor((5120, 1440)), (5120, 1440));
        assert_eq!(for_monitor((5120, 2160)), (3408, 1440));
        assert_eq!(for_monitor((3840, 1820)), (3032, 1440));
        assert_eq!(for_monitor((0, 0)), (2560, 1440));
        // Below 1440 lines or taller than 16:9: 2560x1440, which starts.
        assert_eq!(for_monitor((2560, 1080)), (2560, 1440));
        assert_eq!(for_monitor((3840, 1080)), (2560, 1440));
        assert_eq!(for_monitor((4096, 1152)), (2560, 1440));
        assert_eq!(for_monitor((2752, 1152)), (2560, 1440));
        assert_eq!(for_monitor((1920, 1200)), (2560, 1440));
        assert_eq!(for_monitor((2560, 1600)), (2560, 1440));
        assert_eq!(for_monitor((3840, 2400)), (2560, 1440));
        // An asked size the title starts with: 1440 lines or more, no taller than 16:9.
        assert!(starts((2560, 1440)) && starts((3840, 2160)) && starts((3440, 1440)));
        assert!(!starts((1920, 1080)) && !starts((2560, 1600)) && !starts((1280, 720)));
        // A wide shape over 1440 lines did not start (3840x1600): held to 1440 lines.
        assert!(!starts((3840, 1600)) && !starts((5120, 2160)));
        assert_eq!(held_to_1440((3840, 1600)), Some((3456, 1440)));
        assert_eq!(held_to_1440((5120, 2160)), Some((3408, 1440)));
        assert_eq!(held_to_1440((3840, 2160)), None);
        assert_eq!(held_to_1440((3440, 1440)), None);
    }

    /// The pool sizes by the formula: Series S's stock one (1920x1080
    /// targets), the 1440p one, and Series S's at a 3840x2160 output.
    #[test]
    fn ui_pool_sizes() {
        assert_eq!(ui_pool_bytes((1920, 1080)).unwrap(), 0x520_0000);
        assert_eq!(ui_pool_bytes(DEFAULT).unwrap(), 0x5e0_0000);
        assert_eq!(ui_pool_s_bytes(DEFAULT).unwrap(), 0x5e0_0000);
        assert_eq!(ui_pool_s_bytes((3440, 1440)).unwrap(), 0x5e0_0000);
        assert_eq!(ui_pool_s_bytes((3840, 2160)).unwrap(), 0x800_0000);
    }

    #[test]
    fn series_s_720p_is_off_unless_asked_for_with_1() {
        assert!(!series_s_720p_for(None), "off by default");
        assert!(series_s_720p_for(Some("1")));
        assert!(series_s_720p_for(Some(" 1 ")));
        assert!(!series_s_720p_for(Some("0")));
        assert!(!series_s_720p_for(Some("on")));
    }

    #[test]
    fn the_720p_pool_holds_two_legacy_surfaces_and_two_720p_targets_within_the_assert() {
        // Stock Series S: two 3840x2160 legacy surfaces and two 1920x1080 targets, 82 MiB.
        assert_eq!(ui_pool_bytes((1920, 1080)).unwrap(), 0x520_0000);
        let pool = ui_pool_bytes(S_720P).unwrap();
        assert_eq!(pool, 0x480_0000, "72 MiB");
        // What the surfaces take, unrounded: the title asserts that at most 0x1FFFFF is left.
        let used = ui_surface_bytes(LEGACY_UI_WIDTH, LEGACY_UI_HEIGHT).unwrap() * 2
            + ui_surface_bytes(S_720P.0, S_720P.1).unwrap() * 2;
        assert!(u64::from(pool) >= used && u64::from(pool) - used <= 0x1F_FFFF, "left over: {:#x}", u64::from(pool) - used);
        // The stock pool would leave too much over at 720p: the assert's case.
        assert!(0x520_0000 - used > 0x1F_FFFF);
    }

    #[test]
    fn the_720p_cave_writes_a_1280x720_output_and_fits() {
        let code = settings_cave_bytes_for(S_720P).unwrap();
        assert!(code.len() <= SETTINGS_CAVE_LEN);
        let pair = |w: u32, h: u32| (u64::from(h) << 32 | u64::from(w)).to_le_bytes();
        let output = pair(1280, 720);
        assert!(code.windows(8).any(|w| w == output), "the output size is in the cave");
        assert!(code.windows(8).any(|w| w == pair(LEGACY_UI_WIDTH, LEGACY_UI_HEIGHT)), "the legacy UI size stays 3840x2160");
        // Only the output size differs from the 1440p cave.
        let other = settings_cave_bytes_for(DEFAULT).unwrap();
        assert_eq!(code.len(), other.len());
        assert_eq!(code.iter().zip(&other).filter(|(a, b)| a != b).count(), output.iter().zip(pair(DEFAULT.0, DEFAULT.1).iter()).filter(|(a, b)| a != b).count());
    }

    #[test]
    fn patches_the_retail_image_for_a_720p_series_s_output() {
        let Some(path) = std::env::var_os("DARNER_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let mut image = darner_loader::prepare(&bytes).unwrap();
        prepare_series_s_720p(&mut image).unwrap();
        assert_eq!(*field::<5>(&mut image, UI_POOL_S).unwrap(), [0xb8, 0x00, 0x00, 0x80, 0x04]);
        assert_eq!(*field::<SETTINGS_COPY_LEN>(&mut image, SETTINGS_COPY).unwrap(), settings_copy_bytes().unwrap());
        let code = settings_cave_bytes_for(S_720P).unwrap();
        let cave = *field::<SETTINGS_CAVE_LEN>(&mut image, SETTINGS_CAVE).unwrap();
        assert_eq!(cave[..code.len()], code[..]);
        assert!(cave[code.len()..].iter().all(|b| *b == 0xcc), "the rest of the cave stays padding");
        // The Series X pool, the SDR mode and the temporal scale are not touched.
        assert_eq!(*field::<5>(&mut image, UI_POOL).unwrap(), [0xb9, 0, 0, 0, 4]);
        assert!(same(&field::<16>(&mut image, SDR_MODE).unwrap()[..], STOCK_SDR_MODE));
        assert_eq!(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap(), (2.0f32 / 3.0).to_le_bytes());
    }

    #[test]
    fn a_changed_copy_is_left_whole_by_the_720p_patch() {
        let Some(path) = std::env::var_os("DARNER_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        // A copy whose settings copy is already changed: refused, and not one byte written,
        // the pool's included (it is checked first and written last).
        let mut image = darner_loader::prepare(&bytes).unwrap();
        field::<SETTINGS_COPY_LEN>(&mut image, SETTINGS_COPY).unwrap()[3] ^= 0xff;
        let before = image.bytes.clone();
        assert!(prepare_series_s_720p(&mut image).is_err());
        assert!(image.bytes == before, "nothing written on a mismatch");
        // Patched once already: the second time finds no stock bytes and writes nothing.
        let mut image = darner_loader::prepare(&bytes).unwrap();
        prepare_series_s_720p(&mut image).unwrap();
        let once = image.bytes.clone();
        assert!(prepare_series_s_720p(&mut image).is_err());
        assert!(image.bytes == once);
    }

    #[test]
    fn grows_the_series_s_ui_pool_to_the_series_x_size() {
        let Some(path) = std::env::var_os("DARNER_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        // Series X: the Series S size stays stock.
        let mut image = darner_loader::prepare(&bytes).unwrap();
        prepare(&mut image, false, false).unwrap();
        assert_eq!(*field::<5>(&mut image, UI_POOL_S).unwrap(), [0xb8, 0, 0, 0x20, 5]);
        // Series S: both sizes are the 1440p one.
        let mut image = darner_loader::prepare(&bytes).unwrap();
        prepare(&mut image, false, true).unwrap();
        let x = *field::<5>(&mut image, UI_POOL).unwrap();
        let s = *field::<5>(&mut image, UI_POOL_S).unwrap();
        assert_eq!((s[0], &s[1..]), (0xb8, &x[1..]));
        assert!(u32::from_le_bytes(x[1..].try_into().unwrap()) > 0x0520_0000);
    }

    #[test]
    fn patches_the_retail_image_for_1440p() {
        let Some(path) = std::env::var_os("DARNER_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        for (render_1080p, scene) in [(false, (2560, 1440)), (true, (1920, 1080))] {
            let mut image = darner_loader::prepare(&bytes).unwrap();
            assert_eq!(prepare(&mut image, render_1080p, false).unwrap(), scene);
            assert!(same(&field::<16>(&mut image, SDR_MODE).unwrap()[..], STOCK_SDR_MODE));
            let scale = f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap());
            assert_eq!((width() as f32 * scale) as u32, scene.0);
            // The UI pool holds two legacy surfaces and two 1440p targets.
            assert_eq!(*field::<5>(&mut image, UI_POOL).unwrap(), [0xb9, 0x00, 0x00, 0xe0, 0x05]);
            // The settings copy jumps to the cave, whose jump comes back
            // right after the patched site.
            assert_eq!(*field::<SETTINGS_COPY_LEN>(&mut image, SETTINGS_COPY).unwrap(), settings_copy_bytes().unwrap());
            let code = settings_cave_bytes().unwrap();
            let cave = *field::<SETTINGS_CAVE_LEN>(&mut image, SETTINGS_CAVE).unwrap();
            assert_eq!(cave[..code.len()], code[..]);
            let back = i32::from_le_bytes(code[code.len() - 4..].try_into().unwrap());
            assert_eq!((SETTINGS_CAVE + code.len() as u32).wrapping_add_signed(back), SETTINGS_COPY + SETTINGS_COPY_LEN as u32);
            // Patched once, the image is no longer the stock one: refused.
            assert!(prepare(&mut image, render_1080p, false).is_err());
        }
    }

    /// With the retail executable (as above): renderer 6 every time, and a
    /// second patch refused (the bytes are no longer the stock ones).
    #[test]
    fn patches_the_renderer_to_its_temporal_pass() {
        let Some(path) = std::env::var_os("DARNER_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let mut image = darner_loader::prepare(&bytes).unwrap();
        prepare_temporal(&mut image).unwrap();
        assert_eq!(*field::<8>(&mut image, RENDERER_SELECTION).unwrap(), [0xb8, 6, 0, 0, 0, 0x90, 0x90, 0x90]);
        assert!(prepare_temporal(&mut image).is_err());
    }

    /// With the retail executable (as above): the upscaler path at each
    /// scale, alone (4K output) and after the 1440p patch; the scaled
    /// branch then loads the mode's scale and the noted mode is its
    /// FidelityFX mode.
    #[test]
    fn patches_the_upscaler_path() {
        let Some(path) = std::env::var_os("DARNER_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        for native in [false, true] {
            for mode in [Mode::Dlaa, Mode::Quality, Mode::Balanced, Mode::Performance, Mode::UltraPerformance] {
                let mut image = darner_loader::prepare(&bytes).unwrap();
                if native {
                    prepare(&mut image, false, false).unwrap();
                }
                prepare_upscaler(&mut image, mode).unwrap();
                assert_eq!(*field::<8>(&mut image, RENDERER_SELECTION).unwrap(), [0xb8, 7, 0, 0, 0, 0x90, 0x90, 0x90]);
                let sizing = *field::<14>(&mut image, UPSCALER_SIZING).unwrap();
                assert_eq!(sizing[1], mode.ffx_mode());
                assert_eq!(sizing[12..], [0xeb, 0x0a]);
                // The jump lands on the scaled load.
                assert_eq!(UPSCALER_SIZING + 14 + 0x0a, SCALED_LOAD);
                let disp = i32::from_le_bytes(*field::<4>(&mut image, SCALED_LOAD + 4).unwrap());
                let loaded = (SCALED_LOAD + 8).wrapping_add_signed(disp);
                assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, loaded).unwrap()), mode.scale());
                assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap()), mode.scale());
                // The shared constant stays as it was.
                assert_eq!(*field::<4>(&mut image, UPSCALER_SCALE).unwrap(), (2.0f32 / 3.0).to_le_bytes());
                // Patched once, refused.
                assert!(prepare_upscaler(&mut image, mode).is_err());
            }
        }
    }

    /// With the retail executable (as above): the full-size scene changes
    /// the temporal scene scale alone, and is refused once it is set.
    #[test]
    fn patches_the_native_scene() {
        let Some(path) = std::env::var_os("DARNER_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let mut image = darner_loader::prepare(&bytes).unwrap();
        let stock = image.bytes.clone();
        prepare_native_scene(&mut image).unwrap();
        assert_eq!(f32::from_le_bytes(*field::<4>(&mut image, TEMPORAL_SCALE).unwrap()), 1.0);
        let changed = stock.iter().zip(&image.bytes).filter(|(a, b)| a != b).count();
        assert!((1..=4).contains(&changed));
        assert!(prepare_native_scene(&mut image).is_err());
    }
}
