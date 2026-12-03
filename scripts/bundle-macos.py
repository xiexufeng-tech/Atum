"""Assemble the macOS app from the artifacts reported by cargo build."""

import hashlib
import json
import plistlib
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def app_icon(resources, temporary):
    iconset = Path(temporary) / "Atum.iconset"
    iconset.mkdir()
    for size in (16, 32, 128, 256, 512):
        for scale, suffix in ((1, ""), (2, "@2x")):
            pixels = str(size * scale)
            output = iconset / f"icon_{size}x{size}{suffix}.png"
            subprocess.run([
                "sips", "-z", pixels, pixels, ROOT / "assets/logo.png", "--out", output,
            ], check=True, stdout=subprocess.DEVNULL)
    subprocess.run(["iconutil", "-c", "icns", iconset, "-o", resources / "Atum.icns"], check=True)


def cargo_notices(packages, destination):
    entries = []
    texts = {}
    prefixes = ("license", "licence", "copying", "copyright", "notice", "unlicense")
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        directory = Path(package["manifest_path"]).parent
        files = set()
        for path in directory.iterdir():
            if path.name.lower().startswith(prefixes):
                if path.is_dir():
                    files.update(p for p in path.rglob("*") if p.is_file())
                else:
                    files.add(path)
        if package["license_file"]:
            files.add(directory / package["license_file"])
        lines = [f'{package["name"]} {package["version"]}', package["license"] or "See license file."]
        if package["authors"]:
            lines.append(", ".join(package["authors"]))
        if package["source"]:
            lines.append(f'https://crates.io/crates/{package["name"]}/{package["version"]}')
        if package["repository"]:
            lines.append(package["repository"])
        for path in sorted(files):
            if not path.is_file():
                continue
            data = path.read_bytes()
            digest = hashlib.sha256(data).hexdigest()
            texts[digest] = data.decode("utf-8", errors="replace")
            lines.append(f"{path.relative_to(directory)} [{digest}]")
        entries.append("\n".join(lines))

    with destination.open("w", encoding="utf-8") as output:
        output.write("Cargo packages and license declarations\n\n")
        output.write("\n\n".join(entries))
        for digest in sorted(texts):
            output.write(f"\n\n[{digest}]\n{texts[digest]}")


def main(artifacts, profile):
    name, bundle_id = {
        "release": ("Atum", "dev.atum.desktop"),
        "debug": ("Atum Debug", "dev.atum.desktop.debug"),
    }[profile]
    built = set()
    binary = None
    with artifacts.open() as stream:
        for line in stream:
            event = json.loads(line)
            if event["reason"] != "compiler-artifact":
                continue
            built.add(event["package_id"])
            if (
                event["target"]["name"] == "atum"
                and event["target"]["kind"] == ["bin"]
                and not event["profile"]["test"]
                and event.get("executable")
            ):
                binary = Path(event["executable"])
                atum_id = event["package_id"]

    if binary is None:
        sys.exit("Cargo did not report the Atum executable.")
    arch = subprocess.check_output(["lipo", "-archs", binary], text=True).strip()
    target = {"arm64": "aarch64-apple-darwin", "x86_64": "x86_64-apple-darwin"}[arch]
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--locked", "--format-version", "1",
        "--filter-platform", target,
    ], cwd=ROOT))
    packages = {p["id"]: p for p in metadata["packages"]}
    version = packages[atum_id]["version"]
    destination = binary.with_name(f"{name}.app")
    with tempfile.TemporaryDirectory(dir=binary.parent) as temporary:
        app = Path(temporary) / destination.name
        contents = app / "Contents"
        executable_dir = contents / "MacOS"
        resources = contents / "Resources"
        executable_dir.mkdir(parents=True)
        resources.mkdir()
        app_icon(resources, temporary)
        shutil.copy2(binary, executable_dir / "atum")
        info = {
            "CFBundleExecutable": "atum",
            "CFBundleIdentifier": bundle_id,
            "CFBundleName": name,
            "CFBundleDisplayName": name,
            "CFBundleIconFile": "Atum.icns",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": version,
            "CFBundleVersion": version,
            "NSHighResolutionCapable": True,
        }
        (contents / "Info.plist").write_bytes(plistlib.dumps(info))
        for name in ("LICENSE", "NOTICE"):
            shutil.copyfile(ROOT / name, resources / name)
        licenses = resources / "licenses"
        shutil.copytree(ROOT / "packaging/macos/licenses", licenses)
        shutil.copyfile(ROOT / "vendor/libghostty-vt/LICENSE", licenses / "libghostty-vt.txt")
        cargo_notices([packages[p] for p in built if p != atum_id], licenses / "cargo.txt")
        subprocess.run(["codesign", "--force", "--sign", "-", app], check=True)
        subprocess.run(["codesign", "--verify", "--strict", app], check=True)
        backup = Path(temporary) / "previous.app"
        if destination.exists():
            destination.rename(backup)
        try:
            app.rename(destination)
        except OSError:
            if backup.exists():
                backup.rename(destination)
            raise
    print(destination)


if __name__ == "__main__":
    main(Path(sys.argv[1]), sys.argv[2])
