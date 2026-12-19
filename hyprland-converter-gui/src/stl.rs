//! STL files: binary and text, read and written.
//!
//! Real files break the usual readers in many ways, so this one is lenient:
//! several solids in a file, upper-case keywords, any bytes in names, and
//! binary files whose header starts with "solid".

use crate::mesh::{Mesh, cross, normalize, sub};
use anyhow::{Result, bail};
use rayon::prelude::*;

/// Bytes of the binary header and of one triangle.
const HEADER: usize = 84;
const RECORD: usize = 50;

/// Unique positions and the triangles between them.
pub type Soup = (Vec<[f32; 3]>, Vec<[u32; 3]>);

/// The corners as unique positions and the triangles between them.
pub fn parse(bytes: &[u8]) -> Result<Soup> {
    if let Some(count) = binary_count(bytes) {
        return Ok(read_binary(bytes, count));
    }
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if text
        .trim_ascii_start()
        .get(..5)
        .is_some_and(|word| word.eq_ignore_ascii_case(b"solid"))
    {
        return read_text(text);
    }
    bail!("The STL file is incomplete or damaged.")
}

/// The triangle count when the size fits it. That is the one sure sign of a
/// binary file: text files may start with "solid" too, and so may binary ones.
fn binary_count(bytes: &[u8]) -> Option<usize> {
    let count = u32::from_le_bytes(bytes.get(80..HEADER)?.try_into().ok()?);
    let size = HEADER as u64 + RECORD as u64 * u64::from(count);
    (count > 0 && size <= bytes.len() as u64).then_some(count as usize)
}

fn read_binary(bytes: &[u8], count: usize) -> Soup {
    let mut welder = Welder::new(count * 3);
    let mut triangles = Vec::with_capacity(count);
    for record in bytes[HEADER..].as_chunks::<RECORD>().0.iter().take(count) {
        // Twelve bytes of normal come first.
        let corner = |at: usize| {
            let float = |axis: usize| {
                let from = 12 + at * 12 + axis * 4;
                f32::from_le_bytes([
                    record[from],
                    record[from + 1],
                    record[from + 2],
                    record[from + 3],
                ])
            };
            welder_key([float(0), float(1), float(2)])
        };
        let corners = [corner(0), corner(1), corner(2)];
        triangles.push(corners.map(|position| welder.add(position)));
    }
    (welder.positions, triangles)
}

fn read_text(bytes: &[u8]) -> Result<Soup> {
    // Every triangle takes at least 50 bytes of text, so this is no lie.
    let mut welder = Welder::new(bytes.len() / 8);
    let mut triangles = Vec::new();
    // The corners of the current loop; a loop with more than three is a fan.
    let mut corners: Vec<u32> = Vec::new();
    for (number, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        let mut words = line
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|word| !word.is_empty());
        let Some(first) = words.next() else {
            continue;
        };
        if first.eq_ignore_ascii_case(b"vertex") {
            let mut axis = || {
                let text = std::str::from_utf8(words.next()?).ok()?;
                text.parse::<f32>().ok()
            };
            let (Some(x), Some(y), Some(z)) = (axis(), axis(), axis()) else {
                bail!("Bad number in line {} of the STL file.", number + 1);
            };
            corners.push(welder.add(welder_key([x, y, z])));
            if corners.len() >= 3 {
                triangles.push([
                    corners[0],
                    corners[corners.len() - 2],
                    corners[corners.len() - 1],
                ]);
            }
        } else if first.eq_ignore_ascii_case(b"outer") || first.eq_ignore_ascii_case(b"facet") {
            corners.clear();
        }
    }
    Ok((welder.positions, triangles))
}

/// -0.0 is 0.0.
fn welder_key(position: [f32; 3]) -> [f32; 3] {
    position.map(|value| value + 0.0)
}

/// Merges equal corners. Vertices keep the order in which they first appear.
/// An open table of indices, which beats a hash map by a wide margin here.
struct Welder {
    positions: Vec<[f32; 3]>,
    /// Index plus one; zero is free. Never more than half full.
    table: Vec<u32>,
    shift: u32,
}

impl Welder {
    fn new(corners: usize) -> Self {
        let size = (corners * 2).next_power_of_two().max(16);
        Self {
            positions: Vec::new(),
            table: vec![0; size],
            shift: 64 - size.trailing_zeros(),
        }
    }

    /// The index of a position that went through [`welder_key`].
    fn add(&mut self, position: [f32; 3]) -> u32 {
        let [x, y, z] = position.map(f32::to_bits);
        let mixed = (u64::from(x) | u64::from(y) << 32).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ u64::from(z).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
        let mask = self.table.len() - 1;
        let mut slot = (mixed.wrapping_mul(0xD6E8_FEB8_6659_FD93) >> self.shift) as usize;
        loop {
            match self.table[slot] {
                0 => {
                    self.positions.push(position);
                    self.table[slot] = self.positions.len() as u32;
                    return self.positions.len() as u32 - 1;
                }
                found => {
                    let known = self.positions[found as usize - 1];
                    if known.map(f32::to_bits) == [x, y, z] {
                        return found - 1;
                    }
                }
            }
            slot = (slot + 1) & mask;
        }
    }
}

