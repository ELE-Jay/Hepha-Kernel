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
    env = dict(os.environ, MELDRT_ARM_CC=str(arm_bin / "arm-none-eabi-gcc"),
               CARGO_TARGET_DIR=str(target), CARGO_PROFILE_RELEASE_DEBUG="0")
    env.pop("MELDRT_WAMR_LIB_DIR", None)
    if args.wamr_lib:
        env["MELDRT_WAMR_LIB_DIR"] = str(args.wamr_lib.resolve())
    mode = ["--offline"] if args.offline else []
    subprocess.run(["cargo", "build", "--bin", "hepha-f407", "--locked", "--release",
                    "--target", TARGET, "--jobs", "2", *mode],
                   cwd=HERE, env=env, check=True)

    elf = output / "workload.elf"
    shutil.copyfile(target / TARGET / "release/hepha-f407", elf)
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
    cli.add_argument("--wamr-lib", type=Path)
    cli.add_argument("--offline", action="store_true")
    build(cli.parse_args())
