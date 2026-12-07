fn main() {
    println!("cargo:rerun-if-changed=res/app.rc");
    println!("cargo:rerun-if-changed=res/app.manifest");
    println!("cargo:rerun-if-changed=res/lidless.ico");
    println!("cargo:rerun-if-changed=res/tray.ico");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Load PDH (thermal guard) only when first used, so it isn't mapped while the guard is off.
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:pdh.dll");
        println!("cargo:rustc-link-lib=delayimp");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("res/app.rc", embed_resource::NONE)
            .manifest_required()
            .expect("compile Windows resources");
    }
}
