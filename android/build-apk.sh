#!/bin/sh
# Builds android/out/carplayer.apk (debug-signed, arm64 only) from the Rust library and the Java host: no Gradle,
# only the SDK's own tools. Pattern from dsd-rst's android/build-apk.sh.
set -e
export PATH="$HOME/.cargo/bin:$PATH"
if ! command -v link.exe >/dev/null 2>&1; then
    MSVC=$(ls -d "/c/Program Files/Microsoft Visual Studio/2022/"*/VC/Tools/MSVC/* 2>/dev/null | tail -1)
    KIT_ROOT="/c/Program Files (x86)/Windows Kits/10"
    KIT_VER=$(ls "$KIT_ROOT/Lib" 2>/dev/null | grep '^10\.' | tail -1)
    if [ -n "$MSVC" ] && [ -n "$KIT_VER" ]; then
        MSVC_WIN=$(cygpath -w "$MSVC")
        KIT_WIN=$(cygpath -w "$KIT_ROOT")
        export PATH="$MSVC/bin/Hostx64/x64:$KIT_ROOT/bin/$KIT_VER/x64:$PATH"
        export INCLUDE="$MSVC_WIN\\include;$KIT_WIN\\Include\\$KIT_VER\\ucrt;$KIT_WIN\\Include\\$KIT_VER\\um;$KIT_WIN\\Include\\$KIT_VER\\shared"
        export LIB="$MSVC_WIN\\lib\\x64;$KIT_WIN\\Lib\\$KIT_VER\\ucrt\\x64;$KIT_WIN\\Lib\\$KIT_VER\\um\\x64"
    fi
fi
SDK=${ANDROID_HOME:-/d/Android/android-sdk}
NDK=$(ls -d "$SDK"/ndk/* | tail -1)
BT=$(ls -d "$SDK"/build-tools/* | tail -1)
JAR="$SDK/platforms/android-36/android.jar"
BIN="$NDK/toolchains/llvm/prebuilt/windows-x86_64/bin"
T=aarch64-linux-android
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR=targets/android
# minSdk 34 / targetSdk 36: 16 KB page-size ELF segment alignment + uncompressed 16 KB ZIP alignment
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$BIN/aarch64-linux-android34-clang.cmd"
# common-page-size too: without it NDK 27's lld ends GNU_RELRO on a 4 KB boundary, which Play rejects
# and local paths (user name, project folder) are remapped so the published library doesn't carry them;
# the encoded form (0x1f-separated) because the project path has a space
US=$(printf '\037')
export CARGO_ENCODED_RUSTFLAGS="-Clink-arg=-Wl,-z,max-page-size=16384${US}-Clink-arg=-Wl,-z,common-page-size=16384${US}--remap-path-prefix=$(cygpath -w "$HOME/.cargo")=/cargo${US}--remap-path-prefix=$(cygpath -w "$(pwd)")=/src${US}--remap-path-prefix=$(cygpath -w "$HOME/.rustup")=/rustup"
export CC_aarch64_linux_android="$BIN/aarch64-linux-android34-clang.cmd"
export AR_aarch64_linux_android="$BIN/llvm-ar.exe"
cargo build --release --target $T -p player-android
W=targets/android/apk; rm -rf $W; mkdir -p $W/lib $W/gen $W/classes $W/dex android/out
"$BIN/llvm-strip" -o $W/lib/libplayer_android.so targets/android/$T/release/libplayer_android.so
# Play's 16 KB rule: every LOAD aligned to 16 KB and GNU_RELRO ending on a 16 KB boundary, else stop here
"$BIN/llvm-readelf" -lW $W/lib/libplayer_android.so | python -I android/check-16k.py
# resources (drawables for Like/Dislike, the Android Auto declaration) and the R class the Java code uses
"$BT/aapt2.exe" compile --dir android/res -o $W/res.zip
# Google's Wearable Data Layer for the watch tile (#216): fetched once into targets/phone-deps, resources linked
# with ours (the R classes of each library come from --extra-packages), classes dexed with ours
D=targets/phone-deps
# and Shizuku's client (#167), to set the Bluetooth codec with the shell's rights
python -I android/fetch-aars.py $D com.google.android.gms:play-services-wearable:20.0.1 dev.rikka.shizuku:api:13.1.5 dev.rikka.shizuku:provider:13.1.5 >/dev/null
LIBRES=""
for r in $D/res/*/; do n=$(basename "$r"); "$BT/aapt2.exe" compile --dir "$r" -o $W/lib-$n.zip; LIBRES="$LIBRES $W/lib-$n.zip"; done
"$BT/aapt2.exe" link -o $W/base.apk --manifest android/AndroidManifest.xml -I "$JAR" --java $W/gen --debug-mode \
    --extra-packages "$(cat $D/packages.txt)" $LIBRES -R $W/res.zip --auto-add-overlay
LIBJARS=$(ls $D/jars/*.jar)
javac -source 17 -target 17 -nowarn -Xlint:-options -classpath "$JAR;$(echo $LIBJARS | tr ' ' ';')" -d $W/classes $(find android/java $W/gen -name '*.java')
"$BT/d8.bat" --release --min-api 34 --lib "$JAR" --output $W/dex $(find $W/classes -name '*.class') $LIBJARS
# classes.dex (deflated) and libplayer_android.so (ZIP_STORED uncompressed for 16 KB direct mmap)
python -I -c "import zipfile,sys; z=zipfile.ZipFile(sys.argv[1],'a'); z.write(sys.argv[2],'classes.dex',zipfile.ZIP_DEFLATED); z.write(sys.argv[3],'lib/arm64-v8a/libplayer_android.so',zipfile.ZIP_STORED); z.close()" $W/base.apk $W/dex/classes.dex $W/lib/libplayer_android.so
"$BT/zipalign.exe" -f -P 16 4 $W/base.apk $W/aligned.apk
"$BT/zipalign.exe" -c -P 16 -v 4 $W/aligned.apk | tail -5
"$BT/apksigner.bat" sign --ks ~/.android/debug.keystore --ks-pass pass:android --out android/out/carplayer.apk $W/aligned.apk
ls -l android/out/carplayer.apk
