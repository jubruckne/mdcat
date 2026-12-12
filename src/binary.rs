//! Content-based binary fallback and streaming hex dumps.
use std::{
    fs::File,
    io::{self, BufReader, Read, Write},
    path::Path,
};

/// Indicates that the input cannot be displayed as a text document.
#[derive(Debug)]
pub struct BinaryData;

impl std::fmt::Display for BinaryData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("file contains binary data")
    }
}

impl std::error::Error for BinaryData {}

/// Stop at binary control bytes or malformed UTF-8. A partial UTF-8 sequence
/// at the end of a read must be validated together with the following bytes.
pub fn read_text(path: &Path) -> anyhow::Result<String> {
    let mut file = File::open(path)?;
    let mut bytes = Vec::new();
    let mut valid = 0;
    let mut chunk = [0; 32768];
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            return String::from_utf8(bytes).map_err(|_| BinaryData.into());
        }
        if chunk[..n]
            .iter()
            .any(|b| matches!(b, 0..=6 | 14..=26 | 28..=31))
        {
            return Err(BinaryData.into());
        }
        bytes.extend_from_slice(&chunk[..n]);
        match std::str::from_utf8(&bytes[valid..]) {
            Ok(_) => valid = bytes.len(),
            Err(e) if e.error_len().is_none() => valid += e.valid_up_to(),
            Err(_) => return Err(BinaryData.into()),
        }
    }
}

/// Preserve reader errors for text and inaccessible paths. Unknown binary
/// payloads with misleading extensions can still be inspected.
pub fn fallback(path: &Path, error: &anyhow::Error) -> bool {
    error.is::<BinaryData>()
        || (path.is_file() && read_text(path).is_err_and(|e| e.is::<BinaryData>()))
}

/// Render only printable ASCII in the character column.
pub fn printable(byte: u8) -> char {
    if (32..127).contains(&byte) {
        byte as char
    } else {
        '.'
    }
}

/// Stream a fixed-width hex dump without sending binary data to the terminal.
pub fn dump(path: &Path, mut out: impl Write) -> io::Result<()> {
    let file = File::open(path)?;
    let width = format!("{:08X}", file.metadata()?.len().saturating_sub(1)).len();
    let mut input = BufReader::new(file);
    let mut offset = 0u64;
    let mut row = [0; 16];
    loop {
        let mut len = 0;
        while len < row.len() {
            let n = input.read(&mut row[len..])?;
            if n == 0 {
                break;
            }
            len += n;
        }
        if len == 0 {
            break;
        }
        write!(out, "{offset:0width$X}  ")?;
        for (i, b) in row.iter().enumerate() {
            if i == 8 {
                write!(out, " ")?;
            }
            if i < len {
                write!(out, "{b:02X} ")?;
            } else {
                write!(out, "   ")?;
            }
        }
        writeln!(
            out,
            " |{}|",
            row[..len]
                .iter()
                .copied()
                .map(printable)
                .collect::<String>()
        )?;
        offset += len as u64;
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detect_across_reads_and_dump_literal_bytes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let text = format!("{}界", "x".repeat(32767));
        std::fs::write(file.path(), &text).unwrap();
        assert_eq!(read_text(file.path()).unwrap(), text);
        std::fs::write(file.path(), [0x41, 0x1b, 0, 0xff]).unwrap();
        assert!(read_text(file.path()).unwrap_err().is::<BinaryData>());
        let mut out = vec![];
        dump(file.path(), &mut out).unwrap();
        let dump = String::from_utf8(out).unwrap();
        assert!(dump.starts_with("00000000  41 1B 00 FF"));
        assert!(dump.ends_with("|A...|\n"));
        std::fs::write(file.path(), [0xe2, 0x82]).unwrap();
        assert!(read_text(file.path()).unwrap_err().is::<BinaryData>());
    }
}
