//! Wavefront OBJ files, read on all cores.
//!
//! Only geometry is read: `v`, `vn` and `f`. The file is cut into pieces at
//! line ends. Negative indices count back from what was read so far, which a
//! piece only knows after the ones before it, so they are resolved afterwards.

use anyhow::{Result, bail};
use rayon::prelude::*;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;

/// The size that pieces are cut to.
const PIECE: usize = 1 << 20;
/// No normal.
const NONE: u32 = u32::MAX;

#[derive(Debug, Default, PartialEq)]
pub struct Obj {
    pub positions: Vec<[f32; 3]>,
    /// Empty unless every corner has a normal.
    pub normals: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
}

pub fn parse(bytes: &[u8]) -> Result<Obj> {
    parse_pieces(bytes, PIECE)
}

/// A triangle as the file says it, with what was read before it in its piece.
struct Raw {
    /// Where its line starts in the piece.
    at: u32,
    /// How many positions and normals the piece had read.
    before: [u32; 2],
    /// Position and normal indices as written. Zero is no normal.
    corners: [[i32; 2]; 3],
}

#[derive(Default)]
struct Piece {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    triangles: Vec<Raw>,
    /// Where the piece starts in the file.
    start: usize,
    error: Option<(usize, &'static str)>,
}

fn parse_pieces(bytes: &[u8], size: usize) -> Result<Obj> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let ranges = split(bytes, size.max(1));
    let pieces: Vec<Piece> = ranges
        .into_par_iter()
        .map(|range| read_piece(&bytes[range.clone()], range.start))
        .collect();
    for piece in &pieces {
        if let Some((at, message)) = piece.error {
            let line = bytes[..at].iter().filter(|byte| **byte == b'\n').count() + 1;
            bail!("{message} in line {line} of the OBJ file.");
        }
    }

    // How many positions and normals come before each piece.
    let mut before = Vec::with_capacity(pieces.len());
    let mut totals = [0_usize; 2];
    for piece in &pieces {
        before.push(totals);
        totals[0] += piece.positions.len();
        totals[1] += piece.normals.len();
    }
    let resolved: Vec<Resolved> = pieces
        .par_iter()
        .zip(&before)
        .map(|(piece, before)| resolve(piece, *before, totals))
        .collect();
    for (piece, resolved) in pieces.iter().zip(&resolved) {
        if let Some(at) = resolved.error {
            let at = piece.start + at;
            let line = bytes[..at].iter().filter(|byte| **byte == b'\n').count() + 1;
            bail!("A face points to a missing vertex or normal in line {line} of the OBJ file.");
        }
    }

    let positions: Vec<[f32; 3]> = pieces.iter().flat_map(|p| &p.positions).copied().collect();
    let normals: Vec<[f32; 3]> = pieces.iter().flat_map(|p| &p.normals).copied().collect();
    let triangles: Vec<[u32; 3]> = resolved
        .iter()
        .flat_map(|r| &r.positions)
        .copied()
        .collect();
    let complete = resolved.iter().all(|resolved| resolved.complete);
    if !complete {
        // Mixed or missing: the normals are calculated later.
        return Ok(Obj {
            positions,
            normals: Vec::new(),
            triangles,
        });
    }
    if resolved.iter().all(|resolved| resolved.same) && positions.len() == normals.len() {
        // What we write ourselves: the normal belongs to the position.
        return Ok(Obj {
            positions,
            normals,
            triangles,
        });
    }
    let pairs = resolved
        .iter()
        .flat_map(|r| r.positions.iter().zip(&r.normals));
    Ok(unite(&positions, &normals, triangles.len(), pairs))
}

/// Hashes the one `u64` that a vertex is known by. The standard hash is made
/// to resist attacks and takes most of the time here.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u64(&mut self, key: u64) {
        // The table takes the low bits for the slot and the high ones for its
        // control bytes: spread the product over both.
        let product = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = product ^ (product >> 32);
    }
}

