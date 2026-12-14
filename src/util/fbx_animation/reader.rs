//! A reader for the node tree of a binary FBX file.
//!
//! Only binary FBX 7100 to 7700 is read. Versions 7500 and up use 64-bit node
//! offsets, and array properties may be zlib-compressed.

use anyhow::{Context, bail, ensure};
use flate2::read::ZlibDecoder;
use std::io::Read;

const MAGIC: &[u8] = b"Kaydara FBX Binary  \x00";
const HEADER_LEN: usize = 27;
/// How deep nodes may nest. Real files nest a handful deep.
const MAX_DEPTH: usize = 64;
/// zlib's best ratio is about 1032 to 1, so an array that claims to inflate
/// past this is malformed.
const MAX_INFLATE_RATIO: usize = 1100;

#[derive(Debug)]
pub struct Node {
    pub name: String,
    pub props: Vec<Property>,
    pub children: Vec<Node>,
}

#[derive(Debug)]
pub enum Property {
    Bool(bool),
    I16(i16),
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    String(Vec<u8>),
    Raw(Vec<u8>),
    /// A bool array, which nothing here reads.
    BoolArray,
    I32Array(Vec<i32>),
    I64Array(Vec<i64>),
    F32Array(Vec<f32>),
    F64Array(Vec<f64>),
}

impl Property {
    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Property::Bool(value) => Some(value.into()),
            Property::I16(value) => Some(value.into()),
            Property::I32(value) => Some(value.into()),
            Property::I64(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Property::F32(value) => Some(value.into()),
            Property::F64(value) => Some(value),
            _ => self.as_i64().map(|value| value as f64),
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Property::String(bytes) | Property::Raw(bytes) => Some(bytes),
            _ => None,
        }
    }
}

impl Node {
    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|child| child.name == name)
    }

    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
        self.children.iter().filter(move |child| child.name == name)
    }
}

/// Reads the top-level nodes of a binary FBX file.
pub fn read(data: &[u8]) -> anyhow::Result<Vec<Node>> {
    if !data.starts_with(MAGIC) {
        if data.starts_with(b"; FBX") {
            bail!("ASCII FBX is not supported, export it as binary");
        }
        bail!("Not a binary FBX file");
    }
    ensure!(data.len() >= HEADER_LEN, "FBX header is truncated");

    let version = u32::from_le_bytes(data[23..27].try_into().unwrap());
    ensure!(
        (7100..=7700).contains(&version),
        "FBX version {version} is not supported (7100 to 7700 are)"
    );

    let mut cursor = Cursor {
        data,
        pos: HEADER_LEN,
        is_wide: version >= 7500,
    };

    let mut nodes = Vec::new();
    while let Some(node) = cursor.read_node(0, data.len())? {
        nodes.push(node);
    }

    Ok(nodes)
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
    is_wide: bool,
}

