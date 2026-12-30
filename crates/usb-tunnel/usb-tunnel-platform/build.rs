fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let objc = || {
        let mut build = cc::Build::new();
        build
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .flag("-mmacosx-version-min=13.0");
        build
    };
    for file in ["inventory.m", "host.m", "controller.m"] {
        println!("cargo:rerun-if-changed=src/macos/{file}");
    }
    objc()
        .file("src/macos/inventory.m")
        .file("src/macos/host.m")
        .compile("usb_tunnel_host");
    // Only the separately signed controller helper links this archive.
    objc()
        .file("src/macos/controller.m")
        .cargo_metadata(false)
        .compile("usb_tunnel_controller");
    for framework in ["Foundation", "IOKit", "IOUSBHost", "CoreFoundation"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
