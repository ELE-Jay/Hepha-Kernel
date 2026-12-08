fn main() {
    println!("cargo:rustc-link-arg=-Tlinkall.x");
    println!("cargo:rerun-if-env-changed=HEPHA_GUEST_DIR");
    println!("cargo:rerun-if-env-changed=HEPHA_TINYML_DIR");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let wasm = ["model.wasm", "import.wasm", "counter.wasm", "startup-hook.wasm"];
    let tinyml = ["mnist-weights.bin", "mnist-images.bin", "asc-network.rs", "asc-inputs.bin"];
    for (key, files) in [("HEPHA_GUEST_DIR", wasm), ("HEPHA_TINYML_DIR", tinyml)] {
        if let Some(dir) = std::env::var_os(key) {
            let dir = std::path::PathBuf::from(dir);
            for name in files {
                let path = dir.join(name);
                println!("cargo:rerun-if-changed={}", path.display());
                std::fs::copy(&path, out.join(name)).expect("stage the pinned workload input");
            }
        }
    }
}
