"""Read bundled dependency notices from Cargo sources and the Rust toolchain."""

from html.parser import HTMLParser
from pathlib import Path
import tomllib


NOTICE_PREFIXES = ("license", "licence", "copying", "notice", "copyright", "unlicense")


def notice_files(package):
    source = Path(package["manifest_path"]).parent
    files = sorted(path for path in source.iterdir()
                   if path.is_file() and path.name.lower().startswith(NOTICE_PREFIXES))
    if declared := package["license_file"]:
        explicit = source / declared
        if explicit.is_file() and explicit not in files:
            files.append(explicit)
    return files


def compiled_packages(metadata, artifacts, output_directory):
    """Read the packaged manifests of dependencies Cargo built for the target."""
    workspace = set(metadata["workspace_members"])
    manifests = {artifact["package_id"]: Path(artifact["manifest_path"]) for artifact in artifacts
                 if artifact["reason"] == "compiler-artifact"
                 and any(Path(name).is_relative_to(output_directory) for name in artifact["filenames"])}
    if not manifests.keys() & workspace:
        raise ValueError("Cargo did not report compiled target packages")

    packages = []
    for package_id, manifest in manifests.items():
        if package_id in workspace:
            continue
        with manifest.open("rb") as source:
            package = tomllib.load(source)["package"]
        packages.append({
            "name": package["name"],
            "version": package["version"],
            "license": package.get("license"),
            "license_file": package.get("license-file"),
            "manifest_path": manifest,
        })
    return sorted(packages, key=lambda package: (package["name"], package["version"]))


def rust_library_notice(sysroot):
    return sysroot / "share" / "doc" / "rust" / "COPYRIGHT-library.html"


class NoticeText(HTMLParser):
    """Preserve the visible text and linked sources of Rust's HTML notice."""

    def __init__(self):
        super().__init__()
        self.parts = []
        self.link = None

    def handle_starttag(self, tag, attrs):
        if tag in ("h1", "h2", "h3", "p", "pre", "summary", "li", "br"):
            self.parts.append("\n")
        if tag == "a":
            self.link = dict(attrs).get("href", "")

    def handle_endtag(self, tag):
        if tag == "a" and self.link and not self.link.startswith("#"):
            self.parts.append(f" ({self.link})")
        if tag in ("h1", "h2", "h3", "p", "pre", "summary", "li"):
            self.parts.append("\n")

    def handle_data(self, data):
        self.parts.append(data)


def rust_library_notice_text(sysroot):
    notice = NoticeText()
    notice.feed(rust_library_notice(sysroot).read_text(encoding="utf-8"))
    notice.close()
    return "".join(notice.parts).strip()