/// A binary file. The header does not start with "solid", which some readers
/// take for text.
pub fn encode(mesh: &Mesh) -> Vec<u8> {
    let mut file = vec![0; HEADER + RECORD * mesh.indices.len()];
    let title = b"Converted by Hyprland Converter";
    file[..title.len()].copy_from_slice(title);
    file[80..HEADER].copy_from_slice(&(mesh.indices.len() as u32).to_le_bytes());
    file[HEADER..]
        .par_chunks_mut(RECORD)
        .zip(&mesh.indices)
        .for_each(|(record, &[a, b, c])| {
            let [pa, pb, pc] = [a, b, c].map(|index| mesh.positions[index as usize]);
            let normal = normalize(cross(sub(pb, pa), sub(pc, pa)));
            let floats = normal.into_iter().chain(pa).chain(pb).chain(pc);
            for (bytes, value) in record.as_chunks_mut::<4>().0.iter_mut().zip(floats) {
                bytes.copy_from_slice(&value.to_le_bytes());
            }
        });
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQUARE: &str = "outer loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 1 1 0\nendloop\n";

    fn binary(triangles: &[[[f32; 3]; 3]], header: &[u8]) -> Vec<u8> {
        let mut file = header.to_vec();
        file.resize(80, 0);
        file.extend((triangles.len() as u32).to_le_bytes());
        for corners in triangles {
            file.extend([0; 12]);
            file.extend(
                corners
                    .as_flattened()
                    .iter()
                    .flat_map(|value| value.to_le_bytes()),
            );
            file.extend([0; 2]);
        }
        file
    }

    #[test]
    fn reads_text_files_that_others_choke_on() {
        let one = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0]];
        for text in [
            // The first line is only the keyword, with a byte order mark.
            format!("\u{feff}solid\nfacet normal 0 0 1\n{SQUARE}endfacet\nendsolid\n"),
            // Upper case, and names that are no text or contain keywords.
            format!(
                "SOLID x\r\nFACET NORMAL 0 0 1\r\n{}ENDFACET\r\n",
                SQUARE.to_uppercase()
            ),
        ] {
            let (positions, triangles) = parse(text.as_bytes()).unwrap();
            assert_eq!(positions, one.to_vec());
            assert_eq!(triangles, [[0, 1, 2]]);
        }
        let name = b"solid caf\xe9 vertex 1 2 3\nfacet normal 0 0 1\nouter loop\n\
            vertex 0 0 0\nvertex 1 0 0\nvertex 1 1 0\nendloop\nendfacet\nendsolid caf\xe9\n";
        assert_eq!(parse(name).unwrap().1, [[0, 1, 2]]);
    }

    #[test]
    fn reads_every_solid_of_a_file() {
        let solid = format!("solid a\nfacet normal 0 0 1\n{SQUARE}endfacet\nendsolid a\n");
        let (positions, triangles) = parse(format!("{solid}{solid}").as_bytes()).unwrap();
        assert_eq!((positions.len(), triangles.len()), (3, 2));
    }

    #[test]
    fn splits_loops_with_more_than_three_corners_into_a_fan() {
        let text =
            "solid\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 1 1 0\nvertex 0 1 0\nendloop\n";
        assert_eq!(parse(text.as_bytes()).unwrap().1, [[0, 1, 2], [0, 2, 3]]);
    }

    #[test]
    fn binary_files_win_over_a_solid_header() {
        let triangle = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [-0.0, 1.0, 0.0]];
        let mut file = binary(&[triangle, triangle], b"solid name\nwith a line end");
        let (positions, triangles) = parse(&file).unwrap();
        assert_eq!(positions.len(), 3);
        assert_eq!(triangles, [[0, 1, 2], [0, 1, 2]]);
        // Bytes after the last triangle are allowed.
        file.extend(b"trailing");
        assert_eq!(parse(&file).unwrap().1.len(), 2);
    }

    #[test]
    fn negative_zero_is_zero() {
        let file = binary(
            &[[[0.0, 0.0, 0.0], [-0.0, 0.0, -0.0], [1.0, 0.0, 0.0]]],
            b"x",
        );
        assert_eq!(parse(&file).unwrap().0.len(), 2);
    }

    #[test]
    fn damaged_files_are_errors_and_huge_counts_cost_nothing() {
        let triangle = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0]];
        let good = binary(&[triangle], b"header");
        for end in 0..good.len() {
            assert!(parse(&good[..end]).is_err(), "{end}");
        }
        let mut lying = good.clone();
        lying[80..84].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse(&lying).is_err());
        assert!(
            parse(b"solid x\nvertex 1 two 3\n")
                .unwrap_err()
                .to_string()
                .contains("line 2")
        );
        assert!(parse(b"").is_err());
        // Text cut anywhere never panics.
        let text = format!("solid a\nfacet normal 0 0 1\n{SQUARE}endfacet\n");
        for end in 0..text.len() {
            let _ = parse(&text.as_bytes()[..end]);
        }
    }

    #[test]
    fn written_files_read_back() {
        let positions: Vec<[f32; 3]> = (0..40)
            .map(|n| [n as f32, (n * n % 7) as f32, 1.5])
            .collect();
        let indices: Vec<[u32; 3]> = (0..38).map(|n| [n, n + 1, n + 2]).collect();
        let mesh = Mesh {
            positions: positions.clone(),
            normals: Vec::new(),
            indices: indices.clone(),
        };
        let file = encode(&mesh);
        assert_eq!(file.len(), 84 + 50 * 38);
        assert!(!file.starts_with(b"solid"));
        assert_eq!(parse(&file).unwrap(), (positions, indices));
    }
}
