fn main() {
    println!("cargo:rerun-if-changed=macos/touch-native.plist");
    let macos = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos");
    if macos && std::env::var_os("CARGO_FEATURE_TOUCH_NATIVE").is_some() {
        let plist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("macos/touch-native.plist");
        println!(
            "cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}",
            plist.display()
        );
    }
}
