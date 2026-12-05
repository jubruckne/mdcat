use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) struct Tensor {
    pub(super) name: String,
    pub(super) shape: Vec<u64>,
    pub(super) kind: u32,
    pub(super) offset: u64,
}

pub(super) struct Header {
    pub(super) metadata: BTreeMap<String, Value>,
    pub(super) tensors: Vec<Tensor>,
    pub(super) data_offset: u64,
    pub(super) little: bool,
}

impl Header {
    pub(super) fn read(bytes: &[u8]) -> Result<Self> {
        let little = match bytes.get(..4) {
            Some(b"GGUF") => true,
            Some(b"FUGG") => false,
            _ => bail!("Invalid GGUF magic"),
        };
        let mut reader = Reader {
            remaining: &bytes[4..],
            little,
            version_one: false,
        };
        reader.version_one = match reader.u32()? {
            1 => true,
            2 | 3 => false,
            version => bail!("Unsupported GGUF version: {version}"),
        };
        let tensor_count = reader.length()?;
        let metadata_count = reader.length()?;

        let mut metadata = BTreeMap::new();
        for _ in 0..metadata_count {
            let key = reader.string()?;
            let kind = reader.u32()?;
            let value = if kind == 9 {
                let item_kind = reader.u32()?;
                ensure!(
                    matches!(item_kind, 0..=8 | 10..=12),
                    "Unsupported GGUF array element type: {item_kind}"
                );
                let count = reader.length()?;
                let mut values = Vec::new();
                for _ in 0..count {
                    values.push(reader.scalar(item_kind)?);
                }
                Value::Array(values)
            } else {
                reader.scalar(kind)?
            };
            metadata.insert(key, value);
        }

        // Tensor descriptors carry their type and offset directly. Reading them
        // does not require the storage layout of every GGML type in the file.
        let mut tensors = Vec::new();
        for _ in 0..tensor_count {
            let name = reader.string()?;
            let dimensions = reader.u32()?;
            ensure!(dimensions <= 4, "Tensor {name} has too many dimensions");
            let shape = (0..dimensions)
                .map(|_| reader.u64())
                .collect::<Result<Vec<_>>>()?;
            tensors.push(Tensor {
                name,
                shape,
                kind: reader.u32()?,
                offset: reader.u64()?,
            });
        }

        let alignment = metadata
            .get("general.alignment")
            .and_then(Value::as_u64)
            .filter(|&value| value > 0 && value.is_multiple_of(8))
            .unwrap_or(32);
        let header_len = u64::try_from(bytes.len() - reader.remaining.len())?;
        let padding = (alignment - header_len % alignment) % alignment;
        let data_offset = header_len
            .checked_add(padding)
            .context("GGUF data offset overflow")?;
        Ok(Self {
            metadata,
            tensors,
            data_offset,
            little,
        })
    }
}

struct Reader<'a> {
    remaining: &'a [u8],
    little: bool,
    version_one: bool,
}

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8]> {
        let (bytes, remaining) = self
            .remaining
            .split_at_checked(length)
            .context("Truncated GGUF header")?;
        self.remaining = remaining;
        Ok(bytes)
    }

    fn number<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        bytes.copy_from_slice(self.take(N)?);
        if !self.little {
            bytes.reverse();
        }
        Ok(bytes)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.number()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.number()?))
    }

    fn length(&mut self) -> Result<u64> {
        if self.version_one {
            Ok(u64::from(self.u32()?))
        } else {
            self.u64()
        }
    }

    fn string(&mut self) -> Result<String> {
        let length = self.length()?;
        ensure!(length <= 1 << 30, "GGUF string length exceeds 1 GiB");
        Ok(String::from_utf8_lossy(self.take(usize::try_from(length)?)?).into_owned())
    }

    fn scalar(&mut self, kind: u32) -> Result<Value> {
        Ok(match kind {
            0 => Value::from(self.take(1)?[0]),
            1 => Value::from(self.take(1)?[0] as i8),
            2 => Value::from(u16::from_le_bytes(self.number()?)),
            3 => Value::from(i16::from_le_bytes(self.number()?)),
            4 => Value::from(self.u32()?),
            5 => Value::from(i32::from_le_bytes(self.number()?)),
            6 => Value::from(f32::from_le_bytes(self.number()?)),
            7 => Value::from(self.take(1)?[0] != 0),
            8 => Value::from(self.string()?),
            10 => Value::from(self.u64()?),
            11 => Value::from(i64::from_le_bytes(self.number()?)),
            12 => Value::from(f64::from_le_bytes(self.number()?)),
            _ => bail!("Unsupported GGUF metadata type: {kind}"),
        })
    }
}
