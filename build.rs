//! 构建脚本：把 `statics/` 拷到二进制输出目录，让二进制开箱即用。
//!
//! 运行时按以下顺序找静态资源（见 `src/web/mod.rs`）：
//! 1. `SIDEMEM_STATICS` 环境变量
//! 2. 可执行文件同级 `statics/`
//! 3. 仓库根目录 `statics/`
//!
//! 规则 2 只有在二进制旁边存在 `statics/` 时才生效，而 `cargo build` 只产出
//! 二进制、不会搬运资源。这里在构建结束时把仓库里的 `statics/` 拷到
//! `target/<profile>/statics/`，于是：
//!
//! - `target/debug/sidemem` 可以直接跑
//! - 用 `cargo build --release` 后，`target/release/` 就是一个可分发目录
//!   （二进制 + statics + 被忽略的 db/config 由用户自行放置）
//!
//! 拷贝改为「内容有变化才写」，避免每次构建都刷新 mtime。

use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn main() {
    // 静态资源变动时重新触发构建，保证拷贝版本与源码一致。
    println!("cargo:rerun-if-changed=statics");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let source = manifest_dir.join("statics");
    if !source.is_dir() {
        println!("cargo:warning=statics/ not found, skipping copy");
        return;
    }

    let Some(profile_dir) = profile_dir() else {
        println!("cargo:warning=could not determine target profile dir, skipping copy");
        return;
    };

    let destination = profile_dir.join("statics");
    if let Err(error) = copy_tree(&source, &destination) {
        // 拷贝失败不应让构建硬失败：运行时仍会回退到仓库内的 statics/。
        println!(
            "cargo:warning=failed to copy statics to {}: {error}",
            destination.display()
        );
    }
}

/// 由 `OUT_DIR` 反推 profile 目录。
///
/// `OUT_DIR` 形如 `target/<profile>/build/<pkg>-<hash>/out`，
/// 向上三层即得到 `target/<profile>`。
fn profile_dir() -> Option<PathBuf> {
    let out_dir = PathBuf::from(env::var("OUT_DIR").ok()?);
    out_dir
        .ancestors()
        .nth(3)
        .map(Path::to_path_buf)
        .filter(|path| path.is_dir())
}

/// 递归拷贝目录；内容一致的文件跳过，避免无谓的时间戳变更。
fn copy_tree(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;

    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let target = destination.join(&name);

        if path.is_dir() {
            copy_tree(&path, &target)?;
        } else {
            copy_file_if_changed(&path, &target)?;
        }
    }

    Ok(())
}

fn copy_file_if_changed(source: &Path, destination: &Path) -> std::io::Result<()> {
    if let (Ok(existing), Ok(new)) = (fs::metadata(destination), fs::metadata(source))
        && existing.len() == new.len()
        && let (Ok(a), Ok(b)) = (fs::read(destination), fs::read(source))
        && a == b
    {
        return Ok(());
    }

    fs::copy(source, destination)?;
    Ok(())
}
