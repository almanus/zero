//! Embeds the Windows icon and version info into Zero.exe.
//!
//! * MSVC: `embed-resource` (rc.exe).
//! * GNU/MinGW: `windres`, run in a temporary folder without spaces. windres hands paths to the C
//!   preprocessor unquoted, so it fails when the project lives in a folder with a space in it.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/zero.rc");
    println!("cargo:rerun-if-changed=assets/zero.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("gnu") {
        embed_resource::compile("assets/zero.rc", embed_resource::NONE).manifest_optional().unwrap();
        return;
    }
    let tmp = std::env::temp_dir().join(format!("zero-rc-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    let copied = std::fs::copy("assets/zero.rc", tmp.join("zero.rc")).is_ok() && std::fs::copy("assets/zero.ico", tmp.join("zero.ico")).is_ok();
    let ok = copied
        && Command::new("windres")
            .current_dir(&tmp)
            .args(["zero.rc", "-O", "coff", "-o", "zero_res.o"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    if ok {
        let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("zero_res.o");
        if std::fs::copy(tmp.join("zero_res.o"), &out).is_ok() {
            println!("cargo:rustc-link-arg-bins={}", out.display());
        }
    } else {
        println!("cargo:warning=windres failed: Zero.exe is built without its icon");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}
