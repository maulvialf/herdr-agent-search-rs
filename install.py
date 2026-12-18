#!/usr/bin/env python3
"""Build agent-search and install it.

    python3 -I install.py [--bin-only | --no-mod] [--dry-run]

1. cargo build --release --locked
2. If a herdr-app config dir exists (~/.config/herdr-app), copy mod/* and the binary into
   <config>/mods/agent-search/ (skipped with --bin-only / --no-mod).
3. Always copy the binary to ~/.local/bin/agent-search, where remote searches find it.

No sudo, no shell, no network except what cargo fetches from crates.io.
"""
import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
EXE = "agent-search.exe" if os.name == "nt" else "agent-search"


def find_cargo():
    found = shutil.which("cargo")
    if found:
        return found
    fallback = Path.home() / ".cargo" / "bin" / ("cargo.exe" if os.name == "nt" else "cargo")
    return str(fallback) if fallback.is_file() else None


def herdr_config_dir():
    xdg = os.environ.get("XDG_CONFIG_HOME")
    base = Path(xdg) if xdg else Path.home() / ".config"
    d = base / "herdr-app"
    return d if d.is_dir() else None


def copy(src, dst, mode, dry):
    print(f"  copy {src} -> {dst} (mode {oct(mode)})")
    if dry:
        return
    dst.parent.mkdir(parents=True, exist_ok=True)
    tmp = dst.with_name(f".{dst.name}.tmp{os.getpid()}")
    shutil.copyfile(src, tmp)
    os.chmod(tmp, mode)
    os.replace(tmp, dst)  # atomic: a running search keeps its old inode


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin-only", "--no-mod", dest="bin_only", action="store_true",
                    help="skip the herdr mod; only install ~/.local/bin/agent-search (headless machines)")
    ap.add_argument("--dry-run", action="store_true", help="print what would be done, change nothing")
    args = ap.parse_args()
    dry = args.dry_run

    cargo = find_cargo()
    if not cargo:
        sys.exit("cargo not found (install Rust from https://rustup.rs)")
    cmd = [cargo, "build", "--release", "--locked"]
    print(f"build: {' '.join(cmd)} (in {ROOT})")
    if not dry:
        r = subprocess.run(cmd, cwd=ROOT)
        if r.returncode:
            sys.exit(f"cargo build failed ({r.returncode})")
    binary = ROOT / "target" / "release" / EXE
    if not dry and not binary.is_file():
        sys.exit(f"built binary missing: {binary}")

    if args.bin_only:
        print("mod: skipped (--bin-only)")
    else:
        cfg = herdr_config_dir()
        if cfg is None:
            print("mod: skipped (no ~/.config/herdr-app here; this looks like a headless machine)")
        else:
            dest = cfg / "mods" / "agent-search"
            print(f"mod: {dest}")
            for f in sorted((ROOT / "mod").iterdir()):
                if f.is_file():
                    copy(f, dest / f.name, 0o644, dry)
            copy(binary, dest / EXE, 0o755, dry)
            stale = dest / "search.py"
            if stale.exists():
                print(f"  note: {stale} is from the Python version and is no longer used")

    local_bin = Path.home() / ".local" / "bin"
    print(f"bin: {local_bin / EXE}")
    copy(binary, local_bin / EXE, 0o755, dry)
    if not dry:
        r = subprocess.run([str(local_bin / EXE), "--version"], capture_output=True, text=True)
        print(f"  installed: {r.stdout.strip() or r.stderr.strip()}")
    if str(local_bin) not in os.environ.get("PATH", "").split(os.pathsep):
        print(f"  note: {local_bin} is not on PATH; remote searches still find it there")
    print("dry run: nothing changed" if dry else "done")


if __name__ == "__main__":
    main()
