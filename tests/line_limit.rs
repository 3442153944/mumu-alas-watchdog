//! 代码文件行数约束：所有源码/测试文件不得超过 1000 行。

use std::path::{Path, PathBuf};

fn collect_rs_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|value| value.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn source_files_at_most_1000_lines() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rs_files(&root.join("src"), &mut files);
    collect_rs_files(&root.join("tests"), &mut files);
    files.push(root.join("build.rs"));
    let mut violations = Vec::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let lines = text.lines().count();
        if lines > 1000 {
            violations.push(format!(
                "{}: {lines} 行（上限 1000）",
                path.strip_prefix(root).unwrap_or(&path).display()
            ));
        }
    }
    assert!(violations.is_empty(), "以下文件超过 1000 行:\n{}", violations.join("\n"));
}