/// One vertex for each pair of position and normal, in the order of first use.
/// `count` is the number of triangles.
fn unite<'a>(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    count: usize,
    triangles: impl Iterator<Item = (&'a [u32; 3], &'a [u32; 3])>,
) -> Obj {
    // Usually about one vertex for each position.
    let mut known: HashMap<u64, u32, BuildHasherDefault<KeyHasher>> =
        HashMap::with_capacity_and_hasher(positions.len(), BuildHasherDefault::default());
    let mut obj = Obj {
        positions: Vec::with_capacity(positions.len()),
        normals: Vec::with_capacity(positions.len()),
        triangles: Vec::with_capacity(count),
    };
    for (corners, normal_corners) in triangles {
        let mut triangle = [0; 3];
        for ((out, &position), &normal) in triangle.iter_mut().zip(corners).zip(normal_corners) {
            let key = u64::from(position) << 32 | u64::from(normal);
            *out = *known.entry(key).or_insert_with(|| {
                obj.positions.push(positions[position as usize]);
                obj.normals.push(normals[normal as usize]);
                obj.positions.len() as u32 - 1
            });
        }
        obj.triangles.push(triangle);
    }
    obj
}

/// The ranges of whole lines. A line that ends in a backslash goes on in the
/// next one, so a piece never ends there.
fn split(bytes: &[u8], size: usize) -> Vec<Range<usize>> {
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
            if !continues(&bytes[..end - 1]) {
                break;
            }
        }
        ranges.push(start..end);
        start = end;
    }
    ranges
}

/// Whether the line that ends here, without its end, asks for the next one to be joined.
fn continues(before_end: &[u8]) -> bool {
    let from = before_end
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    before_end[from..].trim_ascii_end().ends_with(b"\\")
}

fn read_piece(bytes: &[u8], start: usize) -> Piece {
    let mut piece = Piece {
        start,
        ..Piece::default()
    };
    let mut corners: Vec<[i32; 2]> = Vec::new();
    for_each_line(bytes, |at, line| {
        let result = read_line(&mut piece, &mut corners, at, line);
        if let Err(message) = result {
            piece.error = Some((start + at, message));
        }
        piece.error.is_none()
    });
    piece
}

/// Calls `each` with the offset and the text of every line, with continued
/// lines joined. Stops when it returns false.
fn for_each_line(bytes: &[u8], mut each: impl FnMut(usize, &[u8]) -> bool) {
    let mut joined: Vec<u8> = Vec::new();
    let mut joined_at = None;
    let mut position = 0;
    while position < bytes.len() {
        let end = bytes[position..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |found| position + found);
        let line = bytes[position..end].trim_ascii_end();
        let at = position;
        position = end + 1;
        if let Some(rest) = line.strip_suffix(b"\\") {
            joined_at.get_or_insert(at);
            joined.extend_from_slice(rest);
            joined.push(b' ');
            continue;
        }
        let go_on = match joined_at.take() {
            Some(first) => {
                joined.extend_from_slice(line);
                let go_on = each(first, &joined);
                joined.clear();
                go_on
            }
            None => each(at, line),
        };
        if !go_on {
            return;
        }
    }
}

fn read_line(
    piece: &mut Piece,
    corners: &mut Vec<[i32; 2]>,
    at: usize,
    line: &[u8],
) -> Result<(), &'static str> {
    let mut words = line
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|word| !word.is_empty());
    match words.next() {
        Some(b"v") => piece.positions.push(vector(words).ok_or("Bad vertex")?),
        Some(b"vn") => piece.normals.push(vector(words).ok_or("Bad normal")?),
        Some(b"f") => {
            corners.clear();
            for word in words {
                corners.push(corner(word).ok_or("Bad face")?);
            }
            let before = [piece.positions.len() as u32, piece.normals.len() as u32];
            for pair in corners.windows(2).skip(1) {
                piece.triangles.push(Raw {
                    at: at as u32,
                    before,
                    corners: [corners[0], pair[0], pair[1]],
                });
            }
        }
        _ => {}
    }
    Ok(())
}

