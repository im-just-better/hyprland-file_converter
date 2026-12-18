//! Draws egui's triangles on the CPU.
//!
//! The wheel is small and rarely changes, so this takes a few milliseconds,
//! while loading an OpenGL driver takes longer than everything else together.

use egui::epaint::{ClippedPrimitive, ClippedShape, ImageData, Mesh, Primitive, Vertex};
use egui::{Color32, Context, FullOutput, Pos2, Rect, TexturesDelta};

/// Pixels `x0..x1` × `y0..y1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

impl Region {
    pub fn width(&self) -> usize {
        self.x1.saturating_sub(self.x0)
    }

    pub fn height(&self) -> usize {
        self.y1.saturating_sub(self.y0)
    }

    fn is_empty(&self) -> bool {
        self.width() == 0 || self.height() == 0
    }

    /// The pixels touched by a rectangle given in points.
    fn around(rect: Rect, scale: f32, margin: f32) -> Self {
        // `as` clamps negative and infinite values.
        Self {
            x0: (rect.min.x * scale - margin).floor() as usize,
            y0: (rect.min.y * scale - margin).floor() as usize,
            x1: (rect.max.x * scale + margin).ceil() as usize,
            y1: (rect.max.y * scale + margin).ceil() as usize,
        }
    }

    fn intersect(self, other: Self) -> Self {
        Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }
}

/// The window contents, kept between frames so that only changes are redrawn.
#[derive(Default)]
pub struct Canvas {
    width: usize,
    height: usize,
    scale: f32,
    /// Premultiplied `0xAARRGGBB`.
    pixels: Vec<u32>,
    font: Font,
    shown: Vec<ClippedShape>,
}

impl Canvas {
    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn everything(&self) -> Region {
        Region {
            x0: 0,
            y0: 0,
            x1: self.width,
            y1: self.height,
        }
    }

    /// The pixels of a region as blue, green, red, alpha.
    pub fn bytes(&self, region: Region) -> Vec<u8> {
        let mut bytes = vec![0; region.width() * region.height() * 4];
        let rows = self.pixels.chunks_exact(self.width);
        let rows = rows.skip(region.y0).take(region.height());
        for (row, out) in rows.zip(bytes.chunks_exact_mut(region.width() * 4)) {
            for (pixel, out) in row[region.x0..].iter().zip(out.as_chunks_mut::<4>().0) {
                *out = pixel.to_le_bytes();
            }
        }
        bytes
    }

    /// Draws the output of a frame and returns the part that is different from
    /// what the window shows.
    pub fn draw(
        &mut self,
        (width, height): (usize, usize),
        output: FullOutput,
        ctx: &Context,
    ) -> Option<Region> {
        let (shapes, scale) = (output.shapes, output.pixels_per_point);
        let mut everything = self.font.update(&output.textures_delta);
        if (self.width, self.height, self.scale) != (width, height, scale) {
            (self.width, self.height, self.scale) = (width, height, scale);
            self.pixels = vec![0; width * height];
            everything = true;
        }
        let all = self.everything();
        let changed = if everything {
            all
        } else {
            // One extra pixel for the soft edges.
            Region::around(difference(&self.shown, &shapes)?, scale, 2.0).intersect(all)
        };
        self.shown.clone_from(&shapes);
        if changed.is_empty() {
            return None;
        }

        let primitives = ctx.tessellate(shapes, scale);
        // Cores draw a band each. Starting a thread costs about as much as
        // drawing a few thousand pixels.
        let bands = (changed.width() * changed.height() / 20_000).clamp(1, BANDS);
        let height = changed.height().div_ceil(bands);
        let first = changed.y0 * width..changed.y1 * width;
        let font = &self.font;
        let mut bands = self.pixels[first]
            .chunks_mut(height * width)
            .enumerate()
            .map(|(index, pixels)| {
                let y0 = changed.y0 + index * height;
                let region = Region {
                    y0,
                    y1: y0 + pixels.len() / width,
                    ..changed
                };
                Band {
                    pixels,
                    width,
                    region,
                    scale,
                    font,
                }
            });
        let mut own = bands.next()?;
        std::thread::scope(|scope| {
            for mut band in bands {
                let primitives = &primitives;
                scope.spawn(move || band.draw(primitives));
            }
            own.draw(&primitives);
        });
        Some(changed)
    }
}

/// Most threads to draw with.
const BANDS: usize = 4;

