#!/bin/sh
# Builds android/out/snowbeat-wear.apk, the Wear OS tile (#216): Java only, no Rust, no Gradle. Signed with the
# same debug key as the phone app, because the Wearable Data Layer only links apps with the same package and key.
# Install, then let the tile read the watch's copy of Snowbeat's session (Wear OS has no screen for this):
#   adb -s WATCH install -r android/out/snowbeat-wear.apk
#   adb -s WATCH shell cmd notification allow_listener app.carplayer/app.carplayer.NowListener
set -e
SDK=${ANDROID_HOME:-/d/Android/android-sdk}
BT=$(ls -d "$SDK"/build-tools/* | tail -1)
JAR="$SDK/platforms/android-36/android.jar"
cd "$(dirname "$0")/.."
W=targets/wear/apk; rm -rf $W; mkdir -p $W/gen $W/classes $W/dex android/out
D=targets/wear-deps
python -I android/fetch-aars.py $D com.google.android.gms:play-services-wearable:20.0.1 androidx.wear.tiles:tiles:1.6.2 \
    androidx.wear.protolayout:protolayout:1.4.2 androidx.concurrent:concurrent-futures:1.3.0 >/dev/null
# the phone's icons, nothing else of its resources
mkdir -p $W/res/drawable
for i in ic_album ic_play ic_pause ic_skip_prev ic_skip_next thumb_up; do cp android/res/drawable/$i.xml $W/res/drawable/; done
"$BT/aapt2.exe" compile --dir $W/res -o $W/res.zip
LIBRES=""
for r in $D/res/*/; do n=$(basename "$r"); "$BT/aapt2.exe" compile --dir "$r" -o $W/lib-$n.zip; LIBRES="$LIBRES $W/lib-$n.zip"; done
"$BT/aapt2.exe" link -o $W/base.apk --manifest android/wear/AndroidManifest.xml -I "$JAR" --java $W/gen --debug-mode \
    --extra-packages "$(cat $D/packages.txt)" $LIBRES -R $W/res.zip --auto-add-overlay
LIBJARS=$(ls $D/jars/*.jar)
javac -source 17 -target 17 -nowarn -Xlint:-options -classpath "$JAR;$(echo $LIBJARS | tr ' ' ';')" -d $W/classes $(find android/wear/java $W/gen -name '*.java')
jar cf $W/app.jar -C $W/classes .
"$BT/d8.bat" --release --min-api 30 --lib "$JAR" --output $W/dex $W/app.jar $LIBJARS > $W/d8.log 2>&1 || { cat $W/d8.log; exit 1; }
python -I -c "import zipfile,sys,os; z=zipfile.ZipFile(sys.argv[1],'a'); [z.write(os.path.join(sys.argv[2],f),f,zipfile.ZIP_DEFLATED) for f in sorted(os.listdir(sys.argv[2])) if f.endswith('.dex')]; z.close()" $W/base.apk $W/dex
"$BT/zipalign.exe" -f -P 16 4 $W/base.apk $W/aligned.apk
"$BT/apksigner.bat" sign --ks ~/.android/debug.keystore --ks-pass pass:android --out android/out/snowbeat-wear.apk $W/aligned.apk 2>/dev/null
ls -l android/out/snowbeat-wear.apk
