fn main() {
    println!("cargo:rustc-link-arg=-Tlinkall.x");
    println!("cargo:rerun-if-env-changed=HEPHA_GUEST_DIR");
    println!("cargo:rerun-if-env-changed=HEPHA_TINYML_DIR");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let wasm = ["model.wasm", "import.wasm", "counter.wasm", "startup-hook.wasm"];
    let tinyml = ["mnist-weights.bin", "mnist-images.bin", "asc-network.rs", "asc-inputs.bin"];
    let phase2 = ["mnist-exit-head.bin", "phase2-images.bin", "phase2-margin.bin"];
    let speech = ["speech-parameters.bin", "speech-inputs.bin", "speech-margin.bin"];
    for (key, files) in [("HEPHA_GUEST_DIR", wasm.as_slice()), ("HEPHA_TINYML_DIR", tinyml.as_slice()),
                         ("HEPHA_PHASE2_EXIT_DIR", phase2.as_slice()), ("HEPHA_PHASE2_SPEECH_DIR", speech.as_slice())] {
        println!("cargo:rerun-if-env-changed={key}");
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
