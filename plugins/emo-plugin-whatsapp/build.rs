use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/macos_bridge.m");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR missing"));
    let obj_path = out_dir.join("macos_bridge.o");
    let lib_path = out_dir.join("libemo_whatsapp_macos.a");

    let status = Command::new("clang")
        .args([
            "-fobjc-arc",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wno-unused-parameter",
            "-c",
            "src/macos_bridge.m",
            "-o",
        ])
        .arg(&obj_path)
        .status()
        .expect("failed to invoke clang for macos_bridge.m");
    assert!(
        status.success(),
        "clang failed compiling src/macos_bridge.m"
    );

    let ar_status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("failed to invoke ar for libemo_whatsapp_macos.a");
    assert!(
        ar_status.success(),
        "ar failed archiving libemo_whatsapp_macos.a"
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=emo_whatsapp_macos");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=CoreGraphics");
    println!("cargo:rustc-link-lib=framework=ApplicationServices");
    println!("cargo:rustc-link-lib=framework=Vision");
    println!("cargo:rustc-link-lib=framework=ScreenCaptureKit");
}
