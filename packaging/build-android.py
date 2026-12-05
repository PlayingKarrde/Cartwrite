"""Cross-compiles cartwrite-cli for Android with the Android NDK, and optionally copies it to a device.

    python packaging/build-android.py [--ndk DIR] [--target TRIPLE] [--api LEVEL] [--push [SERIAL]]

The NDK is found from --ndk, ANDROID_NDK_HOME, ANDROID_NDK_ROOT, or the newest version under the SDK's ndk folder
(ANDROID_HOME, ANDROID_SDK_ROOT, or the usual SDK locations). Prints the path of the built binary.

--push copies it to /data/local/tmp/cartwrite-cli on the device with adb (the only device, or SERIAL) and runs it
once to check that it starts.
"""
import argparse
import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEVICE_PATH = "/data/local/tmp/cartwrite-cli"


def sdk_dirs() -> list[Path]:
    out = [Path(os.environ[v]) for v in ("ANDROID_HOME", "ANDROID_SDK_ROOT") if os.environ.get(v)]
    home = Path.home()
    if os.environ.get("LOCALAPPDATA"):
        out.append(Path(os.environ["LOCALAPPDATA"]) / "Android" / "Sdk")
    out += [home / "Android" / "Sdk", home / "Library" / "Android" / "sdk", Path("C:/Android/sdk")]
    return out


def find_ndk(given: str | None) -> Path:
    for v in (given, os.environ.get("ANDROID_NDK_HOME"), os.environ.get("ANDROID_NDK_ROOT")):
        if v:
            return Path(v)
    for sdk in sdk_dirs():
        versions = sorted((sdk / "ndk").glob("*"), key=lambda p: [int(x) for x in p.name.split(".") if x.isdigit()])
        if versions:
            return versions[-1]
        if (sdk / "ndk-bundle").is_dir():
            return sdk / "ndk-bundle"
    sys.exit("No Android NDK found. Install one with the SDK manager, or pass --ndk.")


def ndk_major(ndk: Path) -> int:
    for line in (ndk / "source.properties").read_text().splitlines():
        if line.startswith("Pkg.Revision"):
            return int(line.split("=")[1].strip().split(".")[0])
    return 0


def host_tag() -> str:
    system = platform.system()
    # The NDK ships x86_64 host tools only; Apple silicon runs them under Rosetta.
    return {"Windows": "windows-x86_64", "Linux": "linux-x86_64", "Darwin": "darwin-x86_64"}[system]


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--ndk")
    ap.add_argument("--target", default="aarch64-linux-android")
    ap.add_argument("--api", type=int, default=29, help="minimum Android API level (default 29, Android 10)")
    ap.add_argument("--push", nargs="?", const="", metavar="SERIAL")
    args = ap.parse_args()

    ndk = find_ndk(args.ndk)
    bin_dir = ndk / "toolchains" / "llvm" / "prebuilt" / host_tag() / "bin"
    if not bin_dir.is_dir():
        sys.exit(f"{ndk} doesn't look like an NDK: {bin_dir} is missing.")
    # The clang wrapper is named for the C target, which for 32-bit ARM differs from Rust's triple.
    clang_target = "armv7a-linux-androideabi" if args.target.startswith("armv7") else args.target
    ext = ".cmd" if platform.system() == "Windows" else ""
    clang = bin_dir / f"{clang_target}{args.api}-clang{ext}"
    if not clang.exists():
        sys.exit(f"{clang} not found. This NDK may not support API level {args.api}; try another --api.")

    env_target = args.target.replace("-", "_")
    env = dict(os.environ)
    env[f"CC_{env_target}"] = str(clang)
    env[f"AR_{env_target}"] = str(bin_dir / f"llvm-ar{'.exe' if ext else ''}")
    env[f"CARGO_TARGET_{env_target.upper()}_LINKER"] = str(clang)

    major = ndk_major(ndk)
    if major < 25:
        # Rust links against libunwind, which NDKs before r25 don't have; their libgcc provides the same symbols.
        shim = ROOT / "target" / "android-ndk-shim"
        shim.mkdir(parents=True, exist_ok=True)
        (shim / "libunwind.a").write_text("INPUT(-lgcc)\n")
        flags = env.get(f"CARGO_TARGET_{env_target.upper()}_RUSTFLAGS", "")
        env[f"CARGO_TARGET_{env_target.upper()}_RUSTFLAGS"] = f"{flags} -L {shim.as_posix()}".strip()
    print(f"NDK r{major} at {ndk}, target {args.target}, API {args.api}", file=sys.stderr)

    subprocess.run(["rustup", "target", "add", args.target], check=True)
    subprocess.run(
        ["cargo", "build", "--release", "-p", "cartwrite-cli", "--target", args.target], cwd=ROOT, env=env, check=True
    )
    binary = ROOT / "target" / args.target / "release" / "cartwrite-cli"
    print(binary)

    if args.push is not None:
        adb = shutil.which("adb") or next(
            (str(p) for s in sdk_dirs() for p in [s / "platform-tools" / f"adb{'.exe' if ext else ''}"] if p.exists()),
            None,
        )
        if not adb:
            sys.exit("adb not found. Put the SDK's platform-tools on PATH.")
        dev = [adb] + (["-s", args.push] if args.push else [])
        subprocess.run(dev + ["push", str(binary), DEVICE_PATH], check=True)
        subprocess.run(dev + ["shell", f"chmod 755 {DEVICE_PATH} && {DEVICE_PATH} >/dev/null 2>&1; [ $? -eq 2 ]"], check=True)
        print(f"Copied to {DEVICE_PATH} and checked that it runs.", file=sys.stderr)


if __name__ == "__main__":
    main()
