//! STL files: binary and text, read and written.
//!
//! Real files break the usual readers in many ways, so this one is lenient:
//! several solids in a file, upper-case keywords, any bytes in names, and
//! binary files whose header starts with "solid".

use crate::dedupe::{first_use, hash3};
use crate::mesh::{Mesh, cross, normalize, sub};
use crate::number;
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
/// Some programs write a count that is wrong (zero, or the one of a longer
/// file); the size then says how many triangles there are, if it is exactly
/// that of whole triangles and the bytes are not text.
fn binary_count(bytes: &[u8]) -> Option<usize> {
    let count = u32::from_le_bytes(bytes.get(80..HEADER)?.try_into().ok()?);
    let size = HEADER as u64 + RECORD as u64 * u64::from(count);
    if count > 0 && size <= bytes.len() as u64 {
        return Some(count as usize);
    }
    let data = &bytes[HEADER..];
    let by_size = data.len() / RECORD;
    let binary = data[..data.len().min(600)]
        .iter()
        .any(|byte| !matches!(byte, 9 | 10 | 13 | 32..=126));
    (by_size > 0 && data.len().is_multiple_of(RECORD) && binary).then_some(by_size)
}

fn read_binary(bytes: &[u8], count: usize) -> Soup {
    let records = &bytes[HEADER..][..count * RECORD];
    // Twelve bytes of normal come first; then three corners of three floats.
    let corner = |item: usize| -> [u32; 3] {
        let at = item / 3 * RECORD + 12 + item % 3 * 12;
        let float = |axis: usize| {
            let from = at + axis * 4;
            let bits = u32::from_le_bytes([
                records[from],
                records[from + 1],
                records[from + 2],
                records[from + 3],
            ]);
            welder_bits(bits)
        };
        [float(0), float(1), float(2)]
    };
    let merged = first_use(count * 3, corner, |bits| hash3(*bits));
    let positions = merged
        .firsts
        .par_iter()
        .map(|item| corner(*item as usize).map(f32::from_bits))
        .collect();
    (positions, triangles_of(&merged.ids))
}

/// The ids of the corners, three for each triangle.
fn triangles_of(ids: &[u32]) -> Vec<[u32; 3]> {
    ids.as_chunks::<3>().0.to_vec()
}

/// The size that the pieces of a text file are cut to.
const PIECE: usize = 4 << 20;

/// What one piece of a text file holds.
#[derive(Default)]
struct Piece {
    /// Every `vertex` line, in order; a position that is used again appears again.
    corners: Vec<[f32; 3]>,
    /// Triangles of the corners above, by their numbers in the piece.
    triangles: Vec<[u32; 3]>,
    /// Where the first bad line starts.
    error: Option<usize>,
}

fn read_text(bytes: &[u8]) -> Result<Soup> {
    read_text_pieces(bytes, PIECE)
}

fn read_text_pieces(bytes: &[u8], size: usize) -> Result<Soup> {
    let ranges = split(bytes, size.max(1));
    let pieces: Vec<Piece> = ranges
        .par_iter()
        .map(|range| read_piece(&bytes[range.clone()], range.start))
        .collect();
    if let Some(at) = pieces.iter().find_map(|piece| piece.error) {
        let line = bytes[..at].iter().filter(|byte| **byte == b'\n').count() + 1;
        bail!("Bad number in line {line} of the STL file.");
    }

    let mut before = Vec::with_capacity(pieces.len());
    let mut total = 0;
    for piece in &pieces {
        before.push(total);
        total += piece.corners.len();
    }
    let corners: Vec<[f32; 3]> = pieces.iter().flat_map(|p| &p.corners).copied().collect();
    let numbers: Vec<[u32; 3]> = pieces
        .par_iter()
        .zip(&before)
        .flat_map_iter(|(piece, before)| {
            piece
                .triangles
                .iter()
                .map(move |triangle| triangle.map(|corner| corner + *before as u32))
        })
        .collect();
    drop(pieces);
    let key = |item: usize| corners[item].map(f32::to_bits);
    let merged = first_use(corners.len(), key, |bits| hash3(*bits));
    let positions = merged
        .firsts
        .par_iter()
        .map(|item| corners[*item as usize])
        .collect();
    let triangles = numbers
        .par_iter()
        .map(|triangle| triangle.map(|corner| merged.ids[corner as usize]))
        .collect();
    Ok((positions, triangles))
}

/// Cuts the text into pieces of about `size` bytes at the lines that start a
/// facet or a loop, where the corners of a polygon begin anew: the pieces
/// do not depend on each other.
fn split(bytes: &[u8], size: usize) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        let mut end = (start + size).min(bytes.len());
        while end < bytes.len() {
            let Some(found) = bytes[end..].iter().position(|byte| *byte == b'\n') else {
                end = bytes.len();
                break;
            };
            end += found + 1;
            let first = bytes[end..]
                .trim_ascii_start()
                .split(|byte| byte.is_ascii_whitespace())
                .next()
                .unwrap_or_default();
            if first.eq_ignore_ascii_case(b"facet") || first.eq_ignore_ascii_case(b"outer") {
                break;
            }
        }
        ranges.push(start..end);
        start = end;
    }
    ranges
}

