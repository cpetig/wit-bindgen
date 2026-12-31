//! `--symmetric --async-api future`: the codegen tests only cover the default API.

use std::path::Path;
use std::process::Command;
use wit_bindgen_core::{Files, wit_parser::Resolve};

/// The same C++ type as the element of several streams, both imported and exported
#[test]
fn streams_in_both_directions() {
    if Command::new("clang++").arg("--version").output().is_err() {
        eprintln!("skipped: there is no clang++");
        return;
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    for name in ["import-export-stream", "import-export-stream-types"] {
        let mut resolve = Resolve::default();
        let wit = manifest.join(format!("../../tests/codegen/{name}.wit"));
        let package = resolve.push_file(wit).unwrap();
        let world = resolve.select_world(&[package], Some("w")).unwrap();
        let mut opts = wit_bindgen_cpp::Opts::default();
        opts.symmetric = true;
        opts.async_api = wit_bindgen_cpp::AsyncApi::Future;
        let mut files = Files::default();
        opts.build(None)
            .generate(&mut resolve, world, &mut files)
            .unwrap();
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("future_api_{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, contents) in files.iter() {
            std::fs::write(dir.join(name), contents).unwrap();
        }
        let output = Command::new("clang++")
            .args(["-std=c++17", "-fsyntax-only", "-I"])
            .arg(manifest.join("test_headers"))
            .arg("-I")
            .arg(manifest.join("../symmetric_executor/cpp-client"))
            .arg(dir.join("w.cpp"))
            .output()
            .unwrap();
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{name}: {errors}");
    }
}
