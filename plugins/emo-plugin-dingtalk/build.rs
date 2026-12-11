use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=native/macos_dingtalk_bridge.m");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
    let obj_path = out_dir.join("macos_dingtalk_bridge.o");
    let lib_path = out_dir.join("libemo_dingtalk_macos.a");

    let status = Command::new("clang")
        .args([
            "-c",
            "-fobjc-arc",
            "-O2",
            "-Wall",
            "-Wextra",
            "-Wno-deprecated-declarations",
            "native/macos_dingtalk_bridge.m",
            "-o",
        ])
        .arg(&obj_path)
        .status()
        .expect("failed to execute clang for native macOS DingTalk bridge");
    assert!(
        status.success(),
        "clang failed compiling native/macos_dingtalk_bridge.m"
    );

    let ar_status = Command::new("ar")
        .arg("rcs")
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("failed to execute ar for libemo_dingtalk_macos.a");
    assert!(
        ar_status.success(),
        "ar failed archiving libemo_dingtalk_macos.a"
    );

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=emo_dingtalk_macos");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=CoreGraphics");
    println!("cargo:rustc-link-lib=framework=ImageIO");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=Vision");
    println!("cargo:rustc-link-lib=framework=ApplicationServices");
    println!("cargo:rustc-link-lib=framework=ScreenCaptureKit");
}
