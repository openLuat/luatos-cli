fn find_profile_dir<'a>(out: &'a std::path::Path, profile: &str) -> Option<&'a std::path::Path> {
    out.ancestors().find(|path| path.file_name().and_then(|name| name.to_str()) == Some(profile))
}

fn main() {
    bundle_ffmpeg().expect("复制随包 FFmpeg 失败");
}

/// 从本项目固定资源复制到产物旁；运行时只依赖发布目录，不引用源码路径。
fn bundle_ffmpeg() -> std::io::Result<()> {
    use std::path::PathBuf;

    let target = std::env::var("TARGET").expect("Cargo TARGET 未设置");
    let source = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../vendor/ffmpeg").join(&target);
    println!("cargo::rerun-if-changed={}", source.display());
    println!("cargo::rerun-if-env-changed=LUATOS_REQUIRE_BUNDLED_FFMPEG");
    let binary = if target.contains("windows") { "bin/ffmpeg.exe" } else { "bin/ffmpeg" };
    if !source.join(binary).is_file() {
        let message = format!("缺少 {target} 的随包 FFmpeg，请先运行 python scripts/prepare_ffmpeg.py --target {target}");
        if std::env::var_os("LUATOS_REQUIRE_BUNDLED_FFMPEG").is_some() {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, message));
        }
        println!("cargo::warning={message}");
        return Ok(());
    }
    // LFS 未拉取时不能将一百余字节的 pointer 误当成程序发布。
    if source.join(binary).metadata()?.len() < 1024 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "FFmpeg 文件过短；请先拉取 Git LFS 资源或运行 prepare_ffmpeg.py",
        ));
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let profile_name = std::env::var("PROFILE").expect("Cargo PROFILE 未设置");
    let profile = find_profile_dir(&out, &profile_name).expect("Cargo OUT_DIR 布局无效");
    let destination = profile.join("tools/ffmpeg");
    std::fs::create_dir_all(destination.join("bin"))?;
    for relative in [binary, "FFmpeg-LICENSE.txt", "FFmpeg-README.txt"] {
        std::fs::copy(source.join(relative), destination.join(relative))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn 从当前_cargo_布局定位_profile_目录() {
        let out = Path::new(r"target\x86_64-pc-windows-msvc\release\build\luatos-cli\409e56bf111aaab8\out");
        let profile = Path::new(r"target\x86_64-pc-windows-msvc\release");
        assert_eq!(find_profile_dir(out, "release"), Some(profile));
    }

    #[test]
    fn 兼容旧_cargo_布局() {
        let out = Path::new(r"target\x86_64-pc-windows-msvc\release\build\luatos-cli-409e56bf111aaab8\out");
        let profile = Path::new(r"target\x86_64-pc-windows-msvc\release");
        assert_eq!(find_profile_dir(out, "release"), Some(profile));
    }
}
