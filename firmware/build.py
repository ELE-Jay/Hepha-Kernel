"""Build the pinned RusT-thread board port for Hepha Kernel."""

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess


HERE = Path(__file__).resolve().parent
TARGET = "thumbv7em-none-eabihf"
UPSTREAM = "4c178e11c0e23a8bcf126d355c915a4210046225"
SOURCE_HASH = "3225f82077c748fdcbeb365a8408f78bcd2c8bd8b281a0ddc9638cf2a51715ea"


def edit(path, old, new):
    content = path.read_text()
    if content.count(old) != 1:
        raise ValueError("Unexpected pinned source at {}".format(path))
    path.write_text(content.replace(old, new))


def update_lock(path):
    # Moving to the already pinned cortex-m 0.7.7 removes its legacy forwarders
    # and their otherwise-unused dependencies. Preserve every other version.
    marker = "\n[[package]]\n"
    obsolete = {'name = "{}"'.format(dep)
                for dep in ("aligned", "as-slice", "generic-array", "typenum", "version_check")}
    packages = []
    for stanza in path.read_text().split(marker):
        name = stanza.splitlines()[0] if stanza else ""
        if name in obsolete:
            continue
        if stanza.startswith('name = "cortex-m"\nversion = "0.') and 'version = "0.7.7"' not in stanza:
            continue
        packages.append(stanza.replace('"cortex-m 0.5.11"', '"cortex-m"')
                        .replace('"cortex-m 0.7.7"', '"cortex-m"'))
    path.write_text(marker.join(packages))


def prepare(upstream, source):
    kernel = upstream / "src/rtthread_rt"
    kernel_files = (file for file in kernel.rglob("*.rs") if not file.name.startswith("."))
    files = sorted({upstream / "Cargo.toml", upstream / "Cargo.lock", *kernel_files})
    digest = hashlib.sha256()
    for file in files:
        name = file.relative_to(upstream).as_posix().encode()
        digest.update(name + b"\0" + hashlib.sha256(file.read_bytes()).digest())
    if digest.hexdigest() != SOURCE_HASH:
        raise ValueError("RusT-thread source differs from the pinned " + UPSTREAM)
    for file in files:
        dest = source / file.relative_to(upstream)
        dest.parent.mkdir(parents=True, exist_ok=True)
        if not dest.is_file() or dest.read_bytes() != file.read_bytes():
            shutil.copyfile(file, dest)
    for dest, name in (
        ("src/main.rs", "main.rs"),
        ("src/joint.rs", "joint.rs"),
        ("src/wasm.rs", "wasm.rs"),
        ("src/wasm_checks.rs", "wasm_checks.rs"),
        ("src/rtthread_rt/hardware/context.rs", "context.rs"),
        ("src/rtthread_rt/mem/allocator.rs", "allocator.rs"),
        ("build.rs", "build.rs"),
        ("memory.x", "memory.x"),
        ("model.c", "model.c"),
    ):
        shutil.copyfile(HERE / name, source / dest)
    edit(source / "Cargo.toml", '[features]', '[features]\nfpu = []')
    edit(source / "Cargo.toml", 'version = "0.5.8"', 'version = "=0.7.7"')
    edit(source / "Cargo.toml", '"stm32f405"', '"stm32f407"')
    update_lock(source / "Cargo.lock")
    edit(source / "src/rtthread_rt/rtconfig.rs",
         "RT_TICK_PER_SECOND: u32 = 1000000", "RT_TICK_PER_SECOND: u32 = 1000")
    edit(source / "src/rtthread_rt/hardware/cpuport.rs",
         "(*stack_frame).flag = 0;", "(*stack_frame).flag = 0xffff_fffd;")
    edit(source / "src/rtthread_rt/thread/scheduler.rs",
         "    {\n        let mut scheduler = RT_SCHEDULER.exclusive_access();\n"
         "        if scheduler.lock_nest > 0 {\n"
         "            rt_hw_interrupt_enable(level);\n            return;\n        }\n"
         "        // 此处scheduler的借用已经释放\n    }",
         "    let locked = RT_SCHEDULER.exclusive_session(|scheduler| scheduler.lock_nest > 0);\n"
         "    if locked {\n        rt_hw_interrupt_enable(level);\n        return;\n    }")
    ipc = source / "src/rtthread_rt/ipc.rs"
    edit(ipc, "queue[i].inner.field_ptr(|thread| &thread.current_priority) > "
         "thread.inner.field_ptr(|thread| &thread.current_priority)",
         "queue[i].inner.exclusive_access().current_priority > "
         "thread.inner.exclusive_access().current_priority")
    # Finish the release decision before PendSV can suspend the releasing task.
    edit(ipc, "    rt_hw_interrupt_enable(level);\n    if need_schedule {\n"
         "        rt_schedule();\n    }",
         "    if need_schedule {\n        rt_schedule();\n    }\n"
         "    rt_hw_interrupt_enable(level);")
    with ipc.open("a") as output:
        output.write((HERE / "ipc_additions.rs").read_text())
    for file in (source / "src/rtthread_rt").rglob("*.rs"):
        content = file.read_text()
        keep = [line for line in content.splitlines(keepends=True)
                if not line.lstrip().startswith("use cortex_m_semihosting::")]
        if len(keep) != len(content.splitlines()):
            file.write_text("".join(keep))


def build(args):
    output = args.output.resolve()
    source = output / "source"
    prepare(args.upstream.resolve(), source)
    env = dict(os.environ, MELDRT_ARM_CC=str(args.arm_bin / "arm-none-eabi-gcc"),
               CARGO_PROFILE_RELEASE_DEBUG="0")
    env.pop("MELDRT_WAMR_LIB_DIR", None)
    if args.wamr_lib:
        env["MELDRT_WAMR_LIB_DIR"] = str(args.wamr_lib.resolve())
    target = Path(env.get("CARGO_TARGET_DIR", output / "target")).resolve()
    env["CARGO_TARGET_DIR"] = str(target)
    mode = ["--offline"] if args.offline else []
    subprocess.run(["cargo", "build", "--locked", "--release", "--target", TARGET,
                    "--features", "fpu", "--jobs", "2", *mode],
                   cwd=source, env=env, check=True)
    elf = output / "workload.elf"
    shutil.copyfile(target / TARGET / "release/RusT-thread", elf)
    subprocess.run([str(args.arm_bin / "arm-none-eabi-objcopy"), "-O", "binary",
                    str(elf), str(output / "workload.bin")], check=True)
    with (output / "symbols.txt").open("w") as symbols:
        subprocess.run([str(args.arm_bin / "arm-none-eabi-nm"), "-S", str(elf)],
                       stdout=symbols, check=True)
    subprocess.run([str(args.arm_bin / "arm-none-eabi-size"), str(elf)], check=True)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--upstream", type=Path,
                     default=HERE.parent / "third_party/rust-thread/src/RusT-thread")
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--arm-bin", type=Path, required=True)
    cli.add_argument("--wamr-lib", type=Path)
    cli.add_argument("--offline", action="store_true")
    build(cli.parse_args())
