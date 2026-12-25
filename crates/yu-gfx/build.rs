fn main() {
    println!("cargo:rerun-if-changed=csrc/png_shim.c");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }
    // `libpng-sys`（links = "png"）的 build.rs 导出 `cargo:include=...`，
    // Cargo 以 `DEP_PNG_INCLUDE` 传给直接依赖的 build script。
    let include = std::env::var("DEP_PNG_INCLUDE")
        .or_else(|_| std::env::var("DEP_PNG_ROOT"))
        .expect("android 构建需要 libpng-sys 导出的 DEP_PNG_INCLUDE");
    let mut build = cc::Build::new();
    for path in std::env::split_paths(&include) {
        build.include(path);
    }
    build
        .file("csrc/png_shim.c")
        .warnings(false)
        .compile("yu_png_shim");
}
