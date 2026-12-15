//! The overlay's font: our own glyphs for the printable ASCII characters,
//! five pixels wide and nine high (seven above the baseline, two below
//! it), drawn here by hand. `#` is a pixel set; rows top to bottom, split
//! by `/`. [`glyph`] smooths them to ten by eighteen (Scale2x), which
//! rounds the diagonals.

/// Glyphs from 0x20 (space) to 0x7E (tilde).
const GLYPHS: [&str; 95] = [
    "...../...../...../...../...../...../...../...../.....", // space
    "..#../..#../..#../..#../..#../...../..#../...../.....", // !
    ".#.#./.#.#./...../...../...../...../...../...../.....", // "
    ".#.#./.#.#./#####/.#.#./#####/.#.#./.#.#./...../.....", // #
    "..#../.####/#.#../.###./..#.#/####./..#../...../.....", // $
    "##.../##..#/...#./..#../.#.../#..##/...##/...../.....", // %
    ".##../#..#./#.#../.#.../#.#.#/#..#./.##.#/...../.....", // &
    "..#../..#../...../...../...../...../...../...../.....", // '
    "...#./..#../.#.../.#.../.#.../..#../...#./...../.....", // (
    ".#.../..#../...#./...#./...#./..#../.#.../...../.....", // )
    "...../..#../#.#.#/.###./#.#.#/..#../...../...../.....", // *
    "...../..#../..#../#####/..#../..#../...../...../.....", // +
    "...../...../...../...../...../..#../..#../.#.../.....", // ,
    "...../...../...../#####/...../...../...../...../.....", // -
    "...../...../...../...../...../...../..#../...../.....", // .
    "...../....#/...#./..#../.#.../#..../...../...../.....", // /
    ".###./#...#/#..##/#.#.#/##..#/#...#/.###./...../.....", // 0
    "..#../.##../..#../..#../..#../..#../.###./...../.....", // 1
    ".###./#...#/....#/...#./..#../.#.../#####/...../.....", // 2
    "#####/...#./..#../...#./....#/#...#/.###./...../.....", // 3
    "...#./..##./.#.#./#..#./#####/...#./...#./...../.....", // 4
    "#####/#..../####./....#/....#/#...#/.###./...../.....", // 5
    "..##./.#.../#..../####./#...#/#...#/.###./...../.....", // 6
    "#####/....#/...#./..#../.#.../.#.../.#.../...../.....", // 7
    ".###./#...#/#...#/.###./#...#/#...#/.###./...../.....", // 8
    ".###./#...#/#...#/.####/....#/...#./.##../...../.....", // 9
    "...../...../..#../...../...../..#../...../...../.....", // :
    "...../...../..#../...../...../..#../.#.../...../.....", // ;
    "...#./..#../.#.../#..../.#.../..#../...#./...../.....", // <
    "...../...../#####/...../#####/...../...../...../.....", // =
    ".#.../..#../...#./....#/...#./..#../.#.../...../.....", // >
    ".###./#...#/....#/...#./..#../...../..#../...../.....", // ?
    ".###./#...#/....#/.##.#/#.#.#/#.#.#/.###./...../.....", // @
    ".###./#...#/#...#/#####/#...#/#...#/#...#/...../.....", // A
    "####./#...#/#...#/####./#...#/#...#/####./...../.....", // B
    ".###./#...#/#..../#..../#..../#...#/.###./...../.....", // C
    "###../#..#./#...#/#...#/#...#/#..#./###../...../.....", // D
    "#####/#..../#..../####./#..../#..../#####/...../.....", // E
    "#####/#..../#..../####./#..../#..../#..../...../.....", // F
    ".###./#...#/#..../#.###/#...#/#...#/.####/...../.....", // G
    "#...#/#...#/#...#/#####/#...#/#...#/#...#/...../.....", // H
    ".###./..#../..#../..#../..#../..#../.###./...../.....", // I
    "..###/...#./...#./...#./...#./#..#./.##../...../.....", // J
    "#...#/#..#./#.#../##.../#.#../#..#./#...#/...../.....", // K
    "#..../#..../#..../#..../#..../#..../#####/...../.....", // L
    "#...#/##.##/#.#.#/#.#.#/#...#/#...#/#...#/...../.....", // M
    "#...#/#...#/##..#/#.#.#/#..##/#...#/#...#/...../.....", // N
    ".###./#...#/#...#/#...#/#...#/#...#/.###./...../.....", // O
    "####./#...#/#...#/####./#..../#..../#..../...../.....", // P
    ".###./#...#/#...#/#...#/#.#.#/#..#./.##.#/...../.....", // Q
    "####./#...#/#...#/####./#.#../#..#./#...#/...../.....", // R
    ".####/#..../#..../.###./....#/....#/####./...../.....", // S
    "#####/..#../..#../..#../..#../..#../..#../...../.....", // T
    "#...#/#...#/#...#/#...#/#...#/#...#/.###./...../.....", // U
    "#...#/#...#/#...#/#...#/#...#/.#.#./..#../...../.....", // V
    "#...#/#...#/#...#/#.#.#/#.#.#/#.#.#/.#.#./...../.....", // W
    "#...#/#...#/.#.#./..#../.#.#./#...#/#...#/...../.....", // X
    "#...#/#...#/#...#/.#.#./..#../..#../..#../...../.....", // Y
    "#####/....#/...#./..#../.#.../#..../#####/...../.....", // Z
    ".###./.#.../.#.../.#.../.#.../.#.../.###./...../.....", // [
    "...../#..../.#.../..#../...#./....#/...../...../.....", // backslash
    ".###./...#./...#./...#./...#./...#./.###./...../.....", // ]
    "..#../.#.#./#...#/...../...../...../...../...../.....", // ^
    "...../...../...../...../...../...../#####/...../.....", // _
    ".#.../..#../...../...../...../...../...../...../.....", // `
    "...../...../.###./....#/.####/#...#/.####/...../.....", // a
    "#..../#..../#.##./##..#/#...#/#...#/####./...../.....", // b
    "...../...../.###./#..../#..../#...#/.###./...../.....", // c
    "....#/....#/.##.#/#..##/#...#/#...#/.####/...../.....", // d
    "...../...../.###./#...#/#####/#..../.###./...../.....", // e
    "..##./.#..#/.#.../###../.#.../.#.../.#.../...../.....", // f
    "...../...../.####/#...#/#...#/#...#/.####/....#/.###.", // g
    "#..../#..../#.##./##..#/#...#/#...#/#...#/...../.....", // h
    "..#../...../.##../..#../..#../..#../.###./...../.....", // i
    "...#./...../..##./...#./...#./...#./...#./#..#./.##..", // j
    "#..../#..../#..#./#.#../##.../#.#../#..#./...../.....", // k
    ".##../..#../..#../..#../..#../..#../.###./...../.....", // l
    "...../...../##.#./#.#.#/#.#.#/#.#.#/#.#.#/...../.....", // m
    "...../...../#.##./##..#/#...#/#...#/#...#/...../.....", // n
    "...../...../.###./#...#/#...#/#...#/.###./...../.....", // o
    "...../...../####./#...#/#...#/#...#/####./#..../#....", // p
    "...../...../.####/#...#/#...#/#...#/.####/....#/....#", // q
    "...../...../#.##./##..#/#..../#..../#..../...../.....", // r
    "...../...../.###./#..../.###./....#/####./...../.....", // s
    ".#.../.#.../###../.#.../.#.../.#..#/..##./...../.....", // t
    "...../...../#...#/#...#/#...#/#..##/.##.#/...../.....", // u
    "...../...../#...#/#...#/#...#/.#.#./..#../...../.....", // v
    "...../...../#...#/#...#/#.#.#/#.#.#/.#.#./...../.....", // w
    "...../...../#...#/.#.#./..#../.#.#./#...#/...../.....", // x
    "...../...../#...#/#...#/#...#/#...#/.####/....#/.###.", // y
    "...../...../#####/...#./..#../.#.../#####/...../.....", // z
    "...#./..#../..#../.#.../..#../..#../...#./...../.....", // {
    "..#../..#../..#../..#../..#../..#../..#../...../.....", // |
    ".#.../..#../..#../...#./..#../..#../.#.../...../.....", // }
    "...../...../.#.../#.#.#/...#./...../...../...../.....", // ~
];

