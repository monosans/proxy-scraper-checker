#!/usr/bin/env bash
# Runs the bench workloads with an instrumented build, so that its profile
# records which code a run keeps busy. LLVM_PROFILE_FILE says where the profile
# goes.
#
# Usage: pgo_train.sh EXE [RUNNER...]
#   RUNNER is a command that runs EXE on another architecture, such as
#   `docker run ... image`. It must pass PROXY_SCRAPER_CHECKER_CONFIG,
#   LLVM_PROFILE_FILE and SSL_CERT_FILE through, pass SIGTERM on, mount the
#   working directory at the same path with out/ writable (or bring out/ and
#   the profiles back, like adb_run.sh), and share the runner's loopback.
set -euo pipefail
# Git Bash on Windows would turn certificate subjects into paths.
export MSYS2_ARG_CONV_EXCL=/CN=

exe="$1"
shift
# In the working directory, which a RUNNER container mounts.
dir="$(mktemp -d "${PWD}/pgo-train.XXXXXX")"
cleanup() {
  local status=$? servers
  servers="$(jobs -p)"
  # shellcheck disable=SC2086 # one PID per word
  [[ -z ${servers} ]] || kill ${servers} 2> /dev/null || true
  if ((status)); then
    tail -n 20 "${dir}"/*.log >&2 || true
  fi
  rm -rf "${dir}"
}
trap cleanup EXIT

quiet() {
  "$@" > "${dir}/quiet.out" 2>&1 || {
    cat "${dir}/quiet.out" >&2
    return 1
  }
}

# The tls workload's certificate, which the check rejects.
quiet openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=127.0.0.1 \
  -keyout "${dir}/tls.key" -out "${dir}/tls.pem"
# The live workload's site, signed by a CA that the program trusts.
bench/live_certs.sh "${dir}"
export SSL_CERT_FILE="${dir}/ca.pem"

"${PYTHON:-python3}" bench/tls_server.py --port 18443 --cert "${dir}/tls.pem" \
  --key "${dir}/tls.key" --count-file "${dir}/count.txt" > "${dir}/tls_server.log" 2>&1 &
"${PYTHON:-python3}" bench/live_server.py --port 18444 --cert "${dir}/site.pem" \
  --key "${dir}/site.key" > "${dir}/live_server.log" 2>&1 &
for port in 18443 18444; do
  for _ in $(seq 300); do
    (exec 3<> "/dev/tcp/127.0.0.1/${port}") 2> /dev/null && continue 2
    sleep 0.1
  done
  echo "Nothing listens on port ${port}" >&2
  exit 1
done

touch "${dir}/start"
for workload in check scrape tls live; do
  echo "::group::${workload}"
  PROXY_SCRAPER_CHECKER_CONFIG="bench/config.${workload}.toml" "$@" "${exe}"
  echo "::endgroup::"
done
# Every working proxy of bench/live_server.py has to pass, or the profile
# never saw a successful check. A run that saves nothing leaves earlier results
# in place, so they have to be newer than the training.
if [[ ! out/proxies/all.txt -nt "${dir}/start" ]]; then
  echo "The live workload saved no proxies" >&2
  exit 1
fi
working="$(grep -c '' out/proxies/all.txt)"
if ((working != 300)); then
  echo "The live workload found ${working} working proxies, not 300" >&2
  exit 1
fi

# The server keeps running, so its clients also stop it. Fewer requests than in
# the benchmark, as some of the builds run under QEMU.
echo "::group::server"
PROXY_SCRAPER_CHECKER_CONFIG=bench/config.server.toml \
  "${PYTHON:-python3}" bench/server_load.py --requests 600 "$@" "${exe}"
echo "::endgroup::"
