#!/usr/bin/env bash
# Builds the player spike APK without Gradle.
# Needs ANDROID_SDK (platforms;android-34, build-tools;34.0.0), a JDK and
# MPV_APK: an armeabi-v7a mpv-android release APK to take libmpv from.
# FFMPEG_LIBS, if set, is a directory of libav*.so and libsw*.so built from
# the same FFmpeg with --enable-indev=lavfi; they replace the APK's.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
sdk="${ANDROID_SDK:?set ANDROID_SDK}"
mpv_apk="${MPV_APK:?set MPV_APK}"
bt="$sdk/build-tools/34.0.0"
jar="$sdk/platforms/android-34/android.jar"
out="${OUT:-$here/build}"

rm -rf "$out" && mkdir -p "$out/classes" "$out/dex" "$out/libs"

"$bt/aapt2" link --manifest "$here/AndroidManifest.xml" -I "$jar" \
    --debug-mode -o "$out/base.apk"

javac --release 11 -nowarn -classpath "$jar" -d "$out/classes" \
    $(find "$here/src" -name '*.java')
(cd "$out/classes" && jar cf "$out/classes.jar" .)
"$bt/d8" --min-api 26 --lib "$jar" --output "$out/dex" "$out/classes.jar"

(cd "$out/libs" && unzip -q "$mpv_apk" 'lib/armeabi-v7a/*')
if [ -n "${FFMPEG_LIBS:-}" ]; then
    cp "$FFMPEG_LIBS"/lib{av,sw}*.so "$out/libs/lib/armeabi-v7a/"
fi

cp "$out/base.apk" "$out/unsigned.apk"
(cd "$out/dex" && zip -q "$out/unsigned.apk" classes.dex)
(cd "$out/libs" && zip -q -r "$out/unsigned.apk" lib)
"$bt/zipalign" -f -p 4 "$out/unsigned.apk" "$out/aligned.apk"

ks="${KEYSTORE:-$HOME/.android/surfcult-debug.keystore}"
if [ ! -f "$ks" ]; then
    mkdir -p "$(dirname "$ks")"
    keytool -genkeypair -keystore "$ks" -storepass android -keypass android \
        -alias debug -keyalg RSA -keysize 2048 -validity 10000 \
        -dname "CN=surfcult debug" >/dev/null
fi
"$bt/apksigner" sign --ks "$ks" --ks-pass pass:android --out "$out/surfcult-spike.apk" "$out/aligned.apk"
echo "$out/surfcult-spike.apk"
