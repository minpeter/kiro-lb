fn main() {
    println!("cargo:rerun-if-changed=assets/kirolb.ico");
    let target = std::env::var("TARGET").expect("TARGET not set by Cargo");
    println!("cargo:rustc-env=KIROLB_BUILD_TARGET={target}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/kirolb.ico");
        res.set("ProductName", "KiroLB");
        res.set("FileDescription", "KiroLB gateway");
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon not embedded: {e}");
        }
    }
}
