//! Read GGUF and m4 metadata and tensor descriptors without loading tensor payloads.
use anyhow::{Context, Result};
use std::{fs::File, path::Path, sync::Arc};

use crate::grouped_integer;
use header::Header;

mod header;
mod iq3_s;
pub mod ttt;

/// Whether this path selects a supported model container.
pub fn matches(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf") || ext.eq_ignore_ascii_case("ttt"))
}

#[allow(unsafe_code)]
fn map_model(path: &Path) -> Result<Arc<memmap2::Mmap>> {
    let file = File::open(path)
        .with_context(|| format!("Could not open model file {}", path.display()))?;
    // As with tensor payloads, the file must remain unchanged while mapped.
    Ok(Arc::new(
        unsafe { memmap2::Mmap::map(&file) }.context("Failed to map model")?,
    ))
}

fn open_model(path: &Path) -> Result<(Header, Arc<memmap2::Mmap>)> {
    let mapping = map_model(path)?;
    let header = Header::read(&mapping).context("Failed to read GGUF")?;
    Ok((header, mapping))
}

/// Render model metadata and tensor descriptors as Markdown.
pub fn render(path: &Path) -> Result<String> {
    if ttt::matches(path) {
        return ttt::render(&map_model(path)?);
    }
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
                grouped_integer(tensor_size(block, bytes, &tensor.shape)?),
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
        assert_eq!(grouped_integer(1_232_128), "1,232,128");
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
    fn opens_and_decodes_nonlinear_and_k_quantizations() {
        // Expected values are from llama.cpp's GGUF reference decoder.
        let cases: [(u32, &[_], &[_]); 4] = [
            (
                20,
                &[
                    (0, -17.5, 5.),
                    (15, 26.5, 12.),
                    (16, 12.5, 10.),
                    (31, 44.5, 14.),
                ],
                &[14336.],
            ),
            (
                13,
                &[
                    (0, 515.75, 19.),
                    (32, -9., 28.),
                    (64, 2.25, 3.),
                    (127, 229.5, 27.),
                    (128, 16.75, 3.),
                    (159, 189.25, 26.),
                    (224, 88.75, 18.),
                    (255, 73.75, 15.),
                ],
                &[
                    14336., 13312., 55., 0., 9., 18., 15., 40., 49., 10., 27., 36., 45., 54., 23.,
                    44., 49., 5.,
                ],
            ),
            (
                14,
                &[
                    (0, -427.5, 51.),
                    (15, -225., 42.),
                    (16, 266., 51.),
                    (63, -410., 42.),
                    (64, 67.5, 17.),
                    (96, -178.5, 35.),
                    (127, 368., 16.),
                    (128, 256.5, 51.),
                    (191, -50., 42.),
                    (255, 52., 36.),
                ],
                &[
                    14336., -45., 28., 101., -82., -9., 64., -119., -46., 27., 100., -83., -10.,
                    63., -120., -47., 26.,
                ],
            ),
            (
                21,
                &[
                    (0, -94.5, -7.),
                    (4, 94.5, 7.),
                    (7, 67.5, 5.),
                    (31, 148.5, 11.),
                    (32, -13.5, -3.),
                    (56, 22.5, 5.),
                    (127, 85.5, 9.),
                    (128, -15.5, -1.),
                    (255, 27.5, 11.),
                ],
                &[14336., 13., 4., 6., 9., 15., 13., 8., 2.],
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weights.gguf");
        for (kind, samples, metadata) in cases {
            let (name, block_len, block_bytes) = tensor_format(kind).unwrap();
            let mut payload: Vec<u8> = (0..block_bytes).map(|i| (i * 73 + 19) as u8).collect();
            let scale = if kind == 14 { Q6_K_SCALE_OFFSET } else { 0 };
            // FP16 0.5 for the block scale and 0.25 for Q5_K's offset scale.
            payload[scale..scale + 2].copy_from_slice(&0x3800_u16.to_le_bytes());
            if kind == 13 {
                payload[2..4].copy_from_slice(&0x3400_u16.to_le_bytes());
            }
            let mut bytes = b"GGUF".to_vec();
            bytes.extend(3u32.to_le_bytes());
            bytes.extend(1u64.to_le_bytes());
            bytes.extend(0u64.to_le_bytes());
            string(&mut bytes, "weights");
            bytes.extend(1u32.to_le_bytes());
            bytes.extend((2 * block_len).to_le_bytes());
            bytes.extend(kind.to_le_bytes());
            bytes.extend(0u64.to_le_bytes());
            bytes.resize(bytes.len().next_multiple_of(32), 0);
            bytes.extend_from_slice(&payload);
            bytes.extend_from_slice(&payload);
            std::fs::write(&path, bytes).unwrap();

            let data = TensorData::open(&path, 0).unwrap();
            let layout = data.quantization().unwrap();
            assert_eq!(data.kind, name);
            assert_eq!(layout.block_len as u64, block_len);
            assert_eq!(layout.metadata.len(), metadata.len());
            for block in 0..2 {
                for (field, &value) in metadata.iter().enumerate() {
                    assert_eq!(
                        data.quantized_number(block, field).unwrap(),
                        value,
                        "{name} field {field}"
                    );
                }
                for &(index, value, code) in samples {
                    let field = metadata.len() + index as usize;
                    assert_eq!(
                        data.quantized_number(block, field).unwrap(),
                        code,
                        "{name} code {index}"
                    );
                    assert_eq!(
                        data.number(block * block_len + index).unwrap(),
                        value,
                        "{name} value {index}"
                    );
                }
            }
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
            encoding: Encoding::Gguf(39),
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
        data.encoding = Encoding::Gguf(8);
        assert_eq!(data.quantized_field(0, 0).unwrap(), "16384");
        for j in 0..32 {
            assert_eq!(
                data.quantized_field(0, j as usize + 1).unwrap(),
                (j as i32 - 16).to_string()
            );
            assert_eq!(data.value(j).unwrap(), ((j as i32 - 16) * 2).to_string());
        }
        data.offset = 72;
        data.encoding = Encoding::Gguf(27);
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
    /// Storage type name.
    pub kind: String,
    encoding: Encoding,
    little: bool,
    elements: u64,
}

#[derive(Clone, Copy)]
enum Encoding {
    Gguf(u32),
    M4(u32), // GGML layout, m4 arithmetic
    Native(ttt::Native),
}
impl Encoding {
    fn ggml(self) -> Option<u32> {
        match self {
            Self::Gguf(id) | Self::M4(id) => Some(id),
            Self::Native(_) => None,
        }
    }
}

enum TensorValue {
    Integer(i64),
    Unsigned(u64),
    Float(f32),
    Float16(half::f16),
    BFloat16(half::bf16),
    Double(f64),
}

fn supports_values(kind: u32) -> bool {
    matches!(kind, 0..=3 | 6..=9 | 13 | 14 | 20 | 21 | 23..=28 | 30 | 39 | 40)
}

impl TensorData {
    /// Read a numeric value for statistics without display rounding.
    /// Integer values are converted to f64 for aggregation.
    pub fn number(&self, index: u64) -> Result<f64> {
        Ok(self.number_and_float_bits(index)?.0)
    }

    /// Return the exponent and mantissa field widths for supported scalar floats.
    pub fn float_field_widths(&self) -> Option<(usize, usize)> {
        if let Encoding::Native(ttt::Native::Float8(m)) = self.encoding {
            return Some((7 - usize::from(m), usize::from(m)));
        }
        match self.encoding.ggml()? {
            0 => Some((8, 23)),
            1 => Some((5, 10)),
            30 => Some((8, 7)),
            _ => None,
        }
    }

    /// Read a numeric value and the original storage bits for floating-point formats with fixed fields.
    pub fn number_and_float_bits(&self, index: u64) -> Result<(f64, Option<u32>)> {
        Ok(match self.decode(index)? {
            TensorValue::Unsigned(value) => (value as f64, None),
            TensorValue::Integer(value) => (value as f64, None),
            TensorValue::Float(value) => (
                f64::from(value),
                match self.encoding {
                    Encoding::Native(ttt::Native::Float8(_)) => {
                        Some(u32::from(self.mapping[self.offset + index as usize]))
                    }
                    _ => (self.encoding.ggml() == Some(0)).then_some(value.to_bits()),
                },
            ),
            TensorValue::Float16(value) => (value.to_f64(), Some(u32::from(value.to_bits()))),
            TensorValue::BFloat16(value) => (value.to_f64(), Some(u32::from(value.to_bits()))),
            TensorValue::Double(value) => (value, None),
        })
    }

    /// Read a value, using six decimal places for floating-point tensor formats.
    pub fn formatted_value(&self, index: u64) -> Result<String> {
        Ok(match self.decode(index)? {
            TensorValue::Unsigned(value) => value.to_string(),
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
            TensorValue::Unsigned(value) => value.to_string(),
            TensorValue::Integer(value) => value.to_string(),
            TensorValue::Float(value) => value.to_string(),
            TensorValue::Float16(value) => value.to_f32().to_string(),
            TensorValue::BFloat16(value) => value.to_f32().to_string(),
            TensorValue::Double(value) => value.to_string(),
        })
    }

    /// Open a descriptor by its file-order index, checking its payload range.
    pub fn open(path: &Path, index: usize) -> Result<Self> {
        if ttt::matches(path) {
            return ttt::open(map_model(path)?, index);
        }
        let (model, mapping) = open_model(path)?;
        let tensor = model
            .tensors
            .get(index)
            .context("Tensor index out of range")?;
        let (kind, block, bytes) = tensor_format(tensor.kind)
            .with_context(|| format!("Unknown GGUF tensor type: {}", tensor.kind))?;
        anyhow::ensure!(
            supports_values(tensor.kind),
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
            encoding: Encoding::Gguf(tensor.kind),
            little: model.little,
            elements,
        })
    }

    fn decode(&self, index: u64) -> Result<TensorValue> {
        anyhow::ensure!(index < self.elements, "Tensor index out of range");
        if let Encoding::Native(native) = self.encoding {
            return Ok(native.decode(&self.mapping[self.offset..], index as usize));
        }
        let type_id = self.encoding.ggml().context("Unsupported encoding")?;
        let (_, block, size) = tensor_format(type_id).context("Unsupported tensor type")?;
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
        // m4 rounds the group scale (and offset) to f16 before the f32 product.
        let group_scale = |v: f32| {
            if matches!(self.encoding, Encoding::M4(_)) {
                half::f16::from_f32(v).to_f32()
            } else {
                v
            }
        };
        let value = match type_id {
            10..=12 | 16..=19 | 22 | 29 => ttt::packed::decode(type_id, b, j),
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
                let packed = match type_id {
                    2 => 2,
                    3 => 4,
                    6 => 6,
                    _ => 8,
                };
                let nibble = split_nibble_code(&b[packed..], j);
                let q = if type_id == 6 || type_id == 7 {
                    let high = u32_at(packed - 4);
                    nibble | (((high >> j) & 1) as u8) << 4
                } else {
                    nibble
                };
                let minimum = if type_id == 3 || type_id == 7 {
                    half_at(2)
                } else {
                    0.0
                };
                let bias = match type_id {
                    2 => 8,
                    6 => 16,
                    _ => 0,
                };
                half_at(0) * (q as i32 - bias) as f32 + minimum
            }
            13 => {
                let (scale, offset) = q5_k_scale_offset(b, j / 32);
                group_scale(half_at(0) * f32::from(scale)) * f32::from(q5_k_code(b, j))
                    - group_scale(half_at(2) * f32::from(offset))
            }
            14 => {
                let scale = q6_k_subscale(b, j / 16);
                let code = i16::from(q6_k_code(b, j)) - 32;
                group_scale(half_at(Q6_K_SCALE_OFFSET) * f32::from(scale)) * f32::from(code)
            }
            20 => half_at(0) * IQ4_NL_VALUES[usize::from(split_nibble_code(&b[2..], j))],
            21 => {
                let scale = 1 + 2 * iq3_s::subscale(b, j / 32);
                group_scale(half_at(0) * f32::from(scale)) * f32::from(iq3_s::code(b, j))
            }
            23 => {
                let group = j / 32;
                let scale = iq4_xs_subscale(b, u16_at(2), group) as i32 - 32;
                let code = split_nibble_code(&b[8 + group * 16..], j % 32);
                group_scale(half_at(0) * scale as f32) * IQ4_NL_VALUES[usize::from(code)]
            }
            39 => {
                // GGML's E2M1 table is doubled; the E8M0 scale is halved.
                let e = b[0] as u32;
                let scale = f32::from_bits(if e < 2 {
                    0x00200000 << e
                } else {
                    (e - 1) << 23
                });
                let q = split_nibble_code(&b[1..], j);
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
    /// Return the block layout when a raw-code view is available.
    pub fn quantization(&self) -> Option<Quantization> {
        let type_id = self.encoding.ggml()?;
        let metadata: &'static [&'static str] = match type_id {
            2 | 6 | 8 | 20 | 39 => &["Scale"],
            3 | 7 => &["Scale", "Min"],
            9 => &["Scale", "Sum"],
            13 => &[
                "Scale",
                "Min",
                "Subscale0",
                "Subscale1",
                "Subscale2",
                "Subscale3",
                "Subscale4",
                "Subscale5",
                "Subscale6",
                "Subscale7",
                "Suboffset0",
                "Suboffset1",
                "Suboffset2",
                "Suboffset3",
                "Suboffset4",
                "Suboffset5",
                "Suboffset6",
                "Suboffset7",
            ],
            14 => &[
                "Scale",
                "Subscale0",
                "Subscale1",
                "Subscale2",
                "Subscale3",
                "Subscale4",
                "Subscale5",
                "Subscale6",
                "Subscale7",
                "Subscale8",
                "Subscale9",
                "Subscale10",
                "Subscale11",
                "Subscale12",
                "Subscale13",
                "Subscale14",
                "Subscale15",
            ],
            40 => &["Scale0", "Scale1", "Scale2", "Scale3"],
            21 | 23 => &[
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
            block_len: tensor_format(type_id)?.1 as usize,
            metadata,
        })
    }

    /// Read stored block metadata or an integer quantization code as text.
    /// FP16 metadata is shown as its unsigned 16-bit storage word; MXFP4 scales
    /// and NVFP4 scales are shown as their unsigned E8M0 and E4M3 bytes.
    pub fn quantized_field(&self, block: u64, field: usize) -> Result<String> {
        Ok(format!("{:.0}", self.quantized_number(block, field)?))
    }

    /// Read an integer storage word, exponent byte, or quantization code.
    /// IQ3_S codes are signed unit values from the packed grid and sign bits.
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
        let type_id = self.encoding.ggml().context("Unsupported encoding")?;
        let (_, _, size) = tensor_format(type_id).context("Unsupported tensor type")?;
        let size = usize::try_from(size)?;
        let start = self.offset + usize::try_from(block)? * size;
        let b = self
            .mapping
            .get(start..start + size)
            .context("Truncated quantization block")?;
        if type_id == 40 {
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
        if type_id == 13 {
            return Ok(match field {
                0 | 1 => f64::from(u16_at(field * 2)),
                2..=9 => f64::from(q5_k_scale_offset(b, field - 2).0),
                10..=17 => f64::from(q5_k_scale_offset(b, field - 10).1),
                _ => f64::from(q5_k_code(b, field - layout.metadata.len())),
            });
        }
        if type_id == 14 {
            return Ok(match field {
                0 => f64::from(u16_at(Q6_K_SCALE_OFFSET)),
                1..=16 => f64::from(q6_k_subscale(b, field - 1)),
                _ => f64::from(q6_k_code(b, field - layout.metadata.len())),
            });
        }
        if type_id == 21 {
            return Ok(match field {
                0 => f64::from(u16_at(0)),
                1..=8 => f64::from(iq3_s::subscale(b, field - 1)),
                _ => f64::from(iq3_s::code(b, field - layout.metadata.len())),
            });
        }
        if type_id == 23 {
            return Ok(if field == 0 {
                f64::from(u16_at(0))
            } else if field < layout.metadata.len() {
                f64::from(iq4_xs_subscale(b, u16_at(2), field - 1))
            } else {
                let j = field - layout.metadata.len();
                f64::from(split_nibble_code(&b[8 + (j / 32) * 16..], j % 32))
            });
        }
        if field < layout.metadata.len() {
            return Ok(if type_id == 39 {
                f64::from(b[0])
            } else {
                f64::from(u16_at(field * 2))
            });
        }
        let j = field - layout.metadata.len();
        if type_id == 8 || type_id == 9 {
            let offset = if type_id == 8 { 2 } else { 4 };
            return Ok(f64::from(b[offset + j] as i8));
        }
        let packed = match type_id {
            2 | 20 => 2,
            3 => 4,
            6 => 6,
            7 => 8,
            39 => 1,
            _ => unreachable!(),
        };
        let mut q = split_nibble_code(&b[packed..], j);
        if type_id == 6 || type_id == 7 {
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

// Numbering follows GGML's scalar dequantizers in ggml-quants.c.
fn split_nibble_code(codes: &[u8], index: usize) -> u8 {
    let packed = codes[index % 16];
    if index < 16 {
        packed & 15
    } else {
        packed >> 4
    }
}

fn q5_k_scale_offset(block: &[u8], group: usize) -> (u8, u8) {
    let fields = &block[4..16];
    if group < 4 {
        (fields[group] & 63, fields[group + 4] & 63)
    } else {
        let packed = fields[group + 4];
        (
            (packed & 15) | ((fields[group - 4] >> 6) << 4),
            (packed >> 4) | ((fields[group] >> 6) << 4),
        )
    }
}

fn q5_k_code(block: &[u8], index: usize) -> u8 {
    let group = index / 32;
    let lane = index % 32;
    let low = (block[48 + group / 2 * 32 + lane] >> (4 * (group % 2))) & 15;
    let high = (block[16 + lane] >> group) & 1;
    low | (high << 4)
}

const Q6_K_SCALE_OFFSET: usize = 208;

fn q6_k_subscale(block: &[u8], group: usize) -> i8 {
    block[192 + group] as i8
}

fn q6_k_code(block: &[u8], index: usize) -> u8 {
    let half = index / 128;
    let group = index % 128 / 32;
    let lane = index % 32;
    let low = (block[half * 64 + group % 2 * 32 + lane] >> (4 * (group / 2))) & 15;
    let high = (block[128 + half * 32 + lane] >> (2 * group)) & 3;
    low | (high << 4)
}

const IQ4_NL_VALUES: [f32; 16] = [
    -127., -104., -83., -65., -49., -35., -22., -10., 1., 13., 25., 38., 53., 69., 89., 113.,
];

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
