fn main() {
    if std::env::var("TARGET").unwrap().ends_with("windows-msvc") {
        println!("cargo:rerun-if-changed=ui/echo.ico");
        println!("cargo:rerun-if-changed=echo.rc");
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("echo.res");
        let sdk = std::path::PathBuf::from(std::env::var_os("ProgramFiles(x86)").unwrap()).join("Windows Kits/10/bin");
        let rc = std::fs::read_dir(sdk).into_iter().flatten().flatten()
            .map(|e| e.path().join("x64/rc.exe")).filter(|p| p.exists()).max().unwrap_or_else(|| "rc.exe".into());
        assert!(std::process::Command::new(rc).args(["/nologo", "/fo"]).arg(&out).arg("echo.rc").status().unwrap().success());
        println!("cargo:rustc-link-arg={}", out.display());
    }
    slint_build::compile("ui/main.slint").unwrap();
}
