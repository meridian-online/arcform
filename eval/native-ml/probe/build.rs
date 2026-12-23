use std::env;
fn main() {
    let w = env::var("ML_PROOF").unwrap();
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let a = if arch == "x86_64" { "amd64" } else { "arm64" };
    let lib = if os == "macos" { format!("{w}/lib/mac") } else { format!("{w}/lib/{a}") };
    println!("cargo:rerun-if-changed=c");
    if env::var("CARGO_FEATURE_MLPACK").is_ok() {
        let mut b = cc::Build::new();
        b.cpp(true).std("c++17").warnings(false).file("c/mlpack_capi.cpp")
            .define("ARMA_DONT_USE_WRAPPER", None).define("ARMA_NO_DEBUG", None).define("NDEBUG", None);
        for i in ["mlpack/src", "arma/include", "ensmallen/include", "cereal/include"] { b.include(format!("{w}/src/{i}")); }
        b.compile("mlpackcapi");
        if os == "macos" { println!("cargo:rustc-link-lib=framework=Accelerate"); }
        else { println!("cargo:rustc-link-search=native={lib}"); println!("cargo:rustc-link-lib=static=openblas"); }
    }
    if env::var("CARGO_FEATURE_YDF").is_ok() {
        println!("cargo:rustc-link-search=native={lib}");
        println!("cargo:rerun-if-changed={lib}/libydf_static.a");
        // YDF finds learners, models and engines by static registration, so keep the whole archive.
        println!("cargo:rustc-link-lib=static:+whole-archive=ydf_static");
        if os == "macos" { println!("cargo:rustc-link-lib=framework=CoreFoundation"); println!("cargo:rustc-link-lib=c++"); }
        else { println!("cargo:rustc-link-lib=stdc++"); }
    }
}
