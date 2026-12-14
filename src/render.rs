use crate::common::{
    format_cost_full, format_number_full, CardKind, UnifiedCardStats,
};
use crate::dates::{generate_weeks_for_year, get_intensity_level, MONTH_NAMES_SHORT, WEEKDAY_NAMES_SHORT};
use base64::Engine;
use rayon::prelude::*;
use std::io::Cursor;
use std::sync::OnceLock;
use tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, Paint, Path, PathBuilder, Pixmap, PixmapMut,
    PixmapPaint, Transform,
};

pub const CANVAS_WIDTH: u32 = 1500;
pub const CANVAS_HEIGHT: u32 = 1400;

mod rate;
pub(crate) use rate::render_rate;

const FONT_REGULAR_TTF: &[u8] = include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf");
const FONT_MEDIUM_TTF: &[u8] = include_bytes!("../assets/fonts/IBMPlexMono-Medium.ttf");
const FONT_BOLD_TTF: &[u8] = include_bytes!("../assets/fonts/IBMPlexMono-Bold.ttf");

const CLAUDE_LOGO_SVG: &str = include_str!("../assets/images/claude-code-logo.svg");
const CODEX_LOGO_PNG: &[u8] = include_bytes!("../assets/images/codex-logo.png");
const ANTIGRAVITY_LOGO_B64: &str = include_str!("../assets/images/antigravity-logo.base64.txt");

pub struct RenderedCard {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub png: Vec<u8>,
}

#[derive(Clone, Copy)]
enum FontWeight {
    Regular, // 400
    Medium,  // 500
    Bold,    // 600 (semibold) & 700 (bold)
}

#[derive(Clone, Copy)]
enum GlyphVerb {
    MoveTo(f32, f32),
    LineTo(f32, f32),
    QuadTo(f32, f32, f32, f32),
    CurveTo(f32, f32, f32, f32, f32, f32),
    Close,
}

#[derive(Clone)]
struct UnitGlyph {
    advance: f32,
    verbs: Vec<GlyphVerb>,
}

struct CachedFont {
    units_per_em: f64,
    ascii: [Option<UnitGlyph>; 128],
    raw_ttf: &'static [u8],
}

struct CachedAssets {
    regular: CachedFont,
    medium: CachedFont,
    bold: CachedFont,
    cc_logo_72: [u8; 72 * 72 * 4],
    codex_logo_72: [u8; 72 * 72 * 4],
    agy_logo_72: [u8; 72 * 72 * 4],
    crc_table: [[u32; 256]; 8],
}

static ASSETS: OnceLock<Result<CachedAssets, String>> = OnceLock::new();

fn get_assets() -> Result<&'static CachedAssets, String> {
    match ASSETS.get_or_init(init_assets) {
        Ok(a) => Ok(a),
        Err(e) => Err(e.clone()),
    }
}

fn init_assets() -> Result<CachedAssets, String> {
    let regular = parse_cached_font(FONT_REGULAR_TTF)?;
    let medium = parse_cached_font(FONT_MEDIUM_TTF)?;
    let bold = parse_cached_font(FONT_BOLD_TTF)?;

    let cc_logo_72 = rasterize_claude_logo_72()?;
    let codex_logo_72 = decode_and_scale_png_72(CODEX_LOGO_PNG)?;

    let agy_png = base64::engine::general_purpose::STANDARD
        .decode(ANTIGRAVITY_LOGO_B64.trim())
        .map_err(|e| format!("Failed to decode antigravity logo base64: {}", e))?;
    let agy_logo_72 = decode_and_scale_png_72(&agy_png)?;

    let crc_table = build_crc32_slice8_table();

    Ok(CachedAssets {
        regular,
        medium,
        bold,
        cc_logo_72,
        codex_logo_72,
        agy_logo_72,
        crc_table,
    })
}

struct OutlineCollector {
    verbs: Vec<GlyphVerb>,
}

impl ttf_parser::OutlineBuilder for OutlineCollector {
    #[inline]
    fn move_to(&mut self, x: f32, y: f32) {
        self.verbs.push(GlyphVerb::MoveTo(x, y));
    }
    #[inline]
    fn line_to(&mut self, x: f32, y: f32) {
        self.verbs.push(GlyphVerb::LineTo(x, y));
    }
    #[inline]
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.verbs.push(GlyphVerb::QuadTo(x1, y1, x, y));
    }
    #[inline]
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.verbs.push(GlyphVerb::CurveTo(x1, y1, x2, y2, x, y));
    }
    #[inline]
    fn close(&mut self) {
        self.verbs.push(GlyphVerb::Close);
    }
}

fn extract_glyph_from_face(face: &ttf_parser::Face<'_>, ch: char) -> Option<UnitGlyph> {
    let gid = face.glyph_index(ch)?;
    let advance = face.glyph_hor_advance(gid).unwrap_or(600) as f32;
    let mut collector = OutlineCollector {
        verbs: Vec::with_capacity(32),
    };
    let _ = face.outline_glyph(gid, &mut collector);
    Some(UnitGlyph {
        advance,
        verbs: collector.verbs,
    })
}

fn parse_cached_font(raw_ttf: &'static [u8]) -> Result<CachedFont, String> {
    let face =
        ttf_parser::Face::parse(raw_ttf, 0).map_err(|e| format!("Font parse error: {:?}", e))?;
    let units_per_em = face.units_per_em() as f64;
    let ascii: [Option<UnitGlyph>; 128] = std::array::from_fn(|code| {
        if (0x20..=0x7E).contains(&code) {
            extract_glyph_from_face(&face, code as u8 as char)
        } else {
            None
        }
    });
    Ok(CachedFont {
        units_per_em,
        ascii,
        raw_ttf,
    })
}

fn rasterize_claude_logo_72() -> Result<[u8; 72 * 72 * 4], String> {
    let d_start = CLAUDE_LOGO_SVG
        .find(" d=\"")
        .ok_or_else(|| "Missing d attribute in claude-code-logo.svg".to_string())?
        + 4;
    let d_rest = &CLAUDE_LOGO_SVG[d_start..];
    let d_end = d_rest
        .find('"')
        .ok_or_else(|| "Unterminated d attribute in claude-code-logo.svg".to_string())?;
    let d_str = &d_rest[..d_end];

    let scale = 72.0_f32 / 1200.0_f32;
    let path = parse_simple_svg_path(d_str, scale)?;

    let mut pixmap = Pixmap::new(72, 72).ok_or_else(|| "Pixmap alloc failed".to_string())?;
    let mut paint = Paint::default();
    paint.set_color(rgb_hex(0xD97757, 1.0));
    paint.anti_alias = true;
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );

    let mut out = [0u8; 72 * 72 * 4];
    out.copy_from_slice(pixmap.data());
    Ok(out)
}

