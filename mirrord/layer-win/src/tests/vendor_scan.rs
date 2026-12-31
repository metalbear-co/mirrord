//! The layer never reads a version resource inside the app.
//!
//! Some EDR possibly crashed an app when the layer called the version APIs in it, so those reads
//! run in a helper process the crash monitor starts (`mirrord vendor-scan`). The layer links
//! `utils-win` too, so neither crate may call them.

use std::path::{Path, PathBuf};

/// The calls that read a version resource. Written in two halves, so this file holds no whole one.
const VERSION_CALLS: [[&str; 2]; 3] = [
    ["GetFileVersion", "Info"],
    ["VerQuery", "Value"],
    ["winver", "::"],
];

/// Every `.rs` file under `directory`.
fn rust_files(directory: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![directory.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("read a source directory") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }
    files
}

#[test]
fn the_layer_crates_never_call_the_version_apis() {
    // The sources come in as the test's runfiles, the `data` its BUILD file lists.
    let layer_lib = mirrord_runfiles::runfile("layer-win/src/lib.rs");
    let crates = layer_lib
        .ancestors()
        .nth(3)
        .expect("the crates' directory, above `layer-win/src/lib.rs`");
    let calls = VERSION_CALLS.map(|[head, tail]| format!("{head}{tail}"));

    let mut found = Vec::new();
    for source in ["layer-win/src", "utils-win/src"] {
        let files = rust_files(&crates.join(source));
        assert!(
            !files.is_empty(),
            "{source} has no sources in the runfiles, so nothing would be scanned"
        );
        for file in files {
            let text = std::fs::read_to_string(&file).expect("read a source file");
            for (number, line) in text.lines().enumerate() {
                // Comments may name the APIs, to say why they are not called here.
                let code = line.split("//").next().unwrap_or_default();
                if calls.iter().any(|call| code.contains(call.as_str())) {
                    found.push(format!(
                        "{}:{}: {}",
                        file.strip_prefix(crates).unwrap_or(&file).display(),
                        number + 1,
                        line.trim()
                    ));
                }
            }
        }
    }

    assert!(
        found.is_empty(),
        "version-resource reads belong in the `mirrord vendor-scan` helper, not in code the \
         layer links:\n{}",
        found.join("\n")
    );
}
