//! 3D mesh loading, conversion and a tiny wireframe preview renderer.
//!
//! Supported formats:
//!   * read:  OBJ, STL, PLY, glTF, GLB
//!   * write: OBJ, STL, PLY, GLB
//!
//! Geometry only: materials and textures are intentionally not carried over.

use anyhow::{Context, Result, bail};
use image::{Rgba, RgbaImage};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use ply_rs::parser::Parser;
use ply_rs::ply::{DefaultElement, Property};

#[derive(Clone, Debug, Default)]
pub struct Mesh {
    pub positions: Vec<[f32; 3]>,
    /// May be empty; call [`Mesh::ensure_normals`] before exporting.
    pub normals: Vec<[f32; 3]>,
    pub indices: Vec<[u32; 3]>,
}

impl Mesh {
    pub fn vertex_count(&self) -> usize {
        self.positions.len()
    }

    pub fn triangle_count(&self) -> usize {
        self.indices.len()
    }

    /// Fill missing (or mismatched) normals with smooth, area-weighted normals.
    pub fn ensure_normals(&mut self) {
        let usable = self.normals.len() == self.positions.len()
            && self.normals.iter().all(|n| n.iter().all(|c| c.is_finite()));
        if usable {
            return;
        }

        let mut normals = vec![[0.0_f32; 3]; self.positions.len()];
        for &[a, b, c] in &self.indices {
            let (Some(pa), Some(pb), Some(pc)) = (
                self.positions.get(a as usize),
                self.positions.get(b as usize),
                self.positions.get(c as usize),
            ) else {
                continue;
            };
            let n = cross(sub(*pb, *pa), sub(*pc, *pa));
            for index in [a, b, c] {
                if let Some(target) = normals.get_mut(index as usize) {
                    *target = add(*target, n);
                }
            }
        }

        for normal in &mut normals {
            *normal = normalize(*normal);
        }
        self.normals = normals;
    }