fn parse_simple_svg_path(d: &str, scale: f32) -> Result<Path, String> {
    let mut pb = PathBuilder::new();
    let bytes = d.as_bytes();
    let mut i = 0usize;

    let skip_ws_comma = |idx: &mut usize| {
        while *idx < bytes.len()
            && (bytes[*idx].is_ascii_whitespace() || bytes[*idx] == b',')
        {
            *idx += 1;
        }
    };

    let parse_f32 = |idx: &mut usize| -> Result<f32, String> {
        skip_ws_comma(idx);
        let start = *idx;
        if *idx < bytes.len() && (bytes[*idx] == b'+' || bytes[*idx] == b'-') {
            *idx += 1;
        }
        while *idx < bytes.len() && (bytes[*idx].is_ascii_digit() || bytes[*idx] == b'.') {
            *idx += 1;
        }
        if *idx < bytes.len() && (bytes[*idx] == b'e' || bytes[*idx] == b'E') {
            *idx += 1;
            if *idx < bytes.len() && (bytes[*idx] == b'+' || bytes[*idx] == b'-') {
                *idx += 1;
            }
            while *idx < bytes.len() && bytes[*idx].is_ascii_digit() {
                *idx += 1;
            }
        }
        let s = std::str::from_utf8(&bytes[start..*idx])
            .map_err(|_| "Invalid UTF-8 in SVG path".to_string())?;
        s.parse::<f32>()
            .map_err(|e| format!("Invalid float '{}' in SVG path: {}", s, e))
    };

    let mut cmd = b' ';
    loop {
        skip_ws_comma(&mut i);
        if i >= bytes.len() {
            break;
        }
        if bytes[i].is_ascii_alphabetic() {
            cmd = bytes[i];
            i += 1;
        }
        match cmd {
            b'M' => {
                let x = parse_f32(&mut i)? * scale;
                let y = parse_f32(&mut i)? * scale;
                pb.move_to(x, y);
                cmd = b'L';
            }
            b'L' => {
                let x = parse_f32(&mut i)? * scale;
                let y = parse_f32(&mut i)? * scale;
                pb.line_to(x, y);
            }
            b'C' => {
                let x1 = parse_f32(&mut i)? * scale;
                let y1 = parse_f32(&mut i)? * scale;
                let x2 = parse_f32(&mut i)? * scale;
                let y2 = parse_f32(&mut i)? * scale;
                let x = parse_f32(&mut i)? * scale;
                let y = parse_f32(&mut i)? * scale;
                pb.cubic_to(x1, y1, x2, y2, x, y);
            }
            b'Z' | b'z' => {
                pb.close();
            }
            other => {
                return Err(format!("Unsupported SVG path command: {}", other as char));
            }
        }
    }

    pb.finish()
        .ok_or_else(|| "Empty SVG logo path".to_string())
}

fn decode_and_scale_png_72(png_bytes: &[u8]) -> Result<[u8; 72 * 72 * 4], String> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("PNG decode header error: {}", e))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("PNG decode frame error: {}", e))?;
    let w = info.width;
    let h = info.height;
    let src_bytes = &buf[..info.buffer_size()];

    let mut src_pixmap =
        Pixmap::new(w, h).ok_or_else(|| "Failed to create source logo pixmap".to_string())?;
    let dst = src_pixmap.data_mut();

    match info.color_type {
        png::ColorType::Rgba => {
            for (d, s) in dst.chunks_exact_mut(4).zip(src_bytes.chunks_exact(4)) {
                let a = s[3] as u32;
                d[0] = ((s[0] as u32 * a + 127) / 255) as u8;
                d[1] = ((s[1] as u32 * a + 127) / 255) as u8;
                d[2] = ((s[2] as u32 * a + 127) / 255) as u8;
                d[3] = s[3];
            }
        }
        png::ColorType::Rgb => {
            for (d, s) in dst.chunks_exact_mut(4).zip(src_bytes.chunks_exact(3)) {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
                d[3] = 255;
            }
        }
        other => {
            return Err(format!("Unsupported logo PNG color type: {:?}", other));
        }
    }

    // Fit within 72x72 preserving aspect ratio (xMidYMid contain)
    let scale = (72.0_f32 / w as f32).min(72.0_f32 / h as f32);
    let tx = (72.0_f32 - (w as f32) * scale) * 0.5;
    let ty = (72.0_f32 - (h as f32) * scale) * 0.5;

    let mut out_pixmap =
        Pixmap::new(72, 72).ok_or_else(|| "Failed to create 72x72 logo pixmap".to_string())?;
    let paint = PixmapPaint {
        opacity: 1.0,
        blend_mode: BlendMode::SourceOver,
        quality: FilterQuality::Bicubic,
    };
    out_pixmap.draw_pixmap(
        0,
        0,
        src_pixmap.as_ref(),
        &paint,
        Transform::from_row(scale, 0.0, 0.0, scale, tx, ty),
        None,
    );

    let mut out = [0u8; 72 * 72 * 4];
    out.copy_from_slice(out_pixmap.data());
    Ok(out)
}

#[derive(Clone, Copy)]
struct CardPalette {
    background: u32,
    surface: u32,
    surface_border: u32,
    text_primary: u32,
    text_secondary: u32,
    text_tertiary: u32,
    text_muted: u32,
    accent_primary: u32,
    accent_secondary: u32,
    bar_muted: u32,
    heatmap: [u32; 7],
    streak: [u32; 7],
    circle_top_right: (f32, f32, f32, f32), // (cx, cy, r, opacity)
    circle_bottom_left: (f32, f32, f32, f32),
    title: &'static str,
    insight_title: &'static str,
    footer: &'static str,
}

