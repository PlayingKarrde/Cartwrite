"""Cross-compiles Cartwrite for Android with the Android NDK, and optionally puts it on a device.

    python packaging/build-android.py [--app] [--ndk DIR] [--target TRIPLE] [--api LEVEL] [--push [SERIAL]]

Without --app it builds cartwrite-cli. With --app it builds the app (crates/cartwrite-android) into a debug-signed
APK, target/android/Cartwrite-<version>-<abi>.apk, which needs the SDK's build-tools and a platform as well, and Java
for apksigner. Prints the path of what it built.

The NDK is found from --ndk, ANDROID_NDK_HOME, ANDROID_NDK_ROOT, or the newest version under the SDK's ndk folder
(ANDROID_HOME, ANDROID_SDK_ROOT, or the usual SDK locations).

--push uses adb on the only connected device, or SERIAL. It installs and starts the APK, or copies the CLI to
/data/local/tmp/cartwrite-cli and runs it once to check that it starts.
"""
import argparse
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEVICE_PATH = "/data/local/tmp/cartwrite-cli"
PACKAGE = "io.github.playingkarrde.cartwrite"
# Android 15 makes apps that target it draw under the system bars, which the app doesn't allow for yet.
MAX_TARGET_SDK = 34
ABIS = {"aarch64": "arm64-v8a", "armv7": "armeabi-v7a", "x86_64": "x86_64", "i686": "x86"}
WINDOWS = platform.system() == "Windows"


def version_key(p: Path) -> list[int]:
    return [int(x) for x in re.findall(r"\d+", p.name)]


def sdk_dirs() -> list[Path]:
    out = [Path(os.environ[v]) for v in ("ANDROID_HOME", "ANDROID_SDK_ROOT") if os.environ.get(v)]
    home = Path.home()
    if os.environ.get("LOCALAPPDATA"):
        out.append(Path(os.environ["LOCALAPPDATA"]) / "Android" / "Sdk")
    out += [home / "Android" / "Sdk", home / "Library" / "Android" / "sdk", Path("C:/Android/sdk")]
    return [d for d in out if d.is_dir()]


def find_sdk() -> Path:
    for sdk in sdk_dirs():
        if (sdk / "build-tools").is_dir() and (sdk / "platforms").is_dir():
            return sdk
    sys.exit("No Android SDK with build-tools and a platform found. Set ANDROID_HOME.")


def find_ndk(given: str | None) -> Path:
    for v in (given, os.environ.get("ANDROID_NDK_HOME"), os.environ.get("ANDROID_NDK_ROOT")):
        if v:
            return Path(v)
    for sdk in sdk_dirs():
        versions = sorted((sdk / "ndk").glob("*"), key=version_key)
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
    # The NDK ships x86_64 host tools only; Apple silicon runs them under Rosetta.
    return {"Windows": "windows-x86_64", "Linux": "linux-x86_64", "Darwin": "darwin-x86_64"}[platform.system()]


def exe(name: str) -> str:
    return name + (".exe" if WINDOWS else "")


def cargo_build(package: str, target: str, api: int, ndk: Path) -> None:
    bin_dir = ndk / "toolchains" / "llvm" / "prebuilt" / host_tag() / "bin"
    if not bin_dir.is_dir():
        sys.exit(f"{ndk} doesn't look like an NDK: {bin_dir} is missing.")
    # The clang wrapper is named for the C target, which for 32-bit ARM differs from Rust's triple.
    clang_target = "armv7a-linux-androideabi" if target.startswith("armv7") else target
    clang = bin_dir / f"{clang_target}{api}-clang{'.cmd' if WINDOWS else ''}"
    if not clang.exists():
        sys.exit(f"{clang} not found. This NDK may not support API level {api}; try another --api.")

    t = target.replace("-", "_")
    env = dict(os.environ)
    env[f"CC_{t}"] = str(clang)
    env[f"CXX_{t}"] = str(clang).replace("-clang", "-clang++")
    env[f"AR_{t}"] = str(bin_dir / exe("llvm-ar"))
    env[f"CARGO_TARGET_{t.upper()}_LINKER"] = str(clang)

    major = ndk_major(ndk)
    if major < 25:
        # Rust links against libunwind, which NDKs before r25 don't have; their libgcc provides the same symbols.
        # Their default linker for some targets is gold, which Rust warns about, so use lld as newer NDKs do.
        shim = ROOT / "target" / "android-ndk-shim"
        shim.mkdir(parents=True, exist_ok=True)
        (shim / "libunwind.a").write_text("INPUT(-lgcc)\n")
        flags = env.get(f"CARGO_TARGET_{t.upper()}_RUSTFLAGS", "")
        env[f"CARGO_TARGET_{t.upper()}_RUSTFLAGS"] = f"{flags} -L {shim.as_posix()} -C link-arg=-fuse-ld=lld".strip()
    print(f"NDK r{major} at {ndk}, target {target}, API {api}", file=sys.stderr)

    subprocess.run(["rustup", "target", "add", target], check=True)
    subprocess.run(["cargo", "build", "--release", "-p", package, "--target", target], cwd=ROOT, env=env, check=True)


def workspace_version() -> str:
    text = (ROOT / "Cargo.toml").read_text()
    return re.search(r'^version\s*=\s*"([^"]+)"', text, re.M).group(1)


def find_java_tool(name: str, sdk: Path) -> str:
    homes = [Path(os.environ["JAVA_HOME"])] if os.environ.get("JAVA_HOME") else []
    homes += sorted(sdk.parent.glob("jdk*"), key=version_key, reverse=True)
    for home in homes:
        if (home / "bin" / exe(name)).exists():
            return str(home / "bin" / exe(name))
    if shutil.which(name):
        return shutil.which(name)
    sys.exit(f"{name} not found. Install a JDK and set JAVA_HOME.")


