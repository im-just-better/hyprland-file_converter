//! Geometry and painting shared by both wheels.

use egui::{self, Align2, Color32, FontId, Painter, Pos2, Rounding, Stroke};

pub const WHEEL_SIZE: f32 = 560.0;
pub const OUTER_RADIUS: f32 = 250.0;
pub const INNER_RADIUS: f32 = 150.0;
pub const CENTER_RADIUS: f32 = 132.0;
/// Corner radius of each ring segment, so the choices get soft like my dih
pub const SEGMENT_RADIUS: f32 = 14.0;
/// Space between neighbouring buttons, in pixels at the middle of the ring.
pub const SEGMENT_GAP: f32 = 12.0;

pub const BACKING: Color32 = Color32::WHITE;
pub const SEGMENT: Color32 = Color32::from_rgb(196, 196, 202);
pub const SEGMENT_HOVER: Color32 = Color32::from_rgb(51, 51, 56);
pub const LABEL: Color32 = Color32::from_rgb(39, 39, 42);

pub const CARD: Color32 = Color32::from_rgb(212, 212, 216);
pub const BORDER: Color32 = Color32::from_rgb(180, 180, 187);
pub const TEXT: Color32 = Color32::from_rgb(24, 24, 27);
pub const MUTED: Color32 = Color32::from_rgb(75, 75, 82);
pub const FAINT: Color32 = Color32::from_rgb(107, 107, 116);
pub const ACCENT: Color32 = Color32::from_rgb(51, 51, 56);
pub const SUCCESS: Color32 = Color32::from_rgb(51, 51, 56);
pub const ERROR: Color32 = Color32::from_rgb(51, 51, 56);

/// Draws text centered on an offset from `center`.
pub fn label(
    painter: &Painter,
    center: Pos2,
    y: f32,
    size: f32,
    color: Color32,
    text: impl ToString,
) {
    painter.text(
        center + egui::vec2(0.0, y),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(size),
        color,
    );
}

/// How wide a line of text at `y` from the center may be.
pub fn center_room(y: f32, size: f32) -> f32 {
    let edge = y.abs() + size * 0.5;
    2.0 * (CENTER_RADIUS * CENTER_RADIUS - edge * edge)
        .max(0.0)
        .sqrt()
        - 28.0
}

/// Like [`label`] inside the center disc, shortened in the middle when the text
/// is too wide for the disc at that height.
pub fn center_label(
    painter: &Painter,
    center: Pos2,
    y: f32,
    size: f32,
    color: Color32,
    text: &str,
) {
    let room = center_room(y, size);
    let font = FontId::proportional(size);
    let layout = |text: String| painter.layout_no_wrap(text, font.clone(), color);

    let mut length = text.chars().count().min(200);
    let mut galley = layout(shorten(text, length));
    while galley.size().x > room && length > MIN_SHORTENED {
        // Jump close to the right length, then approach it.
        let estimate = (length as f32 * room / galley.size().x) as usize + 2;
        length = estimate.min(length - 1).max(MIN_SHORTENED);
        galley = layout(shorten(text, length));
    }
    let position = center + egui::vec2(0.0, y) - galley.size() * 0.5;
    painter.galley(position, galley);
}

/// One button of the ring: its text, maybe a smaller line under it, and
/// whether it may be picked.
pub struct Segment<'a> {
    pub text: &'a str,
    pub caption: Option<&'a str>,
    pub enabled: bool,
}

impl<'a> Segment<'a> {
    pub fn plain(text: &'a str) -> Self {
        Self {
            text,
            caption: None,
            enabled: true,
        }
    }
}

const CAPTION_SIZE: f32 = 12.0;
const CAPTION_GAP: f32 = 2.0;
const DISABLED_FILL: Color32 = Color32::from_rgb(222, 222, 226);
/// Caption on the dark fill of a hovered button.
const CAPTION_HOVER: Color32 = Color32::from_rgb(210, 210, 216);

/// Where the text and the caption sit from the middle of a button, so that the
/// two lines are centered together.
pub fn text_offsets(font_size: f32, has_caption: bool) -> (f32, f32) {
    if has_caption {
        (
            -(CAPTION_SIZE + CAPTION_GAP) * 0.5,
            (font_size + CAPTION_GAP) * 0.5,
        )
    } else {
        (0.0, 0.0)
    }
}