/// A glyph's size before smoothing.
pub(crate) const WIDTH: usize = 5;
pub(crate) const HEIGHT: usize = 9;

/// The glyph of `c` as rows of bits (bit 4 the left column), a box for
/// what the font does not have.
fn rows(c: char) -> [u8; HEIGHT] {
    let code = c as u32;
    if !(0x20..0x7F).contains(&code) {
        return [0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F, 0, 0];
    }
    let mut out = [0u8; HEIGHT];
    for (row, text) in GLYPHS[(code - 0x20) as usize]
        .split('/')
        .enumerate()
        .take(HEIGHT)
    {
        out[row] = text
            .bytes()
            .fold(0, |bits, b| (bits << 1) | u8::from(b == b'#'));
    }
    out
}

/// The glyph of `c` smoothed to twice its size: `2 * HEIGHT` rows of
/// `2 * WIDTH` pixels, true where set.
pub(crate) fn glyph(c: char) -> [[bool; 2 * WIDTH]; 2 * HEIGHT] {
    let rows = rows(c);
    let at = |x: isize, y: isize| {
        (0..WIDTH as isize).contains(&x)
            && (0..HEIGHT as isize).contains(&y)
            && rows[y as usize] >> (WIDTH as isize - 1 - x) & 1 != 0
    };
    let mut out = [[false; 2 * WIDTH]; 2 * HEIGHT];
    for y in 0..HEIGHT as isize {
        for x in 0..WIDTH as isize {
            // Scale2x: each pixel becomes four, a corner taking the colour
            // of the two neighbours beside it when those agree and the two
            // across disagree.
            let p = at(x, y);
            let (up, left, right, down) = (at(x, y - 1), at(x - 1, y), at(x + 1, y), at(x, y + 1));
            let e0 = if left == up && left != down && up != right {
                up
            } else {
                p
            };
            let e1 = if up == right && up != left && right != down {
                right
            } else {
                p
            };
            let e2 = if down == left && down != right && left != up {
                left
            } else {
                p
            };
            let e3 = if right == down && right != up && down != left {
                down
            } else {
                p
            };
            let (ox, oy) = (2 * x as usize, 2 * y as usize);
            out[oy][ox] = e0;
            out[oy][ox + 1] = e1;
            out[oy + 1][ox] = e2;
            out[oy + 1][ox + 1] = e3;
        }
    }
    out
}

