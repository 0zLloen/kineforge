#!/bin/sh
# Verify the native tools before using them to build unsigned AppImages.
set -eu

scratch=$1
architecture=$(uname -m)
case "$architecture" in
    x86_64)
        tool_hash=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
        runtime_hash=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
        ;;
    aarch64)
        tool_hash=f0837e7448a0c1e4e650a93bb3e85802546e60654ef287576f46c71c126a9158
        runtime_hash=00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444
        ;;
    *)
        echo "Unsupported AppImage architecture: $architecture" >&2
        exit 1
        ;;
esac

mkdir -- "$scratch"
cd -- "$scratch"
curl --fail --silent --show-error --location --retry 2 --max-time 60 \
    "https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-$architecture.AppImage" -o appimagetool
curl --fail --silent --show-error --location --retry 2 --max-time 60 \
    "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-$architecture" -o runtime
printf '%s  %s\n' "$tool_hash" appimagetool "$runtime_hash" runtime | sha256sum --check
chmod u+x appimagetool
