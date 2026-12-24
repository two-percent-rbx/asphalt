//! The node tree of a binary FBX, read and written so that whatever isn't
//! changed keeps its bytes. Properties stay encoded until they're asked for.

use anyhow::{Context, bail, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use std::{
    borrow::Cow,
    io::{Read, Write},
};

const MAGIC: &[u8] = b"Kaydara FBX Binary  \x00";
const HEADER_LEN: usize = 27;
/// The first version whose node offsets are 64-bit.
const WIDE_VERSION: u32 = 7500;
/// How deep nodes may nest. Real files nest a handful deep.
const MAX_DEPTH: usize = 64;
const FOOTER_ID_LEN: usize = 16;
const FOOTER_MAGIC: &[u8; 16] = b"\xf8\x5a\x8c\x6a\xde\xf5\xd9\x7e\xec\xe9\x0c\xe3\x75\x8f\x29\x0b";
/// Arrays of more bytes than this are compressed, as Blender does.
const COMPRESS_OVER: usize = 128;

pub struct Document<'a> {
    header: &'a [u8],
    version: u32,
    pub nodes: Vec<Node<'a>>,
    /// The id the footer starts with, which goes with the file's id
    footer_id: &'a [u8],
}

pub struct Node<'a> {
    pub name: Cow<'a, [u8]>,
    pub props: Vec<Property<'a>>,
    pub children: Vec<Node<'a>>,
    /// Whether an empty record follows its children, as it can with none
    has_end: bool,
}

/// A property as the file has it, from its type code on.
#[derive(Clone)]
pub struct Property<'a>(Cow<'a, [u8]>);

impl Property<'_> {
    pub fn f64(value: f64) -> Self {
        let mut bytes = vec![b'D'];
        bytes.extend(value.to_le_bytes());
        Self(bytes.into())
    }

    pub fn string(value: &str) -> Self {
        let mut bytes = vec![b'S'];
        bytes.extend((value.len() as u32).to_le_bytes());
        bytes.extend(value.as_bytes());
        Self(bytes.into())
    }

    pub fn as_i64(&self) -> Option<i64> {
        let value = &self.0[1..];
        Some(match self.0[0] {
            b'C' => value[0].into(),
            b'Y' => i16::from_le_bytes(value.try_into().ok()?).into(),
            b'I' => i32::from_le_bytes(value.try_into().ok()?).into(),
            b'L' => i64::from_le_bytes(value.try_into().ok()?),
            _ => return None,
        })
    }

    pub fn as_f64(&self) -> Option<f64> {
        let value = &self.0[1..];
        match self.0[0] {
            b'F' => Some(f32::from_le_bytes(value.try_into().ok()?).into()),
            b'D' => Some(f64::from_le_bytes(value.try_into().ok()?)),
            _ => self.as_i64().map(|value| value as f64),
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        matches!(self.0[0], b'S' | b'R').then(|| &self.0[5..])
    }

    /// The numbers of an array of f32 or f64, or `None` for anything else.
    pub fn numbers(&self) -> anyhow::Result<Option<Vec<f64>>> {
        let width = match self.0[0] {
            b'f' => 4,
            b'd' => 8,
            _ => return Ok(None),
        };
        let bytes = self.array_bytes(width)?;
        Ok(Some(if width == 4 {
            let (values, _) = bytes.as_chunks::<4>();
            values
                .iter()
                .map(|v| f32::from_le_bytes(*v).into())
                .collect()
        } else {
            let (values, _) = bytes.as_chunks::<8>();
            values.iter().map(|v| f64::from_le_bytes(*v)).collect()
        }))
    }

    /// The numbers of an array of i32, or `None` for anything else.
    pub fn indices(&self) -> anyhow::Result<Option<Vec<i32>>> {
        if self.0[0] != b'i' {
            return Ok(None);
        }
        let bytes = self.array_bytes(4)?;
        let (values, _) = bytes.as_chunks::<4>();
        Ok(Some(
            values.iter().map(|v| i32::from_le_bytes(*v)).collect(),
        ))
    }

    /// An array's bytes, decompressed, of values of `width` bytes each.
    fn array_bytes(&self, width: usize) -> anyhow::Result<Cow<'_, [u8]>> {
        let field = |at: usize| u32::from_le_bytes(self.0[at..at + 4].try_into().unwrap());
        let len = field(1) as usize * width;
        let stored = &self.0[13..];
        let bytes: Cow<[u8]> = match field(5) {
            0 => stored.into(),
            1 => {
                let mut bytes = Vec::new();
                ZlibDecoder::new(stored)
                    .take(len as u64 + 1)
                    .read_to_end(&mut bytes)
                    .context("Failed to decompress an FBX array")?;
                bytes.into()
            }
            other => bail!("Unknown FBX array encoding {other}"),
        };
        ensure!(bytes.len() == len, "An FBX array isn't as long as it says");
        Ok(bytes)
    }

    /// Replaces an array's numbers, keeping whether they're f32 or f64.
    pub fn set_numbers(&mut self, values: &[f64]) -> anyhow::Result<()> {
        let code = self.0[0];
        let bytes: Vec<u8> = match code {
            b'f' => values
                .iter()
                .flat_map(|value| (*value as f32).to_le_bytes())
                .collect(),
            _ => values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect(),
        };
        let (encoding, stored) = if bytes.len() > COMPRESS_OVER {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&bytes)?;
            (1u32, encoder.finish()?)
        } else {
            (0, bytes)
        };
        let mut property = vec![code];
        property.extend(u32::try_from(values.len())?.to_le_bytes());
        property.extend(encoding.to_le_bytes());
        property.extend(u32::try_from(stored.len())?.to_le_bytes());
        property.extend(stored);
        self.0 = property.into();
        Ok(())
    }
}

