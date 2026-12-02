//! 构建期兜底。
//!
//! `rust-embed` 在目录不存在时直接编译失败。开发者可能还没构建前端，这时候不该
//! 让 `cargo check` 挂掉——建一个空目录，运行时会回「前端未构建」，比编译报错好懂。

use std::path::Path;

fn main() {
    let dist = Path::new("../xdsd-web/dist");
    if !dist.exists() {
        let _ = std::fs::create_dir_all(dist);
    }

    // 前端产物变了要重新嵌入
    println!("cargo:rerun-if-changed=../xdsd-web/dist");
    println!("cargo:rerun-if-changed=build.rs");
}