/// Paints the ring of buttons.
pub fn paint_segments<'a>(
    painter: &Painter,
    center: Pos2,
    segments: impl ExactSizeIterator<Item = Segment<'a>>,
    hovered: Option<usize>,
    font_size: f32,
) {
    let count = segments.len();
    let gap = SEGMENT_GAP / (INNER_RADIUS + OUTER_RADIUS);
    for (index, segment) in segments.enumerate() {
        let (start, end) = segment_angles(index, count, gap);
        let (fill, color, caption_color) = match (segment.enabled, hovered == Some(index)) {
            (false, _) => (DISABLED_FILL, FAINT, FAINT),
            (true, true) => (SEGMENT_HOVER, Color32::WHITE, CAPTION_HOVER),
            (true, false) => (SEGMENT, LABEL, MUTED),
        };
        paint_rounded_sector(painter, center, start, end, fill);
        let middle = center
            + egui::Vec2::angled((start + end) * 0.5) * ((INNER_RADIUS + OUTER_RADIUS) * 0.5);
        let (text_y, caption_y) = text_offsets(font_size, segment.caption.is_some());
        label(painter, middle, text_y, font_size, color, segment.text);
        if let Some(caption) = segment.caption {
            label(
                painter,
                middle,
                caption_y,
                CAPTION_SIZE,
                caption_color,
                caption,
            );
        }
    }
}

pub fn paint_center(painter: &Painter, center: Pos2) {
    painter.circle(center, CENTER_RADIUS, CARD, Stroke::new(1.0_f32, BORDER));
}

/// Progress bar with a caption below it. While the fraction is still zero, a
/// travelling segment shows that the work is alive.
pub fn paint_progress(
    painter: &Painter,
    center: Pos2,
    y: f32,
    fraction: f32,
    elapsed: f32,
    waiting: &str,
) {
    paint_progress_with(painter, center, y, fraction, elapsed, waiting, None);
}

/// Like [`paint_progress`], with something after the percentage, such as the
/// time that is left.
pub fn paint_progress_with(
    painter: &Painter,
    center: Pos2,
    y: f32,
    fraction: f32,
    elapsed: f32,
    waiting: &str,
    detail: Option<&str>,
) {
    let bar = progress_bar(center, y);
    let radius = Rounding::same(4.0);
    painter.rect_filled(bar, radius, BORDER);
    let (left, width, caption) = if fraction > 0.0005 {
        (
            bar.left(),
            bar.width() * fraction.clamp(0.02, 1.0),
            match detail {
                Some(detail) => format!("{:.0}% · {detail}", fraction * 100.0),
                None => format!("{:.0}%", fraction * 100.0),
            },
        )
    } else {
        let width = bar.width() * 0.30;
        let phase = (elapsed * 0.9).rem_euclid(2.0);
        let travel = if phase <= 1.0 { phase } else { 2.0 - phase };
        (
            bar.left() + (bar.width() - width) * travel,
            width,
            waiting.to_string(),
        )
    };
    let fill =
        egui::Rect::from_min_size(egui::pos2(left, bar.top()), egui::vec2(width, bar.height()));
    painter.rect_filled(fill, radius, ACCENT);
    // A note may be long: it is shortened to fit the disc.
    center_label(painter, center, y + 21.0, 10.5, FAINT, &caption);
}

pub fn paint_full_bar(painter: &Painter, center: Pos2, y: f32) {
    painter.rect_filled(progress_bar(center, y), Rounding::same(4.0), SUCCESS);
}

fn progress_bar(center: Pos2, y: f32) -> egui::Rect {
    egui::Rect::from_center_size(center + egui::vec2(0.0, y), egui::vec2(184.0, 8.0))
}

/// Soft shadow and the light card that holds the ring.
pub fn paint_backing(painter: &Painter, center: Pos2) {
    paint_shadow(painter, center);
    painter.circle_filled(center, OUTER_RADIUS + 6.0, BACKING);
    painter.circle_stroke(
        center,
        OUTER_RADIUS + 6.0,
        egui::Stroke::new(1.0_f32, BORDER),
    );
}

