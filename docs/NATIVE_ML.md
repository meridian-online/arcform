# Linking machine learning libraries into arc

`ydf@1`, `ydf_analyze@1`, `ydf_apply@1`, `sklearn_linear@1`, `splink@1`, `statsforecast@1`, `surprise@1`, `hmmlearn@1`, `highs@1`, `sklearn_mlp@1`, `rules@1`, `find_topics@1` and `umap_project@1` run Python under `uv`. An app that may start no other program, such as one in the Mac App Sandbox, cannot run them. This page records which machine learning libraries can be linked into `arc` instead, what each costs, and what to watch for. It is a proof, tested on 24 December 2026: none of the libraries in the table below is in `arc` yet. `reduce_columns@1` does its PCA, SVD and t-SNE in `arc` itself, with `linfa-linalg` and `bhtsne`; [ARCHITECTURE.md](ARCHITECTURE.md#reduce_columns1) says why those two.

**All of them link, on macOS arm64, Linux arm64 and Linux amd64.** Intel macOS, which arc also releases for, was not tried. YDF and LightGBM predict what their Python packages predict. The others work with the limits below.

## What each library does

| Library | Predictions against the Python original | Same answer twice with one seed | Class probabilities | Verdict |
|---|---|---|---|---|
| YDF 0.17.0, from its C++ source | Identical (difference 0) on the same platform | Yes | Yes | Use it |
| LightGBM 4.7.0, through `lightgbm3-sys` 1.0.11 | Identical on macOS, and to rounding (at most 1.1e-16) on Linux | Yes | Yes | Use it |
| Prophet, through `augurs-prophet` 0.11.1 | Forecasts within 1.5% of the data's range | Forecasts yes, intervals **no** | Not a classifier | Use it once its intervals can be seeded |
| mlpack 4.9.0: k-means, Gaussian mixture | The same groups as scikit-learn | Yes | Mixture only | Works, but linfa does the same without C++ |
| mlpack 4.9.0: softmax regression | Close: within 0.6 points of scikit-learn's accuracy on standardised columns | Yes | Yes | Usable, on standardised columns |
| mlpack 4.9.0: linear SVM | Within 0.2 points of scikit-learn's accuracy, or better, on standardised columns; far worse on others | Yes | No, scores only | Only with standardised columns |
| linfa 0.9.0: k-means, Gaussian mixture | The same groups as scikit-learn | Yes | Mixture only | Use it |
| linfa 0.9.0: softmax regression | Identical to 1e-6 when it converges; it does not always, and does not say so | Yes | Yes | Not yet |
| linfa 0.9.0: linear SVM | As accurate as scikit-learn on one table; slow | Yes | Yes, by Platt scaling, one class against the rest | Small tables only |

Every classifier and regressor was given the same five folds, read from a column of the table, and its predictions for each held-back fold were written out. Each took them, so their results can be compared row by row. A seed is an ordinary parameter of each. It does not mean the same thing to two libraries.

## What each library costs

Bytes added to `arc` were measured on Linux arm64 by linking each library into `arc` itself, built with the features of a release. Stripped, that `arc` is 93.5 MB. All five together add 15.5 MB, and link beside the DuckDB compiled into `arc` without a clash.

| Library | Added to `arc`, stripped | Clean build | Crates added to `Cargo.lock` |
|---|---|---|---|
| YDF | 5.7 MB | 3 min 40 s on macOS (6 jobs); 10 min on Linux arm64 and 16 min cross-compiled to amd64 (3 jobs each) | none |
| LightGBM | 5.6 MB | in the total below | 8, of which 7 only build it |
| mlpack, with OpenBLAS | 3.5 MB | 36 s, and 5 to 11 min for OpenBLAS on Linux | none |
| linfa | 0.7 MB | in the total below | 29 |
| Prophet | 0.6 MB | in the total below | 17 |

LightGBM, Prophet, linfa and the mlpack wrapper together built from clean in 2 min 51 s on macOS. The first three took about 4 min on Linux arm64. The machine was busy, so treat the times as upper bounds.

## macOS and the App Sandbox

On macOS arm64 the test program holding all five libraries is 10.7 MB. It links only what macOS provides: Accelerate, CoreFoundation, `libc++`, `libiconv` and `libSystem`.

**All five run inside the Mac App Sandbox.** The program was put in an app signed with the sandbox entitlement and no other. It read its data from the app, trained, and wrote predictions and saved models to the app's own container. YDF, LightGBM, mlpack, linfa and Prophet all finished, and a file outside the app was refused, which shows the sandbox was on. The app was signed for local use, not submitted to the App Store.

The size each library adds to `arc` itself was not measured on macOS.

## Licences

All of it is permissive (MIT, Apache-2.0, BSD, Boost, Zlib) except one library:

- **Eigen is MPL-2.0**, and both YDF and LightGBM compile it in. The MPL covers Eigen's own files and not the program they are linked into: a release must say where Eigen's source can be had. LightGBM builds with `EIGEN_MPL2_ONLY`, which refuses the LGPL parts of Eigen. YDF uses Eigen 5.0.1, whose own notice lists only MPL-2.0 and compatible licences; its one file derived from LGPL code was relicensed with the author's permission. `CONTRIBUTING.md` asks for a decision on any licence of this kind, so one is needed before either library ships.
- **YDF** (Apache-2.0) also links Abseil and Highway (Apache-2.0), Protocol Buffers (BSD-3-Clause), Boost (BSL-1.0), FarmHash (MIT) and zlib.
- **LightGBM** (MIT) also links fmt (MIT), fast_double_parser (Apache-2.0 or BSL-1.0) and nanoarrow (Apache-2.0).
- **mlpack** (BSD-3-Clause) also links Armadillo (Apache-2.0), ensmallen and cereal (BSD-3-Clause), and on Linux OpenBLAS (BSD-3-Clause).
- **Prophet's port and linfa** are MIT or Apache-2.0, and so can be every crate they add.
- **The crates that only build LightGBM** (`bindgen`, `doxygen-rs`, `clang-sys`, `libloading`, `cexpr`, `phf_macros` and `shlex`) are BSD-3-Clause, Apache-2.0, ISC or MIT.

## YDF

**It can replace the Python script behind `ydf@1`.** On the same platform the native library gave the same predictions as the Python package, bit for bit, for gradient boosted trees, random forest and CART, for classification and regression, with text, boolean, numeric and missing values. This was checked on macOS arm64 and, for gradient boosted trees and CART, on Linux amd64. `label`, `features`, `task`, `learner`, `num_trees`, `seed`, `score` and `model` all have a direct counterpart. Models saved by either load in the other and predict the same.

- **It would add a platform.** YDF 0.17.0's Python package has no build for Linux arm64, so `ydf@1` cannot run there. The native library can.
- **A seed trains a different model on macOS than on Linux.** YDF draws random numbers with the C++ standard library, which differs between the two. Accuracy moved by less than 0.2 points. Linux arm64 and amd64 share a library and agreed exactly in seven runs of nine; in the other two some probabilities moved, by 0.06 at most. The Python package matches the native library on each platform, so it has the same split and this is not new.
- **gRPC, BoringSSL, curl and Google Cloud C++ need no removing.** YDF's build declares them, but the three learners do not depend on them. Bazel's own list of what they depend on holds only Abseil, Protocol Buffers, Highway, Boost, Eigen, FarmHash and zlib.
- **There is no C interface**, so arc needs its own: about 250 lines of C++ over `AbstractLearner::TrainWithStatus`, building YDF's column descriptions as the Python package does.
- **The build needs Bazel**, so it should run once for each platform and version, and the release build should link the result. Two traps: YDF finds its learners by static registration, so the whole archive must be linked (`+whole-archive`); and Xcode 27's compiler names a file Bazel 7.7 refuses, which a small wrapper around `clang` fixes.

## LightGBM

- **Call `lightgbm3-sys`, not `lightgbm3`.** The `lightgbm3` crate creates every dataset with no parameters, so it cannot say which columns are categories, or set anything else that belongs to the dataset. The crate beneath it exposes LightGBM's whole C interface.
- **Pin the settings that make it repeatable**: `num_threads=1`, `deterministic=true` and `force_row_wise=true`. The tests used all three.
- It is built from source by `cmake` as a static library without OpenMP. The build also runs `bindgen`, which needs `libclang`.

## Prophet

- **What it adds beside classical models** such as AutoETS, AutoARIMA and AutoTheta, which take one season length and evenly spaced dates: seasons that follow the calendar, several at once (a week and a year in daily data), holidays, extra columns that help explain the series, a trend that changes direction, and dates with gaps.
- **It is not better everywhere.** Mean absolute error on the periods held back (the Rust port differs a little between platforms; the other models are those of the Python package `statsforecast`):

  | Series | Prophet (Rust) | Prophet (Python) | AutoETS | AutoARIMA | AutoTheta | Last season |
  |---|---|---|---|---|---|---|
  | Monthly air passengers, 12 months | 33.4 to 34.0 | 33.3 | 35.6 | 18.5 | 19.4 | 47.8 |
  | Made-up daily series with a weekly and a yearly season, 90 days | 1.70 to 1.71 | 1.70 | 1.82 | 8.77 | 10.68 | 9.69 |

- **Its intervals change on every run.** The crate draws them from a generator it seeds from the operating system, and has no setting for it. Python Prophet's repeat when NumPy is seeded. Before arc uses it, either the crate gains a seed or arc draws the intervals itself. Their average width matched Python's.
- **It models no uncertainty in the seasons**, because it only finds the best fit and does not sample. Python Prophet does not either, by default.
- **A saved model needs `serde_json`'s `float_roundtrip` feature.** Without it, numbers read back differ in their last digit and so do the forecasts.

## mlpack and linfa

**mlpack's linear SVM can be far less accurate than scikit-learn's, because its default optimiser stops early.** mlpack trains it with L-BFGS, which expects a smooth function, and the SVM's is not. On columns that are not centred on zero it stalls. On a table of 50,000 rows by 10 columns between 0 and 1, with two classes split by a straight line:

| Method | Accuracy |
|---|---|
| mlpack, L-BFGS (its default) | 61.2% |
| mlpack, Adam | 98.5% |
| scikit-learn `LinearSVC` | 99.6% |

L-BFGS stopped at a training loss of 0.763, where Adam reached 0.116. On standardised columns the default came within 0.2 points of scikit-learn or beat it. An operator must standardise the columns itself.

- **mlpack's softmax regression penalises the intercept** and scikit-learn's does not, so their probabilities differ slightly. It is slow on columns of very different sizes: 28 seconds on a table that took 1 second once they were alike.
- **linfa's softmax regression can fail without saying so.** On columns of very different sizes it reached 34% where scikit-learn reached 99.99%. On standardised digits with a weak penalty it reached 91.6% against 96.9%. With a stronger penalty it matched to 1e-6.
- **linfa's linear SVM is slow**: about 5 seconds for 569 rows over five folds.
- **On Linux, build OpenBLAS with `DYNAMIC_ARCH=1`**, which picks its routines when it runs. Built that way it trained on an amd64 processor with no AVX, and on an arm64 one with no SVE. On macOS mlpack uses Apple's Accelerate and needs no OpenBLAS.

## Order to build in

1. **LightGBM**, as an operator of its own. It is the least work: Cargo builds it from a crate, with no library to prepare first, and it gives a second tool to compare with YDF. Every place that builds arc for release needs `cmake` and `libclang`, which `runner/Dockerfile` does not install, and the cross-compiled Intel macOS build has to be tried first.
2. **YDF**, behind `ydf@1`, keeping its keys. It is worth the most, since it lets an existing operator run in a sandbox and on Linux arm64, but it needs a library built for each platform first.
3. **k-means and Gaussian mixtures through linfa**, if they are wanted: small, no C++, and as good as scikit-learn.
4. **Prophet**, once its intervals can be repeated.
5. **Softmax regression and linear SVM through mlpack**, last. They need arc to standardise columns, and OpenBLAS on Linux.

## How it was tested

- **Linux amd64 was emulated** (QEMU, an Intel Nehalem processor without AVX, AVX2 or AVX-512), so it shows the code runs without them, not how fast it is. It has not run on a real amd64 machine.
- **Intel macOS (`x86_64-apple-darwin`) was not tried** for any library.
- **Data:** 6,000 rows of UCI Adult, UCI Abalone, scikit-learn's digits and breast cancer tables, and made-up tables. YDF's three learners were not all run on every table.
- **The code** is on the branch `native-ml-proof-sources` in this repository: the C interface to YDF, the test program, and the scripts that build and compare.
