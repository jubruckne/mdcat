//! m4tensor version 3 containers. All offsets are absolute and axes are row-major.
use super::{map_model, tensor_format, Encoding, TensorData};
use crate::grouped_integer;
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::{collections::HashSet, fmt::Write, path::Path, sync::Arc};
use xxhash_rust::xxh3::Xxh3;

mod grids;
mod native;
pub(super) mod packed;
pub(super) use native::Native;

/// Select the m4 container by extension.
pub fn matches(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ttt"))
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (bytes, rest) = self
            .0
            .split_at_checked(n)
            .context("Truncated m4tensor header")?;
        self.0 = rest;
        Ok(bytes)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into()?)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn string(&mut self) -> Result<&'a str> {
        let n = self.byte()?;
        Ok(std::str::from_utf8(self.take(n.into())?)?)
    }
}

// m4 datatype.h assigns its own IDs, independent of GGML.
fn layout(id: u8, name: &str) -> Result<Encoding> {
    use Encoding::{Native as Custom, M4};
    let (expected, layout) = match id {
        0..=6 | 18..=38 => {
            let kind = match id {
                0 => 0,
                1 => 1,
                2 => 30,
                3..=6 => u32::from(id) + 21,
                _ => [
                    8, 2, 3, 6, 7, 10, 11, 12, 13, 14, 29, 19, 16, 17, 22, 18, 21, 20, 23, 39, 40,
                ][usize::from(id - 18)],
            };
            (tensor_format(kind).unwrap().0, M4(kind))
        }
        7 => ("u8", Custom(Native::Unsigned(1))),
        8 => ("u16", Custom(Native::Unsigned(2))),
        9 => ("u32", Custom(Native::Unsigned(4))),
        10 => ("u64", Custom(Native::Unsigned(8))),
        11 => ("f8_e4m3", Custom(Native::Float8(3))),
        12 => ("f8_e5m2", Custom(Native::Float8(2))),
        13 => ("f8_e3m4", Custom(Native::Float8(4))),
        14 => ("f8_e2m5", Custom(Native::Float8(5))),
        15 => ("hifloat8", Custom(Native::HiFloat)),
        16 => ("posit8_es1", Custom(Native::Posit(1))),
        17 => ("posit8_es2", Custom(Native::Posit(2))),
        39 => ("qx3_0", Custom(Native::Qx30)),
        40 => ("qx3_1", Custom(Native::Qx31)),
        41 => ("qx3_1_128", Custom(Native::Qx31_128)),
        42 => ("qx3_0_128", Custom(Native::Qx30_128)),
        43 => ("qx2_0", Custom(Native::Qx20)),
        44 => ("qx2_1", Custom(Native::Qx21)),
        _ => anyhow::bail!("Unknown m4 datatype {id} ({name})"),
    };
    ensure!(
        name == expected.to_ascii_lowercase(),
        "Invalid m4 datatype {id} ({name})"
    );
    Ok(layout)
}

