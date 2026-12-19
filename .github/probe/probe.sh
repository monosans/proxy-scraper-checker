#!/usr/bin/env bash
set -x
adb root || true
adb wait-for-device
adb shell getprop ro.product.cpu.abilist
adb shell getprop ro.dalvik.vm.native.bridge
adb shell getprop ro.enable.native.bridge.exec
adb shell 'ls -la /system/bin/ | grep -iE "ndk|houdini|translation|bridge|linker"'
adb shell 'ls /system/lib*/ | grep -iE "ndk_trans|houdini|native_bridge"'
adb shell 'ls -la /system/bin/arm* /system/bin/arm64 2>&1 | head'
adb shell 'ls /proc/sys/fs/binfmt_misc/ 2>&1; cat /proc/sys/fs/binfmt_misc/* 2>&1 | head -40'
adb shell 'grep -rl binfmt /system/etc/init /vendor/etc/init 2>/dev/null; cat $(grep -rl binfmt /system/etc/init /vendor/etc/init 2>/dev/null) 2>/dev/null | head -60'
adb shell mkdir -p /data/local/tmp/p
for t in aarch64-linux-android armv7-linux-androideabi arm-linux-androideabi; do
  exe=$(find "bin/$t" -type f | head -1)
  adb push "$exe" "/data/local/tmp/p/$t" > /dev/null
  adb shell chmod 755 "/data/local/tmp/p/$t"
  echo "== direct $t"; adb shell "/data/local/tmp/p/$t --help 2>&1 | head -3"
  for r in $(adb shell 'ls /system/bin/ | grep -iE "ndk_translation_program_runner|houdini"'); do
    echo "== via $r $t"; adb shell "/system/bin/$r /data/local/tmp/p/$t --help 2>&1 | head -3"
  done
done
true