/// Three numbers. Further ones (the weight, the colors) are not needed.
fn vector<'a>(mut words: impl Iterator<Item = &'a [u8]>) -> Option<[f32; 3]> {
    let mut number = || std::str::from_utf8(words.next()?).ok()?.parse().ok();
    Some([number()?, number()?, number()?])
}

/// `v`, `v/`, `v/vt`, `v//vn` or `v/vt/vn`: the position and normal indices.
fn corner(word: &[u8]) -> Option<[i32; 2]> {
    let mut parts = word.split(|byte| *byte == b'/');
    let index = |part: &[u8]| std::str::from_utf8(part).ok()?.parse::<i32>().ok();
    let position = index(parts.next()?).filter(|index| *index != 0)?;
    let normal = match parts.nth(1) {
        Some(part) if !part.is_empty() => index(part).filter(|index| *index != 0)?,
        _ => 0,
    };
    Some([position, normal])
}

#[derive(Default)]
struct Resolved {
    positions: Vec<[u32; 3]>,
    /// `NONE` where a corner has no normal.
    normals: Vec<[u32; 3]>,
    /// Every corner has a normal.
    complete: bool,
    /// Every normal has the number of its position.
    same: bool,
    /// Where the first bad triangle is, in the piece.
    error: Option<usize>,
}

