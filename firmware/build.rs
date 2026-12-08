use std::{env, fs, path::PathBuf};

fn link_archive_inputs(dir: PathBuf) {
    let link_inputs = dir.join("link-inputs.txt");
    println!("cargo:rerun-if-changed={}", link_inputs.display());
    println!("cargo:rustc-link-arg=--start-group");
    for line in fs::read_to_string(link_inputs).unwrap().lines() {
        println!("cargo:rerun-if-changed={line}");
        println!("cargo:rustc-link-arg={line}");
    }
    println!("cargo:rustc-link-arg=--end-group");
}

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::copy("memory.x", out.join("memory.x")).unwrap();
    println!("cargo:rerun-if-changed=memory.x");
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rustc-link-arg=--nmagic");
    if env::var_os("CARGO_FEATURE_PHASE2_RESOURCES").is_some() {
        println!("cargo:rustc-link-arg=--defsym=HEPHA_RESOURCE_LAYOUT=1");
    }
    if env::var_os("CARGO_FEATURE_SENSOR_REPLAY").is_some() {
        println!("cargo:rustc-link-arg=--defsym=HEPHA_SENSOR_REPLAY=1");
        if env::var_os("CARGO_FEATURE_SENSOR_FLASH").is_none() {
            println!("cargo:rustc-link-arg=--defsym=HEPHA_SRAM_LOAD=1");
        }
    }
    if env::var_os("CARGO_FEATURE_VISION_SRAM").is_some() {
        for symbol in ["HEPHA_SRAM_LOAD", "HEPHA_VISION_SRAM"] {
            println!("cargo:rustc-link-arg=--defsym={symbol}=1");
        }
    }
    println!("cargo:rustc-link-arg=-Tlink.x");
    println!("cargo:rustc-check-cfg=cfg(hepha_wasm)");
    println!("cargo:rerun-if-env-changed=HEPHA_GUEST_DIR");
    println!("cargo:rerun-if-env-changed=HEPHA_TINYML_DIR");
    println!("cargo:rerun-if-env-changed=HEPHA_SENSOR_REPLAY_DIR");
    println!("cargo:rerun-if-env-changed=HEPHA_VISION_REPLAY_DIR");
    println!("cargo:rerun-if-env-changed=HEPHA_PHASE2_EXIT_DIR");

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
    if env::var_os("CARGO_FEATURE_SENSOR_REPLAY").is_some() {
        let dir = PathBuf::from(env::var_os("HEPHA_SENSOR_REPLAY_DIR").expect("prepare sensor replay"));
        let mut inputs = vec!["recorded-inputs.bin", "releases.rs"];
        if env::var_os("CARGO_FEATURE_SENSOR_STAGES").is_some() {
            inputs.push("priors.rs");
        }
        for name in inputs {
            let path = dir.join(name);
            println!("cargo:rerun-if-changed={}", path.display());
            fs::copy(path, out.join(name)).unwrap();
        }
        link_archive_inputs(dir);
    }
    if env::var_os("CARGO_FEATURE_VISION_REPLAY").is_some() {
        let dir = env::var_os("HEPHA_VISION_REPLAY_DIR").expect("prepare the archived NNoM engine");
        link_archive_inputs(PathBuf::from(dir));
    }
    if env::var_os("CARGO_FEATURE_PHASE2_EXIT").is_some() {
        let dir = PathBuf::from(env::var_os("HEPHA_PHASE2_EXIT_DIR").expect("prepare the frozen exit inputs"));
        for name in ["mnist-weights.bin", "mnist-exit-head.bin", "phase2-images.bin", "phase2-margin.bin"] {
            let file = dir.join(name);
            println!("cargo:rerun-if-changed={}", file.display());
            fs::copy(file, out.join(name)).unwrap();
        }
    }
}