    fn validate(&self) -> Result<()> {
        if self.positions.is_empty() {
            bail!("The model contains no vertices.");
        }
        if self.indices.is_empty() {
            bail!("The model contains no triangles.");
        }
        let count = self.positions.len() as u32;
        for &[a, b, c] in &self.indices {
            if a >= count || b >= count || c >= count {
                bail!("The model contains an out-of-range triangle index.");
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

pub fn load(path: &Path) -> Result<Mesh> {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let mesh = match extension.as_str() {
        "obj" => load_obj(path),
        "stl" => load_stl(path),
        "ply" => load_ply(path),
        "glb" | "gltf" => load_gltf(path),
        other => bail!("Unsupported 3D input format: {other}"),
    }?;

    mesh.validate()?;
    Ok(mesh)
}

fn load_obj(path: &Path) -> Result<Mesh> {
    let (models, _materials) = tobj::load_obj(path, &tobj::GPU_LOAD_OPTIONS)
        .with_context(|| format!("Could not read OBJ {}", path.display()))?;

    if models.is_empty() {
        bail!("OBJ contains no meshes.");
    }

    let mut mesh = Mesh::default();
    for model in models {
        let source = model.mesh;
        let base = mesh.positions.len() as u32;

        mesh.positions.extend(
            source
                .positions
                .as_chunks::<3>()
                .0
                .iter()
                .map(|c| [c[0], c[1], c[2]]),
        );
        if source.normals.len() == source.positions.len() {
            mesh.normals.extend(
                source
                    .normals
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|c| [c[0], c[1], c[2]]),
            );
        }
        mesh.indices.extend(
            source
                .indices
                .as_chunks::<3>()
                .0
                .iter()
                .map(|c| [base + c[0], base + c[1], base + c[2]]),
        );
    }

    mesh.ensure_normals();
    Ok(mesh)
}

fn load_stl(path: &Path) -> Result<Mesh> {
    let mut file =
        File::open(path).with_context(|| format!("Could not open STL {}", path.display()))?;
    let stl = stl_io::read_stl(&mut file)
        .with_context(|| format!("Could not read STL {}", path.display()))?;

    let mut mesh = Mesh {
        positions: stl.vertices.iter().map(|v| v.0).collect(),
        indices: stl
            .faces
            .iter()
            .map(|f| {
                [
                    f.vertices[0] as u32,
                    f.vertices[1] as u32,
                    f.vertices[2] as u32,
                ]
            })
            .collect(),
        normals: Vec::new(),
    };
    mesh.ensure_normals();
    Ok(mesh)
}

fn load_ply(path: &Path) -> Result<Mesh> {
    let mut file =
        File::open(path).with_context(|| format!("Could not open PLY {}", path.display()))?;
    let parser = Parser::<DefaultElement>::new();
    let ply = parser
        .read_ply(&mut file)
        .with_context(|| format!("Could not read PLY {}", path.display()))?;

    let vertices = ply
        .payload
        .get("vertex")
        .or_else(|| ply.payload.get("vertices"))
        .context("PLY file has no vertex element")?;

    let mut mesh = Mesh::default();
    for vertex in vertices {
        let x = property_f32(vertex, "x").context("PLY vertex is missing x")?;
        let y = property_f32(vertex, "y").context("PLY vertex is missing y")?;
        let z = property_f32(vertex, "z").context("PLY vertex is missing z")?;
        mesh.positions.push([x, y, z]);
    }

    if let Some(faces) = ply.payload.get("face").or_else(|| ply.payload.get("faces")) {
        for face in faces {
            let indices = property_indices(face, "vertex_indices")
                .or_else(|| property_indices(face, "vertex_index"))
                .context("PLY face is missing vertex indices")?;
            // Fan-triangulate polygons.
            for window in indices.windows(3) {
                mesh.indices.push([window[0], window[1], window[2]]);
            }
        }
    }

    mesh.ensure_normals();
    Ok(mesh)
}

fn property_f32(element: &DefaultElement, key: &str) -> Option<f32> {
    match element.get(key)? {
        Property::Char(v) => Some(*v as f32),
        Property::UChar(v) => Some(*v as f32),
        Property::Short(v) => Some(*v as f32),
        Property::UShort(v) => Some(*v as f32),
        Property::Int(v) => Some(*v as f32),
        Property::UInt(v) => Some(*v as f32),
        Property::Float(v) => Some(*v),
        Property::Double(v) => Some(*v as f32),
        _ => None,
    }
}

fn property_indices(element: &DefaultElement, key: &str) -> Option<Vec<u32>> {
    let values = match element.get(key)? {
        Property::ListChar(v) => v.iter().filter_map(|x| u32::try_from(*x).ok()).collect(),
        Property::ListUChar(v) => v.iter().map(|x| *x as u32).collect(),
        Property::ListShort(v) => v.iter().filter_map(|x| u32::try_from(*x).ok()).collect(),
        Property::ListUShort(v) => v.iter().map(|x| *x as u32).collect(),
        Property::ListInt(v) => v.iter().filter_map(|x| u32::try_from(*x).ok()).collect(),
        Property::ListUInt(v) => v.clone(),
        _ => return None,
    };
    Some(values)
}

type Mat4 = [[f32; 4]; 4];

fn identity_matrix() -> Mat4 {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn matrix_mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [[0.0_f32; 4]; 4];
    for (column, out_column) in out.iter_mut().enumerate() {
        for (row, value) in out_column.iter_mut().enumerate() {
            *value = (0..4).map(|k| a[k][row] * b[column][k]).sum();
        }
    }
    out
}

fn transform_point(matrix: &Mat4, point: [f32; 3]) -> [f32; 3] {
    [
        matrix[0][0] * point[0] + matrix[1][0] * point[1] + matrix[2][0] * point[2] + matrix[3][0],
        matrix[0][1] * point[0] + matrix[1][1] * point[1] + matrix[2][1] * point[2] + matrix[3][1],
        matrix[0][2] * point[0] + matrix[1][2] * point[1] + matrix[2][2] * point[2] + matrix[3][2],
    ]
}

fn transform_normal(matrix: &Mat4, normal: [f32; 3]) -> [f32; 3] {
    normalize([
        matrix[0][0] * normal[0] + matrix[1][0] * normal[1] + matrix[2][0] * normal[2],
        matrix[0][1] * normal[0] + matrix[1][1] * normal[1] + matrix[2][1] * normal[2],
        matrix[0][2] * normal[0] + matrix[1][2] * normal[1] + matrix[2][2] * normal[2],
    ])
}

fn load_gltf(path: &Path) -> Result<Mesh> {
    let (document, buffers, _images) =
        gltf::import(path).with_context(|| format!("Could not read glTF {}", path.display()))?;

    let mut mesh = Mesh::default();
    let mut visited = HashSet::new();
    let identity = identity_matrix();

    if document.scenes().len() == 0 {
        for node in document.nodes() {
            collect_node(&node, &identity, &buffers, &mut mesh, &mut visited);
        }
    } else {
        for scene in document.scenes() {
            for node in scene.nodes() {
                collect_node(&node, &identity, &buffers, &mut mesh, &mut visited);
            }
        }
    }

    mesh.ensure_normals();
    Ok(mesh)
}

fn collect_node(
    node: &gltf::Node<'_>,
    parent: &Mat4,
    buffers: &[gltf::buffer::Data],
    mesh: &mut Mesh,
    visited: &mut HashSet<usize>,
) {
    if !visited.insert(node.index()) {
        return;
    }

    let world = matrix_mul(parent, &node.transform().matrix());

    if let Some(gltf_mesh) = node.mesh() {
        for primitive in gltf_mesh.primitives() {
            if primitive.mode() != gltf::mesh::Mode::Triangles {
                continue;
            }
            let reader = primitive.reader(|buffer| Some(&buffers[buffer.index()]));
            let Some(positions) = reader.read_positions() else {
                continue;
            };
            let positions: Vec<[f32; 3]> = positions.collect();
            if positions.is_empty() {
                continue;
            }

            let normals: Option<Vec<[f32; 3]>> = reader.read_normals().map(|n| n.collect());
            let indices: Vec<u32> = match reader.read_indices() {
                Some(indices) => indices.into_u32().collect(),
                None => (0..positions.len() as u32).collect(),
            };
            if indices.len() < 3 {
                continue;
            }

            let base = mesh.positions.len() as u32;
            mesh.positions
                .extend(positions.into_iter().map(|p| transform_point(&world, p)));
            if let Some(normals) = normals
                && normals.len() == mesh.positions.len() - base as usize
            {
                mesh.normals
                    .extend(normals.into_iter().map(|n| transform_normal(&world, n)));
            }
            for triangle in indices.as_chunks::<3>().0 {
                mesh.indices
                    .push([base + triangle[0], base + triangle[1], base + triangle[2]]);
            }
        }
    }

    for child in node.children() {
        collect_node(&child, &world, buffers, mesh, visited);
    }
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

pub fn write(mesh: &mut Mesh, output: &Path, target: &str) -> Result<()> {
    mesh.ensure_normals();
    mesh.validate()?;

    match target {
        "obj" => write_obj(mesh, output),
        "stl" => write_stl(mesh, output),
        "ply" => write_ply(mesh, output),
        "glb" => write_glb(mesh, output),
        other => bail!("Unsupported 3D output format: {other}"),
    }
}

fn write_obj(mesh: &Mesh, output: &Path) -> Result<()> {
    let file =
        File::create(output).with_context(|| format!("Could not create {}", output.display()))?;
    let mut writer = BufWriter::new(file);

    writeln!(writer, "# Converted by Hyprland Converter")?;
    for p in &mesh.positions {
        writeln!(writer, "v {} {} {}", p[0], p[1], p[2])?;
    }
    for n in &mesh.normals {
        writeln!(writer, "vn {} {} {}", n[0], n[1], n[2])?;
    }
    for &[a, b, c] in &mesh.indices {
        writeln!(writer, "f {0}//{0} {1}//{1} {2}//{2}", a + 1, b + 1, c + 1)?;
    }
    writer.flush()?;
    Ok(())
}

fn write_stl(mesh: &Mesh, output: &Path) -> Result<()> {
    let triangles: Vec<stl_io::Triangle> = mesh
        .indices
        .iter()
        .map(|&[a, b, c]| {
            let pa = mesh.positions[a as usize];
            let pb = mesh.positions[b as usize];
            let pc = mesh.positions[c as usize];
            let normal = normalize(cross(sub(pb, pa), sub(pc, pa)));
            stl_io::Triangle {
                normal: stl_io::Normal::new(normal),
                vertices: [
                    stl_io::Vertex::new(pa),
                    stl_io::Vertex::new(pb),
                    stl_io::Vertex::new(pc),
                ],
            }
        })
        .collect();

    let file =
        File::create(output).with_context(|| format!("Could not create {}", output.display()))?;
    let mut writer = BufWriter::new(file);
    stl_io::write_stl(&mut writer, triangles.iter())
        .with_context(|| format!("Could not write {}", output.display()))?;
    writer.flush()?;
    Ok(())
}

fn write_ply(mesh: &Mesh, output: &Path) -> Result<()> {
    let file =
        File::create(output).with_context(|| format!("Could not create {}", output.display()))?;
    let mut writer = BufWriter::new(file);

    writeln!(writer, "ply")?;
    writeln!(writer, "format ascii 1.0")?;
    writeln!(writer, "comment Converted by Hyprland Converter")?;
    writeln!(writer, "element vertex {}", mesh.positions.len())?;
    writeln!(writer, "property float x")?;
    writeln!(writer, "property float y")?;
    writeln!(writer, "property float z")?;
    writeln!(writer, "property float nx")?;
    writeln!(writer, "property float ny")?;
    writeln!(writer, "property float nz")?;
    writeln!(writer, "element face {}", mesh.indices.len())?;
    writeln!(writer, "property list uchar int vertex_indices")?;
    writeln!(writer, "end_header")?;

    for (position, normal) in mesh.positions.iter().zip(mesh.normals.iter()) {
        writeln!(
            writer,
            "{} {} {} {} {} {}",
            position[0], position[1], position[2], normal[0], normal[1], normal[2]
        )?;
    }
    for &[a, b, c] in &mesh.indices {
        writeln!(writer, "3 {a} {b} {c}")?;
    }
    writer.flush()?;
    Ok(())
}

fn write_glb(mesh: &Mesh, output: &Path) -> Result<()> {
    let vertex_count = mesh.positions.len();
    let index_count = mesh.indices.len() * 3;

    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    let mut binary = Vec::new();

    for p in &mesh.positions {
        for axis in 0..3 {
            min[axis] = min[axis].min(p[axis]);
            max[axis] = max[axis].max(p[axis]);
        }
        for value in p {
            binary.extend_from_slice(&value.to_le_bytes());
        }
    }
    let normal_offset = binary.len();
    for n in &mesh.normals {
        for value in n {
            binary.extend_from_slice(&value.to_le_bytes());
        }
    }
    let index_offset = binary.len();
    for triangle in &mesh.indices {
        for index in triangle {
            binary.extend_from_slice(&index.to_le_bytes());
        }
    }
    let binary_length = binary.len();

    let json = serde_json::json!({
        "asset": {
            "version": "2.0",
            "generator": "Hyprland Converter"
        },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "meshes": [{
            "primitives": [{
                "attributes": { "POSITION": 0, "NORMAL": 1 },
                "indices": 2,
                "mode": 4
            }]
        }],
        "accessors": [
            {
                "bufferView": 0,
                "componentType": 5126,
                "count": vertex_count,
                "type": "VEC3",
                "min": min,
                "max": max
            },
            {
                "bufferView": 1,
                "componentType": 5126,
                "count": vertex_count,
                "type": "VEC3"
            },
            {
                "bufferView": 2,
                "componentType": 5125,
                "count": index_count,
                "type": "SCALAR"
            }
        ],
        "bufferViews": [
            {
                "buffer": 0,
                "byteOffset": 0,
                "byteLength": normal_offset,
                "target": 34962
            },
            {
                "buffer": 0,
                "byteOffset": normal_offset,
                "byteLength": index_offset - normal_offset,
                "target": 34962
            },
            {
                "buffer": 0,
                "byteOffset": index_offset,
                "byteLength": binary_length - index_offset,
                "target": 34963
            }
        ],
        "buffers": [{ "byteLength": binary_length }]
    });

    let mut json = serde_json::to_vec(&json).context("Could not serialize glTF JSON")?;
    while json.len() % 4 != 0 {
        json.push(b' ');
    }
    while binary.len() % 4 != 0 {
        binary.push(0);
    }

    let total_length = 12 + 8 + json.len() + 8 + binary.len();
    let file =
        File::create(output).with_context(|| format!("Could not create {}", output.display()))?;
    let mut writer = BufWriter::new(file);

    writer.write_all(&0x4654_6C67_u32.to_le_bytes())?; // "glTF"
    writer.write_all(&2_u32.to_le_bytes())?;
    writer.write_all(&(total_length as u32).to_le_bytes())?;
    writer.write_all(&(json.len() as u32).to_le_bytes())?;
    writer.write_all(&0x4E4F_534A_u32.to_le_bytes())?; // "JSON"
    writer.write_all(&json)?;
    writer.write_all(&(binary.len() as u32).to_le_bytes())?;
    writer.write_all(&0x004E_4942_u32.to_le_bytes())?; // "BIN\0"
    writer.write_all(&binary)?;
    writer.flush()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Preview
// ---------------------------------------------------------------------------

/// Render a soft isometric wireframe onto a transparent square image.
pub fn preview(mesh: &Mesh, size: usize) -> RgbaImage {
    let size = size.max(32);
    let mut image = RgbaImage::from_pixel(size as u32, size as u32, Rgba([0, 0, 0, 0]));
    if mesh.positions.is_empty() || mesh.indices.is_empty() {
        return image;
    }

    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for p in &mesh.positions {
        for axis in 0..3 {
            min[axis] = min[axis].min(p[axis]);
            max[axis] = max[axis].max(p[axis]);
        }
    }
    let center = [
        (min[0] + max[0]) * 0.5,
        (min[1] + max[1]) * 0.5,
        (min[2] + max[2]) * 0.5,
    ];
    let extent = (max[0] - min[0])
        .max(max[1] - min[1])
        .max(max[2] - min[2])
        .max(0.0001);
    let scale = size as f32 * 0.74 / extent;

    let (sin_yaw, cos_yaw) = 0.65_f32.sin_cos();
    let (sin_pitch, cos_pitch) = (-0.42_f32).sin_cos();

    let project = |point: [f32; 3]| -> [f32; 2] {
        let p = sub(point, center);
        let x = p[0] * cos_yaw + p[2] * sin_yaw;
        let z = -p[0] * sin_yaw + p[2] * cos_yaw;
        let y = p[1] * cos_pitch - z * sin_pitch;
        [size as f32 * 0.5 + x * scale, size as f32 * 0.5 - y * scale]
    };

    let stride = (mesh.indices.len() / 6000).max(1);
    let color = [110_u8, 139, 255];
    for triangle in mesh.indices.iter().step_by(stride) {
        let points = [
            project(mesh.positions[triangle[0] as usize]),
            project(mesh.positions[triangle[1] as usize]),
            project(mesh.positions[triangle[2] as usize]),
        ];
        for edge in 0..3 {
            draw_soft_line(&mut image, points[edge], points[(edge + 1) % 3], color);
        }
    }

    image
}

fn draw_soft_line(image: &mut RgbaImage, from: [f32; 2], to: [f32; 2], color: [u8; 3]) {
    let mut x0 = from[0].round() as i32;
    let mut y0 = from[1].round() as i32;
    let x1 = to[0].round() as i32;
    let y1 = to[1].round() as i32;
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut error = dx + dy;

    loop {
        stamp(image, x0, y0, color);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let doubled = 2 * error;
        if doubled >= dy {
            error += dy;
            x0 += sx;
        }
        if doubled <= dx {
            error += dx;
            y0 += sy;
        }
    }
}

fn stamp(image: &mut RgbaImage, x: i32, y: i32, color: [u8; 3]) {
    let width = image.width() as i32;
    let height = image.height() as i32;
    for (dx, dy, alpha) in [(0, 0, 210_u8), (1, 0, 70), (0, 1, 70)] {
        let px = x + dx;
        let py = y + dy;
        if px < 0 || py < 0 || px >= width || py >= height {
            continue;
        }
        let pixel = image.get_pixel_mut(px as u32, py as u32);
        *pixel = Rgba([color[0], color[1], color[2], alpha]);
    }
}

// ---------------------------------------------------------------------------
// Small vector helpers
// ---------------------------------------------------------------------------

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let length = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if length > 0.0 && length.is_finite() {
        [v[0] / length, v[1] / length, v[2] / length]
    } else {
        [0.0, 0.0, 1.0]
    }
}
