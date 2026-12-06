//! Read GGUF metadata and tensor descriptors without loading tensor payloads.
use anyhow::{Context, Result};
use std::{fs::File, path::Path, sync::Arc};

mod header;

use header::Header;

#[allow(unsafe_code)]
fn open_model(path: &Path) -> Result<(Header, Arc<memmap2::Mmap>)> {
    let file =
        File::open(path).with_context(|| format!("Could not open GGUF file {}", path.display()))?;
    // As with tensor payloads, the file must remain unchanged while mapped.
    let mapping = Arc::new(unsafe { memmap2::Mmap::map(&file) }.context("Failed to map GGUF")?);
    let header = Header::read(&mapping).context("Failed to read GGUF")?;
    Ok((header, mapping))
}

/// Render GGUF metadata and tensor descriptors as Markdown.
pub fn render(path: &Path) -> Result<String> {
    let (model, _) = open_model(path)?;
    let mut out =
        String::from("| Tensor | Shape | Type | Size (bytes) |\n| --- | ---: | --- | ---: |\n");
    for (index, tensor) in model.tensors.iter().enumerate() {
        let name = tensor
            .name
            .replace('\\', "\\\\")
            .replace('|', "\\|")
            .replace(['\n', '\r'], " ");
        let shape = tensor
            .shape
            .iter()
            .rev()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" × ");
        let (kind, size) = match tensor_format(tensor.kind) {
            Some((name, block, bytes)) => (
                name.to_owned(),
                grouped_size(tensor_size(block, bytes, &tensor.shape)?),
            ),
            None => (format!("Unknown ({})", tensor.kind), "—".to_owned()),
        };
        out.push_str(&format!(
            "| [{name}](mdcat-tensor:{index}) | {shape} | {kind} | {size} |\n"
        ));
    }
    out.push_str("\n## Metadata\n\n```json\n");
    out.push_str(&serde_json::to_string_pretty(&model.metadata)?);
    out.push_str("\n```\n");
    Ok(out)
}

