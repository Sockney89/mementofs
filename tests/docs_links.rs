//! Every relative Markdown link in the published docs must resolve.

use std::path::{Path, PathBuf};

fn markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read docs dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            markdown_files(&path, out);
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

fn links(text: &str) -> Vec<&str> {
    let mut links = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("](") {
        let after = &rest[start + 2..];
        let Some(end) = after.find(')') else {
            break;
        };
        links.push(after[..end].trim());
        rest = &after[end + 1..];
    }
    links
}

#[test]
fn documentation_links_exist() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = vec![
        root.join("README.md"),
        root.join("CHANGELOG.md"),
        root.join("CONTRIBUTING.md"),
        root.join("SECURITY.md"),
    ];
    markdown_files(&root.join("docs"), &mut files);
    markdown_files(&root.join("packaging"), &mut files);

    let mut checked = 0;
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for link in links(&text) {
            if link.starts_with("http")
                || link.starts_with('#')
                || link.starts_with("mailto:")
                || link.starts_with("anchor")
            {
                continue;
            }
            let target = link.split('#').next().unwrap_or(link);
            if target.is_empty() {
                continue;
            }
            let resolved = file.parent().unwrap().join(target);
            assert!(
                resolved.exists(),
                "{}: broken link `{link}`",
                file.display()
            );
            checked += 1;
        }
    }
    assert!(
        checked > 40,
        "expected to check the docs set, got {checked}"
    );
}
