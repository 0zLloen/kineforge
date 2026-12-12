#!/usr/bin/env python3
"""Build the versioned static KineForge site and report its transfer size."""

import argparse
import gzip
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

WEB = Path(__file__).resolve().parent
ROOT = WEB.parent
sys.path.insert(0, str(ROOT / "ci"))
from dependency_notices import compiled_packages, notice_files, rust_library_notice_text


TARGET = "wasm32-unknown-unknown"
MARKER = ".kineforge-build"
SHELL_ASSETS = ("app.js", "demo.js", "room.js", "results.js", "styles.css", "storage.js", "storage-worker.js", "offline.js", "pointer.js", "odd.js")
FONTS = ("barlow-medium.ttf", "barlow-semibold.ttf", "barlow-bold.ttf", "pt-mono.ttf")
LICENCE_TEXTS = ("NOTICE", "LICENSE-MIT", "LICENSE-APACHE", "crates/kf-dirgain/LICENSE-MIT",
                 "ui/fonts/Barlow-OFL.txt", "ui/fonts/PT-Mono-OFL.txt")
# The crates.io package omits the upstream workspace's license files.
PROFILING_NOTICE = (
    "Copyright (c) 2020 Philip Degarmo and other contributors\n"
    "Apache-2.0 text is included above under LICENSE-APACHE.\n"
    "https://github.com/aclysma/profiling/blob/8271551172eb6fa4cba47369aedd93790c623df9/LICENSE-APACHE"
)
BROTLI_QUALITY = 6
SIZE_CEILING = 6_000_000


def command(args, **options):
    return subprocess.run(args, cwd=ROOT, check=True, text=True, **options)


def check_bindgen(path):
    if not shutil.which(path):
        raise SystemExit("The pinned wasm-bindgen executable is required. Pass --wasm-bindgen PATH.")
    with (ROOT / "Cargo.lock").open("rb") as lock:
        versions = {p["version"] for p in tomllib.load(lock)["package"] if p["name"] == "wasm-bindgen"}
    actual = command([path, "--version"], capture_output=True).stdout.strip()
    if len(versions) != 1 or actual != f"wasm-bindgen {next(iter(versions))}":
        raise SystemExit(f"Cargo.lock requires wasm-bindgen {', '.join(sorted(versions))}; found {actual}.")


def paths(directory):
    return sorted(path for path in directory.rglob("*") if path.is_file())