fn grouped_size(size: u64) -> String {
    let digits = size.to_string();
    let mut result = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

// GGML storage layout, in elements and bytes per block.
// https://github.com/ggml-org/llama.cpp/blob/master/ggml/src/ggml-common.h
fn tensor_format(kind: u32) -> Option<(&'static str, u64, u64)> {
    Some(match kind {
        0 => ("F32", 1, 4),
        1 => ("F16", 1, 2),
        2 => ("Q4_0", 32, 18),
        3 => ("Q4_1", 32, 20),
        6 => ("Q5_0", 32, 22),
        7 => ("Q5_1", 32, 24),
        8 => ("Q8_0", 32, 34),
        9 => ("Q8_1", 32, 36),
        10 => ("Q2_K", 256, 84),
        11 => ("Q3_K", 256, 110),
        12 => ("Q4_K", 256, 144),
        13 => ("Q5_K", 256, 176),
        14 => ("Q6_K", 256, 210),
        15 => ("Q8_K", 256, 292),
        16 => ("IQ2_XXS", 256, 66),
        17 => ("IQ2_XS", 256, 74),
        18 => ("IQ3_XXS", 256, 98),
        19 => ("IQ1_S", 256, 50),
        20 => ("IQ4_NL", 32, 18),
        21 => ("IQ3_S", 256, 110),
        22 => ("IQ2_S", 256, 82),
        23 => ("IQ4_XS", 256, 136),
        24 => ("I8", 1, 1),
        25 => ("I16", 1, 2),
        26 => ("I32", 1, 4),
        27 => ("I64", 1, 8),
        28 => ("F64", 1, 8),
        29 => ("IQ1_M", 256, 56),
        30 => ("BF16", 1, 2),
        34 => ("TQ1_0", 256, 54),
        35 => ("TQ2_0", 256, 66),
        39 => ("MXFP4", 32, 17),
        40 => ("NVFP4", 64, 36),
        _ => return None,
    })
}

fn tensor_size(block: u64, bytes: u64, shape: &[u64]) -> Result<u64> {
    let elements = shape
        .iter()
        .try_fold(1u64, |n, dim| n.checked_mul(*dim))
        .context("Tensor shape overflow")?;
    anyhow::ensure!(
        shape.first().is_some_and(|dim| dim % block == 0),
        "Invalid quantization block shape"
    );
    (elements / block)
        .checked_mul(bytes)
        .context("Tensor size overflow")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(out: &mut Vec<u8>, value: &str) {
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
    }

    #[test]
    fn reads_descriptors_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.gguf");
        let mut bytes = b"GGUF".to_vec();
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&1u64.to_le_bytes());
        bytes.extend_from_slice(&1u64.to_le_bytes());
        string(&mut bytes, "general.name");
        bytes.extend_from_slice(&8u32.to_le_bytes());
        string(&mut bytes, "Example");
        string(&mut bytes, "weights");
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&32u64.to_le_bytes());
        bytes.extend_from_slice(&4u64.to_le_bytes());
        bytes.extend_from_slice(&39u32.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.resize(bytes.len().next_multiple_of(32) + 96, 0);
        std::fs::write(&path, bytes).unwrap();
        let output = render(&path).unwrap();
        assert!(
            output.contains("[weights](mdcat-tensor:0) | 4 × 32 | MXFP4 | 68"),
            "{output}"
        );
        assert!(output
            .contains("| Tensor | Shape | Type | Size (bytes) |\n| --- | ---: | --- | ---: |"));
        assert_eq!(grouped_size(1_232_128), "1,232,128");
        assert!(output.contains("\"general.name\": \"Example\""));
        let data = TensorData::open(&path, 0).unwrap();
        assert_eq!(data.shape, vec![4, 32]);
        assert_eq!(data.value(127).unwrap(), "0");
        assert!(data.value(128).is_err());
        let length = std::fs::metadata(&path).unwrap().len();
        drop(data);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(length - 40)
            .unwrap();
        assert!(TensorData::open(&path, 0).is_err());
    }

    #[test]
    fn reads_nvfp4_beside_an_unknown_tensor_type() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.gguf");
        let mut bytes = b"GGUF".to_vec();
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&2u64.to_le_bytes());
        bytes.extend_from_slice(&1u64.to_le_bytes());
        string(&mut bytes, "general.alignment");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&128u32.to_le_bytes());
        for (name, kind, offset) in [("future", 123u32, 0u64), ("weights", 40, 128)] {
            string(&mut bytes, name);
            bytes.extend_from_slice(&1u32.to_le_bytes());
            bytes.extend_from_slice(&64u64.to_le_bytes());
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&offset.to_le_bytes());
        }
        bytes.resize(bytes.len().next_multiple_of(128) + 128, 0);
        bytes.extend_from_slice(&[0x38, 0x40, 0x01, 0x7f]);
        bytes.extend_from_slice(&[0x92; 32]);
        std::fs::write(&path, bytes).unwrap();

        let output = render(&path).unwrap();
        assert!(output.contains("[future](mdcat-tensor:0) | 64 | Unknown (123) | —"));
        assert!(output.contains("[weights](mdcat-tensor:1) | 64 | NVFP4 | 36"));
        assert!(TensorData::open(&path, 0).is_err());

        let data = TensorData::open(&path, 1).unwrap();
        let layout = data.quantization().unwrap();
        assert_eq!(layout.block_len, 64);
        assert_eq!(layout.metadata.len(), 4);
        assert_eq!(data.quantized_field(0, 0).unwrap(), "56");
        assert_eq!(data.quantized_field(0, 4).unwrap(), "2");
        assert_eq!(data.quantized_field(0, 12).unwrap(), "9");
        for (index, expected) in [(0, 1.0), (8, -0.5), (16, 2.0), (32, 1.0 / 512.0), (63, 0.0)] {
            assert_eq!(data.number(index).unwrap(), expected);
        }
    }

    #[test]
    #[ignore = "requires an IQ4_XS model in MDCAT_IQ4_XS_TEST_FILE"]
    fn real_iq4_xs_model_if_requested() {
        let path = std::env::var_os("MDCAT_IQ4_XS_TEST_FILE")
            .expect("set MDCAT_IQ4_XS_TEST_FILE to an IQ4_XS model");
        let path = Path::new(&path);
        let (model, _) = open_model(path).unwrap();
        let mut checked = 0;
        for (index, descriptor) in model.tensors.iter().enumerate() {
            if descriptor.kind != 23 {
                continue;
            }
            let data = TensorData::open(path, index).unwrap();
            for i in [0, 15, 16, 31, 32, 255, 256, data.elements - 1] {
                assert!(data.number(i).unwrap().is_finite());
            }
            assert_eq!(data.quantization().unwrap().block_len, 256);
            for block in [0, data.elements / 256 - 1] {
                for field in 0..265 {
                    let value = data.quantized_number(block, field).unwrap();
                    assert!(
                        value >= 0.
                            && value
                                <= if field == 0 {
                                    65535.
                                } else if field < 9 {
                                    63.
                                } else {
                                    15.
                                }
                    );
                }
            }
            checked += 1;
        }
        assert!(checked > 0);
        eprintln!("Checked {checked} IQ4_XS tensors in {}", path.display());
    }

    #[test]
    #[ignore = "requires an MXFP4 model in MDCAT_GGUF_TEST_FILE"]
    fn real_model_if_requested() {
        let path = std::env::var_os("MDCAT_GGUF_TEST_FILE")
            .expect("set MDCAT_GGUF_TEST_FILE to an MXFP4 model");
        let path = Path::new(&path);
        let output = render(path).unwrap();
        assert!(output.contains("MXFP4"));
        assert!(output.contains("tokenizer.ggml.tokens"));
        eprintln!("rendered {} bytes", output.len());
        for index in [0, 1, 20] {
            let data = TensorData::open(path, index).unwrap();
            eprintln!(
                "{} {} {:?}: {}",
                data.name,
                data.kind,
                data.shape,
                data.value(0).unwrap()
            );
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn mapped_quantized_values_follow_ggml_block_layout() {
        let file = tempfile::tempfile().unwrap();
        let mut bytes = vec![0u8; 128];
        // MXFP4 scale 1/2, low nibbles 0..15, high nibbles 15..0.
        bytes[0] = 127;
        for j in 0..16 {
            bytes[1 + j] = j as u8 | ((15 - j) as u8) << 4;
        }
        // Q8_0: half scale 2, signed samples -16..15.
        bytes[32..34].copy_from_slice(&half::f16::from_f32(2.0).to_bits().to_le_bytes());
        for j in 0..32 {
            bytes[34 + j] = (j as i8 - 16) as u8;
        }
        // I64 preserves values beyond f64's exact range.
        bytes[72..80].copy_from_slice(&i64::MAX.to_le_bytes());
        use std::io::{Seek, Write};
        let mut file = file;
        file.write_all(&bytes).unwrap();
        file.rewind().unwrap();
        let mapping = Arc::new(unsafe { memmap2::Mmap::map(&file).unwrap() });
        let mut data = TensorData {
            mapping,
            offset: 0,
            name: "test".into(),
            shape: vec![32],
            kind: "MXFP4".into(),
            type_id: 39,
            little: true,
            elements: 32,
        };
        let expected = [
            0., 0.5, 1., 1.5, 2., 3., 4., 6., 0., -0.5, -1., -1.5, -2., -3., -4., -6.,
        ];
        assert_eq!(data.quantized_field(0, 0).unwrap(), "127");
        for j in 0..16 {
            assert_eq!(
                data.quantized_field(0, j as usize + 1).unwrap(),
                j.to_string()
            );
            assert_eq!(
                data.quantized_field(0, j as usize + 17).unwrap(),
                (15 - j).to_string()
            );
            assert_eq!(
                data.value(j).unwrap().parse::<f32>().unwrap(),
                expected[j as usize]
            );
            assert_eq!(
                data.value(j + 16).unwrap().parse::<f32>().unwrap(),
                expected[15 - j as usize]
            );
        }
        data.offset = 32;
        data.type_id = 8;
        assert_eq!(data.quantized_field(0, 0).unwrap(), "16384");
        for j in 0..32 {
            assert_eq!(
                data.quantized_field(0, j as usize + 1).unwrap(),
                (j as i32 - 16).to_string()
            );
            assert_eq!(data.value(j).unwrap(), ((j as i32 - 16) * 2).to_string());
        }
        data.offset = 72;
        data.type_id = 27;
        data.elements = 1;
        assert_eq!(data.value(0).unwrap(), i64::MAX.to_string());
        assert!(data.quantization().is_none());
    }
}

/// A tensor backed by a read-only mapping. Only requested values are decoded.
pub struct TensorData {
    mapping: Arc<memmap2::Mmap>,
    offset: usize,
    /// Tensor name.
    pub name: String,
    /// Dimensions in PyTorch order (last dimension is contiguous).
    pub shape: Vec<u64>,
    /// GGML storage type name.
    pub kind: String,
    type_id: u32,
    little: bool,
    elements: u64,
}

enum TensorValue {
    Integer(i64),
    Float(f32),
    Float16(half::f16),
    BFloat16(half::bf16),
    Double(f64),
}

impl TensorData {
    /// Read a numeric value for statistics without display rounding.
    /// Integer values are converted to f64 for aggregation.
    pub fn number(&self, index: u64) -> Result<f64> {
        Ok(self.number_and_float_bits(index)?.0)
    }

    /// Return the exponent and mantissa field widths for supported scalar floats.
    pub fn float_field_widths(&self) -> Option<(usize, usize)> {
        match self.type_id {
            0 => Some((8, 23)),
            1 => Some((5, 10)),
            30 => Some((8, 7)),
            _ => None,
        }
    }

    /// Read a numeric value and the original storage bits for F32, F16, or BF16.
    pub fn number_and_float_bits(&self, index: u64) -> Result<(f64, Option<u32>)> {
        Ok(match self.decode(index)? {
            TensorValue::Integer(value) => (value as f64, None),
            TensorValue::Float(value) => (
                f64::from(value),
                (self.type_id == 0).then_some(value.to_bits()),
            ),
            TensorValue::Float16(value) => (value.to_f64(), Some(u32::from(value.to_bits()))),
            TensorValue::BFloat16(value) => (value.to_f64(), Some(u32::from(value.to_bits()))),
            TensorValue::Double(value) => (value, None),
        })
    }

    /// Read a value, using six decimal places for floating-point tensor formats.
    pub fn formatted_value(&self, index: u64) -> Result<String> {
        Ok(match self.decode(index)? {
            TensorValue::Integer(value) => value.to_string(),
            TensorValue::Float(value) => format!("{value:.6}"),
            TensorValue::Float16(value) => format!("{:.6}", value.to_f32()),
            TensorValue::BFloat16(value) => format!("{:.6}", value.to_f32()),
            TensorValue::Double(value) => format!("{value:.6}"),
        })
    }

    /// Read a scalar or dequantize one value, preserving integer formatting.
    pub fn value(&self, index: u64) -> Result<String> {
        Ok(match self.decode(index)? {
            TensorValue::Integer(value) => value.to_string(),
            TensorValue::Float(value) => value.to_string(),
            TensorValue::Float16(value) => value.to_f32().to_string(),
            TensorValue::BFloat16(value) => value.to_f32().to_string(),
            TensorValue::Double(value) => value.to_string(),
        })
    }

    /// Open a descriptor by its file-order index, checking its payload range.
    pub fn open(path: &Path, index: usize) -> Result<Self> {
        let (model, mapping) = open_model(path)?;
        let tensor = model
            .tensors
            .get(index)
            .context("Tensor index out of range")?;
        let (kind, block, bytes) = tensor_format(tensor.kind)
            .with_context(|| format!("Unknown GGUF tensor type: {}", tensor.kind))?;
        anyhow::ensure!(
            matches!(tensor.kind, 0..=3 | 6..=9 | 23..=28 | 30 | 39 | 40),
            "Value exploration is not yet supported for {kind}"
        );
        let size = tensor_size(block, bytes, &tensor.shape)?;
        let offset = model
            .data_offset
            .checked_add(tensor.offset)
            .context("Tensor offset overflow")?;
        let end = offset.checked_add(size).context("Tensor range overflow")?;
        anyhow::ensure!(end <= mapping.len() as u64, "Tensor payload is truncated");
        let elements = tensor
            .shape
            .iter()
            .try_fold(1u64, |n, d| n.checked_mul(*d))
            .context("Tensor size overflow")?;
        anyhow::ensure!(elements > 0, "Tensor is empty");
        Ok(Self {
            mapping,
            offset: usize::try_from(offset)?,
            name: tensor.name.clone(),
            shape: tensor.shape.iter().rev().copied().collect(),
            kind: kind.to_owned(),
            type_id: tensor.kind,
            little: model.little,
            elements,
        })
    }

    fn decode(&self, index: u64) -> Result<TensorValue> {
        anyhow::ensure!(index < self.elements, "Tensor index out of range");
        let (_, block, size) = tensor_format(self.type_id).context("Unsupported tensor type")?;
        let start = self.offset + usize::try_from((index / block) * size)?;
        let b = self
            .mapping
            .get(start..start + size as usize)
            .context("Truncated tensor block")?;
        let u16_at = |offset: usize| {
            let a = [b[offset], b[offset + 1]];
            if self.little {
                u16::from_le_bytes(a)
            } else {
                u16::from_be_bytes(a)
            }
        };
        let u32_at = |offset: usize| {
            let a: [u8; 4] = b[offset..offset + 4].try_into().unwrap();
            if self.little {
                u32::from_le_bytes(a)
            } else {
                u32::from_be_bytes(a)
            }
        };
        let u64_at = || {
            let a: [u8; 8] = b.try_into().unwrap();
            if self.little {
                u64::from_le_bytes(a)
            } else {
                u64::from_be_bytes(a)
            }
        };
        let half_at = |offset| half::f16::from_bits(u16_at(offset)).to_f32();
        let j = (index % block) as usize;
        let value = match self.type_id {
            0 => f32::from_bits(u32_at(0)),
            1 => return Ok(TensorValue::Float16(half::f16::from_bits(u16_at(0)))),
            30 => return Ok(TensorValue::BFloat16(half::bf16::from_bits(u16_at(0)))),
            24 => return Ok(TensorValue::Integer(i64::from(b[0] as i8))),
            25 => return Ok(TensorValue::Integer(i64::from(u16_at(0) as i16))),
            26 => return Ok(TensorValue::Integer(i64::from(u32_at(0) as i32))),
            27 => return Ok(TensorValue::Integer(u64_at() as i64)),
            28 => return Ok(TensorValue::Double(f64::from_bits(u64_at()))),
            8 => half_at(0) * (b[2 + j] as i8) as f32,
            9 => half_at(0) * (b[4 + j] as i8) as f32,
            2 | 3 | 6 | 7 => {
                let packed = match self.type_id {
                    2 => 2,
                    3 => 4,
                    6 => 6,
                    _ => 8,
                };
                let nibble = if j < 16 {
                    b[packed + j] & 15
                } else {
                    b[packed + j - 16] >> 4
                };
                let q = if self.type_id == 6 || self.type_id == 7 {
                    let high = u32_at(packed - 4);
                    nibble | (((high >> j) & 1) as u8) << 4
                } else {
                    nibble
                };
                let minimum = if self.type_id == 3 || self.type_id == 7 {
                    half_at(2)
                } else {
                    0.0
                };
                let bias = match self.type_id {
                    2 => 8,
                    6 => 16,
                    _ => 0,
                };
                half_at(0) * (q as i32 - bias) as f32 + minimum
            }
            23 => {
                // GGML dequantize_row_iq4_xs: eight 32-value nonlinear groups.
                // https://github.com/ggml-org/ggml/blob/master/src/ggml-quants.c
                let values = [
                    -127., -104., -83., -65., -49., -35., -22., -10., 1., 13., 25., 38., 53., 69.,
                    89., 113.,
                ];
                let group = j / 32;
                let scale = iq4_xs_subscale(b, u16_at(2), group) as i32 - 32;
                let packed = b[8 + group * 16 + j % 16];
                let code = if j % 32 < 16 {
                    packed & 15
                } else {
                    packed >> 4
                };
                (half_at(0) * scale as f32) * values[code as usize]
            }
            39 => {
                // GGML's E2M1 table is doubled; the E8M0 scale is halved.
                let e = b[0] as u32;
                let scale = f32::from_bits(if e < 2 {
                    0x00200000 << e
                } else {
                    (e - 1) << 23
                });
                let q = if j < 16 {
                    b[1 + j] & 15
                } else {
                    b[1 + j - 16] >> 4
                };
                E2M1_DOUBLED[q as usize] * scale
            }
            40 => {
                let scale = nvfp4_scale(b[j / 16]);
                E2M1_DOUBLED[nvfp4_code(b, j) as usize] * scale
            }
            _ => unreachable!(),
        };
        Ok(TensorValue::Float(value))
    }
}

/// Layout of one encoded quantization block.
#[derive(Clone, Copy)]
pub struct Quantization {
    /// Number of values sharing block metadata.
    pub block_len: usize,
    /// Metadata columns preceding the raw codes.
    pub metadata: &'static [&'static str],
}

