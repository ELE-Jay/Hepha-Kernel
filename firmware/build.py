"""Build the in-tree Hepha Kernel and the STM32F407 workload."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess


HERE = Path(__file__).resolve().parent
TARGET = "thumbv7em-none-eabihf"


def build(args):
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    arm_bin = args.arm_bin.resolve()
    target = Path(os.environ.get("CARGO_TARGET_DIR", output / "target")).resolve()
    env = dict(os.environ,
               CARGO_TARGET_DIR=str(target), CARGO_PROFILE_RELEASE_DEBUG="0")
    env.pop("HEPHA_GUEST_DIR", None)
    env.pop("HEPHA_TINYML_DIR", None)
    if args.guest_dir:
        env["HEPHA_GUEST_DIR"] = str(args.guest_dir.resolve())
    binary = "hepha-f407"
    feature = []
    if args.tinyml_dir:
        env["HEPHA_TINYML_DIR"] = str(args.tinyml_dir.resolve())
        binary = "hepha-tinyml-f407"
        feature = ["--features", "tinyml-replay"]
    if args.mpu_checks:
        binary = "hepha-mpu-f407"
        feature = ["--features", "mpu-checks"]
    mode = ["--offline"] if args.offline else []
    subprocess.run(["cargo", "build", "--bin", binary, "--locked", "--release",
                    "--target", TARGET, "--jobs", "2", *feature, *mode],
                   cwd=HERE, env=env, check=True)

    elf = output / "workload.elf"
    shutil.copyfile(target / TARGET / "release" / binary, elf)
    subprocess.run([str(arm_bin / "arm-none-eabi-objcopy"), "-O", "binary",
                    str(elf), str(output / "workload.bin")], check=True)
    with (output / "symbols.txt").open("w") as symbols:
        subprocess.run([str(arm_bin / "arm-none-eabi-nm"), "-S", str(elf)],
                       stdout=symbols, check=True)
    subprocess.run([str(arm_bin / "arm-none-eabi-size"), str(elf)], check=True)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--arm-bin", type=Path, required=True)
    workload = cli.add_mutually_exclusive_group()
    workload.add_argument("--guest-dir", type=Path)
    workload.add_argument("--tinyml-dir", type=Path)
    workload.add_argument("--mpu-checks", action="store_true")
    cli.add_argument("--offline", action="store_true")
    build(cli.parse_args())
