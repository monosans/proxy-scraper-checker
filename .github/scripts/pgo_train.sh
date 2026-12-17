#!/usr/bin/env bash
# Runs the bench workloads with an instrumented build, so that its profile
# records which code a run keeps busy. LLVM_PROFILE_FILE says where the profile
# goes.
#
# Usage: pgo_train.sh EXE [RUNNER...]
#   RUNNER is a command that runs EXE on another architecture, such as
#   `docker run ... image`. It must pass PROXY_SCRAPER_CHECKER_CONFIG and
#   LLVM_PROFILE_FILE through and reach the runner's loopback.
set -euo pipefail

exe="$1"
shift
dir="$(mktemp -d)"
# Git Bash on Windows would turn the subject into a path.
if ! MSYS2_ARG_CONV_EXCL=/CN= openssl req -x509 -newkey rsa:2048 -keyout "${dir}/key.pem" \
  -out "${dir}/cert.pem" -days 1 -nodes -subj "/CN=127.0.0.1" 2> "${dir}/openssl.log"; then
  cat "${dir}/openssl.log" >&2
  exit 1
fi
"${PYTHON:-python3}" bench/tls_server.py --port 18443 --cert "${dir}/cert.pem" \
  --key "${dir}/key.pem" --count-file "${dir}/count.txt" > "${dir}/server.log" 2>&1 &
server=$!
trap 'kill "${server}"' EXIT
for _ in $(seq 100); do
  (exec 3<> /dev/tcp/127.0.0.1/18443) 2> /dev/null && break
  sleep 0.1
done

for workload in check scrape tls; do
  echo "::group::${workload}"
  PROXY_SCRAPER_CHECKER_CONFIG="bench/config.${workload}.toml" "$@" "${exe}"
  echo "::endgroup::"
done