def artifact_hash(assets):
    digest = hashlib.sha256()
    entries = [(p.relative_to(assets).as_posix(), p) for p in paths(assets)]
    entries += [(f"/{name}", WEB / name) for name in ("index.html", "_headers", "sw.js")]
    for name, path in entries:
        digest.update(name.encode())
        digest.update(b"\0")
        digest.update(hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()[:16]


def compress_sizes(file_paths):
    # Node's built-in Brotli keeps builds independent of extra Python packages.
    script = """
const { readFileSync } = require('node:fs');
const { brotliCompressSync, constants } = require('node:zlib');
const quality = Number(process.argv[1]);
const params = { [constants.BROTLI_PARAM_QUALITY]: quality };
console.log(JSON.stringify(process.argv.slice(2).map(
  file => brotliCompressSync(readFileSync(file), { params }).byteLength
)));
"""
    encoded = command(["node", "-e", script, str(BROTLI_QUALITY), *map(str, file_paths)], capture_output=True)
    return json.loads(encoded.stdout)


def build_wasm(args):
    cargo = ["cargo", "build", "--locked", "-p", "kf-web", "--target", TARGET, "--release",
             "--message-format=json-render-diagnostics"]
    if args.backend != "dual":
        cargo += ["--no-default-features", "--features", args.backend]
    artifacts = command(cargo, stdout=subprocess.PIPE).stdout
    metadata = json.loads(command(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"],
        capture_output=True,
    ).stdout)
    target_dir = Path(metadata["target_directory"]) / TARGET
    packages = compiled_packages(metadata, map(json.loads, artifacts.splitlines()), target_dir)
    return target_dir / "release" / "kf_web.wasm", packages


def write_notices(destination, packages):
    sections = [f"{name}\n\n{(ROOT / name).read_text(encoding='utf-8').rstrip()}" for name in LICENCE_TEXTS]
    for package in packages:
        name, version = package["name"], package["version"]
        heading = f'{name} {version}'
        if licence := package["license"]:
            heading += f" ({licence})"
        files = notice_files(package)
        if files:
            sections.append(heading + "\n\n" + "\n\n".join(
                f"{path.name}\n\n{path.read_text(encoding='utf-8').rstrip()}" for path in files
            ))
        elif (name, version) == ("profiling", "1.0.18"):
            sections.append(f"{heading}\n\n{PROFILING_NOTICE}")
        else:
            raise SystemExit(f"No bundled license text for {heading}. Review its upstream notices.")
    sysroot = Path(command(["rustc", "--print", "sysroot"], capture_output=True).stdout.strip())
    sections.append("Rust Standard Library (COPYRIGHT-library.html)\n\n" + rust_library_notice_text(sysroot))
    destination.write_text("\n\n".join(sections) + "\n", encoding="utf-8", newline="\n")


def prepare(build, args):
    wasm, packages = build_wasm(args)

    assets = build / "assets" / "pending"
    pkg = assets / "pkg"
    pkg.mkdir(parents=True)
    command([args.wasm_bindgen, str(wasm),
             "--target", "web", "--out-dir", str(pkg), "--out-name", "kf_web", "--no-typescript"])
    if args.wasm_opt:
        wasm = pkg / "kf_web_bg.wasm"
        optimized = pkg / "kf_web_opt.wasm"
        command([args.wasm_opt, "-Oz", str(wasm), "-o", str(optimized)])
        optimized.replace(wasm)
    for name in SHELL_ASSETS:
        shutil.copyfile(WEB / name, assets / name)
    tokens = json.loads((ROOT / "ui" / "signal-bench.json").read_text(encoding="utf-8"))
    declarations = [f"  --{name}: {color};" for name, color in tokens["colors"].items()]
    declarations += [f"  --space-{index}: {space}px;" for index, space in enumerate(tokens["spacing"], 1)]
    (assets / "signal-tokens.css").write_text(":root {\n" + "\n".join(declarations) + "\n}\n", encoding="utf-8")
    (assets / "fonts").mkdir()
    for name in FONTS:
        shutil.copyfile(ROOT / "ui" / "fonts" / name, assets / "fonts" / name)
    write_notices(assets / "licenses.txt", packages)

    version = artifact_hash(assets)
    assets = assets.rename(assets.with_name(version))
    index = (WEB / "index.html").read_text()
    for name in (*SHELL_ASSETS, "signal-tokens.css", "licenses.txt"):
        index = index.replace(f'"./{name}"', f'"./assets/{version}/{name}"')
    (build / "index.html").write_text(index)
    shutil.copyfile(WEB / "_headers", build / "_headers")
    precache = [f"./{path.relative_to(build).as_posix()}" for path in paths(assets)]
    worker = (WEB / "sw.js").read_text().replace("__KF_CACHE_VERSION__", json.dumps(version))
    worker = worker.replace("__KF_PRECACHE__", json.dumps(precache, separators=(",", ":")))
    (build / "sw.js").write_text(worker)

    files = [build / "index.html", build / "sw.js", *paths(assets)]
    components = {}
    for path, compressed in zip(files, compress_sizes(files), strict=True):
        data = path.read_bytes()
        components[path.relative_to(build).as_posix()] = {
            "brotli_bytes": compressed,
            "gzip_bytes": len(gzip.compress(data, compresslevel=BROTLI_QUALITY, mtime=0)),
            "raw_bytes": len(data),
        }
    totals = {key: sum(details[key] for details in components.values())
              for key in ("brotli_bytes", "gzip_bytes", "raw_bytes")}
    report = {"build": version, "backend": args.backend, "brotli_quality": BROTLI_QUALITY,
              **totals, "files": components}
    (build / "build-info.json").write_text(json.dumps(report, indent=2) + "\n")
    (build / MARKER).touch()
    print(f"{args.backend}: {totals['brotli_bytes']:,} B Brotli, {totals['gzip_bytes']:,} B gzip, "
          f"{totals['raw_bytes']:,} B raw", flush=True)
    if totals["brotli_bytes"] > SIZE_CEILING:
        raise SystemExit(f"The Brotli transfer exceeds the {SIZE_CEILING:,} byte W1 ceiling.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=WEB / "dist")
    parser.add_argument("--backend", choices=("dual", "webgpu", "webgl2"), default="dual")
    parser.add_argument("--wasm-bindgen", default=os.environ.get("KF_WASM_BINDGEN", "wasm-bindgen"))
    parser.add_argument("--wasm-opt", help="optional path to an already available Binaryen wasm-opt executable")
    args = parser.parse_args()
    output = args.output.resolve()
    if output.exists() and (not output.is_dir() or (any(output.iterdir()) and not (output / MARKER).is_file())):
        parser.error(f"output is not an empty directory or a previous site build: {output}")
    check_bindgen(args.wasm_bindgen)
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="kf-web-build-", dir=output.parent) as temp:
        build = Path(temp) / "site"
        prepare(build, args)
        previous = Path(temp) / "previous"
        if output.exists():
            output.rename(previous)
        try:
            build.rename(output)
        except OSError:
            if previous.exists():
                previous.rename(output)
            raise
    print(output)


if __name__ == "__main__":
    main()
