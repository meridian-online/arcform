#!/bin/bash
# sandbox.sh BIN: run BIN inside the Mac App Sandbox with no entitlement but the sandbox itself
W=/work/native-ml; A=$W/run/Probe.app; ID=online.meridian.mlprobe; rm -rf $A; mkdir -p $A/Contents/MacOS $A/Contents/Resources
cp "$1" $A/Contents/MacOS/Probe; cp $W/data/{adult,cancer,blobs,air}.csv $A/Contents/Resources/
cat > $A/Contents/Info.plist <<P
<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>$ID</string><key>CFBundleExecutable</key><string>Probe</string><key>CFBundlePackageType</key><string>APPL</string></dict></plist>
P
cat > $W/run/sb.plist <<P
<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>com.apple.security.app-sandbox</key><true/></dict></plist>
P
codesign -f -s - --entitlements $W/run/sb.plist $A 2>&1 | tail -1
C=~/Library/Containers/$ID/Data; R=$A/Contents/Resources; P=$A/Contents/MacOS/Probe
echo "--- outside the container must be refused:"; $P ${T1:-ydf-cart} $W/data/abalone.csv $C/no.csv 2>&1 | grep -v "^note\|^$" | head -3
echo "--- inside:"; for j in "ydf-gbt adult" "ydf-rf adult" "lgbm adult" "softmax-mlpack cancer" "svm-mlpack2 cancer" "kmeans-mlpack blobs" "gmm-mlpack blobs" "softmax-linfa cancer" "prophet air"; do set -- $j; $P $1 $R/$2.csv $C/tmp/$1.csv $([ $1 = prophet ] && echo 12 || echo 123456) 2>&1 | tail -1; done; ls $C/tmp | head -40
