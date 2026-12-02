//! 用系统 `protoc` 把 `proto/` 生成到 `src/generated/`，`lib.rs` 直接 include 那份代码。
//!
//! - 有 `protoc` 且目录可写：更新 `src/generated/`（开发机、CI）；
//! - 没有 `protoc`，或源码目录只读（crates.io 依赖）：跳过，用仓库里已有的副本。

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=proto");
    println!("cargo:rerun-if-changed=src/generated");

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let generated = root.join("src/generated");

    // 打包产物与依赖缓存里都有 `Cargo.toml.orig`（cargo 打包时生成），本地仓库没有。
    // 这两种场景下源码目录不许改（`cargo package --verify` 会直接判失败），
    // 而包里带的本来就是正确的生成结果，跳过即可。
    if root.join("Cargo.toml.orig").exists() {
        println!("cargo:warning=在打包/依赖目录中构建：跳过生成，使用已提交的 src/generated");
        return;
    }

    if !protoc_available() {
        println!(
            "cargo:warning=未找到 protoc：跳过生成，使用 src/generated 中已提交的代码。\
             要修改 proto/ 请先安装 protoc（brew install protobuf / apt-get install protobuf-compiler）"
        );
        return;
    }
    if !writable(&generated) {
        println!(
            "cargo:warning=src/generated 不可写（依赖缓存里的源码目录）：跳过生成，使用已提交的代码"
        );
        return;
    }

    tonic_prost_build::configure()
        .out_dir(&generated)
        .compile_protos(
            &[
                root.join("proto/registry/v1/registry.proto"),
                root.join("proto/config/v1/config.proto"),
            ],
            &[root.join("proto")],
        )
        .expect("proto 编译失败");
}

/// 目录能不能写：源码目录在依赖缓存里是只读的，那种情况下跳过生成即可。
fn writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".write-probe");
    match std::fs::write(&probe, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// `PROTOC` 指了就用它（指错时让编译失败暴露出来）；否则看 PATH 里有没有。
fn protoc_available() -> bool {
    if std::env::var_os("PROTOC").is_some() {
        return true;
    }
    std::process::Command::new("protoc")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}