fn palette_for(kind: CardKind) -> CardPalette {
    match kind {
        CardKind::Cc => CardPalette {
            background: 0xF7F1E9,
            surface: 0xFFF9F2,
            surface_border: 0xE8D7C6,
            text_primary: 0x2B1D13,
            text_secondary: 0x4A3426,
            text_tertiary: 0x6B5142,
            text_muted: 0x8A7264,
            accent_primary: 0xD97757,
            accent_secondary: 0xE6B673,
            bar_muted: 0xC7856B,
            heatmap: [
                0xF0E6DC, 0xE6D6C8, 0xD9C1AE, 0xCBA590, 0xBC8873, 0xAE6E5B, 0x9A5647,
            ],
            streak: [
                0xF1E3D8, 0xE8CFC0, 0xDDBAA5, 0xD1A189, 0xC7856B, 0xBD6C53, 0xD97757,
            ],
            circle_top_right: (1360.0, 80.0, 260.0, 0.12),
            circle_bottom_left: (170.0, 1310.0, 310.0, 0.12),
            title: "Claude Code",
            insight_title: "CACHE EFFICIENCY",
            footer: "claude.ai/code",
        },
        CardKind::Codex => CardPalette {
            background: 0x0B0F1A,
            surface: 0x131A2A,
            surface_border: 0x22304D,
            text_primary: 0xE9EEF8,
            text_secondary: 0xC1CCDE,
            text_tertiary: 0x8FA1C2,
            text_muted: 0x6C7FA1,
            accent_primary: 0x3B82F6,
            accent_secondary: 0x22D3EE,
            bar_muted: 0x2E4E93,
            heatmap: [
                0x101827, 0x1A2540, 0x23325C, 0x2C3E78, 0x3553A0, 0x3B6DD4, 0x3B82F6,
            ],
            streak: [
                0x0D1628, 0x13213A, 0x1A2D52, 0x233B6D, 0x2E4E93, 0x3563B8, 0x3B82F6,
            ],
            circle_top_right: (1380.0, 60.0, 280.0, 0.18),
            circle_bottom_left: (160.0, 1320.0, 320.0, 0.14),
            title: "Codex",
            insight_title: "USAGE DETAIL",
            footer: "openai.com/codex",
        },
        CardKind::Antigravity => CardPalette {
            background: 0x0C1014,
            surface: 0x141A21,
            surface_border: 0x263240,
            text_primary: 0xF1F5F9,
            text_secondary: 0xCBD5E1,
            text_tertiary: 0x94A3B8,
            text_muted: 0x64748B,
            accent_primary: 0x34D399,
            accent_secondary: 0x4285F4,
            bar_muted: 0x217463,
            heatmap: [
                0x121922, 0x142929, 0x163D39, 0x18574E, 0x1B7866, 0x22A081, 0x34D399,
            ],
            streak: [
                0x111C22, 0x142E2E, 0x174540, 0x1B6054, 0x217463, 0x26997D, 0x5EEAD4,
            ],
            circle_top_right: (1380.0, 60.0, 280.0, 0.16),
            circle_bottom_left: (160.0, 1320.0, 320.0, 0.14),
            title: "Antigravity",
            insight_title: "USAGE DETAIL",
            footer: "antigravity.google",
        },
    }
}

#[inline(always)]
fn rgb_hex(hex: u32, alpha: f32) -> Color {
    let r = ((hex >> 16) & 0xFF) as f32 / 255.0;
    let g = ((hex >> 8) & 0xFF) as f32 / 255.0;
    let b = (hex & 0xFF) as f32 / 255.0;
    Color::from_rgba(r, g, b, alpha).unwrap()
}

/// Matches JS `Math.round(x)` (`floor(x + 0.5)`).
#[inline(always)]
fn js_round(x: f64) -> i32 {
    (x + 0.5).floor() as i32
}

/// Matches Satori / `opentype.js` `toPathData(1)` rounding to 0.1 px.
#[inline(always)]
fn satori_round_1(v: f64) -> f32 {
    if v >= 0.0 {
        ((v * 10.0 + 0.5).floor() * 0.1) as f32
    } else {
        (-((-v * 10.0 + 0.5).floor()) * 0.1) as f32
    }
}

enum DrawCmd {
    FillPath {
        path: Path,
        color: Color,
        rule: FillRule,
        y_min: i32,
        y_max: i32,
    },
    BlitLogo72 {
        x: i32,
        y: i32,
        data: &'static [u8; 72 * 72 * 4],
    },
}

impl DrawCmd {
    #[inline(always)]
    fn intersects(&self, y0: i32, y1: i32) -> bool {
        match *self {
            DrawCmd::FillPath { y_min, y_max, .. } => y_max > y0 && y_min < y1,
            DrawCmd::BlitLogo72 { y, .. } => (y + 72) > y0 && y < y1,
        }
    }
}

struct SceneBuilder<'a> {
    assets: &'a CachedAssets,
    cmds: Vec<DrawCmd>,
}

impl<'a> SceneBuilder<'a> {
    fn new(assets: &'a CachedAssets) -> Self {
        Self {
            assets,
            cmds: Vec::with_capacity(512),
        }
    }

    fn push_path(&mut self, path: Path, color: Color, rule: FillRule) {
        let b = path.bounds();
        let y_min = (b.top().floor() as i32 - 1).max(0);
        let y_max = (b.bottom().ceil() as i32 + 1).min(CANVAS_HEIGHT as i32);
        if y_max > y_min {
            self.cmds.push(DrawCmd::FillPath {
                path,
                color,
                rule,
                y_min,
                y_max,
            });
        }
    }

