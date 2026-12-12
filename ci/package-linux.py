#!/usr/bin/env python3
"""Build and stage local, unsigned KineForge archives on Linux."""

import argparse
import gzip
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

from dependency_notices import notice_files, rust_library_notice


BINARIES = ("kf-cli", "kf-trainer")
ARCHITECTURES = {"x86_64-unknown-linux-gnu": "amd64", "aarch64-unknown-linux-gnu": "arm64"}
# Some crates omit their workspace's license files from the registry package.
OMITTED_NOTICES = {
    ("accesskit", "0.25.2"): "accesskit-0.25.2",
    ("ecolor", "0.37.0"): "egui-0.37.0",
    ("egui", "0.37.0"): "egui-0.37.0",
    ("egui-wgpu", "0.37.0"): "egui-0.37.0",
    ("egui-winit", "0.37.0"): "egui-0.37.0",
    ("emath", "0.37.0"): "egui-0.37.0",
    ("epaint", "0.37.0"): "egui-0.37.0",
    ("flatbuffers", "25.12.19"): "flatbuffers-25.12.19",
    ("profiling", "1.0.18"): "profiling-1.0.18",
    ("spirv", "0.4.0+sdk-1.4.341.0"): "spirv-0.4.0+sdk-1.4.341.0",
}


def command(args, *, cwd, env):
    return subprocess.run(args, cwd=cwd, env=env, check=True, text=True, stdout=subprocess.PIPE).stdout


def build(root, target_dir, target, env, offline):
    lock = ["--locked", *(["--offline"] if offline else [])]
    features = ["--features", "kf-cli/odd-hid"] if target in ARCHITECTURES else []
    result = command(
        ["cargo", "build", *lock, *features, "--release", "--target", target, "--target-dir", str(target_dir),
         "-p", BINARIES[0], "-p", BINARIES[1], "--message-format=json-render-diagnostics"],
        cwd=root, env=env,
    )
    built = {message["package_id"] for line in result.splitlines()
             if (message := json.loads(line))["reason"] == "compiler-artifact"}
    metadata = json.loads(command(
        ["cargo", "metadata", *lock, *features, "--format-version", "1", "--filter-platform", target],
        cwd=root, env=env,
    ))
    return metadata, built


def copy_project_notices(root, destination):
    for name in ("LICENSE-MIT", "LICENSE-APACHE", "NOTICE"):
        shutil.copyfile(root / name, destination / name)
    shutil.copyfile(root / "crates" / "kf-dirgain" / "LICENSE-MIT", destination / "ODD-LICENSE-MIT")
    for name in ("Barlow-OFL.txt", "PT-Mono-OFL.txt"):
        shutil.copyfile(root / "ui" / "fonts" / name, destination / name)
    sysroot = Path(command(["rustc", "--print", "sysroot"], cwd=root, env=None).strip())
    shutil.copyfile(rust_library_notice(sysroot), destination / "RUST-LIBRARY-COPYRIGHT.html")


def package_reference(package):
    name_version = f"{package['name']}@{package['version']}"
    return f"pkg:cargo/{name_version}" if package["source"] else f"kineforge:{name_version}"


def dependency_metadata(metadata, built, destination, target, version):
    packages = {p["id"]: p for p in metadata["packages"] if p["id"] in built}
    if packages.keys() != built:
        raise ValueError("Cargo metadata is missing compiled packages")
    references = {key: package_reference(p) for key, p in packages.items()}
    if len(set(references.values())) != len(references):
        raise ValueError("multiple compiled sources share a package name and version")

    components, roots, notices = [], [], []
    for key, package in sorted(packages.items(), key=lambda entry: references[entry[0]]):
        reference = references[key]
        executable = package["source"] is None and package["name"] in BINARIES
        component = {"type": "application" if executable else "library", "bom-ref": reference,
                     "name": package["name"], "version": package["version"]}
        if package["source"]:
            component["purl"] = reference
            licence = package["license"]
            if licence:
                component["licenses"] = [{"expression": licence}]
            source = Path(package["manifest_path"]).parent
            files = notice_files(package)
            if not files and (group := OMITTED_NOTICES.get((package["name"], package["version"]))):
                files = sorted((Path(__file__).with_name("native-notices") / group).iterdir())
            if package["name"] == "epaint_default_fonts":
                files.extend(sorted((source / "fonts").glob("*.txt")))
            folder = destination / "licenses" / f"{package['name']}-{package['version']}"
            for path in files:
                folder.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(path, folder / path.name)
            paths = [str((folder / path.name).relative_to(destination)) for path in files]
            notices.append(f"- `{package['name']} {package['version']}` ({licence or 'see upstream'})"
                           + (f" · {', '.join(paths)}" if paths else " · upstream text review needed"))
        if executable:
            roots.append(reference)
        components.append(component)

    graph = [{"ref": "kineforge:bundle", "dependsOn": sorted(roots)}]
    for node in metadata["resolve"]["nodes"]:
        if node["id"] in references:
            dependencies = {references[edge["pkg"]] for edge in node["deps"]
                            if edge["pkg"] in references
                            and any(kind["kind"] != "dev" for kind in edge["dep_kinds"])}
            graph.append({"ref": references[node["id"]], "dependsOn": sorted(dependencies)})
    graph.sort(key=lambda item: item["ref"])
    bill = {
        "$schema": "https://cyclonedx.org/schema/bom-1.6.schema.json",
        "bomFormat": "CycloneDX", "specVersion": "1.6", "version": 1,
        "metadata": {"component": {"type": "application", "bom-ref": "kineforge:bundle",
                                   "name": "KineForge", "version": version},
                     "properties": [{"name": "kineforge:target", "value": target},
                                    {"name": "kineforge:scope", "value": "Cargo build artifacts"}]},
        "components": components, "dependencies": graph,
        "compositions": [{"aggregate": "incomplete", "assemblies": ["kineforge:bundle"]}],
    }
    (destination / "sbom.cdx.json").write_text(json.dumps(bill, indent=2) + "\n", encoding="utf-8")
    (destination / "THIRD_PARTY_NOTICES.md").write_text(
        "# Cargo dependency inventory\n\n"
        "Licence declarations and available notice files for third-party crates in this build. "
        "OS libraries, graphics drivers, and vendored components inside dependencies need their own review.\n\n"
        + "\n".join(notices) + "\n", encoding="utf-8",
    )


