//! Reads the vertices and faces of PLY files, in text or binary form.

use anyhow::{Context, Result, bail};

/// Vertex positions and the corners of every polygon.
#[derive(Debug, Default, PartialEq)]
pub struct Ply {
    pub positions: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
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
            let text = std::str::from_utf8(rest).context("The PLY file is not valid text.")?;
            read(&elements, Text(text.split_ascii_whitespace()), rest.len())
        }
        "binary_little_endian" => read(&elements, Binary::<false>(rest), rest.len()),
        "binary_big_endian" => read(&elements, Binary::<true>(rest), rest.len()),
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
                                fan(&mut values, *length, *item, &mut ply.triangles)?;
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

/// Splits a polygon into triangles around its first corner.
fn fan(
    values: &mut impl Values,
    length: Number,
    item: Number,
    triangles: &mut Vec<[u32; 3]>,
) -> Result<()> {
    let count = values.next(length)? as usize;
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
