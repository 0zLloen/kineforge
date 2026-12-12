# Unsigned local packages

Build unsigned native artifacts with the repository's pinned Rust toolchain on
an x86-64 or ARM64 GNU/Linux host. The optional Debian package uses `dpkg-deb`
and `dpkg-shlibdeps` from the Debian packaging tools. Passing `--offline`
uses the local Cargo cache.

```sh
python3 ci/package-linux.py --offline --deb target/local-release
(cd target/local-release && sha256sum --check SHA256SUMS)
```

The output directory must be new. It receives a portable `tar.gz`, a
CycloneDX SBOM, and `SHA256SUMS`. The optional `.deb` installs `kf-cli` and
`kf-trainer` under `/usr/bin`. It derives linked-library dependencies from the
host's Debian package metadata. The trainer also needs a desktop session and a
working Vulkan driver. [Debian package builder](https://manpages.debian.org/bookworm/dpkg/dpkg-deb.1.en.html)

To also build an AppImage, fetch the two architecture-matched tools into a
new scratch subdirectory. The script checks the publisher's SHA-256 values
before marking `appimagetool` executable.

```sh
scratch=$(mktemp -d)
sh ci/fetch-appimage-tools.sh "$scratch/tools"
python3 ci/package-linux.py --offline --deb \
  --appimage-tool "$scratch/tools/appimagetool" \
  --appimage-runtime "$scratch/tools/runtime" "$scratch/packages"
python3 ci/smoke-package.py --appimage "$scratch/packages"
```

The AppImage opens the trainer. Pass `--cli` before a command such as `help`
to run the bundled CLI. It uses the host's Linux libraries and graphics
driver. AppImage-specific notices and links to the pinned runtime source are
under `usr/share/doc/kineforge/appimage-runtime`. [appimagetool 1.9.1](https://github.com/AppImage/appimagetool/releases/tag/1.9.1) ·
[AppImage runtime 20251108](https://github.com/AppImage/type2-runtime/releases/tag/20251108)

The archive includes both programs, third-party licence declarations, and
available notice files, including the trainer's bundled font notices and the
project and Open Directional DPI licences and Rust library copyright. The
SBOM inventories packages seen in the Cargo build and records the target.
System libraries, drivers, and vendored components inside dependencies are
outside that inventory. [CycloneDX specification](https://cyclonedx.org/specification/overview/)

## Reproducibility check

Use the same pinned toolchain, linker, packaging tools, and
`SOURCE_DATE_EPOCH` in two independent copies of the source tree. The script
uses epoch zero when the variable is unset, remaps the source and Cargo paths,
and normalizes archive timestamps and ownership. Build each copy into a new
output directory and compare their `SHA256SUMS`. This checks bytes on the
same build environment. [SOURCE_DATE_EPOCH convention](https://reproducible-builds.org/docs/source-date-epoch/)

Extract the archive into a fresh directory and run `bin/kf-cli help` and
`bin/kf-trainer --help`. Use `dpkg-deb --extract` to run the same checks on the
Debian package without installing it. A graphical smoke test on a clean
supported OS is a separate release check.

On H1, the extracted x86-64 Debian package generated a complete scripted
tracking session and passed validation, bit-identical replay, tracking
analysis, Parquet export, and KFZ packaging from an empty home directory.

## macOS and Windows

On macOS, `python3 ci/package-desktop.py target/local-release --dmg` stages
the trainer as a versioned `.app`, the CLI executable, and an unsigned disk
image. On Windows, `py -3 ci/package-desktop.py target/local-release --msi`
stages the executables and builds an unsigned MSI with preinstalled WiX 4 or
newer. Drop `--dmg` or `--msi` to build the portable archive only. Both tasks
produce an SBOM, notices, and `SHA256SUMS`. The portable archives normalize
member order and timestamps. The DMG build normalizes HFS+ metadata before
compressing the filesystem. The MSI build normalizes timestamps and derives
the package GUID from the normalized installer content. The reproducibility
check applies to the unsigned files produced with the same build tools and
`SOURCE_DATE_EPOCH`. [Apple HFS+ format](https://developer.apple.com/library/archive/technotes/tn/tn1150.html) · [MSI package codes](https://learn.microsoft.com/en-us/windows/win32/msi/package-codes)

The **Unsigned release rehearsal** workflow runs on `codex/release-verify/*`
pushes and manual dispatch. The Windows MSI lane uses pinned WiX 4.0.6 in
runner scratch space. The runners check the full artifact checksum manifest
and replay a scripted session from each package. The installer checks use a
normal Debian or MSI installation followed by removal, or a macOS app copy
from an attached read-only disk image. The Linux runner also renders a scripted
benchmark under Xvfb with Mesa Vulkan. [WiX 4.0.6](https://www.nuget.org/packages/wix/4.0.6)

Each macOS and Windows target builds and tests two copies on separate hosted
runners that check out the same commit at different paths. The final job
verifies both artifact manifests and compares all four installer pairs
byte-for-byte. The comparison uses the current workflow attempt's artifacts.
Rerun all jobs to generate both copies again.

Run `dist plan --output-format=json` with cargo-dist 0.34.0 to review the
portable archives for both binaries across the six native targets. The
rehearsal workflow produces the combined installers and their notice files
and SBOMs. Publication will require an explicit workflow that collects those
tested artifacts and keeps each target's checksum manifest beside them.
[cargo-dist 0.34.0](https://github.com/axodotdev/cargo-dist/releases/tag/v0.34.0) ·
[Custom release jobs](https://axodotdev.github.io/cargo-dist/book/ci/customizing.html#custom-jobs)

## Public release prerequisites

- KineForge's first-party source uses `MIT OR Apache-2.0` and the release
  version is `0.1.0`. Choose the public package maintainer identity. The
  local `.deb` uses a reserved placeholder. Audit the final dependency and
  asset notices using cargo-about on each target. Confirm the source and
  relinking materials for the final AppImage runtime before distribution.
- Configure the GitHub publication workflow for the verified native
  artifacts. Confirm the Linux distribution baseline for the AppImage.
  [cargo-dist workflow](https://axodotdev.github.io/cargo-dist/book/ci/index.html)
- Sign Windows artifacts using an authorized code-signing account. Sign
  macOS artifacts with Developer ID, submit for notarization, then staple and
  verify the result. Compare unsigned artifacts for reproducibility before
  signing. [Windows Artifact Signing](https://learn.microsoft.com/en-us/azure/trusted-signing/how-to-signing-integrations) ·
  [Apple notarization](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution)
- After authorizing publication, run fresh-machine install tests on each OS
  and run the web smoke suite against the deployed Pages headers.