def build_apk(target: str, api: int, ndk: Path) -> Path:
    sdk = find_sdk()
    tools = sorted((sdk / "build-tools").iterdir(), key=version_key)[-1]
    platforms = sorted((sdk / "platforms").glob("android-*"), key=version_key)
    usable = [p for p in platforms if version_key(p)[0] <= MAX_TARGET_SDK]
    android_jar = (usable or platforms)[-1] / "android.jar"
    target_sdk = version_key(android_jar.parent)[0]
    abi = ABIS[target.split("-")[0]]

    cargo_build("cartwrite-android", target, api, ndk)
    release = ROOT / "target" / target / "release"
    res = max(release.glob("build/cartwrite-android-*/out/res"), key=lambda p: p.stat().st_mtime)

    version = workspace_version()
    major, minor, patch = (int(x) for x in re.findall(r"\d+", version)[:3])
    out_dir = ROOT / "target" / "android"
    out_dir.mkdir(parents=True, exist_ok=True)
    apk = out_dir / f"Cartwrite-{version}-{abi}.apk"

    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        manifest = (ROOT / "packaging" / "android" / "AndroidManifest.xml").read_text()
        for key, value in {
            "VERSION": version,
            "VERSION_CODE": str(major * 10000 + minor * 100 + patch),
            # The app needs "All files access", which Android 11 (API 30) introduced.
            "MIN_SDK": str(max(api, 30)),
            "TARGET_SDK": str(target_sdk),
        }.items():
            manifest = manifest.replace(f"@{key}@", value)
        (tmp / "AndroidManifest.xml").write_text(manifest)

        aapt2 = str(tools / exe("aapt2"))
        subprocess.run([aapt2, "compile", "--dir", str(res), "-o", str(tmp / "res.zip")], check=True)
        subprocess.run(
            [aapt2, "link", "-o", str(tmp / "unsigned.apk"), "-I", str(android_jar),
             "--manifest", str(tmp / "AndroidManifest.xml"), str(tmp / "res.zip")],
            check=True,
        )

        lib = tmp / "libcartwrite.so"
        strip = ndk / "toolchains" / "llvm" / "prebuilt" / host_tag() / "bin" / exe("llvm-strip")
        subprocess.run([str(strip), "--strip-unneeded", "-o", str(lib), str(release / "libcartwrite.so")], check=True)
        with zipfile.ZipFile(tmp / "unsigned.apk", "a", zipfile.ZIP_DEFLATED) as z:
            z.write(lib, f"lib/{abi}/libcartwrite.so")

        subprocess.run([str(tools / exe("zipalign")), "-f", "-p", "4", str(tmp / "unsigned.apk"), str(tmp / "aligned.apk")],
                       check=True)

        keystore = Path.home() / ".android" / "debug.keystore"
        if not keystore.exists():
            keystore.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run(
                [find_java_tool("keytool", sdk), "-genkeypair", "-keystore", str(keystore), "-storepass", "android",
                 "-alias", "androiddebugkey", "-keypass", "android", "-keyalg", "RSA", "-keysize", "2048",
                 "-validity", "10000", "-dname", "CN=Android Debug,O=Android,C=US"],
                check=True,
            )
        env = dict(os.environ)
        java = Path(find_java_tool("java", sdk))
        env["JAVA_HOME"] = str(java.parent.parent)
        env["PATH"] = str(java.parent) + os.pathsep + env["PATH"]
        subprocess.run(
            [str(tools / ("apksigner.bat" if WINDOWS else "apksigner")), "sign", "--ks", str(keystore),
             "--ks-pass", "pass:android", "--key-pass", "pass:android", "--out", str(apk), str(tmp / "aligned.apk")],
            env=env, check=True,
        )
    apk.with_suffix(".apk.idsig").unlink(missing_ok=True)
    return apk


def adb_command(serial: str) -> list[str]:
    adb = shutil.which("adb") or next(
        (str(p) for s in sdk_dirs() for p in [s / "platform-tools" / exe("adb")] if p.exists()), None
    )
    if not adb:
        sys.exit("adb not found. Put the SDK's platform-tools on PATH.")
    return [adb] + (["-s", serial] if serial else [])


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--app", action="store_true", help="build the app as an APK instead of the CLI")
    ap.add_argument("--ndk")
    ap.add_argument("--target", default="aarch64-linux-android")
    ap.add_argument("--api", type=int, default=29, help="minimum Android API level (default 29, Android 10)")
    ap.add_argument("--push", nargs="?", const="", metavar="SERIAL")
    args = ap.parse_args()
    ndk = find_ndk(args.ndk)

    if args.app:
        apk = build_apk(args.target, args.api, ndk)
        print(apk)
        if args.push is not None:
            adb = adb_command(args.push)
            subprocess.run(adb + ["install", "-r", str(apk)], check=True)
            subprocess.run(adb + ["shell", "am", "start", "-n", f"{PACKAGE}/android.app.NativeActivity"], check=True)
            print("Installed and started. Log: adb logcat -s cartwrite", file=sys.stderr)
        return

    cargo_build("cartwrite-cli", args.target, args.api, ndk)
    binary = ROOT / "target" / args.target / "release" / "cartwrite-cli"
    print(binary)
    if args.push is not None:
        adb = adb_command(args.push)
        subprocess.run(adb + ["push", str(binary), DEVICE_PATH], check=True)
        subprocess.run(adb + ["shell", f"chmod 755 {DEVICE_PATH} && {DEVICE_PATH} >/dev/null 2>&1; [ $? -eq 2 ]"], check=True)
        print(f"Copied to {DEVICE_PATH} and checked that it runs.", file=sys.stderr)


if __name__ == "__main__":
    main()