/// Turns the written indices into indices of the whole file.
fn resolve(piece: &Piece, before: [usize; 2], totals: [usize; 2]) -> Resolved {
    let mut resolved = Resolved {
        complete: true,
        same: true,
        ..Resolved::default()
    };
    let index = |written: i32, before_piece: usize, before_face: u32, total: usize| {
        let global = match written {
            1.. => i64::from(written) - 1,
            _ => (before_piece + before_face as usize) as i64 + i64::from(written),
        };
        usize::try_from(global).ok().filter(|index| *index < total)
    };
    resolved.positions.reserve(piece.triangles.len());
    resolved.normals.reserve(piece.triangles.len());
    for triangle in &piece.triangles {
        let mut positions = [0; 3];
        let mut normals = [NONE; 3];
        for (n, [position, normal]) in triangle.corners.iter().enumerate() {
            let found = index(*position, before[0], triangle.before[0], totals[0]);
            let Some(found) = found else {
                resolved.error.get_or_insert(triangle.at as usize);
                return resolved;
            };
            positions[n] = found as u32;
            if *normal == 0 {
                resolved.complete = false;
                continue;
            }
            let Some(found) = index(*normal, before[1], triangle.before[1], totals[1]) else {
                resolved.error.get_or_insert(triangle.at as usize);
                return resolved;
            };
            normals[n] = found as u32;
        }
        resolved.same &= positions == normals;
        resolved.positions.push(positions);
        resolved.normals.push(normals);
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &[u8]) -> Obj {
        parse(text).unwrap()
    }

    #[test]
    fn reads_plain_triangles_with_every_kind_of_corner() {
        for corner in ["{0}", "{0}/", "{0}/1", "{0}//1", "{0}/1/1"] {
            let face = |a: &str, b: &str, c: &str| {
                format!(
                    "f {} {} {}\n",
                    corner.replace("{0}", a),
                    corner.replace("{0}", b),
                    corner.replace("{0}", c)
                )
            };
            let text = format!(
                "v 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvn 0 0 1\n{}",
                face("1", "2", "3")
            );
            let obj = read(text.as_bytes());
            assert_eq!(obj.positions.len(), 3, "{corner}");
            assert_eq!(obj.triangles.len(), 1, "{corner}");
        }
    }

    #[test]
    fn handles_odd_files() {
        // A byte order mark, CRLF, a continued line, and bytes that are no text.
        let text =
            b"\xef\xbb\xbf# caf\xe9\r\nmtllib \xff.mtl\r\nv 0 0 0 1\r\nv 1 0 0 0.5 0.5 0.5\r\n\
            v 0 1 0\r\ng \xe9\r\nf 1 \\\r\n 2 \\\r\n 3\r\n";
        let obj = read(text);
        assert_eq!(obj.positions.len(), 3);
        assert_eq!(obj.triangles, [[0, 1, 2]]);
    }

    #[test]
    fn splits_polygons_and_skips_short_faces() {
        let obj = read(b"v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nf 1 2 3 4\nf 1 2\nf 3\nl 1 2\n");
        assert_eq!(obj.triangles, [[0, 1, 2], [0, 2, 3]]);
    }

    #[test]
    fn negative_indices_count_back_from_the_line() {
        let text = b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf -3 -2 -1\nv 5 5 5\nf -1 -3 -2\n";
        assert_eq!(read(text).triangles, [[0, 1, 2], [3, 1, 2]]);
    }

    #[test]
    fn pieces_give_the_same_result_as_one() {
        let mut text = String::from("# many\n");
        for n in 0..300 {
            text += &format!("v {n} {} 0\nvn 0 0 1\n", n % 7);
            if n >= 2 {
                text += &format!(
                    "f -3//-3 -2//-2 \\\n -1//-1\nf {0}/1/{0} {1} {2}\n",
                    n - 1,
                    n,
                    n + 1
                );
            }
        }
        text += "f 1//1 2//2 3//3\n";
        let whole = read(text.as_bytes());
        for size in [1, 7, 64, 500] {
            assert_eq!(
                parse_pieces(text.as_bytes(), size).unwrap(),
                whole,
                "{size}"
            );
        }
        // Negative indices that reach into earlier pieces.
        assert_eq!(whole.triangles[0], [0, 1, 2]);
    }

    #[test]
    fn keeps_normals_only_when_every_corner_has_one() {
        let direct =
            read(b"v 0 0 0\nv 1 0 0\nv 0 1 0\nvn 0 0 1\nvn 0 0 1\nvn 0 1 0\nf 1//1 2//2 3//3\n");
        assert_eq!(direct.normals.len(), 3);

        // Different numbers: one vertex for each pair, in first-use order.
        let pairs = read(
            b"v 0 0 0\nv 1 0 0\nv 0 1 0\nvn 0 0 1\nvn 0 1 0\n\
              f 1//1 2//1 3//1\nf 1//2 2//2 3//2\nf 1//1 3//1 2//1\n",
        );
        assert_eq!(pairs.positions.len(), 6);
        assert_eq!(pairs.normals.len(), 6);
        assert_eq!(pairs.triangles, [[0, 1, 2], [3, 4, 5], [0, 2, 1]]);

        let mixed = read(b"v 0 0 0\nv 1 0 0\nv 0 1 0\nvn 0 0 1\nf 1//1 2//1 3\n");
        assert!(mixed.normals.is_empty());
        assert_eq!(mixed.positions.len(), 3);
    }

    #[test]
    fn bad_files_give_errors_with_lines() {
        let line = |text: &[u8]| parse(text).unwrap_err().to_string();
        assert!(line(b"v 0 0 0\nv 1 x 0\n").contains("line 2"));
        assert!(line(b"v 0 0 0\nv 0 0 1\nv 0 1 0\n\nf 1 2 4\n").contains("line 5"));
        assert!(line(b"v 0 0 0\nv 0 0 1\nv 0 1 0\nf 0 1 2\n").contains("line 4"));
        assert!(line(b"v 0 0 0\nv 0 0 1\nv 0 1 0\nf -4 1 2\n").contains("line 4"));
        assert!(line(b"v 0 0 0\nv 0 0 1\nv 0 1 0\nf 1 2 3//5\n").contains("line 4"));
        // Cut anywhere, nothing panics.
        let good = b"v 0 0 0\nv 1 0 0\nv 0 1 0\nvn 0 0 1\nf 1//1 2//1 3//1\n";
        for end in 0..good.len() {
            let _ = parse(&good[..end]);
        }
    }
}
