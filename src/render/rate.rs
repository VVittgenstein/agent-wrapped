use super::*;
use crate::common::format_number_compact;
use crate::dates::{day_number_to_ymd, local_ms};
use crate::rates::{Chart, LABELS};
use std::fmt::Write;
use tiny_skia::{LineCap, LineJoin, PathSegment, Stroke, StrokeDash};

const LEFT: f32 = 199.0;
const RIGHT: f32 = 1384.0;
const TOP: f32 = 504.0;
const BOTTOM: f32 = 1000.0;

fn date(number: i64) -> String {
    let (_, m, d) = day_number_to_ymd(number);
    format!("{} {d}", MONTH_NAMES_SHORT[m as usize - 1])
}

fn rate_label(n: f64) -> String {
    if n >= 1_000_000.0 {
        format_number_compact(n.round() as u64)
    } else if n >= 100.0 {
        format_number_full(n.round() as u64)
    } else if n == 0.0 {
        "0".into()
    } else if n < 0.01 {
        format!("{n:.1e}")
    } else {
        format!("{n:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

fn line(sb: &mut SceneBuilder<'_>, points: &[(f32, f32)], hex: u32, dashed: bool) {
    let Some(&(x, y)) = points.first() else {
        return;
    };
    if points.len() == 1 {
        sb.add_circle(x, y, 4.0, hex, 1.0);
        return;
    }
    let mut path = PathBuilder::new();
    path.move_to(x, y);
    for &(x, y) in &points[1..] {
        path.line_to(x, y);
    }
    let stroke = Stroke {
        width: if dashed { 3.5 } else { 5.0 },
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    let path = path.finish().and_then(|p| {
        if dashed {
            p.dash(&StrokeDash::new(vec![10.0, 11.0], 0.0)?, 1.0)
        } else {
            Some(p)
        }
    });
    if let Some(outline) = path.and_then(|p| p.stroke(&stroke, 1.0)) {
        sb.push_path(outline, rgb_hex(hex, 1.0), FillRule::Winding);
    }
}

// Preserve the same embedded glyph outlines, stroke dashes and clipping as the native PNG.
fn vector_scene(sb: &SceneBuilder<'_>, background: u32) -> String {
    let mut svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {CANVAS_WIDTH} {CANVAS_HEIGHT}" width="{CANVAS_WIDTH}" height="{CANVAS_HEIGHT}"><title>Daily token consumption rate in tokens per second</title><rect width="100%" height="100%" fill="#{background:06x}"/>"##
    );
    for cmd in &sb.cmds {
        let DrawCmd::FillPath {
            path, color, rule, ..
        } = cmd
        else {
            continue;
        };
        let c = color.to_color_u8();
        let fill = if matches!(rule, FillRule::EvenOdd) {
            "evenodd"
        } else {
            "nonzero"
        };
        let _ = write!(
            svg,
            r##"<path fill="#{:02x}{:02x}{:02x}" fill-opacity="{:.3}" fill-rule="{fill}" d=""##,
            c.red(),
            c.green(),
            c.blue(),
            color.alpha()
        );
        for segment in path.segments() {
            let _ = match segment {
                PathSegment::MoveTo(p) => write!(svg, "M{:.2} {:.2}", p.x, p.y),
                PathSegment::LineTo(p) => write!(svg, "L{:.2} {:.2}", p.x, p.y),
                PathSegment::QuadTo(a, b) => {
                    write!(svg, "Q{:.2} {:.2} {:.2} {:.2}", a.x, a.y, b.x, b.y)
                }
                PathSegment::CubicTo(a, b, c) => write!(
                    svg,
                    "C{:.2} {:.2} {:.2} {:.2} {:.2} {:.2}",
                    a.x, a.y, b.x, b.y, c.x, c.y
                ),
                PathSegment::Close => write!(svg, "Z"),
            };
        }
        svg.push_str("\"/>\n");
    }
    svg.push_str("</svg>\n");
    svg
}

pub(crate) fn render_rate(
    chart: &Chart,
    svg: bool,
) -> Result<(RenderedCard, Option<String>), String> {
    let pal = palette_for(CardKind::Codex);
    let colors = [
        pal.accent_primary,
        palette_for(CardKind::Cc).accent_primary,
        palette_for(CardKind::Antigravity).accent_primary,
        pal.text_primary,
    ];
    let mut sb = SceneBuilder::new(get_assets()?);
    let (x, y, r, opacity) = pal.circle_top_right;
    sb.add_circle(x, y, r, pal.accent_primary, opacity);
    let (x, y, r, opacity) = pal.circle_bottom_left;
    sb.add_circle(x, y, r, pal.accent_secondary, opacity);
    for (i, h) in [41, 72, 54].into_iter().enumerate() {
        sb.add_rrect_fill(64 + i as i32 * 26, 136 - h, 20, h, 4.0, colors[i]);
    }
    sb.add_text(
        "Token Rate",
        152,
        64,
        FontWeight::Bold,
        72.0,
        Some(1.0),
        0.0,
        pal.text_primary,
    );
    draw_year(&mut sb, &pal, chart.year);

    let days = &chart.days;
    let n = days.len();
    let (peak_i, peak) = days
        .iter()
        .enumerate()
        .filter_map(|(i, d)| Some((i, d.smooth[3]?)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .ok_or("No daily rates")?;
    let totals: [u64; 4] = std::array::from_fn(|k| days.iter().filter_map(|d| d.tokens[k]).sum());
    let range = if n == 1 {
        date(days[0].number)
    } else {
        format!("{} - {}", date(days[0].number), date(days[n - 1].number))
    };
    let span = if n == 1 {
        "1 Day".into()
    } else {
        format!("{n} Days")
    };
    draw_hero_stat_item(
        &mut sb,
        &pal,
        64,
        168,
        449,
        "DATE RANGE",
        Some(&range),
        &span,
    );
    draw_hero_stat_item(
        &mut sb,
        &pal,
        533,
        168,
        432,
        "PEAK TOKENS/S",
        Some(&format!("{}, 3-day avg", date(days[peak_i].number))),
        &rate_label(peak),
    );
    draw_hero_stat_item(
        &mut sb,
        &pal,
        985,
        168,
        451,
        "TOTAL TOKENS",
        Some("Recorded usage"),
        &format_number_compact(totals[3]),
    );

    sb.add_text(
        "DAILY AVG (TOKENS/S)",
        64,
        421,
        FontWeight::Medium,
        24.0,
        None,
        2.0,
        pal.text_secondary,
    );
    for (k, x) in [589, 777, 1008, 1237].into_iter().enumerate() {
        let x = x as f32;
        line(&mut sb, &[(x, 437.0), (x + 51.0, 437.0)], colors[k], k == 3);
        sb.add_text(
            LABELS[k],
            x as i32 + 68,
            419,
            FontWeight::Medium,
            27.0,
            None,
            0.0,
            pal.text_primary,
        );
    }
    let x_at = |i: usize| {
        if n == 1 {
            (LEFT + RIGHT) / 2.0
        } else {
            LEFT + i as f32 * (RIGHT - LEFT) / (n - 1) as f32
        }
    };
    let target = if peak > 0.0 { peak } else { 1.0 };
    let unit = 10f64.powf((target / 7.0).log10().floor());
    let stride = [1.0, 2.0, 2.5, 5.0, 10.0]
        .into_iter()
        .map(|v| v * unit)
        .find(|v| *v * 7.0 >= target)
        .unwrap_or(10.0 * unit);
    let steps = (target / stride).ceil() as usize;
    let max_rate = steps as f64 * stride;
    let y_at = |v: f64| BOTTOM - (v / max_rate).sqrt() as f32 * (BOTTOM - TOP);
    let ticks = [0.0, 0.1, 0.3, 0.6]
        .into_iter()
        .chain((1..=steps).map(|v| v as f64));
    for (i, tick) in ticks.enumerate() {
        let value = stride * tick;
        let y = y_at(value).round() as i32;
        let label = rate_label(value);
        let width = sb
            .measure_text(&label, FontWeight::Medium, 21.0, None, 0.0)
            .0;
        sb.add_text(
            &label,
            LEFT as i32 - 18 - width,
            y - 14,
            FontWeight::Medium,
            21.0,
            None,
            0.0,
            pal.text_tertiary,
        );
        sb.add_rrect_fill(
            LEFT as i32,
            y,
            (RIGHT - LEFT) as i32,
            if i == 0 { 2 } else { 1 },
            0.0,
            pal.surface_border,
        );
    }
    let intervals = (n - 1).min(8);
    for slot in 0..=intervals {
        let i = (slot * (n - 1) + intervals / 2) / intervals.max(1);
        let x = x_at(i).round() as i32;
        let label = date(days[i].number);
        let width = sb
            .measure_text(&label, FontWeight::Medium, 22.0, None, 0.0)
            .0;
        sb.add_rrect_fill(x, 1001, 2, 10, 0.0, pal.text_muted);
        sb.add_text(
            &label,
            x - width / 2,
            1020,
            FontWeight::Medium,
            22.0,
            None,
            0.0,
            pal.text_secondary,
        );
    }
    for (k, &color) in colors.iter().enumerate() {
        let mut points = Vec::with_capacity(n);
        for (i, day) in days.iter().enumerate() {
            if k < 3 && i < chart.first_usage[k] {
                continue;
            }
            if let Some(v) = day.smooth[k] {
                points.push((x_at(i), y_at(v)));
            } else {
                line(&mut sb, &points, color, k == 3);
                points.clear();
            }
        }
        line(&mut sb, &points, color, k == 3);
    }
    for (i, day) in days.iter().enumerate() {
        if let Some(v) = day.smooth[3] {
            if i == peak_i || day.partial() {
                let radius = if i == peak_i { 9.0 } else { 5.5 };
                sb.add_circle(x_at(i), y_at(v), radius, pal.text_primary, 1.0);
                sb.add_circle(
                    x_at(i),
                    y_at(v),
                    radius - 2.8,
                    if day.partial() {
                        pal.background
                    } else {
                        pal.accent_primary
                    },
                    1.0,
                );
            }
        }
    }
    let gaps = days.iter().filter(|d| d.tokens[3].is_none()).count();
    let partial = days.iter().filter(|d| d.partial()).count();
    sb.add_text(
        "3-day weighted mean  /  Square-root scale",
        64,
        1090,
        FontWeight::Medium,
        22.0,
        None,
        0.0,
        pal.text_tertiary,
    );
    let note = format!("Partial days {partial}   Missing days {gaps}");
    let width = sb
        .measure_text(&note, FontWeight::Medium, 22.0, None, 0.0)
        .0;
    if partial > 0 {
        sb.add_circle(
            (1436 - width - 22) as f32,
            1105.0,
            6.0,
            pal.text_primary,
            1.0,
        );
        sb.add_circle((1436 - width - 22) as f32, 1105.0, 3.0, pal.background, 1.0);
    }
    sb.add_text(
        &note,
        1436 - width,
        1090,
        FontWeight::Medium,
        22.0,
        None,
        0.0,
        pal.text_tertiary,
    );
    for (k, name) in ["GPT TOKENS", "CLAUDE TOKENS", "GEMINI TOKENS"]
        .iter()
        .enumerate()
    {
        let x = 64 + k as i32 * 464;
        draw_stat_box(
            &mut sb,
            &pal,
            x,
            1160,
            444,
            name,
            &format_number_compact(totals[k]),
        );
        sb.add_rrect_fill(x + 187, 1160, 70, 4, 2.0, colors[k]);
    }
    let end = local_ms(chart.end_ms);
    let minute = end.rem_euclid(86_400_000) / 60_000;
    let footer = if minute == 0
        && end.rem_euclid(86_400_000) == 0
        && end.div_euclid(86_400_000) > days[n - 1].number
    {
        "Local time  /  Full calendar days".to_string()
    } else {
        format!(
            "Local time  /  Through {} {:02}:{:02}",
            date(days[n - 1].number),
            minute / 60,
            minute % 60
        )
    };
    let width = sb
        .measure_text(&footer, FontWeight::Medium, 24.0, None, 0.0)
        .0;
    sb.add_text(
        &footer,
        (1500 - width) / 2,
        1310,
        FontWeight::Medium,
        24.0,
        None,
        0.0,
        pal.text_muted,
    );
    let vector = svg.then(|| vector_scene(&sb, pal.background));
    Ok((rasterize(sb, &pal)?, vector))
}