    fn add_circle(&mut self, cx: f32, cy: f32, r: f32, hex: u32, opacity: f32) {
        if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
            self.push_path(path, rgb_hex(hex, opacity), FillRule::Winding);
        }
    }

    fn add_rrect_fill(&mut self, x: i32, y: i32, w: i32, h: i32, r: f32, hex: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let mut pb = PathBuilder::new();
        append_rrect(&mut pb, x as f32, y as f32, w as f32, h as f32, r);
        if let Some(path) = pb.finish() {
            self.push_path(path, rgb_hex(hex, 1.0), FillRule::Winding);
        }
    }

    fn add_card_box(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: f32,
        fill_hex: u32,
        border_hex: u32,
    ) {
        self.add_rrect_fill(x, y, w, h, r, fill_hex);
        if w > 2 && h > 2 {
            let mut pb = PathBuilder::new();
            append_rrect(&mut pb, x as f32, y as f32, w as f32, h as f32, r);
            append_rrect(
                &mut pb,
                (x + 1) as f32,
                (y + 1) as f32,
                (w - 2) as f32,
                (h - 2) as f32,
                (r - 1.0).max(0.0),
            );
            if let Some(ring) = pb.finish() {
                self.push_path(ring, rgb_hex(border_hex, 1.0), FillRule::EvenOdd);
            }
        }
    }

    #[inline]
    fn font_for(&self, weight: FontWeight) -> &'a CachedFont {
        match weight {
            FontWeight::Regular => &self.assets.regular,
            FontWeight::Medium => &self.assets.medium,
            FontWeight::Bold => &self.assets.bold,
        }
    }

    /// Computes Satori's exact Yoga text box `(width_px, height_px, baseline_offset_px)`.
    fn measure_text(
        &self,
        text: &str,
        weight: FontWeight,
        font_size: f64,
        line_height_mult: Option<f64>,
        letter_spacing: f64,
    ) -> (i32, i32, i32) {
        let font = self.font_for(weight);
        let scale = font_size / font.units_per_em;
        let mut raw_w = 0.0_f64;
        let mut lazy_face: Option<ttf_parser::Face<'_>> = None;

        for ch in text.chars() {
            let code = ch as u32;
            let adv = if code < 128 {
                font.ascii[code as usize]
                    .as_ref()
                    .map(|g| g.advance as f64)
                    .unwrap_or(600.0)
            } else {
                let face = lazy_face.get_or_insert_with(|| {
                    ttf_parser::Face::parse(font.raw_ttf, 0).expect("valid embedded TTF")
                });
                face.glyph_index(ch)
                    .and_then(|gid| face.glyph_hor_advance(gid))
                    .unwrap_or(600) as f64
            };
            raw_w += adv * scale + letter_spacing;
        }

        let box_w = (raw_w - 1e-9).ceil().max(0.0) as i32;
        let natural_h = 1.3 * font_size;
        let raw_h = match line_height_mult {
            Some(mult) => mult * font_size,
            None => natural_h,
        };
        let box_h = js_round(raw_h);
        let raw_baseline = 1.025 * font_size + (raw_h - natural_h) * 0.5;
        let baseline_off = js_round(raw_baseline);
        (box_w, box_h, baseline_off)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_text(
        &mut self,
        text: &str,
        box_left: i32,
        box_top: i32,
        weight: FontWeight,
        font_size: f64,
        line_height_mult: Option<f64>,
        letter_spacing: f64,
        hex: u32,
    ) {
        if text.is_empty() {
            return;
        }
        let font = self.font_for(weight);
        let (_, _, baseline_off) =
            self.measure_text(text, weight, font_size, line_height_mult, letter_spacing);
        let baseline_y = (box_top + baseline_off) as f64;
        let scale = font_size / font.units_per_em;

        let mut pb = PathBuilder::new();
        let mut cur_x = box_left as f64;
        let mut has_verbs = false;
        let mut lazy_face: Option<ttf_parser::Face<'_>> = None;

        for ch in text.chars() {
            let code = ch as u32;
            let fallback_glyph;
            let glyph_opt: Option<&UnitGlyph> = if code < 128 {
                font.ascii[code as usize].as_ref()
            } else {
                let face = lazy_face.get_or_insert_with(|| {
                    ttf_parser::Face::parse(font.raw_ttf, 0).expect("valid embedded TTF")
                });
                fallback_glyph = extract_glyph_from_face(face, ch);
                fallback_glyph.as_ref()
            };

            let adv = glyph_opt.map(|g| g.advance as f64).unwrap_or(600.0);
            if let Some(g) = glyph_opt {
                for &v in &g.verbs {
                    has_verbs = true;
                    match v {
                        GlyphVerb::MoveTo(x, y) => {
                            pb.move_to(
                                satori_round_1(cur_x + (x as f64) * scale),
                                satori_round_1(baseline_y - (y as f64) * scale),
                            );
                        }
                        GlyphVerb::LineTo(x, y) => {
                            pb.line_to(
                                satori_round_1(cur_x + (x as f64) * scale),
                                satori_round_1(baseline_y - (y as f64) * scale),
                            );
                        }
                        GlyphVerb::QuadTo(x1, y1, x, y) => {
                            pb.quad_to(
                                satori_round_1(cur_x + (x1 as f64) * scale),
                                satori_round_1(baseline_y - (y1 as f64) * scale),
                                satori_round_1(cur_x + (x as f64) * scale),
                                satori_round_1(baseline_y - (y as f64) * scale),
                            );
                        }
                        GlyphVerb::CurveTo(x1, y1, x2, y2, x, y) => {
                            pb.cubic_to(
                                satori_round_1(cur_x + (x1 as f64) * scale),
                                satori_round_1(baseline_y - (y1 as f64) * scale),
                                satori_round_1(cur_x + (x2 as f64) * scale),
                                satori_round_1(baseline_y - (y2 as f64) * scale),
                                satori_round_1(cur_x + (x as f64) * scale),
                                satori_round_1(baseline_y - (y as f64) * scale),
                            );
                        }
                        GlyphVerb::Close => {
                            pb.close();
                        }
                    }
                }
            }
            cur_x += adv * scale + letter_spacing;
        }

        if has_verbs {
            if let Some(path) = pb.finish() {
                self.push_path(path, rgb_hex(hex, 1.0), FillRule::Winding);
            }
        }
    }
}

fn append_rrect(pb: &mut PathBuilder, x: f32, y: f32, w: f32, h: f32, r: f32) {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    if r <= 0.0 {
        pb.move_to(x, y);
        pb.line_to(x + w, y);
        pb.line_to(x + w, y + h);
        pb.line_to(x, y + h);
        pb.close();
        return;
    }
    const KAPPA: f32 = 0.5522848;
    let k = r * KAPPA;
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
}

fn resolve_heatmap_cell_size(week_count: usize) -> f64 {
    const BASE_CELL_SIZE: f64 = 23.4;
    const CELL_GAP: f64 = 3.0;
    const CONTENT_WIDTH: f64 = 1372.0;
    if week_count == 0 {
        return BASE_CELL_SIZE;
    }
    let max_fitting = (((CONTENT_WIDTH - (week_count.saturating_sub(1) as f64) * CELL_GAP)
        / (week_count as f64))
        * 100.0)
        .floor()
        / 100.0;
    BASE_CELL_SIZE.min(max_fitting)
}

