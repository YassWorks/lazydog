//! Puts the icon into the program.

fn main() {
    println!("cargo:rerun-if-changed=assets/lazydog.res");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins={}/assets/lazydog.res", env!("CARGO_MANIFEST_DIR"));
    }
}
