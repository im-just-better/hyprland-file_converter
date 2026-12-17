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
            if let Some((first, rest)) = indices.split_first() {
                for edge in rest.windows(2) {
                    mesh.indices.push([*first, edge[0], edge[1]]);
                }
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
    let (for_normals, mirrored) = normal_matrix(&world);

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
                let [x, y, z] = for_normals;
                mesh.normals.extend(normals.into_iter().map(|n| {
                    normalize([0, 1, 2].map(|i| x[i] * n[0] + y[i] * n[1] + z[i] * n[2]))
                }));
            }
            // Mirroring turns triangles inside out; swap two corners to undo it.
            mesh.indices
                .extend(indices.as_chunks::<3>().0.iter().map(|&[a, b, c]| {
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
    fn ply_polygons_become_triangle_fans() {
        let path = std::env::temp_dir().join(format!("converter-fan-{}.ply", std::process::id()));
        let ply = "ply\nformat ascii 1.0\nelement vertex 4\nproperty float x\n\
            property float y\nproperty float z\nelement face 1\n\
            property list uchar int vertex_indices\nend_header\n\
            0 0 0\n1 0 0\n1 1 0\n0 1 0\n4 0 1 2 3\n";
        std::fs::write(&path, ply).unwrap();
        let mesh = load(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(mesh.indices, [[0, 1, 2], [0, 2, 3]]);
    }
}