impl<'a> Node<'a> {
    pub fn new(name: &'static str, props: Vec<Property<'a>>) -> Self {
        Self {
            name: name.as_bytes().into(),
            props,
            children: Vec::new(),
            has_end: false,
        }
    }

    pub fn child(&self, name: &str) -> Option<&Node<'a>> {
        self.children_named(name).next()
    }

    pub fn child_mut(&mut self, name: &str) -> Option<&mut Node<'a>> {
        self.children
            .iter_mut()
            .find(|child| *child.name == *name.as_bytes())
    }

    pub fn children_named(&self, name: &str) -> impl Iterator<Item = &Node<'a>> {
        self.children
            .iter()
            .filter(move |child| *child.name == *name.as_bytes())
    }
}

impl<'a> Document<'a> {
    pub fn read(data: &'a [u8]) -> anyhow::Result<Self> {
        ensure!(
            data.starts_with(MAGIC) && data.len() >= HEADER_LEN,
            "Not a binary FBX file"
        );
        let version = u32::from_le_bytes(data[23..HEADER_LEN].try_into()?);
        let mut cursor = Cursor {
            data,
            pos: HEADER_LEN,
            is_wide: version >= WIDE_VERSION,
        };
        let mut nodes = Vec::new();
        while let Some(node) = cursor.node(0)? {
            nodes.push(node);
        }
        Ok(Self {
            header: &data[..HEADER_LEN],
            version,
            nodes,
            footer_id: cursor
                .take(FOOTER_ID_LEN)
                .context("The FBX has no footer")?,
        })
    }

    pub fn node(&self, name: &str) -> Option<&Node<'a>> {
        self.nodes
            .iter()
            .find(|node| *node.name == *name.as_bytes())
    }

    pub fn node_mut(&mut self, name: &str) -> Option<&mut Node<'a>> {
        self.nodes
            .iter_mut()
            .find(|node| *node.name == *name.as_bytes())
    }

    pub fn write(&self) -> anyhow::Result<Vec<u8>> {
        let is_wide = self.version >= WIDE_VERSION;
        let mut out = self.header.to_vec();
        for node in &self.nodes {
            node.write(&mut out, is_wide)?;
        }
        out.extend(end_record(is_wide));

        out.extend(self.footer_id);
        out.extend([0; 4]);
        // Padding to the next 16 bytes, a whole 16 when already there.
        let padding = 16 - out.len() % 16;
        out.extend(std::iter::repeat_n(0, padding));
        out.extend(self.version.to_le_bytes());
        out.extend([0; 120]);
        out.extend(FOOTER_MAGIC);
        Ok(out)
    }
}

fn end_record(is_wide: bool) -> &'static [u8] {
    if is_wide { &[0; 25] } else { &[0; 13] }
}

