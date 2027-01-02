#!/usr/bin/env bash
# A pgo_train.sh RUNNER for an Android device or emulator that adb reaches.
# Runs EXE there, in a copy of the bench inputs under /data/local/tmp, with
# the environment pgo_train.sh passes, and brings back out/ and the profiles.
#
# Usage: adb_run.sh EXE
#   The device must let adbd run as root, as the emulator's google_apis
#   images do.
set -euo pipefail

exe="$1"
dev=/data/local/tmp/pgo
# Host paths in the environment point into the working directory, which the
# device has at ${dev}.
on_dev() { echo "${1/#"${PWD}"/"${dev}"}"; }

# adb root restarts adbd, which can drop the connection before adb hears back
# ("unable to connect for root: closed"), so retry until the shell is root.
for _ in 1 2 3 4 5; do
  [[ "$(adb shell id -u)" == 0 ]] && break
  adb root > /dev/null || sleep 2
  adb wait-for-device
done
if [[ "$(adb shell id -u)" != 0 ]]; then
  echo "adbd doesn't run as root" >&2
  exit 1
fi

# Each run starts from a fresh copy, so nothing of an earlier one is reused or
# comes back as this run's.
adb shell rm -rf "${dev}"
adb shell mkdir -p "${dev}/profiles"
adb push bench "${dev}/" > /dev/null
# The program dials 127.0.0.1, so the device's loopback forwards the ports
# pgo_train.sh's servers listen on: bench/tls_server.py, the site of
# bench/live_server.py and its working and broken proxies. The dead ones stay
# closed, as on the host. The forwards end with the adb connection, so every
# run sets them up.
for port in 18443 18444 $(seq 21000 21599); do
  adb reverse "tcp:${port}" "tcp:${port}" > /dev/null
done
# The other way round for the port of bench/config.server.toml, where
# bench/server_load.py is the client.
adb forward tcp:18445 tcp:18445 > /dev/null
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
adb shell mkdir -p "${cert%/*}"
adb push "${SSL_CERT_FILE}" "${cert}" > /dev/null

# adb doesn't pass signals on, and bash only gets to a trap once it isn't
# waiting for a command in the foreground.
trap 'adb shell "kill -TERM \$(cat ${dev}/pid)"' TERM
adb shell "cd ${dev} && echo \$\$ > pid && exec env LLVM_PROFILE_FILE='${dev}/profiles/${LLVM_PROFILE_FILE##*/}'" \
  "PROXY_SCRAPER_CHECKER_CONFIG='${PROXY_SCRAPER_CHECKER_CONFIG}'" \
  "SSL_CERT_FILE='${cert}' ./exe" &
status=0
wait "$!" || status=$?
# The signal ends the wait, not the program.
if ((status > 128)); then
  status=0
  wait "$!" || status=$?
fi

# Pulls from the emulator break off now and then. adb says why on stdout.
pull() {
  local log
  for _ in 1 2 3 4 5; do
    timeout 60 adb wait-for-device || return
    log="$(adb pull "$1" "$2" 2>&1)" && return
    echo "${log}" >&2
    sleep 2
  done
  return 1
}

profiles="$(dirname "${LLVM_PROFILE_FILE}")"
mkdir -p "${profiles}"
pull "${dev}/profiles/." "${profiles}"
if adb shell test -d "${dev}/out"; then
  mkdir -p out
  pull "${dev}/out/." out
fi
exit "${status}"
