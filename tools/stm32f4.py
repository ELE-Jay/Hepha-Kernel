"""Locked, UID-bound OpenOCD access for the Hepha Kernel test board."""

from contextlib import contextmanager
from datetime import datetime
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory, gettempdir
from time import sleep


FLASH = 0x08000000
FLASH_BYTES = 0x100000
DEFAULT_LOCK = Path(gettempdir()) / "f407-board.lock"
CHIP_GUARD = (
    "mem2array chip 32 0xe0042000 1; mem2array fs 16 0x1fff7a22 1; "
    "if {(($chip(0) & 0xfff) != 0x413) || ($fs(0) != 1024)} {error WRONG_TARGET}; "
)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read(path):
    return json.loads(path.read_text())


def freeze(path, value):
    if path.exists():
        require(read(path) == value, "Recorded evidence differs at {}".format(path))
        return
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
    tmp.replace(path)


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def tclpath(path):
    value = str(path.resolve())
    require(not any(c in value for c in "{}\r\n"), "Unsupported OpenOCD path")
    return "{" + value + "}"


def openocd(log, commands, timeout=30, work_size=0):
    cli = [
        "openocd", "-f", "interface/stlink-v2.cfg",
        "-c", "set WORKAREASIZE " + hex(work_size),
        "-f", "target/stm32f4x.cfg",
        "-c", "gdb_port disabled; tcl_port disabled; telnet_port disabled; "
        "reset_config none; init; " + CHIP_GUARD + commands + "; shutdown",
    ]
    for attempt in range(3):
        with log.open("xb") as stream:
            proc = subprocess.run(cli, stdout=stream, stderr=subprocess.STDOUT, timeout=timeout)
        output = log.read_text(errors="replace")
        if not proc.returncode and "Error:" not in output:
            return output
        # Only retry a failed probe open, before any target command ran.
        if attempt == 2 or "Error: open failed\nin procedure 'init'" not in output:
            raise RuntimeError("OpenOCD failed. See {}".format(log))
        log.rename(log.with_name(f"{log.name}.usb-{attempt + 1}"))
        sleep(2)


def uid_guard(uid):
    require(isinstance(uid, list) and len(uid) == 3
            and all(isinstance(word, str) and re.fullmatch(r"[0-9a-fA-F]{8}", word) for word in uid),
            "Invalid board UID")
    return "mem2array uid 32 0x1fff7a10 3; " + "".join(
        "if {{$uid({}) != 0x{}}} {{error WRONG_CHIP_UID}}; ".format(i, word)
        for i, word in enumerate(uid)
    )


def identity(log):
    output = openocd(log, "reset halt; mdw 0x1fff7a10 3; mdw 0x1fff7a10 3; reset run")
    words = re.findall(r"0x1fff7a10:\s*((?:[0-9a-f]{8}\s+){2}[0-9a-f]{8})", output, re.I)
    require(len(words) == 2 and words[0].split() == words[1].split(),
            "No stable chip UID")
    return words[0].split()


def read_flash(dest, uid):
    openocd(dest.with_suffix(".log"), "reset halt; " + uid_guard(uid)
            + "dump_image {} {:#x} {:#x}; reset run".format(tclpath(dest), FLASH, FLASH_BYTES))
    require(dest.stat().st_size == FLASH_BYTES, "Flash readback is incomplete")
    return sha(dest)


def program(image, log, uid):
    require(8 < image.stat().st_size <= FLASH_BYTES, "Image exceeds board flash capacity")
    commands = "reset halt; " + uid_guard(uid)
    image = tclpath(image)
    commands += "flash write_image erase {0} {1:#x} bin; verify_image {0} {1:#x} bin; reset halt".format(
        image, FLASH)
    openocd(log, commands, timeout=90, work_size=0x2000)


@contextmanager
def board_lock(path):
    with path.open("a") as handle:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def record_reference(output, lock):
    """Record the test board's current firmware and identity through a readback."""
    with board_lock(lock):
        output.mkdir(parents=True, exist_ok=False)
        uid = identity(output / "identify.log")
        digest = read_flash(output / "original.bin", uid)
        freeze(output / "protocol.json", dict(uid=uid, original_flash=digest))


@contextmanager
def board_session(root, original, chip, lock, verified_backup=None, writes_flash=True):
    session = root / ("connection-" + datetime.now().strftime("%Y%m%d-%H%M%S-%f"))

    def snapshot(name):
        dest = session / (name + ".bin")
        if verified_backup is None:
            return read_flash(dest, chip)
        require(verified_backup.stat().st_size == FLASH_BYTES and sha(verified_backup) == original,
                "The persistent comparison backup differs")
        # Obtain a fresh hardware readback. Once it matches byte for byte,
        # the retained file can reference the existing persistent copy.
        with TemporaryDirectory(prefix="hepha-readback-") as tmp:
            captured = Path(tmp) / dest.name
            try:
                digest = read_flash(captured, chip)
            finally:
                for log in captured.parent.glob(captured.stem + ".log*"):
                    shutil.copyfile(log, session / log.name)
            require(digest == original and captured.read_bytes() == verified_backup.read_bytes(),
                    "Live Flash differs from the persistent backup")
        os.link(verified_backup, dest)
        return digest

    with board_lock(lock):
        session.mkdir()
        require(identity(session / "identify.log") == chip, "Board differs from the reference")
        freeze(root / "chip.json", chip)
        backup = session / "before.bin"
        require(snapshot("before") == original, "Existing flash differs from the reference")
        try:
            yield
        finally:
            require(sha(backup) == original, "Backup digest differs")
            if writes_flash:
                program(backup, root / "restore.log", chip)
            require(snapshot("after") == original, "Restored flash differs")
            freeze(session / "restored.json", dict(flash_sha256=original, original_reset_run=True))