fn read_piece(bytes: &[u8], start: usize) -> Piece {
    let mut piece = Piece::default();
    // The corners of the current loop; a loop with more than three is a fan.
    let mut corners: Vec<u32> = Vec::new();
    for (at, line) in number::lines(bytes) {
        let mut words = number::Words(line);
        let Some(first) = words.next() else {
            continue;
        };
        // Only the first letter tells most lines apart.
        match first[0] | 0x20 {
            b'v' if first.eq_ignore_ascii_case(b"vertex") => {
                let mut axis = || number::float_lenient(words.next()?);
                let (Some(x), Some(y), Some(z)) = (axis(), axis(), axis()) else {
                    piece.error = Some(start + at);
                    return piece;
                };
                piece.corners.push(welder_key([x, y, z]));
                corners.push(piece.corners.len() as u32 - 1);
                if corners.len() >= 3 {
                    piece.triangles.push([
                        corners[0],
                        corners[corners.len() - 2],
                        corners[corners.len() - 1],
                    ]);
                }
            }
            b'o' | b'f'
                if first.eq_ignore_ascii_case(b"outer") || first.eq_ignore_ascii_case(b"facet") =>
            {
                corners.clear();
            }
            _ => {}
        }
    }
    piece
}

/// -0.0 is 0.0.
fn welder_key(position: [f32; 3]) -> [f32; 3] {
    position.map(|value| value + 0.0)
}

/// The same for the bits of a float.
fn welder_bits(bits: u32) -> u32 {
    (f32::from_bits(bits) + 0.0).to_bits()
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
        // The size of one whole triangle says what is in the file.
        assert_eq!(parse(&lying).unwrap().1.len(), 1);
        lying.push(0);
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
    fn pieces_give_the_same_result_as_one() {
        let mut text = String::from("solid many\n");
        for n in 0..300 {
            let (x, y) = (n % 17, n % 5);
            text += &format!("facet normal 0 0 1\n outer loop\n vertex {x} {y} 0\n");
            text += &format!(" vertex {} {y} 0\n vertex {x} {} -0\n", x + 1, y + 1);
            if n % 7 == 0 {
                text += " vertex 5 5 5\n";
            }
            text += " endloop\nendfacet\n";
        }
        text += "endsolid many\n";
        let whole = parse(text.as_bytes()).unwrap();
        for size in [1, 7, 64, 500, 100_000] {
            assert_eq!(
                read_text_pieces(text.as_bytes(), size).unwrap(),
                whole,
                "{size}"
            );
        }
        let broken = text.replace("vertex 5 5 5", "vertex 5 five 5");
        for size in [1, 500] {
            let error = read_text_pieces(broken.as_bytes(), size).unwrap_err();
            assert!(error.to_string().contains("line 7"), "{error}");
        }
    }

    #[test]
    fn commas_may_be_decimal_points() {
        let text =
            "solid\nouter loop\nvertex 0,5 0 0\nvertex 1 0,25 0\nvertex 1 1 -2,5e0\nendloop\n";
        let (positions, _) = parse(text.as_bytes()).unwrap();
        assert_eq!(
            positions,
            [[0.5, 0.0, 0.0], [1.0, 0.25, 0.0], [1.0, 1.0, -2.5]]
        );
    }

    #[test]
    fn big_files_weld_like_small_ones() {
        // Enough corners for the parallel merge: a strip of squares.
        let triangles: Vec<[[f32; 3]; 3]> = (0..40_000)
            .map(|n| {
                let x = (n / 2) as f32;
                if n % 2 == 0 {
                    [[x, 0.0, 0.0], [x + 1.0, 0.0, 0.0], [x + 1.0, 1.0, -0.0]]
                } else {
                    [[x - 1.0, 0.0, 0.0], [x, 1.0, 0.0], [x - 1.0, 1.0, 0.0]]
                }
            })
            .collect();
        let (positions, indices) = parse(&binary(&triangles, b"big")).unwrap();
        // Every triangle that is not the first has corners seen before.
        assert_eq!(indices.len(), 40_000);
        let mut seen = std::collections::HashMap::new();
        for (triangle, welded) in triangles.iter().zip(&indices) {
            for (corner, id) in triangle.iter().zip(welded) {
                let key = corner.map(|v| (v + 0.0).to_bits());
                let next = seen.len() as u32;
                assert_eq!(*seen.entry(key).or_insert(next), *id);
            }
        }
        assert_eq!(positions.len(), seen.len());
    }

    #[test]
    fn a_wrong_count_gives_way_to_the_size_of_whole_triangles() {
        let triangle = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0]];
        let other = [[0.0, 0.0, 1.0], [1.0, 0.0, 1.0], [1.0, 1.0, 1.0]];
        for header in [&b"header"[..], b"solid but binary"] {
            let mut file = binary(&[triangle, other], header);
            for lie in [0_u32, 7] {
                file[80..84].copy_from_slice(&lie.to_le_bytes());
                assert_eq!(parse(&file).unwrap().1.len(), 2, "{lie}");
            }
            // Cut in the middle of a triangle: still damaged.
            file.truncate(file.len() - 20);
            assert!(parse(&file).map_or(true, |(positions, _)| positions.is_empty()));
        }
        // Text is not taken for it, whatever its size.
        let text = "solid\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 1 1 0\nendloop\n";
        for pad in 0..60 {
            let text = format!("{text}{}", " ".repeat(pad));
            assert_eq!(parse(text.as_bytes()).unwrap().1.len(), 1, "{pad}");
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