impl Node<'_> {
    fn write(&self, out: &mut Vec<u8>, is_wide: bool) -> anyhow::Result<()> {
        let start = out.len();
        let width = if is_wide { 8 } else { 4 };
        out.extend(std::iter::repeat_n(0, width * 3));
        out.push(u8::try_from(self.name.len())?);
        out.extend(&*self.name);
        let props_start = out.len();
        for property in &self.props {
            out.extend(&*property.0);
        }
        let props_len = out.len() - props_start;
        for child in &self.children {
            child.write(out, is_wide)?;
        }
        if self.has_end || !self.children.is_empty() {
            out.extend(end_record(is_wide));
        }
        for (index, value) in [out.len(), self.props.len(), props_len]
            .into_iter()
            .enumerate()
        {
            let at = start + index * width;
            if is_wide {
                out[at..at + width].copy_from_slice(&(value as u64).to_le_bytes());
            } else {
                let value = u32::try_from(value).context("The FBX is over 4 GB")?;
                out[at..at + width].copy_from_slice(&value.to_le_bytes());
            }
        }
        Ok(())
    }
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
    is_wide: bool,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> anyhow::Result<&'a [u8]> {
        let bytes = self
            .pos
            .checked_add(len)
            .and_then(|end| self.data.get(self.pos..end))
            .context("The FBX is truncated")?;
        self.pos += len;
        Ok(bytes)
    }

    fn u32(&mut self) -> anyhow::Result<usize> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?).try_into()?)
    }

    fn offset(&mut self) -> anyhow::Result<usize> {
        if self.is_wide {
            Ok(u64::from_le_bytes(self.take(8)?.try_into()?).try_into()?)
        } else {
            self.u32()
        }
    }

    /// Reads a node, or `None` at the empty record that ends a list.
    fn node(&mut self, depth: usize) -> anyhow::Result<Option<Node<'a>>> {
        ensure!(depth <= MAX_DEPTH, "The FBX's nodes nest too deep");
        let end = self.offset()?;
        let prop_count = self.offset()?;
        let _props_len = self.offset()?;
        let name_len = self.take(1)?[0];
        if end == 0 {
            return Ok(None);
        }
        let name = self.take(name_len.into())?;

        let mut props = Vec::new();
        for _ in 0..prop_count {
            props.push(self.property()?);
        }
        let mut children = Vec::new();
        let mut has_end = false;
        while self.pos < end && !has_end {
            match self.node(depth + 1)? {
                Some(child) => children.push(child),
                None => has_end = true,
            }
        }
        ensure!(
            self.pos == end,
            "The FBX's node {} doesn't end where it says",
            String::from_utf8_lossy(name)
        );
        Ok(Some(Node {
            name: name.into(),
            props,
            children,
            has_end,
        }))
    }

    fn property(&mut self) -> anyhow::Result<Property<'a>> {
        let start = self.pos;
        let len = match self.take(1)?[0] {
            b'C' => 1,
            b'Y' => 2,
            b'I' | b'F' => 4,
            b'L' | b'D' => 8,
            b'S' | b'R' => self.u32()?,
            b'b' | b'i' | b'l' | b'f' | b'd' => {
                self.take(8)?;
                self.u32()?
            }
            other => bail!("Unknown FBX property type {:?}", char::from(other)),
        };
        self.take(len)?;
        Ok(Property(self.data[start..self.pos].into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_bytes_it_read() {
        for data in [
            include_bytes!("../tests/assets/fbx/rigged_watch.fbx").as_slice(),
            include_bytes!("../tests/assets/fbx/prime.fbx"),
        ] {
            assert!(Document::read(data).unwrap().write().unwrap() == data);
        }
    }

    #[test]
    fn writes_64_bit_offsets_from_version_7500() {
        let mut data = include_bytes!("../tests/assets/fbx/rigged_watch.fbx").to_vec();
        let mut document = Document::read(&data).unwrap();
        document.version = 7500;
        let mut wide = document.write().unwrap();
        wide[23..HEADER_LEN].copy_from_slice(&7500u32.to_le_bytes());
        assert!(rbx_fbx::fbx_to_model(&wide, "watch").is_ok());

        let mut document = Document::read(&wide).unwrap();
        assert!(document.write().unwrap() == wide);
        document.version = 7400;
        let mut narrow = document.write().unwrap();
        narrow[23..HEADER_LEN].copy_from_slice(&data[23..HEADER_LEN]);
        assert!(narrow == data);

        data.truncate(data.len() / 2);
        assert!(Document::read(&data).is_err());
    }

    #[test]
    fn replaces_the_numbers_of_an_array() {
        for (code, count) in [(b'f', 3), (b'f', 300), (b'd', 3), (b'd', 300)] {
            let mut property = Property(vec![code].into());
            let values: Vec<f64> = (0..count).map(f64::from).collect();
            property.set_numbers(&values).unwrap();
            assert_eq!(property.numbers().unwrap(), Some(values));
        }
    }
}
