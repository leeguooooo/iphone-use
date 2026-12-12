#!/bin/bash
# Build the Android HID bridge without Gradle: aapt2 + javac + d8 + apksigner from
# the Android SDK build-tools. Output: build/iphone-use-hid.apk (debug-signed with
# a local key in build/, never committed).
#   ANDROID_HOME   SDK root (default: the first SDK found that has build-tools)
#   JAVA_HOME      JDK 17+ (default: the first JDK 11+ found)
set -euo pipefail
cd "$(dirname "$0")"
SDK=""
for c in "${ANDROID_HOME:-}" "${ANDROID_SDK_ROOT:-}" /opt/homebrew/share/android-commandlinetools "$HOME/Library/Android/sdk"; do
  if [ -n "$c" ] && ls -d "$c"/build-tools/* >/dev/null 2>&1; then SDK="$c"; break; fi
done
[ -n "$SDK" ] || { echo "no Android SDK with build-tools (set ANDROID_HOME)" >&2; exit 1; }
# d8 needs JDK 11+; an older JAVA_HOME (sdkman's 8 here) is skipped.
jdk_ok() { [ -x "$1/bin/javac" ] && "$1/bin/javac" -version 2>&1 | grep -Eq 'javac (1[1-9]|[2-9][0-9])'; }
J=""
for c in "${JAVA_HOME:-}" /opt/homebrew/opt/openjdk@17 /opt/homebrew/opt/openjdk "$(/usr/libexec/java_home -v 17+ 2>/dev/null || true)"; do
  if [ -n "$c" ] && jdk_ok "$c"; then J="$c"; break; fi
done
[ -n "$J" ] || { echo "need JDK 17+ (set JAVA_HOME)" >&2; exit 1; }
JAVA_HOME="$J"
BT=$(ls -d "$SDK"/build-tools/* | sort -V | tail -1)
JAR=$(ls -d "$SDK"/platforms/android-* | sort -V | tail -1)/android.jar
[ -f "$JAR" ] || { echo "no android.jar under $SDK/platforms" >&2; exit 1; }
export PATH="$JAVA_HOME/bin:$PATH"
rm -rf build/out && mkdir -p build/out/classes build/out/dex
"$BT/aapt2" link -o build/out/base.apk -I "$JAR" --manifest AndroidManifest.xml
javac -nowarn -source 11 -target 11 -classpath "$JAR" -d build/out/classes $(find src -name '*.java') 2>&1 | grep -v '^warning\|^1 warning' || true
"$BT/d8" --min-api 28 --lib "$JAR" --output build/out/dex $(find build/out/classes -name '*.class')
cp build/out/base.apk build/out/unsigned.apk
(cd build/out/dex && zip -q ../unsigned.apk classes.dex)
"$BT/zipalign" -f 4 build/out/unsigned.apk build/out/aligned.apk
[ -f build/debug.keystore ] || keytool -genkeypair -keystore build/debug.keystore -storepass android \
  -keypass android -alias debug -keyalg RSA -dname CN=iphone-use-hid -validity 10000 >/dev/null 2>&1
"$BT/apksigner" sign --ks build/debug.keystore --ks-pass pass:android --out build/iphone-use-hid.apk build/out/aligned.apk
echo "built $(pwd)/build/iphone-use-hid.apk"