/// Some rows of the canvas.
struct Band<'a> {
    pixels: &'a mut [u32],
    width: usize,
    /// What to draw. The first pixel belongs to the top row of it.
    region: Region,
    scale: f32,
    font: &'a Font,
}

impl Band<'_> {
    fn draw(&mut self, primitives: &[ClippedPrimitive]) {
        for row in self.pixels.chunks_exact_mut(self.width) {
            row[self.region.x0..self.region.x1].fill(0);
        }
        for ClippedPrimitive {
            clip_rect,
            primitive,
        } in primitives
        {
            let clip = Region::around(*clip_rect, self.scale, 0.0).intersect(self.region);
            if let Primitive::Mesh(mesh) = primitive
                && !clip.is_empty()
            {
                self.mesh(mesh, clip);
            }
        }
    }

    fn mesh(&mut self, mesh: &Mesh, clip: Region) {
        for &[a, b, c] in mesh.indices.as_chunks::<3>().0 {
            let mut corners = [a, b, c].map(|index| mesh.vertices[index as usize]);
            for corner in &mut corners {
                corner.pos = (corner.pos.to_vec2() * self.scale).to_pos2();
            }
            self.triangle(corners, clip);
        }
    }

    /// Fills the pixels whose centers are inside. Neighbouring triangles share
    /// edges that are computed identically, so no pixel is missed or drawn twice.
    fn triangle(&mut self, mut corners: [Vertex; 3], clip: Region) {
        corners.sort_unstable_by(|a, b| {
            a.pos
                .y
                .total_cmp(&b.pos.y)
                .then(a.pos.x.total_cmp(&b.pos.x))
        });
        let [top, middle, bottom] = corners;
        let first = pixel(top.pos.y).max(clip.y0);
        let last = pixel(bottom.pos.y).min(clip.y1);
        if first >= last {
            return;
        }
        let Some(fill) = self.font.fill(&corners) else {
            return;
        };

        let long = Edge::new(top.pos, bottom.pos);
        let (upper, lower) = (
            Edge::new(top.pos, middle.pos),
            Edge::new(middle.pos, bottom.pos),
        );
        let turn = pixel(middle.pos.y);
        for y in first..last {
            let center = y as f32 + 0.5;
            let a = long.at(center);
            let b = if y < turn { &upper } else { &lower }.at(center);
            let x0 = pixel(a.min(b)).max(clip.x0);
            let x1 = pixel(a.max(b)).min(clip.x1);
            if x0 >= x1 {
                continue;
            }
            let start = (y - self.region.y0) * self.width;
            let row = &mut self.pixels[start + x0..start + x1];
            match &fill {
                Fill::Solid(color) if color >> 24 == 255 => row.fill(*color),
                Fill::Solid(color) => {
                    for pixel in row {
                        *pixel = blend(*pixel, *color);
                    }
                }
                Fill::Varying {
                    origin,
                    start,
                    right,
                    down,
                    textured,
                } => {
                    let offset = [x0 as f32 + 0.5 - origin.x, center - origin.y];
                    let mut value: [f32; 6] = std::array::from_fn(|i| {
                        start[i] + right[i] * offset[0] + down[i] * offset[1]
                    });
                    for pixel in row {
                        let [r, g, b, a, u, v] = value;
                        let light = if *textured {
                            self.font.sample(u, v)
                        } else {
                            1.0
                        };
                        let byte = |channel: f32| (channel * light + 0.5) as u8;
                        let color = u32::from_be_bytes([byte(a), byte(r), byte(g), byte(b)]);
                        if color != 0 {
                            *pixel = blend(*pixel, color);
                        }
                        for (value, step) in value.iter_mut().zip(right) {
                            *value += step;
                        }
                    }
                }
            }
        }
    }
}

/// Index of the first pixel whose center is at or after a coordinate.
fn pixel(coordinate: f32) -> usize {
    (coordinate - 0.5).ceil() as usize
}

struct Edge {
    from: Pos2,
    slope: f32,
}

impl Edge {
    fn new(from: Pos2, to: Pos2) -> Self {
        let height = to.y - from.y;
        let slope = if height > 0.0 {
            (to.x - from.x) / height
        } else {
            0.0
        };
        Self { from, slope }
    }

    fn at(&self, y: f32) -> f32 {
        self.from.x + (y - self.from.y) * self.slope
    }
}

