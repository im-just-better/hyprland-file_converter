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
    let edge = y.abs() + size * 0.5;
    let room = 2.0
        * (CENTER_RADIUS * CENTER_RADIUS - edge * edge)
            .max(0.0)
            .sqrt()
        - 28.0;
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

/// Paints the ring of buttons.
pub fn paint_segments<'a>(
    painter: &Painter,
    center: Pos2,
    labels: impl ExactSizeIterator<Item = &'a str>,
    hovered: Option<usize>,
    font_size: f32,
) {
    let count = labels.len();
    let gap = SEGMENT_GAP / (INNER_RADIUS + OUTER_RADIUS);
    for (index, text) in labels.enumerate() {
        let (start, end) = segment_angles(index, count, gap);
        let (fill, color) = if hovered == Some(index) {
            (SEGMENT_HOVER, Color32::WHITE)
        } else {
            (SEGMENT, LABEL)
        };
        paint_rounded_sector(painter, center, start, end, fill);
        let middle =
            egui::Vec2::angled((start + end) * 0.5) * ((INNER_RADIUS + OUTER_RADIUS) * 0.5);
        label(painter, center + middle, 0.0, font_size, color, text);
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
    label(painter, center, y + 21.0, 10.5, FAINT, caption);
}

/// A choice in the middle of the wheel: a pill, and maybe a line under it.
pub struct Choice {
    pub rect: egui::Rect,
    pub text: String,
    pub caption: Option<String>,
    /// A pill that is dimmed cannot be picked.
    pub enabled: bool,
}

/// Paints a title and the choices that replace the ring's text while one of
/// them is to be picked, and a hint at the bottom.
pub fn paint_choices(
    painter: &Painter,
    center: Pos2,
    (title, title_y): (&str, f32),
    choices: &[Choice],
    hovered: Option<usize>,
    (hint, hint_y): (&str, f32),
) {
    label(painter, center, title_y, 13.0, MUTED, title);
    for (index, choice) in choices.iter().enumerate() {
        let (fill, color) = match (choice.enabled, hovered == Some(index)) {
            (false, _) => (Color32::from_rgb(222, 222, 226), FAINT),
            (true, true) => (SEGMENT_HOVER, Color32::WHITE),
            (true, false) => (SEGMENT, LABEL),
        };
        painter.rect_filled(choice.rect, Rounding::same(10.0), fill);
        label(
            painter,
            choice.rect.center(),
            0.0,
            12.5,
            color,
            &choice.text,
        );
        if let Some(caption) = &choice.caption {
            let at = choice.rect.center_bottom() + egui::vec2(0.0, 13.0);
            label(painter, at, 0.0, 10.5, FAINT, caption);
        }
    }
    label(painter, center, hint_y, 10.5, FAINT, hint);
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

    let mut points = Vec::new();
    // Outer-start corner: radial edge going out, then along the outer arc.
    push_corner(
        &mut points,
        point(start, outer),
        er(start),
        et(start),
        r,
        steps,
    );
    let a0 = start + r / outer;
    let a1 = end - r / outer;
    for step in 1..arc_steps {
        let angle = a0 + (a1 - a0) * step as f32 / arc_steps as f32;
        points.push(point(angle, outer));
    }
    // Outer-end corner.
    push_corner(&mut points, point(end, outer), et(end), -er(end), r, steps);
    // Inner-end corner: radial edge going in, then back along the inner arc.
    push_corner(&mut points, point(end, inner), -er(end), -et(end), r, steps);
    let b0 = end - r / inner;
    let b1 = start + r / inner;
    for step in 1..arc_steps {
        let angle = b0 + (b1 - b0) * step as f32 / arc_steps as f32;
        points.push(point(angle, inner));
    }
    // Inner-start corner.
    push_corner(
        &mut points,
        point(start, inner),
        -et(start),
        er(start),
        r,
        steps,
    );
    points
}

fn push_corner(
    points: &mut Vec<Pos2>,
    corner: Pos2,
    t_in: egui::Vec2,
    t_out: egui::Vec2,
    r: f32,
    steps: usize,
) {
    // For a right-angle corner the arc center sits r in both tangent
    // directions from the sharp corner.
    let arc_center = corner + (t_out - t_in) * r;
    let start = -t_out;
    let end = t_in;
    let a0 = start.y.atan2(start.x);
    let a1 = end.y.atan2(end.x);
    let mut delta = a1 - a0;
    while delta > std::f32::consts::PI {
        delta -= std::f32::consts::TAU;
    }
    while delta < -std::f32::consts::PI {
        delta += std::f32::consts::TAU;
    }
    for step in 0..=steps {
        let angle = a0 + delta * step as f32 / steps as f32;
        points.push(arc_center + egui::vec2(angle.cos(), angle.sin()) * r);
    }
}

/// Angular bounds of a ring segment, with the first segment centered at the
/// top of the wheel and `gap` radians left open on either side.
pub fn segment_angles(index: usize, count: usize, gap: f32) -> (f32, f32) {
    let span = std::f32::consts::TAU / count as f32;
    let base = -std::f32::consts::FRAC_PI_2 - span * 0.5 + index as f32 * span;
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
    let mut angle = offset.y.atan2(offset.x) + std::f32::consts::FRAC_PI_2;
    if angle < 0.0 {
        angle += std::f32::consts::TAU;
    }
    let span = std::f32::consts::TAU / count as f32;
    Some((((angle + span * 0.5) / span).floor() as usize) % count)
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
        for count in [3, 5, 6] {
            for index in 0..count {
                let (start, end) = segment_angles(index, count, 0.0);
                let mid = (start + end) * 0.5;
                let point = center
                    + egui::vec2(mid.cos(), mid.sin()) * ((INNER_RADIUS + OUTER_RADIUS) * 0.5);
                assert_eq!(segment_at(point, center, count), Some(index));
            }
        }
    }

    #[test]
    fn sector_outline_mirrors_into_a_strip() {
        let center = egui::pos2(0.0, 0.0);
        for count in 1..=6 {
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
}
