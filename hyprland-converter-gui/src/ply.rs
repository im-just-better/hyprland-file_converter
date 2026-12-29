//! Reads the vertices and faces of PLY files, in text or binary form.

use crate::number;
use anyhow::{Context, Result, bail};
use rayon::prelude::*;

/// Vertex positions and the corners of every polygon.
#[derive(Debug, Default, PartialEq)]
pub struct Ply {
    pub positions: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
    /// While reading: the first triangle and the number of triangles of every
    /// polygon with more than three corners. Empty in the end.
    polygons: Vec<(usize, usize)>,
}

#[derive(Clone, Copy)]
enum Number {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
}

impl Number {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "char" | "int8" => Self::I8,
            "uchar" | "uint8" => Self::U8,
            "short" | "int16" => Self::I16,
            "ushort" | "uint16" => Self::U16,
            "int" | "int32" => Self::I32,
            "uint" | "uint32" => Self::U32,
            "float" | "float32" => Self::F32,
            "double" | "float64" => Self::F64,
            other => bail!("Unknown PLY type: {other}"),
        })
    }
}

#[derive(Clone, Copy)]
enum Layout {
    One(Number),
    /// The types of the length and of the items.
    List(Number, Number),
}

struct Element {
    name: String,
    count: usize,
    properties: Vec<(String, Layout)>,
}

/// The data after the header. Every type fits into an `f64` exactly.
trait Values {
    fn next(&mut self, kind: Number) -> Result<f64>;
}

struct Text<'a>(std::str::SplitAsciiWhitespace<'a>);

impl Values for Text<'_> {
    fn next(&mut self, _: Number) -> Result<f64> {
        let word = self.0.next().context("The PLY file ends too early.")?;
        word.parse()
            .with_context(|| format!("Not a number in the PLY file: {word}"))
    }
}

struct Binary<'a, const BIG: bool>(&'a [u8]);

impl<const BIG: bool> Binary<'_, BIG> {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (bytes, rest) = self
            .0
            .split_first_chunk::<N>()
            .context("The PLY file ends too early.")?;
        self.0 = rest;
        let mut bytes = *bytes;
        if BIG {
            bytes.reverse();
        }
        Ok(bytes)
    }
}

impl<const BIG: bool> Values for Binary<'_, BIG> {
    #[inline]
    fn next(&mut self, kind: Number) -> Result<f64> {
        Ok(match kind {
            Number::I8 => i8::from_le_bytes(self.bytes()?).into(),
            Number::U8 => u8::from_le_bytes(self.bytes()?).into(),
            Number::I16 => i16::from_le_bytes(self.bytes()?).into(),
            Number::U16 => u16::from_le_bytes(self.bytes()?).into(),
            Number::I32 => i32::from_le_bytes(self.bytes()?).into(),
            Number::U32 => u32::from_le_bytes(self.bytes()?).into(),
            Number::F32 => f32::from_le_bytes(self.bytes()?).into(),
            Number::F64 => f64::from_le_bytes(self.bytes()?),
        })
    }
}

pub fn parse(file: &[u8]) -> Result<Ply> {
    parse_with(file, true)
}

/// With `quick` the readers that expect plain files go first.
fn parse_with(file: &[u8], quick: bool) -> Result<Ply> {
    let mut ply = parse_raw(file, quick)?;
    finish(&mut ply)?;
    Ok(ply)
}

