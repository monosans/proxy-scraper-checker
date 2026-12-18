#!/usr/bin/env bash
# Writes the live workload's certificates to DIR: a CA (ca.pem) and the site
# certificate it signs (site.pem, site.key) for bench/live_server.py. macOS and
# Windows verify against the system's store, so there the CA is added to it;
# everything else trusts it through SSL_CERT_FILE=DIR/ca.pem.
#
# Usage: live_certs.sh DIR
set -euo pipefail
# Git Bash on Windows would turn certificate subjects into paths.
export MSYS2_ARG_CONV_EXCL=/CN=

dir="$1"
mkdir -p "${dir}"
quiet() {
  "$@" > "${dir}/openssl.out" 2>&1 || {
    cat "${dir}/openssl.out" >&2
    return 1
  }
}

printf '%s\n' basicConstraints=critical,CA:TRUE keyUsage=critical,keyCertSign \
  subjectKeyIdentifier=hash > "${dir}/ca.ext"
printf '%s\n' basicConstraints=critical,CA:FALSE keyUsage=critical,digitalSignature \
  extendedKeyUsage=serverAuth subjectAltName=IP:127.0.0.1 subjectKeyIdentifier=hash \
  authorityKeyIdentifier=keyid > "${dir}/site.ext"
for name in ca site; do
  quiet openssl ecparam -name prime256v1 -genkey -noout -out "${dir}/${name}.key"
done
quiet openssl req -new -key "${dir}/ca.key" -subj "/CN=Bench CA" -out "${dir}/ca.csr"
quiet openssl x509 -req -days 1 -in "${dir}/ca.csr" -signkey "${dir}/ca.key" \
  -extfile "${dir}/ca.ext" -out "${dir}/ca.pem"
quiet openssl req -new -key "${dir}/site.key" -subj /CN=127.0.0.1 -out "${dir}/site.csr"
quiet openssl x509 -req -days 1 -in "${dir}/site.csr" -CA "${dir}/ca.pem" -CAkey "${dir}/ca.key" \
  -set_serial 1 -extfile "${dir}/site.ext" -out "${dir}/site.pem"
# Where the CA is trusted machine-wide, nobody can sign anything else with it.
rm "${dir}/ca.key"
case "$(uname -s)" in
  Darwin)
    sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain \
      "${dir}/ca.pem"
    ;;
  MINGW* | MSYS*) quiet certutil -addstore -f Root "${dir}/ca.pem" ;;
esac
