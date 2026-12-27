use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // These binaries use #![no_main]. MSVC needs an explicit reference to
    // pull libFuzzer's entry point out of its static library.
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let entry = if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86") {
            "_main"
        } else {
            "main"
        };
        println!("cargo:rustc-link-arg-bins=/INCLUDE:{entry}");
    }
}