/// Cuts the concave polygons again, to cover their area.
fn finish(ply: &mut Ply) -> Result<()> {
    let polygons = std::mem::take(&mut ply.polygons);
    /// The first triangle of a polygon, its corners, and the triangles it is cut to.
    type Cut = (usize, Vec<u32>, Vec<[u32; 3]>);
    let cuts: Vec<Option<Cut>> = polygons
        .par_iter()
        .map(|&(start, count)| {
            let fan = &ply.triangles[start..start + count];
            let ids: Vec<u32> = [fan[0][0], fan[0][1]]
                .into_iter()
                .chain(fan.iter().map(|triangle| triangle[2]))
                .collect();
            let points: Option<Vec<[f32; 3]>> = ids
                .iter()
                .map(|id| ply.positions.get(*id as usize).copied())
                .collect();
            let cut = crate::polygon::retriangulate(&points?)?;
            Some((start, ids, cut))
        })
        .collect();
    // A face that points nowhere is left alone; the model check finds it.
    for (start, ids, cut) in cuts.into_iter().flatten() {
        for (n, triangle) in cut.iter().enumerate() {
            ply.triangles[start + n] = triangle.map(|local| ids[local as usize]);
        }
    }
    Ok(())
}

fn parse_raw(file: &[u8], quick: bool) -> Result<Ply> {
    let mut rest = file;
    let mut line = || -> Result<&str> {
        let end = rest
            .iter()
            .position(|byte| *byte == b'\n')
            .context("The PLY header does not end.")?;
        let line = &rest[..end];
        rest = &rest[end + 1..];
        // Comments may use any encoding.
        Ok(std::str::from_utf8(line).unwrap_or_default().trim())
    };
    if line()? != "ply" {
        bail!("This is not a PLY file.");
    }
    let mut format = String::new();
    let mut elements: Vec<Element> = Vec::new();
    loop {
        let words: Vec<&str> = line()?.split_whitespace().collect();
        match words[..] {
            ["end_header"] => break,
            ["format", name, ..] => format = name.into(),
            ["element", name, count] => elements.push(Element {
                name: name.into(),
                count: count.parse().context("The PLY header has a bad count.")?,
                properties: Vec::new(),
            }),
            ["property", ref layout @ .., name] => {
                let layout = match layout {
                    ["list", length, item] => {
                        Layout::List(Number::parse(length)?, Number::parse(item)?)
                    }
                    [kind] => Layout::One(Number::parse(kind)?),
                    _ => bail!("The PLY header has a bad property."),
                };
                let element = elements
                    .last_mut()
                    .context("A PLY property has no element.")?;
                element.properties.push((name.into(), layout));
            }
            // Comments and empty lines.
            _ => {}
        }
    }
    match format.as_str() {
        "ascii" => {
            // Files as exporters write them: a line for each vertex or face.
            // Anything else goes the slow way, which also finds the errors.
            if let Some(ply) = quick.then(|| read_lines(&elements, rest, LINES)).flatten() {
                return Ok(ply);
            }
            let text = std::str::from_utf8(rest).context("The PLY file is not valid text.")?;
            read(&elements, Text(text.split_ascii_whitespace()), rest.len())
        }
        "binary_little_endian" => quick
            .then(|| read_fixed::<false>(&elements, rest))
            .flatten()
            .map_or_else(|| read(&elements, Binary::<false>(rest), rest.len()), Ok),
        "binary_big_endian" => quick
            .then(|| read_fixed::<true>(&elements, rest))
            .flatten()
            .map_or_else(|| read(&elements, Binary::<true>(rest), rest.len()), Ok),
        other => bail!("Unknown PLY format: {other}"),
    }
}

