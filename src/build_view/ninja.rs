//! Recorded output timings and compiler-discovered inputs from Ninja logs.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use super::absolute;

pub(super) fn timings(root: &Path) -> HashMap<PathBuf, u64> {
    let Ok(file) = File::open(root.join(".ninja_log")) else {
        return HashMap::new();
    };
    let mut lines = BufReader::new(file).lines().map_while(Result::ok);
    if !matches!(
        lines.next().as_deref(),
        Some("# ninja log v5" | "# ninja log v6" | "# ninja log v7")
    ) {
        return HashMap::new();
    }
    lines
        .filter_map(|line| {
            let mut fields = line.splitn(5, '\t');
            let start = fields.next()?.parse().ok()?;
            let end = fields.next()?.parse::<u64>().ok()?;
            let output = fields.nth(1)?;
            fields.next()?;
            Some((absolute(root, Path::new(output)), end.checked_sub(start)?))
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Dependencies {
    paths: Vec<PathBuf>,
    inputs: HashMap<PathBuf, Vec<usize>>,
}

impl Dependencies {
    pub(super) fn get(&self, output: &Path) -> Option<impl ExactSizeIterator<Item = &Path>> {
        Some(
            self.inputs
                .get(output)?
                .iter()
                .map(|&id| self.paths[id].as_path()),
        )
    }
}

pub(super) fn dependencies(root: &Path) -> Option<Dependencies> {
    let bytes = fs::read(root.join(".ninja_deps")).ok()?;
    let bytes = bytes.strip_prefix(b"# ninjadeps\n")?;
    let (version, mut tail) = bytes.split_first_chunk::<4>()?;
    let word = match *version {
        [4, 0, 0, 0] => u32::from_le_bytes,
        [0, 0, 0, 4] => u32::from_be_bytes,
        _ => return None,
    };
    let mut deps = Dependencies::default();
    while let Some((header, bytes)) = tail.split_first_chunk::<4>() {
        let header = word(*header);
        let size = (header & 0x7fff_ffff) as usize;
        let Some((record, rest)) = bytes.split_at_checked(size) else {
            // Ninja may be writing the next record while the viewer reads it.
            break;
        };
        tail = rest;
        if !size.is_multiple_of(4) {
            break;
        }
        if header & 0x8000_0000 == 0 {
            let Some((path, checksum)) = record.split_last_chunk::<4>() else {
                break;
            };
            if word(*checksum) != !(deps.paths.len() as u32) {
                break;
            }
            let name = path.split(|&byte| byte == 0).next().unwrap_or_default();
            deps.paths
                .push(absolute(root, Path::new(&*String::from_utf8_lossy(name))));
        } else if let Some((header, inputs)) = record.split_first_chunk::<12>() {
            let id = word(header[..4].try_into().unwrap()) as usize;
            if let Some(output) = deps.paths.get(id) {
                let inputs = inputs
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&id| word(id) as usize)
                    .collect::<Vec<_>>();
                if inputs.iter().all(|&id| id < deps.paths.len()) {
                    deps.inputs.insert(output.clone(), inputs);
                }
            }
        }
    }
    Some(deps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_latest_records_and_ignores_an_incomplete_dependency_tail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join(".ninja_log"),
            "# ninja log v7\n1\t10\t123\ttarget.o\tabc\n5\t20\t124\ttarget.o\tabc\n1\t",
        )
        .unwrap();
        assert_eq!(timings(root)[&root.join("target.o")], 15);

        let mut deps = b"# ninjadeps\n\x04\x00\x00\x00".to_vec();
        for (id, name) in [b"target.o".as_slice(), b"old.h\0\0\0", b"new.h\0\0\0"]
            .into_iter()
            .enumerate()
        {
            deps.extend(12_u32.to_le_bytes());
            deps.extend(name);
            deps.extend((!(id as u32)).to_le_bytes());
        }
        for id in [1_u32, 2] {
            for word in [0x8000_0010_u32, 0, 0, 0, id] {
                deps.extend(word.to_le_bytes());
            }
        }
        deps.extend(0x8000_0010_u32.to_le_bytes());
        fs::write(root.join(".ninja_deps"), deps).unwrap();
        assert_eq!(
            dependencies(root)
                .unwrap()
                .get(&root.join("target.o"))
                .unwrap()
                .collect::<Vec<_>>(),
            [root.join("new.h")],
        );
    }
}
