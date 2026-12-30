// 为 Windows 可执行文件嵌入资源图标（Explorer / 任务栏 / 快捷方式显示）。
fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=resource.rc");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let rc = match find_rc() {
        Some(p) => p,
        None => {
            println!("cargo:warning=rc.exe not found, skipping executable icon resource");
            return;
        }
    };
    let res = out_dir.join("app_icon.res");
    let status = std::process::Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res)
        .arg("resource.rc")
        .current_dir(&manifest)
        .status()
        .expect("failed to run rc.exe");
    assert!(status.success(), "rc.exe failed to compile resource.rc");
    println!("cargo:rustc-link-arg-bins={}", res.display());
}

fn find_rc() -> Option<std::path::PathBuf> {
    let kits = std::path::Path::new(
        r"C:\Program Files (x86)\Windows Kits\10\bin",
    );
    let mut versions: Vec<_> = std::fs::read_dir(kits)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    versions.reverse();
    for v in versions {
        for arch in ["x64", "x86"] {
            let candidate = v.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}