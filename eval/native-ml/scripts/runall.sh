#!/bin/bash
# runall.sh BIN OUTDIR [prefix...]: every probe, twice where a seed matters
W=$(cd "$(dirname "$0")"; pwd); B=$1; O=$2; shift 2; mkdir -p $O $O-again; D=$W/data
one() { "$@" 2>>$O.log || echo "FAILED: $*" >> $O.log; }
job() { # tool data
  one "${P[@]}" $B $1 $D/$2.csv $O/$1_$2.csv ${3:-123456}; one "${P[@]}" $B $1 $D/$2.csv $O-again/$1_$2.csv ${3:-123456}; cmp $O/$1_$2.csv $O-again/$1_$2.csv >/dev/null && echo "same twice: $1 $2" >> $O.log || echo "DIFFERS: $1 $2" >> $O.log; }
P=("$@"); : > $O.log
( for n in adult abalone three; do job ydf-gbt $n; done ) & ( job ydf-rf abalone; job ydf-rf adult ) & 
( for n in adult abalone digits three; do job ydf-cart $n; job lgbm $n; done ) &
( for n in digits cancer three; do for t in softmax-mlpack svm-mlpack0 svm-mlpack1 svm-mlpack2 softmax-linfa; do job $t $n; done; done ) &
( job svm-linfa cancer; for t in kmeans-mlpack gmm-mlpack kmeans-linfa gmm-linfa; do job $t blobs 1; done; job prophet air 12; job prophet daily 90 ) &
wait; echo done >> $O.log
