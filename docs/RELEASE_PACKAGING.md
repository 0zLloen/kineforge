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

The archive includes both programs, third-party licence declarations, and
available notice files, including the trainer's bundled font notices. The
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
member order and timestamps. Native installer reproducibility still needs
checks on the respective operating systems. [Apple bundle layout](https://developer.apple.com/go/?id=bundle-structure) · [WiX command line](https://docs.firegiant.com/wix/tools/wixexe/)

The **Unsigned release rehearsal** workflow runs on `codex/release-verify/*`
pushes and manual dispatch. The Windows MSI lane uses pinned WiX 4.0.6 in
runner scratch space. The native runners check the full artifact checksum
manifest and run both executables after package extraction. The workflow
produces unsigned verification artifacts. [WiX 4.0.6](https://www.nuget.org/packages/wix/4.0.6)

## Public release prerequisites

- Choose KineForge's first-party licence, release version, and package
  maintainer identity. The local `.deb` uses a reserved placeholder. Audit
  the final dependency and asset notices using cargo-about on each target.
- Pin cargo-dist on the release runners and configure the GitHub release
  workflow. Build and verify Windows MSI and macOS `.app`/`.dmg` artifacts on
  native runners. Validate the Linux distribution baseline and AppImage.
  [cargo-dist workflow](https://axodotdev.github.io/cargo-dist/book/ci/index.html)
- Sign Windows artifacts using an authorized code-signing account. Sign
  macOS artifacts with Developer ID, submit for notarization, then staple and
  verify the result. Compare unsigned artifacts for reproducibility before
  signing. [Windows Artifact Signing](https://learn.microsoft.com/en-us/azure/trusted-signing/how-to-signing-integrations) ·
  [Apple notarization](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution)
- After authorizing publication, run fresh-machine install tests on each OS
  and run the web smoke suite against the deployed Pages headers.