/// Rasterises `text`, a non-ASCII Unicode character and any marks that take
/// no column after it, into a `width_px` x `height_px` greyscale coverage
/// mask (0..=255) using Windows GDI, cached per text and size. Returns `None`
/// on non-Windows targets or if GDI setup fails.
pub(super) fn rasterize_unicode(
    text: &str,
    width_px: u32,
    height_px: u32,
    traditional_cjk: bool,
) -> Option<std::sync::Arc<[u8]>> {
    #[cfg(windows)]
    {
        windows_gdi::rasterize(text, width_px, height_px, traditional_cjk)
    }
    #[cfg(not(windows))]
    {
        let _ = (text, width_px, height_px, traditional_cjk);
        None
    }
}

#[cfg(windows)]
mod windows_gdi {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex, OnceLock};

    #[repr(C)]
    struct BitmapInfoHeader {
        size: u32,
        width: i32,
        height: i32,
        planes: u16,
        bit_count: u16,
        compression: u32,
        size_image: u32,
        x_pels_per_meter: i32,
        y_pels_per_meter: i32,
        clr_used: u32,
        clr_important: u32,
    }

    #[repr(C)]
    struct BitmapInfo {
        header: BitmapInfoHeader,
        colors: [u32; 1],
    }

    #[repr(C)]
    struct GdiSize {
        cx: i32,
        cy: i32,
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
        fn DeleteDC(hdc: *mut c_void) -> i32;
        fn CreateDIBSection(
            hdc: *mut c_void,
            info: *const BitmapInfo,
            usage: u32,
            bits: *mut *mut c_void,
            section: *mut c_void,
            offset: u32,
        ) -> *mut c_void;
        fn SelectObject(hdc: *mut c_void, object: *mut c_void) -> *mut c_void;
        fn DeleteObject(object: *mut c_void) -> i32;
        #[allow(clippy::too_many_arguments)]
        fn CreateFontW(
            height: i32,
            width: i32,
            escapement: i32,
            orientation: i32,
            weight: i32,
            italic: u32,
            underline: u32,
            strikeout: u32,
            charset: u32,
            out_precision: u32,
            clip_precision: u32,
            quality: u32,
            pitch_and_family: u32,
            face: *const u16,
        ) -> *mut c_void;
        fn SetBkMode(hdc: *mut c_void, mode: i32) -> i32;
        fn SetTextColor(hdc: *mut c_void, color: u32) -> u32;
        fn TextOutW(hdc: *mut c_void, x: i32, y: i32, text: *const u16, count: i32) -> i32;
        fn GetTextExtentPoint32W(hdc: *mut c_void, text: *const u16, count: i32, size: *mut GdiSize) -> i32;
        fn GetTextFaceW(hdc: *mut c_void, count: i32, face: *mut u16) -> i32;
        fn GdiFlush() -> i32;
    }

    const TRANSPARENT: i32 = 1;
    const ANTIALIASED_QUALITY: u32 = 4;
    const FW_NORMAL: i32 = 400;

    fn installed(families: &[&str]) -> Vec<u16> {
        let wide = |name: &str| name.encode_utf16().chain([0]).collect::<Vec<u16>>();
        // SAFETY: self-owned DC and font objects, deleted before returning.
        let found = unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return wide(families[0]);
            }
            let found = families.iter().copied().find(|family| {
                let asked = wide(family);
                let font = CreateFontW(-16, 0, 0, 0, FW_NORMAL, 0, 0, 0, 1, 0, 0, 0, 0, asked.as_ptr());
                if font.is_null() {
                    return false;
                }
                let old = SelectObject(dc, font);
                if old.is_null() {
                    DeleteObject(font);
                    return false;
                }
                let mut got = [0u16; 64];
                let len = GetTextFaceW(dc, got.len() as i32, got.as_mut_ptr());
                SelectObject(dc, old);
                DeleteObject(font);
                let len = usize::try_from(len).unwrap_or(0).min(got.len());
                let got = String::from_utf16_lossy(&got[..len]);
                got.trim_end_matches('\0').eq_ignore_ascii_case(family)
            });
            DeleteDC(dc);
            found
        };
        wide(found.unwrap_or(families[0]))
    }

    fn face_for(text: &str, traditional_cjk: bool) -> &'static [u16] {
        static LATIN: OnceLock<Vec<u16>> = OnceLock::new();
        static CJK_SC: OnceLock<Vec<u16>> = OnceLock::new();
        static CJK_TC: OnceLock<Vec<u16>> = OnceLock::new();
        // Wide characters, and the CJK marks that take no column.
        if text.chars().any(|c| larp_core::i18n::char_width(c) != 1) {
            if traditional_cjk {
                CJK_TC.get_or_init(|| {
                    installed(&[
                        "Microsoft JhengHei UI",
                        "Microsoft JhengHei",
                        "Microsoft YaHei UI",
                    ])
                })
            } else {
                CJK_SC
                    .get_or_init(|| installed(&["Microsoft YaHei UI", "Microsoft YaHei", "SimHei"]))
            }
        } else {
            LATIN.get_or_init(|| installed(&["Consolas", "Segoe UI", "Tahoma"]))
        }
    }

    type CacheDimensions = (u32, u32, bool);
    type TextCache = HashMap<String, Arc<[u8]>>;

    pub(super) fn rasterize(
        text: &str,
        width_px: u32,
        height_px: u32,
        traditional_cjk: bool,
    ) -> Option<std::sync::Arc<[u8]>> {
        if width_px == 0 || height_px == 0 {
            return None;
        }
        static CACHE: OnceLock<Mutex<HashMap<CacheDimensions, TextCache>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let dimensions = (width_px, height_px, traditional_cjk);
        // Borrow the cluster text on cache hits. Allocating a String for every
        // overlay raster pass would turn cached glyph lookup into per-frame heap traffic.
        if let Some(hit) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&dimensions)
            .and_then(|by_text| by_text.get(text))
        {
            return Some(Arc::clone(hit));
        }

        let face = face_for(text, traditional_cjk);
        let units: Vec<u16> = text.encode_utf16().collect();
        let count = i32::try_from(units.len()).ok()?;

        // Font height slightly below cell height so ascenders/descenders fit cleanly.
        let font_px = ((height_px as f32 * 0.88).round() as i32).max(8);

        let info = BitmapInfo {
            header: BitmapInfoHeader {
                size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                width: width_px as i32,
                height: -(height_px as i32),
                planes: 1,
                bit_count: 32,
                compression: 0,
                size_image: 0,
                x_pels_per_meter: 0,
                y_pels_per_meter: 0,
                clr_used: 0,
                clr_important: 0,
            },
            colors: [0],
        };

        let mut alpha = Vec::new();
        // SAFETY: DC, DIB section, and font are owned by this call and released before return.
        let ok = unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return None;
            }
            let mut bits_ptr: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(dc, &info, 0, &mut bits_ptr, std::ptr::null_mut(), 0);
            if bmp.is_null() || bits_ptr.is_null() {
                if !bmp.is_null() {
                    DeleteObject(bmp);
                }
                DeleteDC(dc);
                return None;
            }
            let old_bmp = SelectObject(dc, bmp);
            let font = CreateFontW(-font_px, 0, 0, 0, FW_NORMAL, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY, 0, face.as_ptr());
            if font.is_null() {
                SelectObject(dc, old_bmp);
                DeleteObject(bmp);
                DeleteDC(dc);
                return None;
            }
            let old_font = SelectObject(dc, font);

            let total = (width_px * height_px) as usize;
            std::ptr::write_bytes(bits_ptr.cast::<u32>(), 0, total);
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, 0x00FF_FFFF);

            let mut extent = GdiSize { cx: 0, cy: 0 };
            GetTextExtentPoint32W(dc, units.as_ptr(), count, &mut extent);
            let x = ((width_px as i32 - extent.cx) / 2).max(0);
            let y = ((height_px as i32 - extent.cy) / 2).max(0);
            TextOutW(dc, x, y, units.as_ptr(), count);
            GdiFlush();

            let raw = std::slice::from_raw_parts(bits_ptr.cast::<u32>(), total);
            alpha.reserve(total);
            for &pixel in raw {
                let r = (pixel >> 16) & 0xFF;
                let g = (pixel >> 8) & 0xFF;
                let b = pixel & 0xFF;
                let lum = ((r + 2 * g + b) / 4) as u8;
                alpha.push(lum);
            }

            SelectObject(dc, old_font);
            DeleteObject(font);
            SelectObject(dc, old_bmp);
            DeleteObject(bmp);
            DeleteDC(dc);
            true
        };

        if !ok {
            return None;
        }
        // Keep the mask allocation shared: returning a cloned Vec here copied
        // every cached pixel buffer on every overlay raster pass.
        let alpha: Arc<[u8]> = alpha.into();
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(dimensions)
            .or_default()
            .insert(text.to_owned(), Arc::clone(&alpha));
        Some(alpha)
    }

    #[cfg(test)]
    mod tests {
        use super::rasterize;
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        use std::time::Instant;

        #[test]
        fn cache_hits_share_mask_storage() {
            let text = "cache-hit-arc-か\u{3099}";
            let Some(first) = rasterize(text, 137, 29, false) else {
                eprintln!("skipping cache identity: Windows GDI setup failed");
                return;
            };
            let second =
                rasterize(text, 137, 29, false).expect("cached mask should remain available");
            assert!(
                Arc::ptr_eq(&first, &second),
                "a cache hit must share the original pixel allocation"
            );
        }

        /// Measures warm glyph-mask cache hits on this host, alternating runs and reporting
        /// medians against the previous `main` flat `(char, dims) -> Vec<u8>` cache and the
        /// intermediate flat `(String, dims) -> Vec<u8>` cache.
        ///
        /// Run: `cargo test -p larp-gpu --release --lib overlay::font::windows_gdi::tests::glyph_cache_hit_bench -- --ignored --nocapture`
        #[test]
        #[ignore = "hot-path microbenchmark; run explicitly in release mode"]
        fn glyph_cache_hit_bench() {
            const ROUNDS: usize = 7;
            const ITERS: usize = 50_000;
            const CHARS: [char; 8] = ['が', 'か', 'あ', 'い', 'う', 'え', 'お', '漢'];
            const CLUSTERS: [&str; 8] = [
                "か\u{3099}",
                "が",
                "あ",
                "い",
                "う",
                "え",
                "お",
                "漢",
            ];

            fn median(mut xs: Vec<f64>) -> f64 {
                xs.sort_by(f64::total_cmp);
                xs[xs.len() / 2]
            }

            for (label, w, h) in [
                ("scale1 16x16 (256 B)", 16u32, 16u32),
                ("scale2 32x32 (1024 B)", 32u32, 32u32),
                ("scale4 64x64 (4096 B)", 64u32, 64u32),
            ] {
                let mut old_main_map: HashMap<(char, u32, u32, bool), Vec<u8>> = HashMap::new();
                let mut old_flat_map: HashMap<(String, u32, u32, bool), Vec<u8>> = HashMap::new();
                let mut prod_ptrs = Vec::with_capacity(CLUSTERS.len());

                for (&ch, &cl) in CHARS.iter().zip(&CLUSTERS) {
                    let Some(mask) = rasterize(cl, w, h, false) else {
                        eprintln!("skipping glyph_cache_hit_bench: Windows GDI setup failed");
                        return;
                    };
                    prod_ptrs.push(Arc::as_ptr(&mask));
                    old_main_map.insert((ch, w, h, false), mask.to_vec());
                    old_flat_map.insert((cl.to_owned(), w, h, false), mask.to_vec());
                }

                let old_main = Mutex::new(old_main_map);
                let old_flat = Mutex::new(old_flat_map);

                let mut main_ns = Vec::with_capacity(ROUNDS);
                let mut flat_ns = Vec::with_capacity(ROUNDS);
                let mut new_ns = Vec::with_capacity(ROUNDS);

                for round in 0..ROUNDS {
                    for slot in 0..3 {
                        match (round + slot) % 3 {
                            0 => {
                                let t0 = Instant::now();
                                for i in 0..ITERS {
                                    let ch = CHARS[i & 7];
                                    let hit = old_main
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .get(&(ch, w, h, false))
                                        .cloned()
                                        .unwrap();
                                    std::hint::black_box(hit.as_ptr());
                                }
                                main_ns.push(t0.elapsed().as_nanos() as f64 / ITERS as f64);
                            }
                            1 => {
                                let t0 = Instant::now();
                                for i in 0..ITERS {
                                    let cl = CLUSTERS[i & 7];
                                    let key = (cl.to_owned(), w, h, false);
                                    let hit = old_flat
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .get(&key)
                                        .cloned()
                                        .unwrap();
                                    std::hint::black_box(hit.as_ptr());
                                }
                                flat_ns.push(t0.elapsed().as_nanos() as f64 / ITERS as f64);
                            }
                            _ => {
                                let t0 = Instant::now();
                                for i in 0..ITERS {
                                    let cl = CLUSTERS[i & 7];
                                    let hit = rasterize(cl, w, h, false).unwrap();
                                    debug_assert_eq!(Arc::as_ptr(&hit), prod_ptrs[i & 7]);
                                    std::hint::black_box(Arc::as_ptr(&hit));
                                }
                                new_ns.push(t0.elapsed().as_nanos() as f64 / ITERS as f64);
                            }
                        }
                    }
                }

                let m_main = median(main_ns);
                let m_flat = median(flat_ns);
                let m_new = median(new_ns);
                let mask_bytes = (w * h) as usize;
                eprintln!(
                    "{label}: old_main(char+Vec::clone, 1 alloc/{mask_bytes}B)={m_main:6.1} ns/hit, \
                     old_flat(String+Vec::clone, 2 allocs)={m_flat:6.1} ns/hit, \
                     new(nested+Arc, 0 allocs/0B)={m_new:6.1} ns/hit \
                     ({:.2}x vs main, {:.2}x vs flat-String)",
                    m_main / m_new,
                    m_flat / m_new
                );
            }
        }
    }
}
