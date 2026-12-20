#!/usr/bin/env bash
# A pgo_train.sh RUNNER for an Android device or emulator that adb reaches.
# Runs EXE there, in a copy of the bench inputs under /data/local/tmp, with
# the environment pgo_train.sh passes, and brings back out/ and the profiles.
#
# Usage: adb_run.sh EXE
#   adb must be root, as on the emulator's google_apis images.
set -euo pipefail

exe="$1"
dev=/data/local/tmp/pgo
# Host paths in the environment point into the working directory, which the
# device has at ${dev}.
on_dev() { echo "${1/#"${PWD}"/"${dev}"}"; }

if ! adb shell test -d "${dev}/bench"; then
  adb shell mkdir -p "${dev}"
  adb push bench "${dev}/" > /dev/null
fi
# The program dials 127.0.0.1, so the device's loopback forwards the ports
# pgo_train.sh's servers listen on: bench/tls_server.py, the site of
# bench/live_server.py and its working and broken proxies. The dead ones stay
# closed, as on the host. The forwards end with the adb connection, so every
# run sets them up.
for port in 18443 18444 $(seq 21000 21599); do
  adb reverse "tcp:${port}" "tcp:${port}" > /dev/null
done
# The instrumented builds come out with OSABI GNU in the ELF header, and the
# x86 images run ARM programs through binfmt_misc entries that match OSABI 0
# only. Bionic ignores the field, so the copy on the device has it cleared.
tmp="$(mktemp)"
cp "${exe}" "${tmp}"
chmod 755 "${tmp}"
printf '\0' | dd of="${tmp}" bs=1 seek=7 conv=notrunc status=none
adb push "${tmp}" "${dev}/exe" > /dev/null
rm "${tmp}"
cert="$(on_dev "${SSL_CERT_FILE}")"
profiles="$(dirname "${LLVM_PROFILE_FILE}")"
# Results and profiles of an earlier run must not come back as this run's.
adb shell rm -rf "${dev}/out" "$(on_dev "${profiles}")"
adb shell mkdir -p "${cert%/*}" "$(on_dev "${profiles}")"
adb push "${SSL_CERT_FILE}" "${cert}" > /dev/null

status=0
adb shell "cd ${dev} && LLVM_PROFILE_FILE='$(on_dev "${LLVM_PROFILE_FILE}")'" \
  "PROXY_SCRAPER_CHECKER_CONFIG='${PROXY_SCRAPER_CHECKER_CONFIG}'" \
  "SSL_CERT_FILE='${cert}' ./exe" || status=$?

mkdir -p "${profiles}"
adb pull "$(on_dev "${profiles}")/." "${profiles}" > /dev/null
if adb shell test -d "${dev}/out"; then
  mkdir -p out
  adb pull "${dev}/out/." out > /dev/null
fi
exit "${status}"
