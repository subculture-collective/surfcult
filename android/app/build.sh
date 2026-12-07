#!/usr/bin/env bash
# Builds the surfcult APK for 32-bit ARM Android TV boxes, without Gradle.
# Needs:
#   ANDROID_SDK      platforms;android-34 and build-tools;34.0.0
#   ANDROID_NDK_HOME an NDK (r27c tested), for cargo-ndk
#   MPV_APK          an armeabi-v7a mpv-android release APK to take libmpv from
#   FFMPEG_LIBS      libav*.so and libsw*.so of the same FFmpeg commit built
#                    with --enable-indev=lavfi (see the Android TV spec)
# and cargo-ndk with the armv7-linux-androideabi target.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
sdk="${ANDROID_SDK:?set ANDROID_SDK}"
mpv_apk="${MPV_APK:?set MPV_APK}"
ffmpeg="${FFMPEG_LIBS:?set FFMPEG_LIBS}"
: "${ANDROID_NDK_HOME:?set ANDROID_NDK_HOME}"
bt="$sdk/build-tools/34.0.0"
jar="$sdk/platforms/android-34/android.jar"
out="${OUT:-$here/build}"
abi=armeabi-v7a

rm -rf "$out" && mkdir -p "$out/classes" "$out/dex" "$out/libs/lib/$abi"

(cd "$here/../jni" && cargo ndk -t "$abi" -P 26 -o "$out/jnilibs" build --release --locked)

"$bt/aapt2" link --manifest "$here/AndroidManifest.xml" -I "$jar" \
    --debug-mode -o "$out/base.apk"

javac --release 11 -nowarn -classpath "$jar" -d "$out/classes" \
    $(find "$here/src" -name '*.java')
(cd "$out/classes" && jar cf "$out/classes.jar" .)
"$bt/d8" --min-api 26 --lib "$jar" --output "$out/dex" "$out/classes.jar"

(cd "$out/libs" && unzip -q "$mpv_apk" "lib/$abi/*")
cp "$ffmpeg"/lib{av,sw}*.so "$out/libs/lib/$abi/"
cp "$out/jnilibs/$abi/libsurfcult_android.so" "$out/libs/lib/$abi/"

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
"$bt/apksigner" sign --ks "$ks" --ks-pass pass:android --out "$out/surfcult.apk" "$out/aligned.apk"
echo "$out/surfcult.apk"
