fn main() {
    zvec_rust_build::configure();
    // The resolved native library directory, for tests that need to run a
    // private copy of the binary (the library's location depends on how
    // zvec-rust-sys resolved it: prebuilt package, SDK prefix, or source
    // build — never assume a layout relative to the dictionary).
    if let Some(dir) = zvec_rust_build::lib_dir() {
        println!("cargo:rustc-env=ZVEC_RUST_NATIVE_LIB_DIR={}", dir.display());
    }
}
