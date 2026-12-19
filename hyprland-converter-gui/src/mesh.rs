//! 3D mesh loading and conversion.
//!
//! Supported formats:
//!   * read:  OBJ, STL, PLY, glTF, GLB
//!   * write: OBJ, STL, PLY, GLB
//!
//! Geometry only: materials and textures are intentionally not carried over.

use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::{obj, ply, stl};
use rayon::prelude::*;

#[derive(Clone, Debug, Default)]
pub struct Mesh {
    pub positions: Vec<[f32; 3]>,
    /// May be empty; call [`Mesh::ensure_normals`] before exporting.
    pub normals: Vec<[f32; 3]>,
    pub indices: Vec<[u32; 3]>,
}

impl Mesh {
    #[cfg(test)]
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

    /// Scans have vertices that are NaN. Triangles that use one are dropped, and
    /// the coordinates become 0, which every format can write.
    fn drop_non_finite(&mut self) {
        let finite = |position: &[f32; 3]| position.iter().all(|value| value.is_finite());
        if self.positions.par_iter().all(finite) {
            return;
        }
        let bad: Vec<bool> = self.positions.iter().map(|p| !finite(p)).collect();
        let is_bad = |index: &u32| bad.get(*index as usize).copied().unwrap_or(false);
        self.indices.retain(|corners| !corners.iter().any(is_bad));
        for (position, bad) in self.positions.iter_mut().zip(&bad) {
            if *bad {
                *position = [0.0; 3];
            }
        }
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

    let mut mesh = match extension.as_str() {
        "obj" => load_obj(path),
        "stl" => load_stl(path),
        "ply" => load_ply(path),
        "glb" | "gltf" => load_gltf(path),
        other => bail!("Unsupported 3D input format: {other}"),
    }?;

    mesh.drop_non_finite();
    mesh.validate()?;
    Ok(mesh)
}

fn load_obj(path: &Path) -> Result<Mesh> {
    let read = || obj::parse(&std::fs::read(path)?);
    let obj = read().with_context(|| format!("Could not read OBJ {}", path.display()))?;
    Ok(Mesh {
        positions: obj.positions,
        normals: obj.normals,
        indices: obj.triangles,
    })
}

fn load_stl(path: &Path) -> Result<Mesh> {
    let read = || stl::parse(&std::fs::read(path)?);
    let (positions, indices) =
        read().with_context(|| format!("Could not read STL {}", path.display()))?;
    Ok(Mesh {
        positions,
        indices,
        normals: Vec::new(),
    })
}

fn load_ply(path: &Path) -> Result<Mesh> {
    let read = || ply::parse(&std::fs::read(path)?);
    let ply = read().with_context(|| format!("Could not read PLY {}", path.display()))?;
    Ok(Mesh {
        positions: ply.positions,
        indices: ply.triangles,
        normals: Vec::new(),
    })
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

/// The upper 3x3 part turned into a matrix for normals, and whether the
/// transform mirrors. Normals need the inverse transpose, or they tilt on
/// stretched objects; the cofactors equal it up to a scale.
fn normal_matrix(matrix: &Mat4) -> ([[f32; 3]; 3], bool) {
    let [x, y, z] = [0, 1, 2].map(|i| [matrix[i][0], matrix[i][1], matrix[i][2]]);
    let cofactors = [cross(y, z), cross(z, x), cross(x, y)];
    let mirrored = (0..3).map(|i| x[i] * cofactors[0][i]).sum::<f32>() < 0.0;
    let sign = if mirrored { -1.0 } else { 1.0 };
    (cofactors.map(|column| column.map(|v| v * sign)), mirrored)
}

fn load_gltf(path: &Path) -> Result<Mesh> {
    // Skips the textures, which are not converted and may be missing.
    let read = || {
        let gltf::Gltf { document, blob } = gltf::Gltf::open(path)?;
        let buffers = gltf::import_buffers(&document, path.parent(), blob)?;
        gltf::Result::Ok((document, buffers))
    };
    let (document, buffers) =
        read().with_context(|| format!("Could not read glTF {}", path.display()))?;

    let mut mesh = Mesh::default();
    let mut visited = HashSet::new();
    let identity = identity_matrix();

    if document.scenes().len() == 0 {
        for node in document.nodes() {
            collect_node(&node, &identity, &buffers, &mut mesh, &mut visited);
        }
    } else if let Some(scene) = document.default_scene() {
        // The file says which scene to show; the others may be alternatives.
        for node in scene.nodes() {
            collect_node(&node, &identity, &buffers, &mut mesh, &mut visited);
        }
    } else {
        for scene in document.scenes() {
            for node in scene.nodes() {
                collect_node(&node, &identity, &buffers, &mut mesh, &mut visited);
            }
        }
    }

    Ok(mesh)
}

/// The triangles of a primitive. Points, lines and anything else give none.
/// Strips and fans lose the degenerate triangles that only join their parts.
fn triangles(mode: gltf::mesh::Mode, indices: &[u32]) -> Vec<[u32; 3]> {
    use gltf::mesh::Mode;
    let proper = |&[a, b, c]: &[u32; 3]| a != b && b != c && a != c;
    match mode {
        Mode::Triangles => indices.as_chunks::<3>().0.to_vec(),
        Mode::TriangleStrip => indices
            .windows(3)
            .enumerate()
            // Every other triangle is wound the other way round.
            .map(|(n, w)| {
                if n % 2 == 0 {
                    [w[0], w[1], w[2]]
                } else {
                    [w[1], w[0], w[2]]
                }
            })
            .filter(proper)
            .collect(),
        Mode::TriangleFan => indices
            .windows(2)
            .skip(1)
            .map(|w| [indices[0], w[0], w[1]])
            .filter(proper)
            .collect(),
        _ => Vec::new(),
    }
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
    let (for_normals, mirrored) = normal_matrix(&world);

    if let Some(gltf_mesh) = node.mesh() {
        for primitive in gltf_mesh.primitives() {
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
            let triangles = triangles(primitive.mode(), &indices);
            if triangles.is_empty() {
                continue;
            }

            let base = mesh.positions.len() as u32;
            mesh.positions
                .extend(positions.into_iter().map(|p| transform_point(&world, p)));
            if let Some(normals) = normals
                && normals.len() == mesh.positions.len() - base as usize
            {
                let [x, y, z] = for_normals;
                mesh.normals.extend(normals.into_iter().map(|n| {
                    normalize([0, 1, 2].map(|i| x[i] * n[0] + y[i] * n[1] + z[i] * n[2]))
                }));
            }
            // Mirroring turns triangles inside out; swap two corners to undo it.
            mesh.indices.extend(triangles.into_iter().map(|[a, b, c]| {
                let [b, c] = if mirrored { [c, b] } else { [b, c] };
                [base + a, base + b, base + c]
            }));
        }
    }

    for child in node.children() {
        collect_node(&child, &world, buffers, mesh, visited);
    }
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// Expects a mesh that `load` has checked.
pub fn write(mesh: &mut Mesh, output: &Path, target: &str) -> Result<()> {
    // STL has a normal for each facet, which it calculates itself.
    if target != "stl" {
        mesh.ensure_normals();
    }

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
    write_lines(&mut writer, &mesh.positions, |out, [x, y, z]| {
        writeln!(out, "v {x} {y} {z}")
    })?;
    write_lines(&mut writer, &mesh.normals, |out, [x, y, z]| {
        writeln!(out, "vn {x} {y} {z}")
    })?;
    write_lines(&mut writer, &mesh.indices, |out, corners| {
        let [a, b, c] = corners.map(|index| index + 1);
        writeln!(out, "f {a}//{a} {b}//{b} {c}//{c}")
    })?;
    writer.flush()?;
    Ok(())
}

/// Formats on all cores, because turning numbers into text is slow.
fn write_lines<T: Sync>(
    writer: &mut impl Write,
    items: &[T],
    line: impl Fn(&mut Vec<u8>, &T) -> std::io::Result<()> + Sync,
) -> Result<()> {
    let parts: Vec<Vec<u8>> = items
        .par_chunks(1 << 14)
        .map(|items| {
            let mut text = Vec::with_capacity(items.len() * 40);
            items.iter().try_for_each(|item| line(&mut text, item))?;
            Ok(text)
        })
        .collect::<std::io::Result<_>>()?;
    for part in parts {
        writer.write_all(&part)?;
    }
    Ok(())
}

fn write_stl(mesh: &Mesh, output: &Path) -> Result<()> {
    std::fs::write(output, stl::encode(mesh))
        .with_context(|| format!("Could not write {}", output.display()))
}

fn write_ply(mesh: &Mesh, output: &Path) -> Result<()> {
    let header = format!(
        "ply\nformat binary_little_endian 1.0\ncomment Converted by Hyprland Converter\n\
         element vertex {}\nproperty float x\nproperty float y\nproperty float z\n\
         property float nx\nproperty float ny\nproperty float nz\n\
         element face {}\nproperty list uchar int vertex_indices\nend_header\n",
        mesh.positions.len(),
        mesh.indices.len()
    );
    // One buffer of the exact size, filled on all cores.
    let mut file = vec![0; header.len() + 24 * mesh.positions.len() + 13 * mesh.indices.len()];
    file[..header.len()].copy_from_slice(header.as_bytes());
    let (vertex_bytes, face_bytes) = file[header.len()..].split_at_mut(24 * mesh.positions.len());
    vertex_bytes
        .par_chunks_mut(24)
        .zip(mesh.positions.par_iter().zip(&mesh.normals))
        .for_each(|(bytes, (position, normal))| {
            fill_floats(bytes, position.iter().chain(normal));
        });
    face_bytes
        .par_chunks_mut(13)
        .zip(&mesh.indices)
        .for_each(|(bytes, triangle)| {
            bytes[0] = 3;
            for (bytes, index) in bytes[1..].as_chunks_mut::<4>().0.iter_mut().zip(triangle) {
                bytes.copy_from_slice(&index.to_le_bytes());
            }
        });
    std::fs::write(output, file).with_context(|| format!("Could not write {}", output.display()))
}

/// Writes the values little-endian into consecutive groups of four bytes.
fn fill_floats<'a>(bytes: &mut [u8], values: impl Iterator<Item = &'a f32>) {
    for (bytes, value) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(values) {
        bytes.copy_from_slice(&value.to_le_bytes());
    }
}

fn write_glb(mesh: &Mesh, output: &Path) -> Result<()> {
    let vertex_count = mesh.positions.len();
    let index_count = mesh.indices.len() * 3;
    let (min, max) = mesh
        .positions
        .par_iter()
        .fold(
            || ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]),
            |(min, max), p| {
                (
                    std::array::from_fn(|i| min[i].min(p[i])),
                    std::array::from_fn(|i| max[i].max(p[i])),
                )
            },
        )
        .reduce(
            || ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]),
            |(min, max), (low, high)| {
                (
                    std::array::from_fn(|i| min[i].min(low[i])),
                    std::array::from_fn(|i| max[i].max(high[i])),
                )
            },
        );
    let normal_offset = vertex_count * 12;
    let index_offset = normal_offset * 2;
    let binary_length = index_offset + index_count * 4;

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
    json.resize(json.len().next_multiple_of(4), b' ');
    // Everything is a multiple of four bytes already.
    let total_length = 12 + 8 + json.len() + 8 + binary_length;

    // One buffer of the exact size, filled on all cores.
    let mut file = Vec::with_capacity(total_length);
    file.extend_from_slice(&0x4654_6C67_u32.to_le_bytes()); // "glTF"
    file.extend_from_slice(&2_u32.to_le_bytes());
    file.extend_from_slice(&(total_length as u32).to_le_bytes());
    file.extend_from_slice(&(json.len() as u32).to_le_bytes());
    file.extend_from_slice(&0x4E4F_534A_u32.to_le_bytes()); // "JSON"
    file.extend_from_slice(&json);
    file.extend_from_slice(&(binary_length as u32).to_le_bytes());
    file.extend_from_slice(&0x004E_4942_u32.to_le_bytes()); // "BIN\0"
    let start = file.len();
    file.resize(total_length, 0);

    let (positions, rest) = file[start..].split_at_mut(normal_offset);
    let (normals, indices) = rest.split_at_mut(normal_offset);
    for (bytes, values) in [(positions, &mesh.positions), (normals, &mesh.normals)] {
        bytes
            .par_chunks_mut(12)
            .zip(values)
            .for_each(|(bytes, value)| fill_floats(bytes, value.iter()));
    }
    indices
        .par_chunks_mut(12)
        .zip(&mesh.indices)
        .for_each(|(bytes, triangle)| {
            for (bytes, index) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(triangle) {
                bytes.copy_from_slice(&index.to_le_bytes());
            }
        });
    std::fs::write(output, file).with_context(|| format!("Could not write {}", output.display()))
}