impl TensorData {
    /// Return the encoded block layout, or `None` for directly stored scalars.
    pub fn quantization(&self) -> Option<Quantization> {
        let metadata: &'static [&'static str] = match self.type_id {
            2 | 6 | 8 | 39 => &["Scale"],
            3 | 7 => &["Scale", "Min"],
            9 => &["Scale", "Sum"],
            40 => &["Scale0", "Scale1", "Scale2", "Scale3"],
            23 => &[
                "Scale",
                "Subscale0",
                "Subscale1",
                "Subscale2",
                "Subscale3",
                "Subscale4",
                "Subscale5",
                "Subscale6",
                "Subscale7",
            ],
            _ => return None,
        };
        Some(Quantization {
            block_len: tensor_format(self.type_id)?.1 as usize,
            metadata,
        })
    }

    /// Read stored block metadata or an unmodified integer code as text.
    /// FP16 metadata is shown as its unsigned 16-bit storage word; MXFP4 scales
    /// and NVFP4 scales are shown as their unsigned E8M0 and E4M3 bytes.
    pub fn quantized_field(&self, block: u64, field: usize) -> Result<String> {
        Ok(format!("{:.0}", self.quantized_number(block, field)?))
    }

    /// Read an integer storage word, exponent byte, or raw quantization code.
    pub fn quantized_number(&self, block: u64, field: usize) -> Result<f64> {
        let layout = self
            .quantization()
            .context("Tensor is not block-quantized")?;
        anyhow::ensure!(
            block < self.elements / layout.block_len as u64,
            "Block index out of range"
        );
        anyhow::ensure!(
            field < layout.metadata.len() + layout.block_len,
            "Block field out of range"
        );
        let (_, _, size) = tensor_format(self.type_id).context("Unsupported tensor type")?;
        let size = usize::try_from(size)?;
        let start = self.offset + usize::try_from(block)? * size;
        let b = self
            .mapping
            .get(start..start + size)
            .context("Truncated quantization block")?;
        if self.type_id == 40 {
            return Ok(f64::from(if field < layout.metadata.len() {
                b[field]
            } else {
                nvfp4_code(b, field - layout.metadata.len())
            }));
        }
        let u16_at = |i| {
            let a = [b[i], b[i + 1]];
            if self.little {
                u16::from_le_bytes(a)
            } else {
                u16::from_be_bytes(a)
            }
        };
        if self.type_id == 23 {
            return Ok(if field == 0 {
                f64::from(u16_at(0))
            } else if field < layout.metadata.len() {
                f64::from(iq4_xs_subscale(b, u16_at(2), field - 1))
            } else {
                let j = field - layout.metadata.len();
                let packed = b[8 + (j / 32) * 16 + j % 16];
                f64::from(if j % 32 < 16 {
                    packed & 15
                } else {
                    packed >> 4
                })
            });
        }
        if field < layout.metadata.len() {
            return Ok(if self.type_id == 39 {
                f64::from(b[0])
            } else {
                f64::from(u16_at(field * 2))
            });
        }
        let j = field - layout.metadata.len();
        if self.type_id == 8 || self.type_id == 9 {
            let offset = if self.type_id == 8 { 2 } else { 4 };
            return Ok(f64::from(b[offset + j] as i8));
        }
        let packed = match self.type_id {
            2 => 2,
            3 => 4,
            6 => 6,
            7 => 8,
            39 => 1,
            _ => unreachable!(),
        };
        let mut q = if j < 16 {
            b[packed + j] & 15
        } else {
            b[packed + j - 16] >> 4
        };
        if self.type_id == 6 || self.type_id == 7 {
            let a: [u8; 4] = b[packed - 4..packed].try_into().unwrap();
            let high = if self.little {
                u32::from_le_bytes(a)
            } else {
                u32::from_be_bytes(a)
            };
            q |= (((high >> j) & 1) as u8) << 4;
        }
        Ok(f64::from(q))
    }
}

