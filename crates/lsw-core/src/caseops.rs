use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "build",
    "zig-out",
    "bin",
    "obj",
    "node_modules",
    "verify-dumps",
    "deps",
    ".vscode",
];

#[derive(Debug, Clone, PartialEq, Eq)]
/// Case Hazard.
pub struct CaseHazard {
    /// Dir.
    pub dir: String,
    /// Names.
    pub names: Vec<String>,
}

/// Hazards.
pub fn hazards(root: &Path) -> Vec<CaseHazard> {
    let mut out = Vec::new();
    scan(root, root, &mut out);
    out.sort_by(|a, b| a.dir.cmp(&b.dir));
    out
}

fn scan(dir: &Path, root: &Path, out: &mut Vec<CaseHazard>) {
    const MAX_DIRS: usize = 100_000;
    const MAX_HAZARDS: usize = 100_000;
    const MAX_ENTRIES_PER_DIR: usize = 1_000_000;
    let mut stack = vec![dir.to_path_buf()];
    let mut queued = 1usize;
    while let Some(dir) = stack.pop() {
        if out.len() >= MAX_HAZARDS {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut folded: BTreeMap<Vec<u8>, Vec<String>> = BTreeMap::new();
        for entry in entries.flatten().take(MAX_ENTRIES_PER_DIR) {
            let raw = entry.file_name();
            let key = match raw.to_str() {
                Some(s) => s.to_lowercase().into_bytes(),
                None => raw.as_bytes().to_vec(),
            };
            let name = raw.to_string_lossy().into_owned();
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if is_dir && !SKIP_DIRS.contains(&name.as_str()) && queued < MAX_DIRS {
                queued += 1;
                stack.push(entry.path());
            }
            folded.entry(key).or_default().push(name);
        }
        for (_, mut names) in folded {
            if out.len() >= MAX_HAZARDS {
                break;
            }
            if names.len() > 1 {
                names.sort();
                let rel = dir.strip_prefix(root).unwrap_or(&dir);
                let label = rel.to_string_lossy();
                out.push(CaseHazard {
                    dir: if label.is_empty() {
                        ".".to_owned()
                    } else {
                        label.into_owned()
                    },
                    names,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_case_insensitive_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("README.md"), b"a").unwrap();
        std::fs::write(tmp.path().join("readme.md"), b"b").unwrap();
        std::fs::write(tmp.path().join("unique.txt"), b"c").unwrap();
        let h = hazards(tmp.path());
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].names, vec!["README.md", "readme.md"]);
    }

    #[test]
    fn clean_tree_has_no_hazards() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("main.c"), b"a").unwrap();
        std::fs::write(tmp.path().join("util.c"), b"b").unwrap();
        assert_eq!(hazards(tmp.path()), [] as [CaseHazard; 0]);
    }
}