def make_archive(root, archive, prefix, epoch):
    with archive.open("wb") as raw, gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=epoch) as gz:
        with tarfile.open(fileobj=gz, mode="w", format=tarfile.GNU_FORMAT) as tar:
            for path in [root, *sorted(root.rglob("*"))]:
                relative = path.relative_to(root)
                info = tar.gettarinfo(path, arcname=str(Path(prefix) / relative))
                info.uid = info.gid = 0
                info.uname = info.gname = "root"
                info.mtime = epoch
                info.mode = 0o755 if path.is_dir() or relative.parent == Path("bin") else 0o644
                if info.isfile():
                    with path.open("rb") as content:
                        tar.addfile(info, content)
                else:
                    tar.addfile(info)


def make_deb(stage, scratch, artifact, version, architecture, env):
    packaging = scratch / "debian-build"
    debian = packaging / "debian"
    debian.mkdir(parents=True)
    maintainer = "KineForge local build <local@kineforge.invalid>"
    (debian / "control").write_text(
        f"Source: kineforge\nMaintainer: {maintainer}\n\nPackage: kineforge\nArchitecture: any\n"
        "Description: Local KineForge trainer and session tools\n", encoding="utf-8",
    )
    root = debian / "kineforge"
    control = root / "DEBIAN"
    control.mkdir(parents=True)
    shutil.copytree(stage / "bin", root / "usr" / "bin")
    shutil.copytree(stage / "share" / "doc" / "kineforge", root / "usr" / "share" / "doc" / "kineforge")
    paths = [f"-e{(root / 'usr' / 'bin' / name).relative_to(packaging)}" for name in BINARIES]
    dependency = command(["dpkg-shlibdeps", "-O", *paths], cwd=packaging, env=env).strip()
    prefix = "shlibs:Depends="
    if not dependency.startswith(prefix) or "\n" in dependency:
        raise ValueError("unexpected dpkg-shlibdeps output")
    # wgpu and winit load these libraries dynamically, outside dpkg-shlibdeps' scan.
    runtime = (
        "libvulkan1, libwayland-client0, libx11-6, libx11-xcb1, libxcursor1, libxi6, "
        "libxkbcommon0, libxkbcommon-x11-0"
    )
    (control / "control").write_text(
        f"Package: kineforge\nVersion: {version}\nArchitecture: {architecture}\n"
        f"Maintainer: {maintainer}\nDepends: {dependency.removeprefix(prefix)}, {runtime}\n"
        "Section: games\nPriority: optional\n"
        "Description: Local KineForge trainer and session tools\n", encoding="utf-8",
    )
    epoch = int(env["SOURCE_DATE_EPOCH"])
    for path in [root, *root.rglob("*")]:
        relative = path.relative_to(root)
        path.chmod(0o755 if path.is_dir() or relative.parent == Path("usr/bin") else 0o644)
        os.utime(path, (epoch, epoch))
    command(["dpkg-deb", "--root-owner-group", "--threads-max=1", "--build", str(root),
             str(artifact)], cwd=packaging, env=env)


def make_appimage(stage, scratch, artifact, architecture, tool, runtime, env):
    appdir = scratch / "KineForge.AppDir"
    shutil.copytree(stage, appdir / "usr")
    resources = Path(__file__).with_name("appimage")
    for name in ("AppRun", "kineforge.desktop", "kineforge.svg"):
        shutil.copyfile(resources / name, appdir / name)
    runtime_docs = appdir / "usr" / "share" / "doc" / "kineforge" / "appimage-runtime"
    shutil.copytree(resources / "runtime-notices", runtime_docs)
    epoch = int(env["SOURCE_DATE_EPOCH"])
    for path in [*appdir.rglob("*"), appdir]:
        executable = path.is_dir() or path.parent == appdir / "usr" / "bin" or path == appdir / "AppRun"
        path.chmod(0o755 if executable else 0o644)
        os.utime(path, (epoch, epoch))
    appimage_env = {**env, "ARCH": architecture, "APPIMAGE_EXTRACT_AND_RUN": "1"}
    command([str(tool), "--no-appstream", "--runtime-file", str(runtime), str(appdir), str(artifact)],
            cwd=scratch, env=appimage_env)


