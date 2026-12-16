fn main() {
    if std::env::var("CARGO_CFG_TARGET_FAMILY").as_deref() == Ok("wasm") {
        // ifc-lite-geometry recurses on nested solids and placements past the default stack of 1 MiB
        println!("cargo:rustc-link-arg-cdylib=-zstack-size=67108864");
    }
}
