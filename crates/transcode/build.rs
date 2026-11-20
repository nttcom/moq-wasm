//! With the `htj2k` feature, compiles the C shims over OpenJPH's C++ API
//! against the system OpenJPH, found through pkg-config.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "htj2k")]
    build_htj2k_shim();
}

#[cfg(feature = "htj2k")]
fn build_htj2k_shim() {
    let openjph = pkg_config::Config::new()
        .atleast_version("0.33")
        .probe("openjph")
        .expect("OpenJPH 0.33 or later must be installed and visible to pkg-config");
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++14")
        .file("shim/htj2k/encoder.cpp")
        .file("shim/htj2k/decoder.cpp");
    for path in &openjph.include_paths {
        build.include(path).include(path.join("openjph"));
    }
    build.compile("htj2k_shim");
    println!("cargo:rerun-if-changed=shim/htj2k/encoder.cpp");
    println!("cargo:rerun-if-changed=shim/htj2k/encoder.h");
    println!("cargo:rerun-if-changed=shim/htj2k/decoder.cpp");
    println!("cargo:rerun-if-changed=shim/htj2k/decoder.h");
}
