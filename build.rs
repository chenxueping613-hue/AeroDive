use std::path::PathBuf;
use std::process::Command;

/// 动态从本机 Rust 工具链中提取 gnullvm 缺失的系统导入库（仅 libbcrypt.a / libadvapi32.a）
/// 放入独立 OUT_DIR，既避免 .cargo/config.toml 硬编码路径，又绝不遮蔽 gnullvm 的 UCRT 运行库。
fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let target = std::env::var("TARGET").unwrap_or_default();
    if target != "x86_64-pc-windows-gnullvm" {
        return;
    }

    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let Ok(out) = Command::new(rustc).args(["--print", "sysroot"]).output() else {
        return;
    };
    if !out.status.success() {
        return;
    }

    let sysroot = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let gnu_sc = PathBuf::from(&sysroot)
        .join("lib")
        .join("rustlib")
        .join("x86_64-pc-windows-gnu")
        .join("lib")
        .join("self-contained");

    let staging = PathBuf::from(&out_dir).join("import_libs");
    if std::fs::create_dir_all(&staging).is_err() {
        return;
    }

    let mut copied_any = false;
    for lib in ["libbcrypt.a", "libadvapi32.a"] {
        let src = gnu_sc.join(lib);
        let dst = staging.join(lib);
        if src.exists() && std::fs::copy(&src, &dst).is_ok() {
            copied_any = true;
        }
    }

    if copied_any {
        println!("cargo:rustc-link-search=native={}", staging.display());
    }
}
