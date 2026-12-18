#!/usr/bin/env bash
# Merges the raw profiles of pgo_train.sh into OUT for -Cprofile-use, without
# the code that training can't reach: the TUI (CI has no terminal) and the
# GeoIP databases, which the bench configs turn off. Left out of the profile,
# that code is optimized as usual rather than as cold. It uses the llvm-profdata
# of the active toolchain, which needs the llvm-tools component.
#
# Usage: pgo_merge.sh [--tui] OUT PROFRAW...
#   --tui: the build has the TUI, so its crates must be in the profile.
set -euo pipefail

tui=false
if [[ "$1" == --tui ]]; then
  tui=true
  shift
fi
out="$1"
shift
llvm_profdata=("$(rustc --print sysroot)"/lib/rustlib/*/bin/llvm-profdata)

"${llvm_profdata[@]}" merge --output "${out}.unfiltered" "$@"
functions="$("${llvm_profdata[@]}" show --all-functions "${out}.unfiltered")"
names=(ipdb maxminddb)
if "${tui}"; then
  names+=(tui ratatui ratatui_core ratatui_crossterm ratatui_widgets crossterm tui_logger unicode_width unicode_segmentation)
fi
# Symbol names spell each path segment as its length and its name.
filter=""
for name in "${names[@]}"; do
  # A name that matches nothing would leave its code in the profile.
  if ! grep -q "${#name}${name}" <<< "${functions}"; then
    echo "The profile has no function of ${name}" >&2
    exit 1
  fi
  filter+="${filter:+|}${#name}${name}"
done
"${llvm_profdata[@]}" merge --no-function="(${filter})" --output "${out}" "${out}.unfiltered"
rm "${out}.unfiltered"
functions="$("${llvm_profdata[@]}" show --all-functions "${out}")"
if grep -E --max-count 20 "${filter}" <<< "${functions}"; then
  echo "The filter left these functions in the profile" >&2
  exit 1
fi