def package(args):
    root = Path(__file__).resolve().parents[1]
    output = args.output.resolve()
    if output.exists():
        raise ValueError(f"output already exists: {output}")
    env = os.environ.copy()
    epoch = int(env.get("SOURCE_DATE_EPOCH", "0"))
    if not 0 <= epoch < 2**32:
        raise ValueError("SOURCE_DATE_EPOCH must fit in an unsigned 32-bit timestamp")
    env.update(SOURCE_DATE_EPOCH=str(epoch), CARGO_INCREMENTAL="0")
    rust_info = command(["rustc", "-vV"], cwd=root, env=env)
    target = next(line.removeprefix("host: ") for line in rust_info.splitlines() if line.startswith("host: "))
    if target not in ARCHITECTURES:
        raise ValueError(f"expected a supported native GNU/Linux host, found {target}")
    cargo_home = Path(env.get("CARGO_HOME", Path.home() / ".cargo")).resolve()
    # Cargo's encoded flags keep paths with spaces intact. The same paths can
    # appear in C debug/file strings when a build dependency embeds C code.
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(
        [f"--remap-path-prefix={root}=/kineforge", f"--remap-path-prefix={cargo_home}=/cargo"]
    )
    env["CFLAGS"] = shlex.join(
        [f"-ffile-prefix-map={root}=/kineforge", f"-ffile-prefix-map={cargo_home}=/cargo"]
    )
    env["CC_SHELL_ESCAPED_FLAGS"] = "1"
    target_dir = (root / env.get("CARGO_TARGET_DIR", "target/release-package")).resolve()
    metadata, built = build(root, target_dir, target, env, args.offline)
    members = set(metadata["workspace_members"])
    versions = {p["version"] for p in metadata["packages"] if p["id"] in members and p["name"] in BINARIES}
    if len(versions) != 1:
        raise ValueError("the CLI and trainer must share a release version")
    version, = versions
    if not re.fullmatch(r"[0-9][0-9A-Za-z.+-]*", version):
        raise ValueError(f"unsupported package version {version!r}")
    prefix = f"kineforge-{version}-{target}"
    output.parent.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="kf-package-", dir=output.parent) as temp:
        scratch = Path(temp)
        stage = scratch / "stage"
        artifacts = scratch / "out"
        docs = stage / "share" / "doc" / "kineforge"
        docs.mkdir(parents=True)
        artifacts.mkdir()
        (stage / "bin").mkdir()
        for name in BINARIES:
            target_file = stage / "bin" / name
            shutil.copyfile(target_dir / target / "release" / name, target_file)
            target_file.chmod(0o755)
        (docs / "README.txt").write_text(
            "KineForge local unsigned build\n\n"
            "Run kf-cli help for the session tools or kf-trainer --help for trainer options.\n"
            "The graphical trainer needs a desktop session and working Vulkan graphics driver.\n",
            encoding="utf-8",
        )
        copy_project_notices(root, docs)
        dependency_metadata(metadata, built, docs, target, version)
        make_archive(stage, artifacts / f"{prefix}.tar.gz", prefix, epoch)
        shutil.copyfile(docs / "sbom.cdx.json", artifacts / f"{prefix}.sbom.cdx.json")
        if args.deb:
            architecture = ARCHITECTURES[target]
            make_deb(stage, scratch, artifacts / f"kineforge_{version}_{architecture}.deb", version, architecture, env)
        if args.appimage_tool:
            make_appimage(stage, scratch, artifacts / f"{prefix}.AppImage", target.split("-")[0],
                          args.appimage_tool.resolve(), args.appimage_runtime.resolve(), env)
        hashes = []
        for path in sorted(artifacts.iterdir()):
            with path.open("rb") as content:
                hashes.append(f"{hashlib.file_digest(content, 'sha256').hexdigest()}  {path.name}\n")
        (artifacts / "SHA256SUMS").write_text("".join(hashes), encoding="utf-8")
        artifacts.rename(output)
    print(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New directory for archives, SBOM, and SHA256SUMS")
    parser.add_argument("--offline", action="store_true", help="Use dependencies already in the Cargo cache")
    parser.add_argument("--deb", action="store_true", help="Also build a local Debian package using dpkg-dev")
    parser.add_argument("--appimage-tool", type=Path, help="Also build an AppImage using this pinned appimagetool executable")
    parser.add_argument("--appimage-runtime", type=Path, help="Local, pinned AppImage runtime for the native architecture")
    args = parser.parse_args()
    if bool(args.appimage_tool) != bool(args.appimage_runtime):
        parser.error("--appimage-tool and --appimage-runtime must be provided together")
    try:
        package(args)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"package-linux: {error}\n")


if __name__ == "__main__":
    main()
