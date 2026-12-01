"""Package the native Cargo release binary and its runtime dependencies."""

import argparse
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import tarfile
import tempfile
import zipfile


ARCHIVES = {
    "x86_64-unknown-linux-gnu": "zterm-linux-x86_64.tar.gz",
    "x86_64-pc-windows-gnu": "zterm-windows-x64.zip",
    "aarch64-apple-darwin": "zterm-macos-arm64.zip",
}


def output(*args):
    return subprocess.check_output(args, text=True, encoding="utf-8", errors="replace").strip()


def rust_notices(packages, destination):
    for package in packages:
        if not package["source"]:
            continue
        root = Path(package["manifest_path"]).parent
        notices = {f for pattern in ("LICENSE*", "LICENCE*", "COPYING*", "NOTICE*")
                   for f in root.glob(pattern) if f.is_file()}
        if package["license_file"]:
            notices.add(root / package["license_file"])
        for notice in notices:
            directory = destination / f"{package['name']}-{package['version']}"
            directory.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(notice, directory / notice.name)


def linux(package, binary):
    shutil.copy2(binary, package / "zterm")
    lib = package / "lib"
    lib.mkdir()
    for module, soname in [("freerdp-client3", "libfreerdp-client3.so.3"),
                           ("freerdp3", "libfreerdp3.so.3"), ("winpr3", "libwinpr3.so.3")]:
        directory = Path(output("pkg-config", "--variable=libdir", module))
        shutil.copy2(directory / soname, lib / soname)
    prefix = Path(output("pkg-config", "--variable=prefix", "freerdp-client3"))
    shutil.copyfile(prefix / "share/doc/freerdp3-dev/copyright", package / "licenses/FreeRDP")
    if "not found" in output("ldd", package / "zterm"):
        raise RuntimeError("The packaged Linux executable has unresolved runtime dependencies")


def windows(package, binary):
    destination = package / "zterm.exe"
    shutil.copy2(binary, destination)
    sdk = Path(os.environ["FREERDP_DIR"])
    runtime = {p.name.lower(): p for p in (sdk / "bin").glob("*.dll")}
    system = Path(os.environ["SystemRoot"]) / "System32"
    pending = [destination]
    seen = set()
    while pending:
        image = pending.pop()
        if image.name.lower() in seen:
            continue
        seen.add(image.name.lower())
        headers = output(sdk / "bin/objdump.exe", "-p", image)
        for name in re.findall(r"DLL Name:\s*([^\s]+)", headers):
            key = name.lower()
            if key in runtime:
                pending.append(runtime[key])
            elif not key.startswith(("api-ms-", "ext-ms-")) and not (system / name).is_file():
                raise RuntimeError(f"{image.name} requires missing DLL {name}")
        if image != destination:
            shutil.copy2(image, package / image.name)
    shutil.copytree(sdk / "share/licenses", package / "licenses/MSYS2")


def macos(package, binary, version):
    if output("lipo", "-archs", binary) != "arm64":
        raise RuntimeError("The macOS release must be built for Apple Silicon")
    app = package / "zterm.app"
    contents = app / "Contents"
    (contents / "MacOS").mkdir(parents=True)
    shutil.copy2(binary, contents / "MacOS/zterm")
    info = {
        "CFBundleName": "zterm", "CFBundleIdentifier": "dev.zzhtl.zterm",
        "CFBundleExecutable": "zterm", "CFBundlePackageType": "APPL",
        "CFBundleVersion": version, "CFBundleShortVersionString": version,
        "LSMinimumSystemVersion": "15.0", "NSHighResolutionCapable": True,
    }
    with (contents / "Info.plist").open("wb") as f:
        plistlib.dump(info, f)
    subprocess.run(["codesign", "--force", "--sign", "-", app], check=True)
    subprocess.run(["codesign", "--verify", "--strict", app], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=ARCHIVES)
    args = parser.parse_args()
    target = args.target
    metadata = json.loads(output("cargo", "metadata", "--locked", "--format-version", "1",
                                 "--filter-platform", target))
    workspace = Path(metadata["workspace_root"])
    build = Path(metadata["target_directory"])
    version = next(p["version"] for p in metadata["packages"] if p["id"] == metadata["resolve"]["root"])
    archive = build / "dist" / ARCHIVES[target]
    archive.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as temp:
        package = Path(temp) / archive.name.split(".")[0]
        package.mkdir()
        (package / "licenses").mkdir()
        shutil.copyfile(workspace / "README.md", package / "README.md")
        rust_notices(metadata["packages"], package / "licenses/Rust")
        binary = build / "release" / ("zterm.exe" if target.endswith("windows-gnu") else "zterm")
        if target.endswith("linux-gnu"):
            linux(package, binary)
            with tarfile.open(archive, "w:gz") as tar:
                tar.add(package, arcname=package.name)
        else:
            if target.endswith("windows-gnu"):
                windows(package, binary)
            else:
                macos(package, binary, version)
            with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as zip_file:
                for file in sorted(package.rglob("*")):
                    if file.is_file():
                        zip_file.write(file, file.relative_to(temp))
    print(f"Packaged {archive} ({archive.stat().st_size:,} bytes)")


if __name__ == "__main__":
    main()