// Unsigned six-bit storage code; decoding subtracts 32 from this value.
fn iq4_xs_subscale(block: &[u8], high: u16, group: usize) -> u8 {
    ((block[4 + group / 2] >> (4 * (group % 2))) & 15) | (((high >> (2 * group)) & 3) as u8) << 4
}

// GGML uses doubled E2M1 values and half the scale for both FP4 formats.
// https://github.com/ggml-org/llama.cpp/blob/master/ggml/src/ggml-quants.c
const E2M1_DOUBLED: [f32; 16] = [
    0., 1., 2., 3., 4., 6., 8., 12., 0., -1., -2., -3., -4., -6., -8., -12.,
];

fn nvfp4_scale(scale: u8) -> f32 {
    if scale == 0x7f {
        return 0.0;
    }
    let exponent = i32::from((scale >> 3) & 15);
    let mantissa = f32::from(scale & 7);
    if exponent == 0 {
        mantissa / 1024.0
    } else {
        (8.0 + mantissa) * 2.0_f32.powi(exponent - 11)
    }
}

fn nvfp4_code(block: &[u8], index: usize) -> u8 {
    // Each group stores its first eight codes in the low nibbles.
    let packed = block[4 + (index / 16) * 8 + index % 8];
    if index % 16 < 8 {
        packed & 15
    } else {
        packed >> 4
    }
}