pub fn render_card(
    stats: &UnifiedCardStats,
    now_local_ymd: (i32, u32, u32),
) -> Result<RenderedCard, String> {
    let assets = get_assets()?;
    let pal = palette_for(stats.kind);
    let mut sb = SceneBuilder::new(assets);

    // 0. Background decorative corner circles
    let (tr_cx, tr_cy, tr_r, tr_op) = pal.circle_top_right;
    sb.add_circle(tr_cx, tr_cy, tr_r, pal.accent_primary, tr_op);
    let (bl_cx, bl_cy, bl_r, bl_op) = pal.circle_bottom_left;
    sb.add_circle(bl_cx, bl_cy, bl_r, pal.accent_secondary, bl_op);

    // 1. Header (x=64..1436, y=64..136)
    let logo_sprite = match stats.kind {
        CardKind::Cc => &assets.cc_logo_72,
        CardKind::Codex => &assets.codex_logo_72,
        CardKind::Antigravity => &assets.agy_logo_72,
    };
    sb.cmds.push(DrawCmd::BlitLogo72 {
        x: 64,
        y: 64,
        data: logo_sprite,
    });
    sb.add_text(
        pal.title,
        152,
        64,
        FontWeight::Bold,
        72.0,
        Some(1.0),
        -1.0,
        pal.text_primary,
    );

    draw_year(&mut sb, &pal, stats.year);

    // 2. Hero Row (y=168, height=223 due to Weekly card)
    let hero_y = 168;
    let days_ago_str = if stats.kind == CardKind::Antigravity && stats.days_since_first_session == 1
    {
        "1 Day Ago".to_string()
    } else {
        format!("{} Days Ago", stats.days_since_first_session)
    };
    let started_sub = if stats.first_session_formatted.is_empty() {
        None
    } else {
        Some(stats.first_session_formatted.as_str())
    };
    let mad_sub = stats
        .most_active_day
        .as_ref()
        .map(|m| m.weekday_name.as_str())
        .filter(|s| !s.is_empty());
    let mad_val = stats
        .most_active_day
        .as_ref()
        .map(|m| m.formatted_date.as_str())
        .unwrap_or("N/A");

    let w_started = measure_hero_stat_width(&sb, "STARTED", started_sub, &days_ago_str);
    let w_mad = measure_hero_stat_width(&sb, "MOST ACTIVE DAY", mad_sub, mad_val);
    let w_weekly = 474;

    let x_started = 64;
    let x_mad = 64 + w_started + js_round((1372 - w_started - w_mad - w_weekly) as f64 * 0.5);
    let x_weekly = 1436 - w_weekly; // 962

    draw_hero_stat_item(
        &mut sb,
        &pal,
        x_started,
        hero_y,
        w_started,
        "STARTED",
        started_sub,
        &days_ago_str,
    );
    draw_hero_stat_item(
        &mut sb,
        &pal,
        x_mad,
        hero_y,
        w_mad,
        "MOST ACTIVE DAY",
        mad_sub,
        mad_val,
    );

    // Weekly card (x=962, y=168, w=474, h=223)
    sb.add_card_box(
        x_weekly,
        hero_y,
        w_weekly,
        223,
        12.0,
        pal.surface,
        pal.surface_border,
    );
    let wk_in_x = x_weekly + 33; // 995
    let wk_in_y = hero_y + 33; // 201
    sb.add_text(
        "WEEKLY",
        wk_in_x,
        wk_in_y,
        FontWeight::Medium,
        24.0,
        None,
        2.0,
        pal.text_secondary,
    );

    let bars_bottom = wk_in_y + 31 + 100; // 332
    let wk_max = stats.weekday_activity.max_count;
    let wk_best = stats.weekday_activity.most_active_day;
    for i in 0..7 {
        let count = stats.weekday_activity.counts[i];
        let pct = if wk_max > 0 {
            (count as f64) / (wk_max as f64)
        } else {
            0.0
        };
        let bar_h = js_round(pct * 100.0).max(8);
        let bar_x = wk_in_x + (i as i32) * 60;
        let bar_y = bars_bottom - bar_h;
        let is_hi = match stats.kind {
            CardKind::Antigravity => wk_max > 0 && i == wk_best,
            CardKind::Cc | CardKind::Codex => i == wk_best,
        };
        let bar_color = if is_hi {
            pal.accent_primary
        } else {
            pal.bar_muted
        };
        sb.add_rrect_fill(bar_x, bar_y, 48, bar_h, 4.0, bar_color);

        let lbl = WEEKDAY_NAMES_SHORT[i];
        let lbl_weight = if is_hi {
            FontWeight::Bold
        } else {
            FontWeight::Regular
        };
        let lbl_color = if is_hi {
            pal.accent_primary
        } else {
            pal.text_muted
        };
        let (lbl_w, _, _) = sb.measure_text(lbl, lbl_weight, 14.0, None, 0.0);
        let lbl_x = bar_x + js_round((48 - lbl_w) as f64 * 0.5);
        sb.add_text(
            lbl,
            lbl_x,
            bars_bottom + 8,
            lbl_weight,
            14.0,
            None,
            0.0,
            lbl_color,
        );
    }

    // 3. Activity Section (y=423)
    let act_y = hero_y + 223 + 32; // 423
    sb.add_text(
        "ACTIVITY",
        64,
        act_y,
        FontWeight::Medium,
        24.0,
        None,
        2.0,
        pal.text_secondary,
    );

    let months_y = act_y + 31 + 16; // 470
    let weeks = generate_weeks_for_year(stats.year, now_local_ymd);
    let cell_size = resolve_heatmap_cell_size(weeks.len());
    let cell_step = cell_size + 3.0;

    // Month labels
    let mut last_month: i32 = -1;
    for (wk_idx, week) in weeks.iter().enumerate() {
        for date_opt in week {
            if let Some(date_str) = date_opt {
                if date_str.len() >= 7 {
                    if let Ok(m_num) = date_str[5..7].parse::<i32>() {
                        let m_idx = m_num - 1;
                        if (0..12).contains(&m_idx) && m_idx != last_month {
                            let mx = 64 + js_round((wk_idx as f64) * cell_step);
                            sb.add_text(
                                MONTH_NAMES_SHORT[m_idx as usize],
                                mx,
                                months_y,
                                FontWeight::Medium,
                                14.0,
                                None,
                                0.0,
                                pal.text_muted,
                            );
                            last_month = m_idx;
                        }
                    }
                }
                break;
            }
        }
    }

    // Heatmap grid (y=502)
    let grid_y = months_y + 20 + 4 + 8; // 502
    let max_daily = stats.daily_activity.values().copied().max().unwrap_or(0);
    let max_rows = weeks.iter().map(|w| w.len()).max().unwrap_or(7);

    for (wk_idx, week) in weeks.iter().enumerate() {
        let col_left_rel = (wk_idx as f64) * cell_step;
        let cx0 = 64 + js_round(col_left_rel);
        let cx1 = 64 + js_round(col_left_rel + cell_size);
        let cw = cx1 - cx0;

        for (day_idx, date_opt) in week.iter().enumerate() {
            if let Some(date_str) = date_opt {
                let row_top_rel = (day_idx as f64) * cell_step;
                let cy0 = grid_y + js_round(row_top_rel);
                let cy1 = grid_y + js_round(row_top_rel + cell_size);
                let ch = cy1 - cy0;

                let count = stats.daily_activity.get(date_str).copied().unwrap_or(0);
                let level = get_intensity_level(count, max_daily).min(6);
                let is_streak = stats.max_streak_days.contains(date_str);
                let hex = if is_streak {
                    pal.streak[level]
                } else {
                    pal.heatmap[level]
                };
                sb.add_rrect_fill(cx0, cy0, cw, ch, 4.0, hex);
            }
        }
    }

    let grid_h = if max_rows > 0 {
        js_round((max_rows as f64) * cell_size + (max_rows.saturating_sub(1) as f64) * 3.0)
    } else {
        0
    };

    // Legend row
    let legend_y = grid_y + grid_h + 8 + 12; // 704 (or 701 on 53 weeks)
    let (less_w, legend_h, _) = sb.measure_text("Less", FontWeight::Medium, 12.0, None, 0.0);
    sb.add_text(
        "Less",
        64,
        legend_y,
        FontWeight::Medium,
        12.0,
        None,
        0.0,
        pal.text_muted,
    );
    let legend_cells_x = 64 + less_w + 8; // 101
    let legend_cell_y = legend_y + js_round((legend_h - 14) as f64 * 0.5);
    for (lvl, &hex) in pal.heatmap.iter().enumerate() {
        sb.add_rrect_fill(
            legend_cells_x + (lvl as i32) * 20,
            legend_cell_y,
            14,
            14,
            3.0,
            hex,
        );
    }
    let more_x = legend_cells_x + 7 * 14 + 6 * 6 + 8; // 243
    sb.add_text(
        "More",
        more_x,
        legend_y,
        FontWeight::Medium,
        12.0,
        None,
        0.0,
        pal.text_muted,
    );

    // 4. Two-Column Cards: Top Models + InsightCard
    let cards_y = legend_y + legend_h + 32; // 752 (or 749 on 53 weeks)
    let n_models = stats.top_models.len() as i32;
    let ranking_list_h = if n_models > 0 {
        n_models * 42 + (n_models - 1) * 16
    } else {
        0
    };
    let ranking_card_h = 101 + ranking_list_h;

    let insight_lh_mult = if stats.kind == CardKind::Antigravity {
        Some(1.1)
    } else {
        None
    };
    let (_, insight_row_h, _) =
        sb.measure_text("X", FontWeight::Medium, 20.0, insight_lh_mult, 0.0);
    let n_insights = stats.insights.len() as i32;
    let insight_list_h = if n_insights > 0 {
        n_insights * insight_row_h + (n_insights - 1) * 12
    } else {
        0
    };
    let insight_card_h = 101 + insight_list_h;
    let cards_h = ranking_card_h.max(insight_card_h);

    // Left card: Top Models (x=64, w=654)
    sb.add_card_box(64, cards_y, 654, cards_h, 12.0, pal.surface, pal.surface_border);
    sb.add_text(
        "TOP MODELS",
        89,
        cards_y + 25,
        FontWeight::Medium,
        24.0,
        None,
        2.0,
        pal.text_secondary,
    );
    let list_y0 = cards_y + 76;
    for (idx, model) in stats.top_models.iter().enumerate() {
        let ry = list_y0 + (idx as i32) * 58;
        let rank_str = (idx + 1).to_string();
        sb.add_text(
            &rank_str,
            89,
            ry,
            FontWeight::Bold,
            32.0,
            None,
            0.0,
            pal.text_tertiary,
        );
        let (_, name_h, _) = sb.measure_text(&model.name, FontWeight::Medium, 24.0, None, 0.0);
        let name_y = ry + js_round((42 - name_h) as f64 * 0.5);
        sb.add_text(
            &model.name,
            153,
            name_y,
            FontWeight::Medium,
            24.0,
            None,
            0.0,
            pal.text_primary,
        );
    }

    // Right card: InsightCard (x=782, w=654)
    sb.add_card_box(
        782,
        cards_y,
        654,
        cards_h,
        12.0,
        pal.surface,
        pal.surface_border,
    );
    sb.add_text(
        pal.insight_title,
        807,
        cards_y + 25,
        FontWeight::Medium,
        24.0,
        None,
        2.0,
        pal.text_secondary,
    );
    for (idx, row) in stats.insights.iter().enumerate() {
        let ry = list_y0 + (idx as i32) * (insight_row_h + 12);
        sb.add_text(
            &row.label,
            807,
            ry,
            FontWeight::Medium,
            20.0,
            insight_lh_mult,
            0.0,
            pal.text_tertiary,
        );
        let (val_w, _, _) =
            sb.measure_text(&row.value, FontWeight::Bold, 20.0, insight_lh_mult, 0.0);
        sb.add_text(
            &row.value,
            1411 - val_w,
            ry,
            FontWeight::Bold,
            20.0,
            insight_lh_mult,
            0.0,
            pal.text_primary,
        );
    }

    // 5. StatsGrid (marginTop=16)
    let stats_y1 = cards_y + cards_h + 16;
    let sessions_str = format_number_full(stats.total_sessions);
    let messages_str = format_number_full(stats.total_messages);
    let tokens_str = format_number_full(stats.total_tokens);
    let projects_str = format_number_full(stats.total_projects);
    let streak_str = format!("{}d", stats.max_streak);

    let tok_label = if stats.has_usage_cost {
        "TOTAL TOKENS"
    } else {
        "TOKENS"
    };
    draw_stat_box(&mut sb, &pal, 64, stats_y1, 444, "SESSIONS", &sessions_str);
    draw_stat_box(&mut sb, &pal, 528, stats_y1, 444, "MESSAGES", &messages_str);
    draw_stat_box(&mut sb, &pal, 992, stats_y1, 444, tok_label, &tokens_str);

    let stats_y2 = stats_y1 + 129 + 20;
    if stats.has_usage_cost {
        let cost_str = format_card_cost(stats.kind, stats.total_cost);
        draw_stat_box(&mut sb, &pal, 64, stats_y2, 444, "PROJECTS", &projects_str);
        draw_stat_box(&mut sb, &pal, 528, stats_y2, 444, "STREAK", &streak_str);
        draw_stat_box(&mut sb, &pal, 992, stats_y2, 444, "USAGE COST", &cost_str);
    } else {
        draw_stat_box(&mut sb, &pal, 64, stats_y2, 676, "PROJECTS", &projects_str);
        draw_stat_box(&mut sb, &pal, 760, stats_y2, 676, "STREAK", &streak_str);
    }

    // 6. Footer (marginTop=8)
    let footer_y = stats_y2 + 129 + 8;
    let (ft_w, _, _) = sb.measure_text(pal.footer, FontWeight::Medium, 24.0, None, 0.0);
    let ft_x = 64 + js_round((1372 - ft_w) as f64 * 0.5);
    sb.add_text(
        pal.footer,
        ft_x,
        footer_y,
        FontWeight::Medium,
        24.0,
        None,
        0.0,
        pal.text_muted,
    );

    rasterize(sb, &pal)
}

