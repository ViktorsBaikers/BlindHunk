use std::fmt::Write as _;
use std::path::Path;
use std::{env, fs};

const SKIP_FILES: [&str; 3] = ["package.json", "package-lock.json", "requirements-dev.txt"];

// Watches every scanned directory, including those holding a provisioned subtree (`.venv`,
// `node_modules`; never embedded), so a new direct file there is embedded on the next build.
// Cargo scans a watched directory recursively: provisioning reruns this script, which is cheap.
fn walk(dir: &Path, prefix: &str, files: &mut Vec<String>, watched: &mut Vec<String>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    watched.push(prefix.trim_end_matches('/').to_owned());
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|e| e.expect("dir entry"))
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().into_string().expect("utf-8 fixture name");
        let is_dir = entry.file_type().expect("file type").is_dir();
        if name.starts_with('.')
            || name == "node_modules"
            || (!is_dir && SKIP_FILES.contains(&name.as_str()))
        {
            continue;
        }
        let rel = format!("{prefix}{name}");
        if is_dir {
            walk(&entry.path(), &format!("{rel}/"), files, watched);
        } else {
            files.push(rel);
        }
    }
}

fn main() {
    let manifest = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let root = fs::canonicalize(Path::new(&manifest).join("../../fixtures/retry"))
        .expect("fixtures/retry");
    let mut files = Vec::new();
    let mut watched = Vec::new();
    walk(&root, "", &mut files, &mut watched);
    let mut table = String::from("pub static FILES: &[(&str, &[u8])] = &[\n");
    for rel in &files {
        let abs = root.join(rel);
        println!("cargo:rerun-if-changed={}", abs.display());
        writeln!(
            table,
            "    ({rel:?}, include_bytes!({:?})),",
            abs.to_str().expect("utf-8 path")
        )
        .unwrap();
    }
    table.push_str("];\npub static WATCHED: &[&str] = &[\n");
    for dir in &watched {
        writeln!(table, "    {dir:?},").unwrap();
    }
    table.push_str("];\n");
    let out = Path::new(&env::var("OUT_DIR").expect("OUT_DIR")).join("embedded.rs");
    fs::write(out, table).expect("write embedded.rs");
    println!("cargo:rerun-if-changed=build.rs");
}