impl Cursor<'_> {
    fn take(&mut self, len: usize) -> anyhow::Result<&[u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.data.len())
            .context("FBX file is truncated")?;
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> anyhow::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> anyhow::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> anyhow::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn offset(&mut self) -> anyhow::Result<u64> {
        if self.is_wide {
            self.u64()
        } else {
            self.u32().map(u64::from)
        }
    }

    /// Reads a node record that ends by `parent_end`, or `None` at the null
    /// record that ends a list.
    fn read_node(&mut self, depth: usize, parent_end: usize) -> anyhow::Result<Option<Node>> {
        ensure!(depth <= MAX_DEPTH, "FBX nodes nest too deep");

        let end_offset = self.offset()?;
        let prop_count = self.offset()?;
        let _prop_list_len = self.offset()?;
        let name_len = self.u8()?;

        if end_offset == 0 {
            return Ok(None);
        }

        let name = String::from_utf8_lossy(self.take(name_len.into())?).into_owned();

        // Every node ends after its own header, so reading always moves on.
        let end_offset = usize::try_from(end_offset)?;
        ensure!(
            end_offset >= self.pos && end_offset <= parent_end,
            "FBX node {name:?} ends outside its parent"
        );

        let mut props = Vec::new();
        for _ in 0..prop_count {
            props.push(self.read_property()?);
        }
        ensure!(
            self.pos <= end_offset,
            "FBX node {name:?}'s properties run past its end"
        );

        let mut children = Vec::new();
        while self.pos < end_offset {
            match self.read_node(depth + 1, end_offset)? {
                Some(child) => children.push(child),
                None => break,
            }
        }
        self.pos = end_offset;

        Ok(Some(Node {
            name,
            props,
            children,
        }))
    }

    fn read_property(&mut self) -> anyhow::Result<Property> {
        let type_code = self.u8()?;
        Ok(match type_code {
            b'C' => Property::Bool(self.u8()? != 0),
            b'Y' => Property::I16(i16::from_le_bytes(self.take(2)?.try_into().unwrap())),
            b'I' => Property::I32(i32::from_le_bytes(self.take(4)?.try_into().unwrap())),
            b'L' => Property::I64(i64::from_le_bytes(self.take(8)?.try_into().unwrap())),
            b'F' => Property::F32(f32::from_le_bytes(self.take(4)?.try_into().unwrap())),
            b'D' => Property::F64(f64::from_le_bytes(self.take(8)?.try_into().unwrap())),
            b'S' | b'R' => {
                let len = self.u32()?;
                let bytes = self.take(usize::try_from(len)?)?.to_vec();
                if type_code == b'S' {
                    Property::String(bytes)
                } else {
                    Property::Raw(bytes)
                }
            }
            b'b' => {
                self.read_array(1, |_| ())?;
                Property::BoolArray
            }
            b'i' => Property::I32Array(
                self.read_array(4, |bytes| i32::from_le_bytes(bytes.try_into().unwrap()))?,
            ),
            b'l' => Property::I64Array(
                self.read_array(8, |bytes| i64::from_le_bytes(bytes.try_into().unwrap()))?,
            ),
            b'f' => Property::F32Array(
                self.read_array(4, |bytes| f32::from_le_bytes(bytes.try_into().unwrap()))?,
            ),
            b'd' => Property::F64Array(
                self.read_array(8, |bytes| f64::from_le_bytes(bytes.try_into().unwrap()))?,
            ),
            other => bail!("Unknown FBX property type {:?}", other as char),
        })
    }

    fn read_array<T>(
        &mut self,
        element_len: usize,
        decode: impl Fn(&[u8]) -> T,
    ) -> anyhow::Result<Vec<T>> {
        let len = usize::try_from(self.u32()?)?;
        let encoding = self.u32()?;
        let stored_len = usize::try_from(self.u32()?)?;
        let stored = self.take(stored_len)?;
        let byte_len = len
            .checked_mul(element_len)
            .context("FBX array is too long")?;

        let bytes = match encoding {
            0 => stored.to_vec(),
            1 => {
                ensure!(
                    byte_len <= stored_len.saturating_mul(MAX_INFLATE_RATIO),
                    "FBX array claims to inflate {stored_len} bytes to {byte_len}"
                );
                let mut bytes = Vec::with_capacity(byte_len.min(stored_len.saturating_mul(4)));
                ZlibDecoder::new(stored)
                    .take(byte_len as u64 + 1)
                    .read_to_end(&mut bytes)
                    .context("Failed to decompress an FBX array")?;
                bytes
            }
            other => bail!("Unknown FBX array encoding {other}"),
        };
        ensure!(
            bytes.len() == byte_len,
            "FBX array holds {} bytes, expected {byte_len}",
            bytes.len()
        );

        Ok(bytes.chunks_exact(element_len).map(decode).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Vec<u8> {
        let mut data = MAGIC.to_vec();
        data.extend_from_slice(&[0x1a, 0x00]);
        data.extend_from_slice(&7400u32.to_le_bytes());
        data
    }

    const NULL_RECORD: [u8; 13] = [0; 13];

    /// Starts a 32-bit node record and returns where its end offset goes.
    fn begin_node(data: &mut Vec<u8>, name: &[u8], prop_count: u32) -> usize {
        let start = data.len();
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&prop_count.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.push(name.len() as u8);
        data.extend_from_slice(name);
        start
    }

    fn set_end(data: &mut [u8], start: usize, end: usize) {
        data[start..start + 4].copy_from_slice(&(end as u32).to_le_bytes());
    }

    #[test]
    fn reads_nested_nodes() {
        let mut data = header();
        let parent = begin_node(&mut data, b"P", 0);
        let child = begin_node(&mut data, b"C", 0);
        let end = data.len();
        set_end(&mut data, child, end);
        data.extend_from_slice(&NULL_RECORD);
        let end = data.len();
        set_end(&mut data, parent, end);
        data.extend_from_slice(&NULL_RECORD);

        let nodes = read(&data).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].children[0].name, "C");
    }

    #[test]
    fn rejects_a_node_ending_before_its_header() {
        let mut data = header();
        let node = begin_node(&mut data, b"A", 0);
        set_end(&mut data, node, HEADER_LEN);
        data.extend_from_slice(&NULL_RECORD);
        assert!(read(&data).is_err());
    }

    #[test]
    fn rejects_a_child_ending_past_its_parent() {
        let mut data = header();
        let parent = begin_node(&mut data, b"P", 0);
        let child = begin_node(&mut data, b"C", 0);
        set_end(&mut data, child, 10_000);
        data.extend_from_slice(&NULL_RECORD);
        let end = data.len();
        set_end(&mut data, parent, end);
        data.extend_from_slice(&[0; 10_000]);
        assert!(read(&data).is_err());
    }

    #[test]
    fn rejects_deep_nesting() {
        let mut data = header();
        let starts: Vec<usize> = (0..MAX_DEPTH + 10)
            .map(|_| begin_node(&mut data, b"N", 0))
            .collect();
        for start in starts.into_iter().rev() {
            data.extend_from_slice(&NULL_RECORD);
            let end = data.len();
            set_end(&mut data, start, end);
        }
        data.extend_from_slice(&NULL_RECORD);
        let error = read(&data).unwrap_err();
        assert!(error.to_string().contains("too deep"), "{error}");
    }

    #[test]
    fn rejects_an_array_inflating_past_its_ratio() {
        let mut data = header();
        let node = begin_node(&mut data, b"A", 1);
        data.push(b'd');
        data.extend_from_slice(&u32::MAX.to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&4u32.to_le_bytes());
        data.extend_from_slice(&[0; 4]);
        let end = data.len();
        set_end(&mut data, node, end);
        data.extend_from_slice(&NULL_RECORD);
        let error = read(&data).unwrap_err();
        assert!(format!("{error:?}").contains("inflate"), "{error:?}");
    }
}