fn draw_year(sb: &mut SceneBuilder<'_>, pal: &CardPalette, year: i32) {
    let year_str = year.to_string();
    let (wrapped_w, _, _) = sb.measure_text("wrapped", FontWeight::Medium, 48.0, Some(1.0), 0.0);
    let (year_w, _, _) = sb.measure_text(&year_str, FontWeight::Bold, 48.0, Some(1.0), 0.0);
    let year_x = 1436 - year_w;
    let wrapped_x = year_x - 8 - wrapped_w;
    sb.add_text("wrapped", wrapped_x, 64, FontWeight::Medium, 48.0, Some(1.0), 0.0, pal.text_tertiary);
    sb.add_text(&year_str, year_x, 64, FontWeight::Bold, 48.0, Some(1.0), 0.0, pal.accent_primary);
}

fn rasterize(sb: SceneBuilder<'_>, pal: &CardPalette) -> Result<RenderedCard, String> {
    let assets = sb.assets;
    let cmds = sb.cmds;
    let bg_rgba = [
        ((pal.background >> 16) & 0xFF) as u8,
        ((pal.background >> 8) & 0xFF) as u8,
        (pal.background & 0xFF) as u8,
        0xFFu8,
    ];
    let bg_u32 = u32::from_ne_bytes(bg_rgba);

    const BAND_ROWS: usize = 50;
    const PAD_ROWS: i32 = 2;
    let row_bytes = (CANVAS_WIDTH as usize) * 4;
    let band_bytes = BAND_ROWS * row_bytes;
    let mut rgba = vec![0u8; (CANVAS_WIDTH as usize) * (CANVAS_HEIGHT as usize) * 4];

    thread_local! {
        static BAND_SCRATCH: std::cell::RefCell<Vec<u32>> =
            std::cell::RefCell::new(vec![0u32; (CANVAS_WIDTH as usize) * 54]);
    }

    rgba.par_chunks_mut(band_bytes)
        .enumerate()
        .for_each(|(band_idx, band_buf)| {
            let y0 = (band_idx * BAND_ROWS) as i32;
            let bh = (band_buf.len() / row_bytes) as i32;
            let y1 = y0 + bh;

            // Pad top/bottom by 2 rows (except at canvas edges 0 and CANVAS_HEIGHT) so no interior pixel ever hits a sub-pixmap boundary
            let py0 = (y0 - PAD_ROWS).max(0);
            let py1 = (y1 + PAD_ROWS).min(CANVAS_HEIGHT as i32);
            let pbh = (py1 - py0) as usize;
            let top_trim = (y0 - py0) as usize;

            BAND_SCRATCH.with(|cell| {
                let mut scratch = cell.borrow_mut();
                let needed = (CANVAS_WIDTH as usize) * pbh;
                if scratch.len() < needed {
                    scratch.resize(needed, bg_u32);
                }
                let scratch_words = &mut scratch[..needed];
                scratch_words.fill(bg_u32);
                let scratch_bytes: &mut [u8] = unsafe {
                    std::slice::from_raw_parts_mut(
                        scratch_words.as_mut_ptr() as *mut u8,
                        scratch_words.len() * 4,
                    )
                };

                let mut pm = PixmapMut::from_bytes(scratch_bytes, CANVAS_WIDTH, pbh as u32)
                    .expect("valid padded band pixmap");
                let ts = Transform::from_translate(0.0, -(py0 as f32));
                let mut paint = Paint::default();
                paint.anti_alias = true;

                for cmd in &cmds {
                    if !cmd.intersects(py0, py1) {
                        continue;
                    }
                    match *cmd {
                        DrawCmd::FillPath {
                            ref path,
                            color,
                            rule,
                            ..
                        } => {
                            paint.set_color(color);
                            pm.fill_path(path, &paint, rule, ts, None);
                        }
                        DrawCmd::BlitLogo72 { x, y, data } => {
                            blit_premul_72(
                                pm.data_mut(),
                                CANVAS_WIDTH as usize,
                                py0,
                                pbh as i32,
                                x,
                                y,
                                data,
                            );
                        }
                    }
                }

                let src_start = top_trim * row_bytes;
                band_buf.copy_from_slice(&pm.data_mut()[src_start..src_start + band_buf.len()]);
            });
        });

    let png = encode_png_fast(&rgba, CANVAS_WIDTH, CANVAS_HEIGHT, &assets.crc_table);

    Ok(RenderedCard {
        width: CANVAS_WIDTH,
        height: CANVAS_HEIGHT,
        rgba,
        png,
    })
}