/// Draws a premultiplied color over another one.
fn blend(below: u32, above: u32) -> u32 {
    // Two channels at a time; `x * 257 + 2^15 >> 16` rounds `x / 255`.
    let keep = 255 - (above >> 24);
    let scale = |pair: u32| {
        let scaled = pair * keep + 0x0080_0080;
        ((scaled + ((scaled >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF
    };
    let (even, odd) = (below & 0x00FF_00FF, (below >> 8) & 0x00FF_00FF);
    above.wrapping_add(scale(even) | scale(odd) << 8)
}

enum Fill {
    Solid(u32),
    /// Red, green, blue, alpha and the texture position, which change linearly.
    Varying {
        origin: Pos2,
        start: [f32; 6],
        right: [f32; 6],
        down: [f32; 6],
        textured: bool,
    },
}

/// egui's only texture: white glyphs, and one white pixel for plain shapes.
#[derive(Default)]
struct Font {
    width: usize,
    height: usize,
    /// Opacity from 0 to 1.
    coverage: Vec<f32>,
}

impl Font {
    /// Returns true when glyphs may have moved, so that everything is stale.
    fn update(&mut self, delta: &TexturesDelta) -> bool {
        let mut replaced = false;
        for (_, change) in &delta.set {
            let ImageData::Font(image) = &change.image else {
                continue;
            };
            // The contrast curve of `FontImage::srgba_pixels`, but skipping the
            // empty space that makes up most of the image.
            let pixels = image.pixels.iter().map(|coverage| match *coverage {
                0.0 => 0.0,
                coverage => (coverage.powf(0.55) * 255.0).round() / 255.0,
            });
            let [width, height] = image.size;
            if let Some([left, top]) = change.pos {
                let pixels: Vec<f32> = pixels.collect();
                for (y, row) in pixels.chunks_exact(width).enumerate() {
                    let start = (top + y) * self.width + left;
                    self.coverage[start..start + width].copy_from_slice(row);
                }
            } else {
                (self.width, self.height) = (width, height);
                self.coverage = pixels.collect();
                replaced = true;
            }
        }
        replaced
    }

    /// Glyphs are drawn at the size they were rendered at, so the nearest pixel
    /// is the exact one.
    fn sample(&self, u: f32, v: f32) -> f32 {
        let x = (u as usize).min(self.width - 1);
        let y = (v as usize).min(self.height - 1);
        self.coverage[y * self.width + x]
    }

    /// `None` for triangles without an area.
    fn fill(&self, corners: &[Vertex; 3]) -> Option<Fill> {
        let [a, b, c] = corners;
        let textured = a.uv != b.uv || a.uv != c.uv;
        let uv = |vertex: &Vertex| {
            [
                vertex.uv.x * self.width as f32,
                vertex.uv.y * self.height as f32,
            ]
        };
        let light = if textured {
            1.0
        } else {
            self.sample(uv(a)[0], uv(a)[1])
        };
        if !textured && light == 1.0 && a.color == b.color && a.color == c.color {
            return Some(Fill::Solid(argb(a.color)));
        }

        let (ab, ac) = (b.pos - a.pos, c.pos - a.pos);
        let area = ab.x * ac.y - ab.y * ac.x;
        if area == 0.0 {
            return None;
        }
        let values = |vertex: &Vertex| {
            let [r, g, b, a] = vertex
                .color
                .to_array()
                .map(|value| f32::from(value) * light);
            let [u, v] = uv(vertex);
            [r, g, b, a, u, v]
        };
        let (start, to_b, to_c) = (values(a), values(b), values(c));
        let slope = |i: usize| (to_b[i] - start[i], to_c[i] - start[i]);
        Some(Fill::Varying {
            origin: a.pos,
            start,
            right: std::array::from_fn(|i| {
                let (b, c) = slope(i);
                (b * ac.y - c * ab.y) / area
            }),
            down: std::array::from_fn(|i| {
                let (b, c) = slope(i);
                (c * ab.x - b * ac.x) / area
            }),
            textured,
        })
    }
}

fn argb(color: Color32) -> u32 {
    let [r, g, b, a] = color.to_array();
    u32::from_be_bytes([a, r, g, b])
}

/// Bounds of everything that differs between two frames, in points.
fn difference(old: &[ClippedShape], new: &[ClippedShape]) -> Option<Rect> {
    let same = old.len().min(new.len());
    let bounds = |shape: &ClippedShape| {
        shape
            .shape
            .visual_bounding_rect()
            .intersect(shape.clip_rect)
    };
    let changed = old[..same]
        .iter()
        .zip(&new[..same])
        .filter(|(old, new)| old != new)
        .map(|(old, new)| bounds(old).union(bounds(new)));
    let extra = old[same..].iter().chain(&new[same..]).map(bounds);
    changed
        .chain(extra)
        .filter(|rect| rect.is_positive())
        .reduce(Rect::union)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Shape, pos2, vec2};

    const SIZE: usize = 64;

    fn draw(canvas: &mut Canvas, ctx: &egui::Context, shapes: Vec<Shape>) -> Option<Region> {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(64.0, 64.0))),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            ctx.layer_painter(egui::LayerId::background())
                .extend(shapes.clone());
        });
        canvas.draw((SIZE, SIZE), output, ctx)
    }

    fn square(x: f32, color: Color32) -> Shape {
        Shape::rect_filled(
            Rect::from_min_size(pos2(x, 10.0), vec2(10.0, 10.0)),
            0.0,
            color,
        )
    }

    #[test]
    fn draws_plain_colors_exactly() {
        let mut canvas = Canvas::default();
        draw(
            &mut canvas,
            &egui::Context::default(),
            vec![square(10.0, Color32::from_rgb(1, 2, 3))],
        );
        assert_eq!(canvas.pixels[15 * SIZE + 15], 0xFF01_0203);
        assert_eq!(canvas.pixels[15 * SIZE + 40], 0);
    }

    #[test]
    fn redraws_only_what_changed() {
        let ctx = egui::Context::default();
        let mut canvas = Canvas::default();
        let left = square(10.0, Color32::RED);
        draw(
            &mut canvas,
            &ctx,
            vec![left.clone(), square(40.0, Color32::RED)],
        );
        assert_eq!(
            draw(
                &mut canvas,
                &ctx,
                vec![left.clone(), square(40.0, Color32::RED)]
            ),
            None
        );
        let changed = draw(
            &mut canvas,
            &ctx,
            vec![left.clone(), square(40.0, Color32::BLUE)],
        );
        assert!(changed.unwrap().x0 > 30);

        let mut fresh = Canvas::default();
        let ctx = egui::Context::default();
        draw(&mut fresh, &ctx, vec![left, square(40.0, Color32::BLUE)]);
        assert!(canvas.pixels == fresh.pixels);
    }

    #[test]
    fn neighbouring_triangles_leave_no_seams() {
        // A see-through fan shows both gaps and overlaps.
        let color = Color32::from_rgba_premultiplied(60, 60, 60, 120);
        let mut mesh = Mesh::default();
        let center = pos2(32.3, 31.7);
        mesh.colored_vertex(center, color);
        for step in 0..=24 {
            let angle = step as f32 / 24.0 * std::f32::consts::TAU;
            mesh.colored_vertex(center + egui::Vec2::angled(angle) * 25.0, color);
        }
        for step in 1..=24 {
            mesh.add_triangle(0, step, step + 1);
        }
        let mut canvas = Canvas::default();
        draw(
            &mut canvas,
            &egui::Context::default(),
            vec![Shape::mesh(mesh)],
        );
        for (index, pixel) in canvas.pixels.iter().enumerate() {
            let at = pos2((index % SIZE) as f32 + 0.5, (index / SIZE) as f32 + 0.5);
            if at.distance(center) < 24.0 {
                assert_eq!(*pixel, argb(color), "{at:?}");
            }
        }
    }

    #[test]
    fn glyphs_have_the_contrast_of_the_gpu_painters() {
        let mut image = egui::FontImage::new([256, 1]);
        for (index, coverage) in image.pixels.iter_mut().enumerate() {
            *coverage = index as f32 / 255.0;
        }
        let expected: Vec<f32> = image
            .srgba_pixels(None)
            .map(|color| f32::from(color.a()) / 255.0)
            .collect();
        let mut font = Font::default();
        font.update(&TexturesDelta {
            set: vec![(
                egui::TextureId::default(),
                egui::epaint::ImageDelta::full(image, egui::TextureOptions::LINEAR),
            )],
            free: Vec::new(),
        });
        assert_eq!(font.coverage, expected);
    }

    #[test]
    fn blending_rounds_like_the_gpu() {
        for below in (0..=255_u32).step_by(5) {
            for alpha in 0..=255_u32 {
                let exact = (below * (255 - alpha)) as f32 / 255.0;
                let result = blend(below * 0x0101_0101, alpha << 24) & 0xFF;
                assert_eq!(result, exact.round() as u32);
            }
        }
    }
}
