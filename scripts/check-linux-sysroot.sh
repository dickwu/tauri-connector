#!/usr/bin/env bash
set -euo pipefail

# Type-check against real Debian headers from prepare-linux-check.py. This is
# not ELF linking, a Linux runtime, or a substitute for native WebKitGTK tests.
task_sysroot=$(cd "${1:?Pass the prepared sysroot root directory}" && pwd)
task_target_dir=${2:-target/linux-sysroot-check}
export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_SYSROOT_DIR="$task_sysroot"
export PKG_CONFIG_LIBDIR="$task_sysroot/usr/lib/x86_64-linux-gnu/pkgconfig:$task_sysroot/usr/share/pkgconfig"
export PKG_CONFIG_PATH=
export CC_x86_64_unknown_linux_gnu="clang --target=x86_64-unknown-linux-gnu --sysroot=$task_sysroot"
export BINDGEN_EXTRA_CLANG_ARGS_x86_64_unknown_linux_gnu="--target=x86_64-unknown-linux-gnu --sysroot=$task_sysroot"

# The feature sets of the plugin jobs in ci.yml. --all-targets instead of --tests,
# because a test build also has what the library defines only for its tests.
for task_features in '' xcap native-screenshot 'xcap,native-screenshot'; do
  echo "Plugin for Linux / ${task_features:-no features}"
  cargo check -p tauri-plugin-connector --target x86_64-unknown-linux-gnu \
    --no-default-features --features "$task_features" --all-targets --locked \
    --target-dir "$task_target_dir"
done
cargo check --manifest-path examples/workflow-fixture/Cargo.toml \
  --target x86_64-unknown-linux-gnu --locked --target-dir "$task_target_dir"