struct Tensor<'a> {
    kind: &'a str,
    layout: Encoding,
    axes: Vec<&'a str>,
    shape: Vec<u64>,
    elements: u64,
}
struct Entry<'a> {
    name: &'a str,
    tensor: Option<Tensor<'a>>,
    offset: usize,
    len: usize,
    hash: u128,
}
fn header_id(bytes: &[u8]) -> u128 {
    let mut hash = Xxh3::new();
    hash.update(&bytes[..20]);
    hash.update(&bytes[36..]);
    hash.digest128()
}
fn entries(bytes: &[u8]) -> Result<Vec<Entry<'_>>> {
    let mut r = Reader(bytes);
    ensure!(r.take(8)? == b"m4tensor", "Invalid m4tensor magic");
    let version = u32::from_le_bytes(r.array()?);
    ensure!(version == 3, "Unsupported m4tensor version {version}");
    let size = u32::from_le_bytes(r.array()?) as usize;
    let count = u32::from_le_bytes(r.array()?);
    let id = u128::from_be_bytes(r.array()?);
    r.0 = bytes
        .get(36..size)
        .context("Invalid m4tensor header size")?;
    ensure!(
        header_id(&bytes[..size]) == id,
        "Invalid m4tensor header ID"
    );
    let mut names = HashSet::new();
    let mut entries = Vec::new();
    let mut end = size;
    for _ in 0..count {
        let tag = r.byte()?;
        ensure!(tag <= 1, "Unknown m4 entry kind {tag}");
        let n = u16::from_le_bytes(r.array()?);
        let name = std::str::from_utf8(r.take(n.into())?)?;
        ensure!(names.insert(name), "Duplicate m4 entry {name}");
        let tensor = if tag == 0 {
            let id = r.byte()?;
            let kind = r.string()?;
            let layout = layout(id, kind)?;
            let mut axes = Vec::new();
            let mut shape = Vec::new();
            let mut elements = 1u64;
            for _ in 0..r.byte()? {
                axes.push(r.string()?);
                let dim = u64::from_le_bytes(r.array()?);
                elements = elements.checked_mul(dim).context("Tensor shape overflow")?;
                shape.push(dim);
            }
            Some(Tensor {
                kind,
                layout,
                axes,
                shape,
                elements,
            })
        } else {
            None
        };
        let offset = usize::try_from(u64::from_le_bytes(r.array()?))?;
        let len = usize::try_from(u64::from_le_bytes(r.array()?))?;
        let hash = u128::from_be_bytes(r.array()?);
        ensure!(
            offset >= end && offset.is_multiple_of(16),
            "Invalid offset for {name}"
        );
        end = offset.checked_add(len).context("m4 entry range overflow")?;
        ensure!(end <= bytes.len(), "Truncated m4 entry {name}");
        if let Some(t) = &tensor {
            let (block, width) = match t.layout {
                Encoding::M4(k) | Encoding::Gguf(k) => {
                    let (_, b, w) = tensor_format(k).unwrap();
                    (b, w)
                }
                Encoding::Native(k) => k.layout(),
            };
            ensure!(
                t.shape.last().copied().unwrap_or(1).is_multiple_of(block)
                    && (t.elements / block).checked_mul(width) == Some(len as u64),
                "Invalid storage size for {name}"
            );
        }
        entries.push(Entry {
            name,
            tensor,
            offset,
            len,
            hash,
        });
    }
    ensure!(r.0.is_empty(), "Unexpected bytes in m4tensor header");
    Ok(entries)
}

pub(super) fn open(mapping: Arc<memmap2::Mmap>, index: usize) -> Result<TensorData> {
    let entry = entries(&mapping)?
        .into_iter()
        .filter(|e| e.tensor.is_some())
        .nth(index)
        .context("Tensor index out of range")?;
    let t = entry.tensor.unwrap();
    ensure!(t.elements > 0, "Tensor is empty");
    Ok(TensorData {
        name: entry.name.into(),
        shape: t.shape,
        kind: t.kind.into(),
        offset: entry.offset,
        elements: t.elements,
        little: true,
        encoding: t.layout,
        mapping,
    })
}

/// An embedded file and its byte range. Large or binary entries stay on disk.
pub struct Embedded {
    /// Entry label, never interpreted as a filesystem path.
    pub name: String,
    /// Absolute start of the file.
    pub offset: usize,
    /// Length in bytes.
    pub len: usize,
    /// Text when suitable for in-memory viewing.
    pub text: Option<String>,
}
/// Load one embedded entry by file index.
pub fn embedded(path: &Path, index: usize) -> Result<Embedded> {
    let mapping = map_model(path)?;
    let e = entries(&mapping)?
        .into_iter()
        .filter(|e| e.tensor.is_none())
        .nth(index)
        .context("Embedded file index out of range")?;
    let data = &mapping[e.offset..e.offset + e.len];
    let text = if e.len <= 32 * 1024 * 1024 && !data.iter().any(|b| matches!(b, 0..=8 | 14..=31)) {
        std::str::from_utf8(data).ok().map(str::to_owned)
    } else {
        None
    };
    Ok(Embedded {
        name: e.name.into(),
        offset: e.offset,
        len: e.len,
        text,
    })
}

