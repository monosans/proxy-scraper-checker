#!/usr/bin/env bash
# Runs the bench workloads with an instrumented build, so that its profile
# records which code a run keeps busy. LLVM_PROFILE_FILE says where the profile
# goes.
#
# Usage: pgo_train.sh EXE [RUNNER...]
#   RUNNER is a command that runs EXE on another architecture, such as
#   `docker run ... image`. It must pass PROXY_SCRAPER_CHECKER_CONFIG,
#   LLVM_PROFILE_FILE and SSL_CERT_FILE through, mount the working directory
#   at the same path with out/ writable, and reach the runner's loopback.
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
printf '%s\n' basicConstraints=critical,CA:TRUE keyUsage=critical,keyCertSign \
  subjectKeyIdentifier=hash > "${dir}/ca.ext"
printf '%s\n' basicConstraints=critical,CA:FALSE keyUsage=critical,digitalSignature \
  extendedKeyUsage=serverAuth subjectAltName=IP:127.0.0.1 subjectKeyIdentifier=hash \
  authorityKeyIdentifier=keyid > "${dir}/site.ext"
for name in ca site; do
  quiet openssl ecparam -name prime256v1 -genkey -noout -out "${dir}/${name}.key"
done
quiet openssl req -new -key "${dir}/ca.key" -subj "/CN=PGO training CA" -out "${dir}/ca.csr"
quiet openssl x509 -req -days 1 -in "${dir}/ca.csr" -signkey "${dir}/ca.key" \
  -extfile "${dir}/ca.ext" -out "${dir}/ca.pem"
quiet openssl req -new -key "${dir}/site.key" -subj /CN=127.0.0.1 -out "${dir}/site.csr"
quiet openssl x509 -req -days 1 -in "${dir}/site.csr" -CA "${dir}/ca.pem" -CAkey "${dir}/ca.key" \
  -set_serial 1 -extfile "${dir}/site.ext" -out "${dir}/site.pem"
# macOS and Windows verify against the system's store, everything else against
# SSL_CERT_FILE when it's set.
case "$(uname -s)" in
  Darwin)
    sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain \
      "${dir}/ca.pem"
    ;;
  MINGW* | MSYS*) quiet certutil -addstore -f Root "${dir}/ca.pem" ;;
esac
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

for workload in check scrape tls live; do
  echo "::group::${workload}"
  PROXY_SCRAPER_CHECKER_CONFIG="bench/config.${workload}.toml" "$@" "${exe}"
  echo "::endgroup::"
done
# Every working proxy of bench/live_server.py has to pass, or the profile
# never saw a successful check.
working="$(grep -c '' out/proxies/all.txt)"
if ((working != 300)); then
  echo "The live workload found ${working} working proxies, not 300" >&2
  exit 1
fi
