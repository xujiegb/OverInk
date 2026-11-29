fn main() {
    println!("cargo:rerun-if-changed=src/native/macos/direct_touch.m");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let Some(sdl_root) = std::env::var_os("DEP_SDL3_OUT_DIR") else {
        panic!("The bundled SDL build did not report its header location");
    };
    // Only the Cocoa adapter needs Objective-C. The application remains Rust;
    // the adapter communicates with Rust using SDL events and scalar window IDs.
    cc::Build::new()
        .file("src/native/macos/direct_touch.m")
        .include(std::path::PathBuf::from(sdl_root).join("include"))
        .flag("-fobjc-arc")
        .compile("overink_direct_touch");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=QuartzCore");
    // Older macOS releases can launch without ScreenCaptureKit. The Rust
    // capture code checks the available classes and selectors at runtime.
    println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
}