fn format_card_cost(kind: CardKind, cost: f64) -> String {
    match kind {
        CardKind::Antigravity => format_cost_full(cost),
        CardKind::Cc | CardKind::Codex => {
            if !cost.is_finite() || cost <= 0.0 {
                return "$0".to_string();
            }
            let cents = (cost * 100.0 + 1e-9).round() as u128;
            let dollars = cents / 100;
            let rem = cents % 100;
            let dollars_str = crate::common::format_u128_commas(dollars);
            if rem == 0 {
                format!("${}", dollars_str)
            } else if rem % 10 == 0 {
                format!("${}.{}", dollars_str, rem / 10)
            } else {
                format!("${}.{:02}", dollars_str, rem)
            }
        }
    }
}

fn measure_hero_stat_width(
    sb: &SceneBuilder<'_>,
    label: &str,
    subtitle: Option<&str>,
    value: &str,
) -> i32 {
    let (w_lbl, _, _) = sb.measure_text(label, FontWeight::Medium, 24.0, None, 2.0);
    let w_sub = subtitle
        .map(|s| sb.measure_text(s, FontWeight::Medium, 32.0, None, 0.0).0)
        .unwrap_or(0);
    let (w_val, _, _) = sb.measure_text(value, FontWeight::Medium, 56.0, Some(1.0), 0.0);
    w_lbl.max(w_sub).max(w_val) + 66
}

#[allow(clippy::too_many_arguments)]
fn draw_hero_stat_item(
    sb: &mut SceneBuilder<'_>,
    pal: &CardPalette,
    x: i32,
    y: i32,
    w: i32,
    label: &str,
    subtitle: Option<&str>,
    value: &str,
) {
    sb.add_card_box(x, y, w, 222, 12.0, pal.surface, pal.surface_border);
    let in_x = x + 33;
    let in_y = y + 33; // 201, inner height = 156
    sb.add_text(
        label,
        in_x,
        in_y,
        FontWeight::Medium,
        24.0,
        None,
        2.0,
        pal.text_secondary,
    );
    if let Some(sub) = subtitle {
        // space-between across 156px with heights (31, 42, 56): gap = (156 - 129) / 2 = 13.5 -> y_sub = in_y + 31 + 14 = in_y + 45
        sb.add_text(
            sub,
            in_x,
            in_y + 45,
            FontWeight::Medium,
            32.0,
            None,
            0.0,
            pal.text_tertiary,
        );
    }
    sb.add_text(
        value,
        in_x,
        in_y + 156 - 56,
        FontWeight::Medium,
        56.0,
        Some(1.0),
        0.0,
        pal.text_primary,
    );
}

