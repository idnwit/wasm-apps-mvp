#!/usr/bin/env bash
# Emulator evidence collection for android-demo.
#
# TCG software emulation is slow: the first GPUI frame can take ~30s and
# system ANR dialogs cover the app. Poll for 2.5 minutes, tapping "Wait"
# (dialog center on the 1080x2400 AVD) whenever an ANR dialog appears,
# then capture process/window/screenshot/logcat evidence.
set -e

adb install -r apk/android-demo.apk
adb logcat -c || true
adb shell am start -n com.idnwit.androiddemo/android.app.NativeActivity

for _ in $(seq 1 30); do
  sleep 5
  adb shell uiautomator dump /sdcard/ui.xml > /dev/null 2>&1 || true
  if adb shell cat /sdcard/ui.xml 2>/dev/null | grep -q aerr_wait; then
    adb shell input tap 540 1299 || true
  fi
done

adb shell pidof com.idnwit.androiddemo > pid.txt 2>&1 || echo "APP NOT RUNNING" >> pid.txt
adb shell dumpsys window > window.txt 2>&1 || true
adb exec-out screencap -p > android-demo.png
adb logcat -d > logcat-full.txt || true
grep -aiE 'androiddemo|AndroidRuntime|FATAL|gpui|NativeActivity|libEGL' \
  logcat-full.txt | tail -120 > logcat-app.txt || true
