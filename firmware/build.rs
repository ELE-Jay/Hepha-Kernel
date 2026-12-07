use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::copy("memory.x", out.join("memory.x")).unwrap();
    println!("cargo:rerun-if-changed=memory.x");
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rustc-link-arg=--nmagic");
    println!("cargo:rustc-link-arg=-Tlink.x");
    println!("cargo:rustc-check-cfg=cfg(meldrt_wamr)");
    println!("cargo:rerun-if-env-changed=MELDRT_WAMR_LIB_DIR");
    println!("cargo:rerun-if-env-changed=MELDRT_ARM_CC");
    println!("cargo:rerun-if-changed=model.c");

    let compiler = env::var("MELDRT_ARM_CC").unwrap();
    let arch = ["-mcpu=cortex-m4", "-mthumb", "-mfpu=fpv4-sp-d16", "-mfloat-abi=hard"];
    let mut model = cc::Build::new();
    model.compiler(&compiler).file("model.c").opt_level(2);
    for flag in arch {
        model.flag(flag);
    }
    model.compile("meldrt_model");

    if let Ok(dir) = env::var("MELDRT_WAMR_LIB_DIR") {
        let dir = PathBuf::from(dir);
        let runtime = dir.join("libmeldrt_wamr.a");
        for image in ["model.wasm", "import.wasm", "counter.wasm", "startup-hook.wasm"] {
            let path = dir.join(image);
            println!("cargo:rerun-if-changed={}", path.display());
            fs::copy(path, out.join(image)).unwrap();
        }
        println!("cargo:rustc-cfg=meldrt_wamr");
        println!("cargo:rerun-if-changed={}", runtime.display());
        println!("cargo:rustc-link-arg=--start-group");
        println!("cargo:rustc-link-arg={}", runtime.display());
        for library in ["libc_nano.a", "libm.a", "libgcc.a", "libnosys.a"] {
            let output = Command::new(&compiler).args(arch)
                .arg(format!("-print-file-name={library}")).output().unwrap();
            let path = String::from_utf8(output.stdout).unwrap();
            assert!(output.status.success() && std::path::Path::new(path.trim()).is_file());
            println!("cargo:rustc-link-arg={}", path.trim());
        }
        println!("cargo:rustc-link-arg=--end-group");
    }
}
