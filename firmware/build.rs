use std::{env, fs, path::PathBuf};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::copy("memory.x", out.join("memory.x")).unwrap();
    println!("cargo:rerun-if-changed=memory.x");
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rustc-link-arg=--nmagic");
    println!("cargo:rustc-link-arg=-Tlink.x");
    println!("cargo:rustc-check-cfg=cfg(hepha_wasm)");
    println!("cargo:rerun-if-env-changed=HEPHA_GUEST_DIR");
    println!("cargo:rerun-if-env-changed=HEPHA_TINYML_DIR");

    if let Ok(dir) = env::var("HEPHA_GUEST_DIR") {
        let dir = PathBuf::from(dir);
        for image in ["model.wasm", "import.wasm", "counter.wasm", "startup-hook.wasm"] {
            let path = dir.join(image);
            println!("cargo:rerun-if-changed={}", path.display());
            fs::copy(path, out.join(image)).unwrap();
        }
        println!("cargo:rustc-cfg=hepha_wasm");
    }
    if env::var_os("CARGO_FEATURE_TINYML_REPLAY").is_some() {
        let dir = PathBuf::from(env::var_os("HEPHA_TINYML_DIR").expect("prepare the pinned TinyML inputs"));
        for name in ["mnist-weights.bin", "mnist-images.bin", "asc-network.rs", "asc-inputs.bin"] {
            let path = dir.join(name);
            println!("cargo:rerun-if-changed={}", path.display());
            fs::copy(path, out.join(name)).unwrap();
        }
    }
}