pub(super) fn render(bytes: &[u8]) -> Result<String> {
    let entries = entries(bytes)?;
    let mut files = Vec::new();
    let mut tensors = Vec::new();
    let mut out = String::new();
    for file in [true, false] {
        for e in entries.iter().filter(|e| e.tensor.is_none() == file) {
            let name = e
                .name
                .replace('\\', "\\\\")
                .replace('|', "\\|")
                .replace('[', "\\[")
                .replace(']', "\\]")
                .replace(char::is_control, " ");
            let mut info = json!({
                "name": e.name, "offset": e.offset, "bytes": e.len,
                "hash": format!("{:032x}", e.hash),
            });
            let size = grouped_integer(e.len as u64);
            if let Some(t) = &e.tensor {
                if tensors.is_empty() {
                    out.push_str(
                        "| Tensor | Shape | Type | Size (bytes) |\n| --- | ---: | --- | ---: |\n",
                    );
                }
                let shape = if t.shape.is_empty() {
                    "scalar".to_owned()
                } else {
                    t.shape
                        .iter()
                        .map(u64::to_string)
                        .collect::<Vec<_>>()
                        .join(" × ")
                };
                writeln!(
                    out,
                    "| [{name}](mdcat-tensor:{}) | {shape} | {} | {size} |",
                    tensors.len(),
                    t.kind
                )?;
                info["axes"] = json!(t.axes);
                info["shape"] = json!(t.shape);
                info["datatype"] = json!(t.kind);
                tensors.push(info);
            } else {
                if files.is_empty() {
                    out.push_str("| Embedded file | Size (bytes) |\n| --- | ---: |\n");
                }
                writeln!(out, "| [{name}](mdcat-embedded:{}) | {size} |", files.len())?;
                files.push(info);
            }
        }
        if file && !files.is_empty() {
            out.push('\n');
        }
    }
    let metadata = json!({
        "format": "m4tensor", "version": 3,
        "id": format!("{:032x}", u128::from_be_bytes(bytes[20..36].try_into()?)),
        "header_bytes": u32::from_le_bytes(bytes[12..16].try_into()?),
        "entry_count": entries.len(), "files": files, "tensors": tensors,
    });
    writeln!(
        out,
        "\n## Metadata\n\n```json\n{}\n```",
        serde_json::to_string_pretty(&metadata)?
    )?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_m4_reference_for_every_datatype() -> Result<()> {
        // m4 encoded sin(i * 0.71) * 3.2 as 2 × 256 values for each datatype
        // in ID order. The digest covers m4's decoded little-endian f32 values.
        let path = Path::new("tests/fixtures/m4-datatypes.ttt");
        let (_, overview) = crate::read_input(path.to_str().unwrap())?;
        assert_eq!(overview.matches("mdcat-tensor:").count(), 45);
        assert!(overview.contains("2 × 256 | qx3_1_128 | 224"));
        assert!(overview.contains("\"columns\""));
        let mut digest = Xxh3::new();
        for index in 0..45 {
            let t = TensorData::open(path, index)?;
            assert_eq!(t.shape, [2, 256]);
            assert_eq!(t.kind, t.name);
            for i in 0..512 {
                let v = t.number(i)? as f32;
                digest.update(&if v == 0. { 0f32 } else { v }.to_le_bytes());
            }
            assert!(t.value(512).is_err());
        }
        assert_eq!(digest.digest128(), 0x94231ebe170af466d7160c2063af2ce1);
        assert!(TensorData::open(path, 45).is_err());
        Ok(())
    }

    #[test]
    fn rejects_damaged_headers_and_invalid_ranges() {
        let bytes = include_bytes!("../../tests/fixtures/m4-scalar.TTT");
        for n in 0..bytes.len() {
            assert!(entries(&bytes[..n]).is_err());
        }
        // m4 wrote a scalar followed by config.json. Recompute the header ID
        // to exercise field validation independently of the checksum.
        for (pos, value) in [
            (0, 0),
            (8, 2),
            (36, 2),
            (45, 1),
            (51, 145),
            (51, 16),
            (59, 8),
            (97, 144),
        ] {
            let mut data = *bytes;
            data[pos] = value;
            let id = header_id(&data[..129]);
            data[20..36].copy_from_slice(&id.to_be_bytes());
            assert!(entries(&data).is_err(), "byte {pos}");
        }
        let mut data = *bytes;
        data[20] ^= 1;
        assert!(entries(&data).is_err());
    }
}
