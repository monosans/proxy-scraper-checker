#!/usr/bin/env bash
# Installs cargo-portable CARGO_PORTABLE_VERSION and puts it on the PATH of the
# later steps. It's the GNU build, which bundles Clang. The archive must carry a
# build provenance attestation from the release workflow of the repository it
# comes from, at that version's tag: the release's own .sha256 would pass for an
# archive replaced along with it. -monosans.N prereleases come from the
# monosans/cargo-portable fork.
set -euo pipefail
repo=messense/cargo-portable
if [[ "${CARGO_PORTABLE_VERSION}" == *-monosans.* ]]; then
  repo=monosans/cargo-portable
fi
asset="cargo-portable-$(uname -m)-unknown-linux-gnu.tar.xz"
gh release download "v${CARGO_PORTABLE_VERSION}" --repo "${repo}" --pattern "${asset}" --dir "${RUNNER_TEMP}"
gh attestation verify "${RUNNER_TEMP}/${asset}" --repo "${repo}" --deny-self-hosted-runners \
  --cert-identity "https://github.com/${repo}/.github/workflows/release.yml@refs/tags/v${CARGO_PORTABLE_VERSION}"
mkdir -p "${RUNNER_TEMP}/cargo-portable-bin"
tar -xJf "${RUNNER_TEMP}/${asset}" -C "${RUNNER_TEMP}/cargo-portable-bin" --strip-components 1 "${asset%.tar.xz}/cargo-portable"
echo "${RUNNER_TEMP}/cargo-portable-bin" >> "${GITHUB_PATH}"
