# Sources of the native machine learning proof

The code behind `docs/NATIVE_ML.md`. It is kept for whoever builds the operators, and is not part of arc or tested by its CI.

- `ydf/arc_capi/`: the C interface to YDF and its Bazel target. Copy it and `ydf/arc_x86/` (a toolchain that cross-compiles to Linux amd64) into a checkout of YDF at `pydf_0.17.0`.
- `probe/`: the test program, one Cargo feature for each library, with the C interface to mlpack in `probe/c/`.
- `scripts/`: `mkdata.py`, `mkhard.py` and `mksvm.py` make the tables; `lin_*.sh` and `mac_ydf.sh` build; `runall.sh` runs every library twice; `ref.py` runs the Python packages; `cmp.py`, `macparity.py`, `xload.py` and `lin_cmp.py` compare; `sandbox.sh` runs the program inside the Mac App Sandbox.

The scripts expect a work folder at `/work/native-ml`, holding `src/` (YDF, mlpack 4.9.0, Armadillo 14.4.1, ensmallen, cereal, OpenBLAS 0.3.34), `bin/`, `lib/`, `data/`, `ref/`, `run/` and `out/`.