// ---------------------------------------------------------------------------
// Small vector helpers
// ---------------------------------------------------------------------------

pub(crate) fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(crate) fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(crate) fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(crate) fn normalize(v: [f32; 3]) -> [f32; 3] {
    let length = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if length > 0.0 && length.is_finite() {
        [v[0] / length, v[1] / length, v[2] / length]
    } else {
        [0.0, 0.0, 1.0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normals_follow_stretched_and_mirrored_objects() {
        // Stretched along x: the normal of the plane x + y = 0 leans to y.
        let mut stretch = identity_matrix();
        stretch[0][0] = 2.0;
        let (columns, mirrored) = normal_matrix(&stretch);
        assert!(!mirrored);
        assert_eq!(columns, [[1.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 2.0]]);

        let mut mirror = identity_matrix();
        mirror[0][0] = -1.0;
        let (columns, mirrored) = normal_matrix(&mirror);
        assert!(mirrored);
        assert_eq!(
            columns,
            [[-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
        );
    }

    #[test]
    fn every_format_keeps_the_shape() {
        let mut mesh = Mesh {
            positions: vec![
                [0.0, 0.0, 0.1],
                [1.0, 0.0, 0.0],
                [1.0, 1.5, 0.0],
                [0.0, 1.0, -7.25],
            ],
            indices: vec![[0, 1, 2], [0, 2, 3]],
            normals: Vec::new(),
        };
        let corners = |mesh: &Mesh| -> Vec<[f32; 3]> {
            let corners = mesh.indices.as_flattened().iter();
            corners
                .map(|index| mesh.positions[*index as usize])
                .collect()
        };
        for format in ["obj", "stl", "ply", "glb"] {
            let path = std::env::temp_dir()
                .join(format!("converter-shape-{}.{format}", std::process::id()));
            write(&mut mesh, &path, format).unwrap();
            let result = load(&path).unwrap();
            let _ = std::fs::remove_file(&path);
            assert_eq!(corners(&result), corners(&mesh), "{format}");
        }
    }

    /// A GLB with one mesh and node per primitive. Accessor 0 has the corners of
    /// a square, 1 the indices 0 1 2 2 3 and 2 the first three of those.
    fn glb(primitives: &[&str], scenes: &str) -> Vec<u8> {
        let mut bin: Vec<u8> = [[0.0_f32, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]]
            .iter()
            .flat_map(|[x, y]| [*x, *y, 0.0])
            .flat_map(f32::to_le_bytes)
            .collect();
        bin.extend(
            [0_u16, 1, 2, 2, 3]
                .iter()
                .flat_map(|index| index.to_le_bytes()),
        );
        bin.extend([0, 0]);
        let meshes: Vec<_> = primitives
            .iter()
            .map(|primitive| {
                format!(r#"{{"primitives": [{{"attributes": {{"POSITION": 0}}, {primitive}}}]}}"#)
            })
            .collect();
        let nodes: Vec<_> = (0..primitives.len())
            .map(|n| format!(r#"{{"mesh": {n}}}"#))
            .collect();
        let json = format!(
            r#"{{"asset": {{"version": "2.0"}}, "buffers": [{{"byteLength": {}}}],
            "bufferViews": [{{"buffer": 0, "byteLength": 48}},
                {{"buffer": 0, "byteOffset": 48, "byteLength": 10}}],
            "accessors": [
                {{"bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3",
                  "min": [0, 0, 0], "max": [1, 1, 0]}},
                {{"bufferView": 1, "componentType": 5123, "count": 5, "type": "SCALAR"}},
                {{"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"}}],
            "meshes": [{}], "nodes": [{}], {scenes}}}"#,
            bin.len(),
            meshes.join(","),
            nodes.join(",")
        );
        let mut json = json.into_bytes();
        json.resize(json.len().next_multiple_of(4), b' ');
        let mut file = b"glTF".to_vec();
        let length = 12 + 8 + json.len() + 8 + bin.len();
        file.extend((2_u32).to_le_bytes());
        file.extend((length as u32).to_le_bytes());
        file.extend((json.len() as u32).to_le_bytes());
        file.extend(b"JSON");
        file.extend(&json);
        file.extend((bin.len() as u32).to_le_bytes());
        file.extend(b"BIN\0");
        file.extend(&bin);
        file
    }

    fn load_glb(name: &str, primitives: &[&str], scenes: &str) -> Mesh {
        let path =
            std::env::temp_dir().join(format!("converter-{name}-{}.glb", std::process::id()));
        std::fs::write(&path, glb(primitives, scenes)).unwrap();
        let mesh = load(&path);
        let _ = std::fs::remove_file(&path);
        mesh.unwrap()
    }

    #[test]
    fn gltf_strips_and_fans_become_triangles() {
        let all = r#""scenes": [{"nodes": [0]}]"#;
        // Strip: the second triangle is flipped.
        let strip = load_glb("strip", &[r#""mode": 5"#], all);
        assert_eq!(strip.indices, [[0, 1, 2], [2, 1, 3]]);
        let fan = load_glb("fan", &[r#""mode": 6"#], all);
        assert_eq!(fan.indices, [[0, 1, 2], [0, 2, 3]]);
        // Repeated corners only join strips together.
        let joined = load_glb("joined", &[r#""mode": 5, "indices": 1"#], all);
        assert_eq!(joined.indices, [[0, 1, 2]]);
        // Lines are still skipped: only the triangles of the other mesh remain.
        let both = r#""scenes": [{"nodes": [0, 1]}]"#;
        let mixed = load_glb("lines", &[r#""mode": 1"#, r#""indices": 2"#], both);
        assert_eq!(mixed.indices, [[0, 1, 2]]);
    }

    #[test]
    fn gltf_uses_the_default_scene_when_there_is_one() {
        let (one, two) = (r#""indices": 2"#, r#""mode": 5"#);
        let scenes = r#""scenes": [{"nodes": [0]}, {"nodes": [1]}]"#;
        let all = load_glb("scenes", &[one, two], scenes);
        assert_eq!(all.triangle_count(), 3);
        let chosen = format!(r#""scene": 1, {scenes}"#);
        assert_eq!(
            load_glb("default", &[one, two], &chosen).triangle_count(),
            2
        );
    }

    fn temp_file(name: &str) -> std::path::PathBuf {
        let (stem, extension) = name.rsplit_once('.').unwrap();
        std::env::temp_dir().join(format!(
            "converter-{stem}-{}.{extension}",
            std::process::id()
        ))
    }

    #[test]
    fn nan_vertices_lose_their_triangles() {
        let path = temp_file("nan.obj");
        std::fs::write(
            &path,
            "v 0 0 0\nv 1 0 0\nv 0 1 0\nv nan 0 0\nv 1 1 inf\nf 1 2 3\nf 1 2 4\nf 3 2 5\n",
        )
        .unwrap();
        let mesh = load(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(mesh.indices, [[0, 1, 2]]);
        assert!(
            mesh.positions
                .iter()
                .flatten()
                .all(|value| value.is_finite())
        );
        assert_eq!(mesh.positions[3], [0.0; 3]);

        let glb = temp_file("nan.glb");
        let mut mesh = mesh;
        write(&mut mesh, &glb, "glb").unwrap();
        let _ = std::fs::remove_file(&glb);
    }

    #[test]
    fn obj_and_stl_round_trip_a_few_hundred_triangles() {
        let positions: Vec<[f32; 3]> = (0..202)
            .map(|n| {
                [
                    n as f32 * 0.25,
                    (n * n % 13) as f32 - 6.0,
                    1.0 / (n as f32 + 1.0),
                ]
            })
            .collect();
        let indices: Vec<[u32; 3]> = (0..200).map(|n| [n, n + 1, n + 2]).collect();
        let mut mesh = Mesh {
            positions,
            normals: Vec::new(),
            indices,
        };
        for format in ["obj", "stl", "ply", "glb"] {
            let path = temp_file(&format!("round.{format}"));
            write(&mut mesh, &path, format).unwrap();
            let loaded = load(&path).unwrap();
            let _ = std::fs::remove_file(&path);
            assert_eq!(loaded.indices.len(), 200, "{format}");
            let corners = |m: &Mesh| -> Vec<[f32; 3]> {
                m.indices
                    .iter()
                    .flatten()
                    .map(|i| m.positions[*i as usize])
                    .collect()
            };
            assert_eq!(corners(&loaded), corners(&mesh), "{format}");
            if format == "obj" {
                // What we write loads without a table: same vertices, same normals.
                assert_eq!(loaded.positions, mesh.positions);
                assert_eq!(loaded.normals, mesh.normals);
            }
        }
    }
}