/// A ring that fades out evenly; stacked circles would show their edges.
fn paint_shadow(painter: &Painter, center: Pos2) {
    const RINGS: u32 = 8;
    const POINTS: u32 = 128;
    const DARKEST: f32 = 50.0;
    let (inner, outer) = (OUTER_RADIUS + 4.0, WHEEL_SIZE * 0.5 - 2.0);

    let mut mesh = egui::Mesh::default();
    for ring in 0..=RINGS {
        let out = ring as f32 / RINGS as f32;
        let radius = egui::lerp(inner..=outer, out);
        let alpha = DARKEST * (1.0 - out) * (1.0 - out);
        let color = Color32::from_black_alpha(alpha.round() as u8);
        for point in 0..POINTS {
            let angle = std::f32::consts::TAU * point as f32 / POINTS as f32;
            mesh.colored_vertex(center + egui::Vec2::angled(angle) * radius, color);
            if ring > 0 {
                let (this, next) = (ring * POINTS, ring * POINTS + (point + 1) % POINTS);
                mesh.add_triangle(this + point, next, this + point - POINTS);
                mesh.add_triangle(next, next - POINTS, this + point - POINTS);
            }
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// One rounded annular sector. Drawn as a triangle mesh instead of
/// `Shape::convex_polygon`: an annular sector is concave along its inner arc,
/// which made the old polygon fill and stroke spill a stray line into each
/// segment. The mesh also gets a one-pixel transparent rim, because a raw mesh
/// has hard edges and looks jagged on the rounded corners.
fn paint_rounded_sector(painter: &Painter, center: Pos2, start: f32, end: f32, fill: Color32) {
    let outline = rounded_sector_outline(
        center,
        INNER_RADIUS,
        OUTER_RADIUS,
        start,
        end,
        SEGMENT_RADIUS,
    );
    let normals = outline_normals(&outline);
    let feathering = 1.0_f32;

    let mut mesh = egui::Mesh::default();
    // Opaque interior vertices, then an outer ring of transparent vertices.
    for point in &outline {
        mesh.colored_vertex(*point, fill);
    }
    for (point, normal) in outline.iter().zip(&normals) {
        mesh.colored_vertex(*point + *normal * feathering, Color32::TRANSPARENT);
    }

    let edge = outline.len() as u32;
    // The outer half of the outline runs from start to end and the inner half
    // runs back with equally many points, so mirrored points form a strip.
    for outer in 0..edge / 2 - 1 {
        let inner = edge - 1 - outer;
        mesh.add_triangle(outer, outer + 1, inner);
        mesh.add_triangle(outer + 1, inner - 1, inner);
    }
    for index in 0..edge {
        let next = (index + 1) % edge;
        mesh.add_triangle(index, next, edge + index);
        mesh.add_triangle(next, edge + next, edge + index);
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// Outward unit normals for a simple polygon boundary.
fn outline_normals(points: &[Pos2]) -> Vec<egui::Vec2> {
    let count = points.len();
    let mut area = 0.0_f32;
    for index in 0..count {
        let a = points[index];
        let b = points[(index + 1) % count];
        area += a.x * b.y - b.x * a.y;
    }
    let orientation = if area >= 0.0 { 1.0 } else { -1.0 };
    (0..count)
        .map(|index| {
            let prev = points[(index + count - 1) % count];
            let next = points[(index + 1) % count];
            let tangent = (next - prev).normalized();
            egui::vec2(tangent.y, -tangent.x) * orientation
        })
        .collect()
}

fn rounded_sector_outline(
    center: Pos2,
    inner: f32,
    outer: f32,
    start: f32,
    end: f32,
    radius: f32,
) -> Vec<Pos2> {
    let steps = 10;
    // Sample the arcs finely enough that the curves stay smooth on a 1x
    // display, where a coarse ring would show flat facets.
    let arc_steps = (((end - start).abs() / 0.035).ceil() as usize).clamp(12, 96);
    // Leave a small gap between neighbours; the rounded corners provide most
    // of the visual separation.
    let r = radius.min((outer - inner) * 0.45);
    let er = |angle: f32| egui::vec2(angle.cos(), angle.sin());
    let et = |angle: f32| egui::vec2(-angle.sin(), angle.cos());
    let point = |angle: f32, dist: f32| center + er(angle) * dist;

    // Each fillet touches the radial edge and the arc, so its center is
    // `r` inside the outer arc or `r` outside the inner arc.
    let phi_o = (r / (outer - r)).asin();
    let phi_i = (r / (inner + r)).asin();

    let mut points = Vec::new();
    // Outer-start corner: radial edge going out, then along the outer arc.
    let c = point(start + phi_o, outer - r);
    push_corner(&mut points, c, -et(start), er(start + phi_o), r, steps);
    let a0 = start + phi_o;
    let a1 = end - phi_o;
    for step in 1..arc_steps {
        let angle = a0 + (a1 - a0) * step as f32 / arc_steps as f32;
        points.push(point(angle, outer));
    }
    // Outer-end corner.
    let c = point(end - phi_o, outer - r);
    push_corner(&mut points, c, er(end - phi_o), et(end), r, steps);
    // Inner-end corner: radial edge going in, then back along the inner arc.
    let c = point(end - phi_i, inner + r);
    push_corner(&mut points, c, et(end), -er(end - phi_i), r, steps);
    let b0 = end - phi_i;
    let b1 = start + phi_i;
    for step in 1..arc_steps {
        let angle = b0 + (b1 - b0) * step as f32 / arc_steps as f32;
        points.push(point(angle, inner));
    }
    // Inner-start corner.
    let c = point(start + phi_i, inner + r);
    push_corner(&mut points, c, -er(start + phi_i), -et(start), r, steps);
    points
}

/// Points of an arc around `fillet` from direction `from` to `to`, the short way.
fn push_corner(
    points: &mut Vec<Pos2>,
    fillet: Pos2,
    from: egui::Vec2,
    to: egui::Vec2,
    r: f32,
    steps: usize,
) {
    let a0 = from.y.atan2(from.x);
    let a1 = to.y.atan2(to.x);
    let mut delta = a1 - a0;
    while delta > std::f32::consts::PI {
        delta -= std::f32::consts::TAU;
    }
    while delta < -std::f32::consts::PI {
        delta += std::f32::consts::TAU;
    }
    for step in 0..=steps {
        let angle = a0 + delta * step as f32 / steps as f32;
        points.push(fillet + egui::vec2(angle.cos(), angle.sin()) * r);
    }
}

/// Where the first segment starts. Normally it is centered at the top of the
/// wheel; two segments are the left and the right half instead. Drawing and
/// hit testing both start here, so they cannot disagree.
fn first_start(count: usize) -> f32 {
    let span = std::f32::consts::TAU / count as f32;
    if count == 2 {
        std::f32::consts::FRAC_PI_2
    } else {
        -std::f32::consts::FRAC_PI_2 - span * 0.5
    }
}

/// Angular bounds of a ring segment, with `gap` radians left open on either
/// side.
pub fn segment_angles(index: usize, count: usize, gap: f32) -> (f32, f32) {
    let span = std::f32::consts::TAU / count as f32;
    let base = first_start(count) + index as f32 * span;
    (base + gap, base + span - gap)
}

pub fn segment_at(pointer: Pos2, center: Pos2, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let offset = pointer - center;
    let radius = offset.length();
    if radius < INNER_RADIUS || radius > OUTER_RADIUS {
        return None;
    }
    let angle = (offset.y.atan2(offset.x) - first_start(count)).rem_euclid(std::f32::consts::TAU);
    let span = std::f32::consts::TAU / count as f32;
    Some(((angle / span).floor() as usize) % count)
}

const MIN_SHORTENED: usize = 5;

/// Replaces the middle with "…", which keeps file extensions readable.
fn shorten(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars || max_chars < MIN_SHORTENED {
        return text.to_string();
    }
    let keep = (max_chars - 1) / 2;
    let head: String = chars[..keep].iter().collect();
    let tail: String = chars[chars.len() - keep..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortens_the_middle() {
        assert_eq!(shorten("photo.png", 9), "photo.png");
        assert_eq!(shorten("holiday-photo.png", 9), "holi….png");
        assert_eq!(shorten("őűőűőűőű", 5), "őű…őű");
    }

    #[test]
    fn segment_hit_testing_matches_the_painted_ring() {
        let center = egui::pos2(280.0, 280.0);
        let middle = (INNER_RADIUS + OUTER_RADIUS) * 0.5;
        let at = |angle: f32| center + egui::Vec2::angled(angle) * middle;
        for count in 1..=8 {
            for index in 0..count {
                let (start, end) = segment_angles(index, count, 0.0);
                assert_eq!(
                    segment_at(at((start + end) * 0.5), center, count),
                    Some(index)
                );
                // Just inside the borders, and just outside them.
                assert_eq!(segment_at(at(start + 0.01), center, count), Some(index));
                assert_eq!(segment_at(at(end - 0.01), center, count), Some(index));
                assert_eq!(
                    segment_at(at(start - 0.01), center, count),
                    Some((index + count - 1) % count)
                );
                assert_eq!(
                    segment_at(at(end + 0.01), center, count),
                    Some((index + 1) % count)
                );
            }
        }
    }

    #[test]
    fn two_segments_are_the_left_and_the_right_half() {
        let center = egui::pos2(280.0, 280.0);
        for y in [-120.0, -30.0, 30.0, 120.0] {
            assert_eq!(
                segment_at(center + egui::vec2(-200.0, y), center, 2),
                Some(0)
            );
            assert_eq!(
                segment_at(center + egui::vec2(200.0, y), center, 2),
                Some(1)
            );
        }
        // The others still start at the top.
        assert_eq!(
            segment_at(center + egui::vec2(0.0, -200.0), center, 3),
            Some(0)
        );
        assert_eq!(
            segment_at(center + egui::vec2(0.0, -200.0), center, 6),
            Some(0)
        );
    }

    #[test]
    fn the_texts_of_a_segment_fit_inside_it() {
        let ctx = egui::Context::default();
        let center = egui::pos2(280.0, 280.0);
        let gap = SEGMENT_GAP / (INNER_RADIUS + OUTER_RADIUS);
        let middle = (INNER_RADIUS + OUTER_RADIUS) * 0.5;
        // Text, caption, font size and the number of segments.
        let cases: [(&str, Option<&str>, f32, usize); 5] = [
            ("2×", Some("15360 × 8640"), 24.0, 2),
            ("4×", Some("too large"), 24.0, 2),
            ("1 min", None, 19.0, 6),
            ("10 s", None, 19.0, 6),
            ("UPSCALE", None, 19.0, 7),
        ];
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            for (text, caption, size, count) in cases {
                let (text_y, caption_y) = text_offsets(size, caption.is_some());
                let lines = [
                    (Some(text), text_y, size),
                    (caption, caption_y, CAPTION_SIZE),
                ];
                for index in 0..count {
                    let (start, end) = segment_angles(index, count, gap);
                    let spot = center + egui::Vec2::angled((start + end) * 0.5) * middle;
                    for (line, y, size) in lines {
                        let Some(line) = line else { continue };
                        let width = ctx.fonts(|fonts| {
                            let font = egui::FontId::proportional(size);
                            fonts.layout_no_wrap(line.into(), font, TEXT).size().x
                        });
                        let (half_width, half_height) = (width * 0.5, size * 0.5);
                        for (x, up) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                            let corner = spot + egui::vec2(x * half_width, y + up * half_height);
                            let distance = (corner - center).length();
                            assert!(
                                (INNER_RADIUS..=OUTER_RADIUS).contains(&distance),
                                "{line} at {count}"
                            );
                            let angle = ((corner - center).angle() - start)
                                .rem_euclid(std::f32::consts::TAU);
                            assert!(angle <= end - start, "{line} at {count}");
                        }
                    }
                }
            }
        });
    }

    #[test]
    fn sector_outline_mirrors_into_a_strip() {
        let center = egui::pos2(0.0, 0.0);
        for count in 1..=8 {
            let (start, end) = segment_angles(0, count, 0.03);
            let outline =
                rounded_sector_outline(center, INNER_RADIUS, OUTER_RADIUS, start, end, 14.0);
            assert_eq!(outline.len() % 2, 0);
            let (outer, inner) = outline.split_at(outline.len() / 2);
            for (outer, inner) in outer.iter().zip(inner.iter().rev()) {
                assert!(outer.distance(center) > inner.distance(center));
                // Mirrored points sit at nearly the same angle.
                let turn = outer
                    .to_vec2()
                    .normalized()
                    .dot(inner.to_vec2().normalized());
                assert!(turn > 0.99, "{turn}");
            }
        }
    }

    #[test]
    fn sector_outline_has_no_dents() {
        let center = egui::pos2(0.0, 0.0);
        let gap = SEGMENT_GAP / (INNER_RADIUS + OUTER_RADIUS);
        for count in 1..=8 {
            let (start, end) = segment_angles(0, count, gap);
            let outline = rounded_sector_outline(
                center,
                INNER_RADIUS,
                OUTER_RADIUS,
                start,
                end,
                SEGMENT_RADIUS,
            );
            for point in &outline {
                let distance = point.distance(center);
                assert!(distance >= INNER_RADIUS - 0.01, "{distance} at {count}");
                assert!(distance <= OUTER_RADIUS + 0.01, "{distance} at {count}");
            }
            // Signed turn at each point, without the zero-length edges.
            let len = outline.len();
            let mut turns = Vec::new();
            for index in 0..len {
                let before = outline[index] - outline[(index + len - 1) % len];
                let after = outline[(index + 1) % len] - outline[index];
                if before.length() < 1e-4 || after.length() < 1e-4 {
                    continue;
                }
                let turn = before.x * after.y - before.y * after.x;
                turns.push((index, turn.atan2(before.dot(after))));
            }
            for (index, turn) in &turns {
                assert!(turn.abs() <= 0.2, "turn {turn} at {index} of {count}");
            }
            // The outer half is convex, so it never turns the other way.
            let sign = turns[len / 4].1.signum();
            for (index, turn) in turns
                .iter()
                .filter(|(index, _)| (1..len / 2 - 1).contains(index))
            {
                assert!(turn * sign >= -1e-3, "turn {turn} at {index} of {count}");
            }
        }
    }
}