fn read(elements: &[Element], mut values: impl Values, size: usize) -> Result<Ply> {
    let mut ply = Ply::default();
    for element in elements {
        // Do not trust the header with the memory.
        let expected = element.count.min(size);
        match element.name.as_str() {
            "vertex" | "vertices" => {
                let axes = element.axes()?;
                ply.positions.reserve(expected);
                for _ in 0..element.count {
                    let mut position = [0.0; 3];
                    for ((_, layout), axis) in element.properties.iter().zip(&axes) {
                        match (layout, axis) {
                            (Layout::One(kind), Some(axis)) => {
                                position[*axis] = values.next(*kind)? as f32;
                            }
                            _ => skip(&mut values, *layout)?,
                        }
                    }
                    ply.positions.push(position);
                }
            }
            "face" | "faces" => {
                let corners = |name: &str| matches!(name, "vertex_indices" | "vertex_index");
                if element.count > 0 && !element.properties.iter().any(|(name, _)| corners(name)) {
                    bail!("The PLY faces have no vertex indices.");
                }
                ply.triangles.reserve(expected);
                for _ in 0..element.count {
                    for (name, layout) in &element.properties {
                        match layout {
                            Layout::List(length, item) if corners(name) => {
                                fan(&mut values, *length, *item, &mut ply)?;
                            }
                            _ => skip(&mut values, *layout)?,
                        }
                    }
                }
            }
            // Nothing to read, however many the header claims.
            _ if element.properties.is_empty() => {}
            _ => {
                for _ in 0..element.count {
                    for (_, layout) in &element.properties {
                        skip(&mut values, *layout)?;
                    }
                }
            }
        }
    }
    Ok(ply)
}

impl Number {
    fn size(self) -> usize {
        match self {
            Self::I8 | Self::U8 => 1,
            Self::I16 | Self::U16 => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }
}

/// A number at the start of `bytes`, which holds enough of them.
#[inline]
fn value<const BIG: bool>(kind: Number, bytes: &[u8]) -> f64 {
    fn take<const BIG: bool, const N: usize>(bytes: &[u8]) -> [u8; N] {
        let mut array: [u8; N] = bytes[..N].try_into().unwrap();
        if BIG {
            array.reverse();
        }
        array
    }
    match kind {
        Number::I8 => i8::from_le_bytes(take::<BIG, 1>(bytes)).into(),
        Number::U8 => u8::from_le_bytes(take::<BIG, 1>(bytes)).into(),
        Number::I16 => i16::from_le_bytes(take::<BIG, 2>(bytes)).into(),
        Number::U16 => u16::from_le_bytes(take::<BIG, 2>(bytes)).into(),
        Number::I32 => i32::from_le_bytes(take::<BIG, 4>(bytes)).into(),
        Number::U32 => u32::from_le_bytes(take::<BIG, 4>(bytes)).into(),
        Number::F32 => f32::from_le_bytes(take::<BIG, 4>(bytes)).into(),
        Number::F64 => f64::from_le_bytes(take::<BIG, 8>(bytes)),
    }
}

/// Reads a binary file whose records have a fixed size, except that faces may
/// be lists of one kind (a count of one byte). Vertices are read on all cores.
/// `None` for anything else or for a file that is cut short, which the slow
/// reader handles and reports.
fn read_fixed<const BIG: bool>(elements: &[Element], mut data: &[u8]) -> Option<Ply> {
    let mut ply = Ply::default();
    for element in elements {
        if element.properties.is_empty() {
            continue;
        }
        let fixed = element
            .properties
            .iter()
            .map(|(_, layout)| match layout {
                Layout::One(kind) => Some(kind.size()),
                Layout::List(..) => None,
            })
            .sum::<Option<usize>>();
        match (element.name.as_str(), fixed) {
            ("vertex" | "vertices", Some(stride)) => {
                let axes = element.axes().ok()?;
                let mut places = [(Number::F32, 0); 3];
                let mut at = 0;
                for ((_, layout), axis) in element.properties.iter().zip(&axes) {
                    let Layout::One(kind) = layout else {
                        return None;
                    };
                    if let Some(axis) = axis {
                        places[*axis] = (*kind, at);
                    }
                    at += kind.size();
                }
                let (records, rest) = data.split_at_checked(element.count.checked_mul(stride)?)?;
                data = rest;
                ply.positions
                    .par_extend(records.par_chunks_exact(stride).map(|record| {
                        places.map(|(kind, at)| value::<BIG>(kind, &record[at..]) as f32)
                    }));
            }
            ("face" | "faces", None) => data = read_faces::<BIG>(element, data, &mut ply)?,
            (_, Some(stride)) => {
                data = data.get(element.count.checked_mul(stride)?..)?;
            }
            _ => return None,
        }
    }
    Some(ply)
}

/// The faces, whose triangles go into `ply`. Returns what follows them.
fn read_faces<'a, const BIG: bool>(
    element: &Element,
    mut data: &'a [u8],
    ply: &mut Ply,
) -> Option<&'a [u8]> {
    // The sizes of what comes before and after the list of corners.
    let (mut before, mut after) = (0, 0);
    let mut list = None;
    for (name, layout) in &element.properties {
        match layout {
            Layout::One(kind) if list.is_none() => before += kind.size(),
            Layout::One(kind) => after += kind.size(),
            Layout::List(Number::U8, item)
                if list.is_none()
                    && matches!(name.as_str(), "vertex_indices" | "vertex_index")
                    && !matches!(item, Number::F32 | Number::F64) =>
            {
                list = Some(*item);
            }
            Layout::List(..) => return None,
        }
    }
    let item = list?;
    let size = item.size();
    // Do not trust the header with the memory.
    ply.triangles.reserve(element.count.min(data.len()));
    for _ in 0..element.count {
        let count = usize::from(*data.get(before)?);
        let end = before + 1 + count * size + after;
        let record = data.get(..end)?;
        let items = &record[before + 1..end - after];
        let index = |at: usize| -> Option<u32> {
            let value = value::<BIG>(item, &items[at * size..]);
            (0.0..=f64::from(u32::MAX))
                .contains(&value)
                .then_some(value as u32)
        };
        note_polygon(&mut ply.polygons, ply.triangles.len(), count);
        if count >= 3 {
            let first = index(0)?;
            let mut last = index(1)?;
            for corner in 2..count {
                let next = index(corner)?;
                ply.triangles.push([first, last, next]);
                last = next;
            }
        } else {
            // A short face adds nothing, but its numbers must still be fine.
            for corner in 0..count {
                index(corner)?;
            }
        }
        data = &data[end..];
    }
    Some(data)
}

