//! Compiles the compute shader with glslc (or $GLSLC) when it's installed;
//! otherwise the committed SPIR-V next to the source is used (no network
//! needed).

use std::path::Path;
use std::process::Command;

fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    let glslc = std::env::var("GLSLC").unwrap_or_else(|_| "glslc".into());
    let name = "tilediff.comp";
    let src = Path::new("shaders").join(name);
    let committed = Path::new("shaders").join(format!("{name}.spv"));
    let dst = Path::new(&out).join(format!("{name}.spv"));
    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed={}", committed.display());
    println!("cargo:rerun-if-env-changed=GLSLC");
    let compiled = Command::new(glslc)
        .args(["-O", "-o"])
        .arg(&dst)
        .arg(&src)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !compiled {
        std::fs::copy(&committed, &dst).expect("copying the committed SPIR-V");
    }
}
