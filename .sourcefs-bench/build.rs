use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=shim/ninja_shim.c");
    let out = format!("{}/ninja_shim.so", std::env::var("OUT_DIR").unwrap());
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let ok = Command::new(cc)
        .args(["-O2", "-Wall", "-shared", "-fPIC", "shim/ninja_shim.c", "-o", &out, "-ldl"])
        .status()
        .expect("C compiler not found")
        .success();
    assert!(ok, "building the ninja shim failed");
}
