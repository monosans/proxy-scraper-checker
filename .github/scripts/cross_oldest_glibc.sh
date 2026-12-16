#!/bin/sh
# Replaces the glibc of a cross image with the oldest one Rust supports on the
# target. cross runs it as a pre-build script, with the target as the argument.
set -eu

centos=https://vault.centos.org/altarch/7/updates/ppc64le/Packages
raring=https://old-releases.ubuntu.com/ubuntu/pool/main/e/eglibc
xenial=https://archive.ubuntu.com/ubuntu/pool/universe/c/cross-toolchain-base-ports

directory=$(mktemp -d)
cd "${directory}"

download() {
  curl --fail --location --silent --show-error --retry 5 --remote-name "$2"
  echo "$1  ${2##*/}" | sha256sum --check
}

# The CentOS packages for big-endian PowerPC only run on POWER7 and newer.
case "$1" in
  powerpc-unknown-linux-gnu)
    arch=powerpc sysroot=/usr/powerpc-linux-gnu
    libraries="lib/powerpc-linux-gnu usr/lib/powerpc-linux-gnu"
    download 82ef904ed0799c6339704547607d285dac1065a00fbcb0a8c819fdd1b5518994 \
      "${raring}/libc6_2.17-0ubuntu5_powerpc.deb"
    download 5054dd171b58565ac63d175d11cc15c49066c44b38ba21c8d0cb6524ed631059 \
      "${raring}/libc6-dev_2.17-0ubuntu5_powerpc.deb"
    ;;
  powerpc64-unknown-linux-gnu)
    arch=ppc64 sysroot=/usr/powerpc64-linux-gnu
    libraries="lib64 usr/lib64"
    download cf78add48b83bdf807ac3bd6529c0a9c550ab5a91cb88a9647cd58fb126ef2ee \
      "${raring}/libc6-ppc64_2.17-0ubuntu5_powerpc.deb"
    download 69121602cfe4a134f908bfe536cf56ca5b45c6db41d5ed28cf8618c5119aa359 \
      "${raring}/libc6-dev-ppc64_2.17-0ubuntu5_powerpc.deb"
    # The headers shared with 32-bit PowerPC.
    download 5054dd171b58565ac63d175d11cc15c49066c44b38ba21c8d0cb6524ed631059 \
      "${raring}/libc6-dev_2.17-0ubuntu5_powerpc.deb"
    ;;
  powerpc64le-unknown-linux-gnu)
    arch=ppc64el sysroot=/usr/powerpc64le-linux-gnu
    libraries="lib64 usr/lib64"
    download f96e7b9f3909fe549bbcbb1e3cc4e97701fc2914c58df6e823c4d6f9e16c5572 \
      "${centos}/glibc-2.17-326.el7_9.3.ppc64le.rpm"
    download 1391ec4d864562911fdf030c8497c26d715595336709690ed6413a5b943e74e0 \
      "${centos}/glibc-devel-2.17-326.el7_9.3.ppc64le.rpm"
    download 69f5f35a635d7196adb06d5ac06273a377756bdb25bc83ee6167e7d3b2d25896 \
      "${centos}/glibc-headers-2.17-326.el7_9.3.ppc64le.rpm"
    apt-get update
    apt-get install --assume-yes --no-install-recommends libarchive-tools
    ;;
  sparc64-unknown-linux-gnu)
    arch=sparc64 sysroot=/usr/sparc64-linux-gnu
    libraries=usr/sparc64-linux-gnu/lib
    download 0661c92f365fd30396be45a19e40ab6d1a3dfbbf32bc6f939f65abcf9b63229a \
      "${xenial}/libc6-sparc64-cross_2.23-0ubuntu3cross1_all.deb"
    download a6a377a73e1644688cef34875b7ac3afd9bb9ae73defa02b1f0354278ea6a216 \
      "${xenial}/libc6-dev-sparc64-cross_2.23-0ubuntu3cross1_all.deb"
    ;;
  *)
    echo "No older glibc for $1" >&2
    exit 1
    ;;
esac

for package in *.deb *.rpm; do
  case "${package}" in
    \**) ;;
    *.deb) dpkg --extract "${package}" . ;;
    *.rpm) bsdtar -xf "${package}" ;;
  esac
done

dpkg --force-depends --purge "libc6-${arch}-cross" "libc6-dev-${arch}-cross"
# libc6-dev-ppc64 links the directories that libc6-dev brings.
find . -path "*/include/*" -type l -delete
for include in usr/include usr/include/powerpc-linux-gnu usr/sparc64-linux-gnu/include; do
  if [ -d "${include}" ]; then
    cp -a "${include}/." "${sysroot}/include"
  fi
done
for library in ${libraries}; do
  cp -a "${library}/." "${sysroot}/lib"
done

# The cross toolchain looks for all libraries in one directory, while the links
# and linker scripts of the packages point into several.
cd "${sysroot}/lib"
find . -maxdepth 1 -type l | while read -r link; do
  ln -sfn "$(basename "$(readlink "${link}")")" "${link}"
done
sed -i 's#/[^ ]*/##g' libc.so libpthread.so
rm -r "${directory}"