/// The size that the text is cut to, for all cores.
const LINES: usize = 1 << 20;

/// What the lines of one piece of text hold.
#[derive(Default)]
struct Lines {
    positions: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
    polygons: Vec<(usize, usize)>,
}

/// The lines that an element takes.
struct Span<'a> {
    range: std::ops::Range<usize>,
    element: &'a Element,
    /// Which coordinate each property is, for vertices.
    axes: Vec<Option<usize>>,
}

/// Reads an ASCII file whose vertices and faces are one to a line, in pieces
/// of about `size` bytes on all cores. `None` when the file is not like that.
fn read_lines(elements: &[Element], text: &[u8], size: usize) -> Option<Ply> {
    // Where the pieces start: after a line end.
    let mut cuts = vec![0];
    while *cuts.last()? < text.len() {
        let from = (*cuts.last()? + size.max(1)).min(text.len());
        let end = text[from..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(text.len(), |found| from + found + 1);
        cuts.push(end);
    }
    let pieces: Vec<&[u8]> = cuts.windows(2).map(|cut| &text[cut[0]..cut[1]]).collect();
    // How many lines come before each piece.
    let counts: Vec<usize> = pieces
        .par_iter()
        .map(|piece| {
            let ends = piece.iter().filter(|byte| **byte == b'\n').count();
            ends + usize::from(piece.last().is_some_and(|byte| *byte != b'\n'))
        })
        .collect();
    let mut first = Vec::with_capacity(pieces.len());
    let mut total = 0_usize;
    for count in &counts {
        first.push(total);
        total += count;
    }

    // The lines that each element takes. One without properties takes none.
    let mut spans = Vec::new();
    let mut at = 0_usize;
    for element in elements {
        if element.properties.is_empty() {
            continue;
        }
        let end = at.checked_add(element.count)?;
        let vertices = matches!(element.name.as_str(), "vertex" | "vertices");
        let axes = if vertices {
            element.axes().ok()?
        } else {
            Vec::new()
        };
        if vertices
            && element
                .properties
                .iter()
                .any(|(_, l)| matches!(l, Layout::List(..)))
        {
            return None;
        }
        spans.push(Span {
            range: at..end,
            element,
            axes,
        });
        at = end;
    }
    if at > total {
        return None;
    }
    let spans = &spans;

    let parts: Vec<Option<Lines>> = pieces
        .par_iter()
        .zip(&first)
        .zip(&counts)
        .map(|((piece, first), count)| read_piece(spans, piece, *first, *count))
        .collect();
    let mut ply = Ply::default();
    for part in parts {
        let part = part?;
        let start = ply.triangles.len();
        ply.polygons
            .extend(part.polygons.iter().map(|(at, count)| (start + at, *count)));
        ply.positions.extend(part.positions);
        ply.triangles.extend(part.triangles);
    }
    Some(ply)
}

fn read_piece(spans: &[Span], piece: &[u8], first: usize, count: usize) -> Option<Lines> {
    let mut lines = Lines::default();
    let mut span = 0;
    let mut words: Vec<&[u8]> = Vec::new();
    for (number, (_, line)) in number::lines(piece).take(count).enumerate() {
        let number = first + number;
        while spans.get(span).is_some_and(|span| span.range.end <= number) {
            span += 1;
        }
        let Some(Span { element, axes, .. }) = spans.get(span) else {
            // Past the last element: nothing more is read.
            break;
        };
        words.clear();
        words.extend(number::Words(line));
        match element.name.as_str() {
            "vertex" | "vertices" => {
                if words.len() != axes.len() {
                    return None;
                }
                let mut position = [0.0; 3];
                for (word, axis) in words.iter().zip(axes) {
                    if let Some(axis) = axis {
                        position[*axis] = number::float(word)?;
                    }
                }
                lines.positions.push(position);
            }
            "face" | "faces" => {
                let corners = |name: &str| matches!(name, "vertex_indices" | "vertex_index");
                let mut next = 0;
                for (name, layout) in &element.properties {
                    match layout {
                        Layout::One(_) => next += 1,
                        Layout::List(..) => {
                            let length =
                                usize::try_from(number::integer(words.get(next)?)?).ok()?;
                            let items = words.get(next + 1..next + 1 + length)?;
                            next += 1 + length;
                            if corners(name) {
                                fan_words(items, &mut lines)?;
                            }
                        }
                    }
                }
                if next != words.len() {
                    return None;
                }
            }
            _ => {}
        }
    }
    Some(lines)
}

/// Splits a polygon into triangles around its first corner.
fn fan_words(items: &[&[u8]], lines: &mut Lines) -> Option<()> {
    note_polygon(&mut lines.polygons, lines.triangles.len(), items.len());
    let triangles = &mut lines.triangles;
    let mut first = 0;
    let mut last = 0;
    for (corner, item) in items.iter().enumerate() {
        let index = u32::try_from(number::integer(item)?).ok()?;
        match corner {
            0 => first = index,
            1 => {}
            _ => triangles.push([first, last, index]),
        }
        last = index;
    }
    Some(())
}

impl Element {
    /// Which coordinate each property is.
    fn axes(&self) -> Result<Vec<Option<usize>>> {
        let axis = |name: &str| ["x", "y", "z"].iter().position(|axis| *axis == name);
        let axes: Vec<_> = self.properties.iter().map(|(name, _)| axis(name)).collect();
        for (index, name) in ["x", "y", "z"].iter().enumerate() {
            if !axes.contains(&Some(index)) {
                bail!("The PLY vertices have no {name}.");
            }
        }
        Ok(axes)
    }
}

/// Remembers a polygon with more than three corners that is about to be cut.
fn note_polygon(polygons: &mut Vec<(usize, usize)>, start: usize, corners: usize) {
    if (4..=u32::MAX as usize).contains(&corners) {
        polygons.push((start, corners - 2));
    }
}

/// Splits a polygon into triangles around its first corner.
fn fan(values: &mut impl Values, length: Number, item: Number, ply: &mut Ply) -> Result<()> {
    let count = values.next(length)? as usize;
    note_polygon(&mut ply.polygons, ply.triangles.len(), count);
    let triangles = &mut ply.triangles;
    let (mut first, mut last) = (0, 0);
    for corner in 0..count {
        let value = values.next(item)?;
        if !(0.0..=f64::from(u32::MAX)).contains(&value) {
            bail!("The PLY file has a bad vertex index: {value}");
        }
        let index = value as u32;
        match corner {
            0 => first = index,
            1 => {}
            _ => triangles.push([first, last, index]),
        }
        last = index;
    }
    Ok(())
}

fn skip(values: &mut impl Values, layout: Layout) -> Result<()> {
    match layout {
        Layout::One(kind) => {
            values.next(kind)?;
        }
        Layout::List(length, item) => {
            for _ in 0..values.next(length)? as usize {
                values.next(item)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROPERTIES: &str = "comment caf\u{e9}\nelement vertex 4\nproperty double x\n\
        property uchar red\nproperty float y\nproperty float32 z\nelement edge 1\n\
        property list uchar short other\nelement face 2\nproperty short flag\n\
        property list uchar int vertex_indices\nend_header\n";

    fn expected() -> Ply {
        Ply {
            positions: vec![
                [0.0, 0.0, 0.5],
                [1.5, 0.0, 0.5],
                [1.0, -1.0, 0.5],
                [0.0, 1.0, 0.5],
            ],
            triangles: vec![[0, 1, 2], [0, 2, 3], [1, 2, 3]],
            polygons: Vec::new(),
        }
    }

    #[test]
    fn reads_text_with_windows_line_ends() {
        let body =
            "0 255 0 0.5\n1.5 1 0 .5\n1e0 2 -1 0.5\n0 3 1 0.5\n2 7 8\n9 4 0 1 2 3\n9 3 1 2 3\n";
        let file = format!("ply\nformat ascii 1.0\n{PROPERTIES}{body}").replace('\n', "\r\n");
        assert_eq!(parse(file.as_bytes()).unwrap(), expected());
    }

    #[test]
    fn reads_both_binary_orders() {
        for (name, order) in [("little", 1), ("big", -1)] {
            let mut file =
                format!("ply\nformat binary_{name}_endian 1.0\n{PROPERTIES}").into_bytes();
            let mut put = |bytes: &[u8]| {
                let mut bytes = bytes.to_vec();
                if order < 0 {
                    bytes.reverse();
                }
                file.extend(bytes);
            };
            for [x, y, z] in expected().positions {
                put(&f64::from(x).to_le_bytes());
                put(&[200]);
                put(&y.to_le_bytes());
                put(&z.to_le_bytes());
            }
            put(&[2]);
            put(&7_i16.to_le_bytes());
            put(&8_i16.to_le_bytes());
            for face in [&[0_i32, 1, 2, 3][..], &[1, 2, 3]] {
                put(&9_i16.to_le_bytes());
                put(&[face.len() as u8]);
                for index in face {
                    put(&index.to_le_bytes());
                }
            }
            assert_eq!(parse(&file).unwrap(), expected());
            assert!(parse(&file[..file.len() - 1]).is_err());
        }
    }

    /// A mesh of quads and triangles as a file, with odd extras.
    fn big_file(format: &str, vertices: usize) -> Vec<u8> {
        let header = format!(
            "ply\nformat {format} 1.0\ncomment x\nelement vertex {vertices}\n\
            property float x\nproperty float y\nproperty uchar red\nproperty double z\n\
            element face {}\nproperty uchar flag\nproperty list uchar uint vertex_indices\n\
            property float quality\nend_header\n",
            vertices - 3
        );
        let mut file = header.into_bytes();
        let ascii = format == "ascii";
        let big = format == "binary_big_endian";
        let mut put = |text: String, bytes: &[u8]| {
            if ascii {
                file.extend(text.bytes());
            } else if big {
                file.extend(bytes.iter().rev());
            } else {
                file.extend(bytes);
            }
        };
        for n in 0..vertices {
            let (x, y, z) = (
                n as f32 * 0.37 - 5.0,
                (n % 13) as f32 / 8.0,
                n as f64 * 1e-3,
            );
            put(format!("{x} "), &x.to_le_bytes());
            put(format!("{y} "), &y.to_le_bytes());
            put(format!("{} ", n % 256), &[(n % 256) as u8]);
            put(format!("{z}\n"), &z.to_le_bytes());
        }
        for n in 0..vertices - 3 {
            let corners: Vec<u32> = if n % 3 == 0 {
                vec![n as u32, n as u32 + 1, n as u32 + 2, n as u32 + 3]
            } else if n % 11 == 0 {
                vec![n as u32, n as u32 + 1]
            } else {
                vec![n as u32 + 2, n as u32 + 1, n as u32]
            };
            put(format!("{} ", n % 5), &[(n % 5) as u8]);
            put(format!("{}", corners.len()), &[corners.len() as u8]);
            for corner in corners {
                put(format!(" {corner}"), &corner.to_le_bytes());
            }
            let quality = n as f32 / 3.0;
            put(format!(" {quality}\n"), &quality.to_le_bytes());
        }
        file
    }

    #[test]
    fn quick_readers_give_what_the_slow_one_gives() {
        for format in ["ascii", "binary_little_endian", "binary_big_endian"] {
            let file = big_file(format, 1000);
            let slow = parse_with(&file, false).unwrap();
            assert_eq!(slow.positions.len(), 1000);
            assert!(slow.triangles.len() > 1000);
            assert!(parse(&file).unwrap() == slow, "{format}");
            for end in [0, 1, 30, file.len() / 2, file.len() - 1] {
                assert_eq!(
                    parse(&file[..file.len() - end]).is_ok(),
                    parse_with(&file[..file.len() - end], false).is_ok(),
                    "{format} {end}"
                );
            }
        }
        // Pieces of any size give the same.
        let file = big_file("ascii", 300);
        let slow = parse_with(&file, false).unwrap();
        let text = &file[file.windows(11).position(|w| w == b"end_header\n").unwrap() + 11..];
        let elements = [
            Element {
                name: "vertex".into(),
                count: 300,
                properties: ["x", "y", "red", "z"]
                    .map(|name| (name.to_string(), Layout::One(Number::F32)))
                    .to_vec(),
            },
            Element {
                name: "face".into(),
                count: 297,
                properties: vec![
                    ("flag".into(), Layout::One(Number::U8)),
                    (
                        "vertex_indices".into(),
                        Layout::List(Number::U8, Number::U32),
                    ),
                    ("quality".into(), Layout::One(Number::F32)),
                ],
            },
        ];
        for size in [1, 5, 100, 1000, 1 << 20] {
            let mut quick = read_lines(&elements, text, size).unwrap();
            finish(&mut quick).unwrap();
            assert!(quick == slow, "{size}");
        }
    }

    #[test]
    fn quick_readers_hand_odd_files_to_the_slow_one() {
        let header = "ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\n\
            property float y\nproperty float z\nelement face 1\n\
            property list uchar int vertex_indices\nend_header\n";
        // Blank lines, records over several lines, no end of line, numbers like 1e0.
        for body in [
            "0 0 0\n\n1 0 0\n0 1 0\n3 0 1 2\n",
            "0 0 0 1 0 0\n0 1 0\n3 0 1 2\n",
            "0 0 0\n1 0 0\n0 1 0\n3 0 1 2",
            "0 0 0\n1e0 0 0\n0 1 0\n3.0 0 1 2.0\n",
            "0 0 0\r\n1 0 0\r\n0 1 0\r\n3 0 1 2\r\n\r\n",
            "0 0 0\n1 0 0\n0 1 0\n3 0 1 2\ntrailing text\n",
            "0 0 0\n1 0 0\n0 1\n3 0 1 2\n",
        ] {
            let file = format!("{header}{body}");
            assert_eq!(
                parse(file.as_bytes()).ok(),
                parse_with(file.as_bytes(), false).ok(),
                "{body:?}"
            );
        }
    }

    #[test]
    fn concave_faces_are_cut_to_cover_their_area_in_every_kind_of_file() {
        let text = "ply\nformat ascii 1.0\nelement vertex 5\nproperty float x\n\
            property float y\nproperty float z\nelement face 2\n\
            property list uchar int vertex_indices\nend_header\n\
            0 0 0\n4 0 0\n4 4 0\n2 1 0\n0 4 0\n5 0 1 2 3 4\n3 0 1 2\n";
        let ply = parse(text.as_bytes()).unwrap();
        assert_eq!(ply.triangles.len(), 4);
        assert_eq!(ply.triangles[3], [0, 1, 2]);
        let area: f32 = ply.triangles[..3]
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|n| ply.positions[n as usize]);
                ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])) / 2.0
            })
            .sum();
        assert_eq!(area, 10.0);
        assert_eq!(parse_with(text.as_bytes(), false).unwrap(), ply);
        // The binary readers do the same.
        for order in [false, true] {
            let name = if order { "big" } else { "little" };
            let mut file = format!(
                "ply\nformat binary_{name}_endian 1.0\nelement vertex 5\nproperty float x\n\
                property float y\nproperty float z\nelement face 2\n\
                property list uchar int vertex_indices\nend_header\n"
            )
            .into_bytes();
            let mut put = |bytes: &[u8]| {
                let mut bytes = bytes.to_vec();
                if order {
                    bytes.reverse();
                }
                file.extend(bytes);
            };
            for p in [
                [0.0_f32, 0.0, 0.0],
                [4.0, 0.0, 0.0],
                [4.0, 4.0, 0.0],
                [2.0, 1.0, 0.0],
                [0.0, 4.0, 0.0],
            ] {
                p.iter().for_each(|v| put(&v.to_le_bytes()));
            }
            for face in [&[0_i32, 1, 2, 3, 4][..], &[0, 1, 2]] {
                put(&[face.len() as u8]);
                face.iter().for_each(|v| put(&v.to_le_bytes()));
            }
            assert_eq!(parse(&file).unwrap(), ply, "{name}");
            assert_eq!(parse_with(&file, false).unwrap(), ply, "{name}");
        }
    }

    #[test]
    fn rejects_broken_files() {
        let header = "ply\nformat ascii 1.0\nelement vertex 99999999999\nproperty float x\n\
            property float y\nproperty float z\nend_header\n1 2 3\n";
        for file in [
            "",
            "ply\n",
            "solid\n",
            header,
            &header.replace("float z", "float w"),
        ] {
            assert!(parse(file.as_bytes()).is_err(), "{file}");
        }
        let face = "ply\nformat ascii 1.0\nelement face 1\n\
            property list uchar int vertex_index\nend_header\n3 0 -1 2\n";
        assert!(parse(face.as_bytes()).is_err());
    }

    #[test]
    fn skips_elements_without_properties_at_once() {
        let file = "ply\nformat ascii 1.0\nelement vertex 1\nproperty float x\n\
            property float y\nproperty float z\nelement empty 1000000000000000000\n\
            end_header\n1 2 3\n";
        assert_eq!(parse(file.as_bytes()).unwrap().positions, [[1.0, 2.0, 3.0]]);
    }
}