fn draw_stat_box(
    sb: &mut SceneBuilder<'_>,
    pal: &CardPalette,
    x: i32,
    y: i32,
    w: i32,
    label: &str,
    value: &str,
) {
    sb.add_card_box(x, y, w, 129, 12.0, pal.surface, pal.surface_border);
    let (lbl_w, _, _) = sb.measure_text(label, FontWeight::Medium, 24.0, None, 1.0);
    let lbl_x = x + js_round((w - lbl_w) as f64 * 0.5);
    sb.add_text(
        label,
        lbl_x,
        y + 25,
        FontWeight::Medium,
        24.0,
        None,
        1.0,
        pal.text_tertiary,
    );

    let (val_w, _, _) = sb.measure_text(value, FontWeight::Bold, 40.0, Some(1.0), 0.0);
    let val_x = x + js_round((w - val_w) as f64 * 0.5);
    sb.add_text(
        value,
        val_x,
        y + 64,
        FontWeight::Bold,
        40.0,
        Some(1.0),
        0.0,
        pal.text_primary,
    );
}

fn blit_premul_72(
    band_buf: &mut [u8],
    canvas_w: usize,
    band_y0: i32,
    band_h: i32,
    dst_x: i32,
    dst_y: i32,
    sprite: &[u8; 72 * 72 * 4],
) {
    let sy_start = (band_y0 - dst_y).max(0);
    let sy_end = (band_y0 + band_h - dst_y).min(72);
    if sy_start >= sy_end {
        return;
    }
    let row_stride = canvas_w * 4;
    for sy in sy_start..sy_end {
        let dy = (dst_y + sy - band_y0) as usize;
        let dst_row = &mut band_buf[dy * row_stride + (dst_x as usize) * 4
            ..dy * row_stride + (dst_x as usize + 72) * 4];
        let src_row = &sprite[(sy as usize) * 72 * 4..(sy as usize + 1) * 72 * 4];
        for (d, s) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
            let sa = s[3] as u32;
            if sa == 255 {
                d.copy_from_slice(s);
            } else if sa > 0 {
                let inv_a = 255 - sa;
                d[0] = (s[0] as u32 + (d[0] as u32 * inv_a + 127) / 255) as u8;
                d[1] = (s[1] as u32 + (d[1] as u32 * inv_a + 127) / 255) as u8;
                d[2] = (s[2] as u32 + (d[2] as u32 * inv_a + 127) / 255) as u8;
                d[3] = 255;
            }
        }
    }
}

fn encode_png_fast(rgba: &[u8], width: u32, height: u32, crc_tbl: &[[u32; 256]; 8]) -> Vec<u8> {
    let row_bytes = (width as usize) * 4;
    let filtered_stride = 1 + row_bytes;
    let mut filtered = vec![0u8; (height as usize) * filtered_stride];

    // Parallel Up-zero / Paeth row filter for compact (~130 KB), ultra-fast fdeflate PNG encoding
    filtered
        .par_chunks_mut(filtered_stride * 25)
        .enumerate()
        .for_each(|(chunk_idx, out_chunk)| {
            let start_row = chunk_idx * 25;
            let rows_in_chunk = out_chunk.len() / filtered_stride;
            for r in 0..rows_in_chunk {
                let y = start_row + r;
                let (flt, dst) = out_chunk[r * filtered_stride..(r + 1) * filtered_stride]
                    .split_first_mut()
                    .unwrap();
                let cur = &rgba[y * row_bytes..(y + 1) * row_bytes];
                if y == 0 {
                    *flt = 1; // Sub
                    dst[0..4].copy_from_slice(&cur[0..4]);
                    for i in 4..row_bytes {
                        dst[i] = cur[i].wrapping_sub(cur[i - 4]);
                    }
                } else {
                    let prev = &rgba[(y - 1) * row_bytes..y * row_bytes];
                    if cur == prev {
                        *flt = 2; // Up: identical row -> all zeros
                        dst.fill(0);
                    } else {
                        *flt = 4; // Paeth
                        for i in 0..4 {
                            dst[i] = cur[i].wrapping_sub(prev[i]);
                        }
                        for i in 4..row_bytes {
                            let a = cur[i - 4] as i32;
                            let b = prev[i] as i32;
                            let c = prev[i - 4] as i32;
                            let p = a + b - c;
                            let pa = (p - a).abs();
                            let pb = (p - b).abs();
                            let pc = (p - c).abs();
                            let pr = if pa <= pb && pa <= pc {
                                a as u8
                            } else if pb <= pc {
                                b as u8
                            } else {
                                c as u8
                            };
                            dst[i] = cur[i].wrapping_sub(pr);
                        }
                    }
                }
            }
        });

    let idat_zlib = fdeflate::compress_to_vec(&filtered);

    let mut png = Vec::with_capacity(64 + idat_zlib.len());
    // PNG signature
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    // IHDR (13 bytes)
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth 8
    ihdr[9] = 6; // color type 6 = RGBA
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // interlace
    write_png_chunk(&mut png, b"IHDR", &ihdr, crc_tbl);

    // IDAT
    write_png_chunk(&mut png, b"IDAT", &idat_zlib, crc_tbl);

    // IEND
    write_png_chunk(&mut png, b"IEND", &[], crc_tbl);

    png
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8], crc_tbl: &[[u32; 256]; 8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = crc32_slice8(&out[crc_start..], crc_tbl);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn build_crc32_slice8_table() -> [[u32; 256]; 8] {
    let mut tbl = [[0u32; 256]; 8];
    for i in 0..256u32 {
        let mut c = i;
        for _ in 0..8 {
            c = if (c & 1) != 0 {
                0xEDB88320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        tbl[0][i as usize] = c;
    }
    for k in 1..8 {
        for i in 0..256 {
            let prev = tbl[k - 1][i];
            tbl[k][i] = tbl[0][(prev & 0xFF) as usize] ^ (prev >> 8);
        }
    }
    tbl
}

fn crc32_slice8(bytes: &[u8], tbl: &[[u32; 256]; 8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let lo = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) ^ crc;
        let hi = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        crc = tbl[7][(lo & 0xFF) as usize]
            ^ tbl[6][((lo >> 8) & 0xFF) as usize]
            ^ tbl[5][((lo >> 16) & 0xFF) as usize]
            ^ tbl[4][((lo >> 24) & 0xFF) as usize]
            ^ tbl[3][(hi & 0xFF) as usize]
            ^ tbl[2][((hi >> 8) & 0xFF) as usize]
            ^ tbl[1][((hi >> 16) & 0xFF) as usize]
            ^ tbl[0][((hi >> 24) & 0xFF) as usize];
    }
    for &b in chunks.remainder() {
        crc = tbl[0][((crc ^ (b as u32)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}
