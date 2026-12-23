use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc() -> Option<PathBuf> {
    if let Some(rc) = std::env::var_os("RC") {
        let rc = PathBuf::from(rc);
        if rc.is_file() {
            return Some(rc);
        }
    }

    let mut roots = Vec::new();
    if let Some(program_files) = std::env::var_os("ProgramFiles(x86)") {
        roots.push(PathBuf::from(program_files).join("Windows Kits").join("10").join("bin"));
    }
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        roots.push(PathBuf::from(program_files).join("Windows Kits").join("10").join("bin"));
    }

    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        versions.sort();
        for version in versions.into_iter().rev() {
            for arch in ["x64", "x86", "arm64"] {
                let candidate = version.join(arch).join("rc.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/MyMusicServer.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let Some(rc) = find_rc() else {
        println!("cargo:warning=rc.exe was not found; MyMusicServer.exe will have no embedded icon");
        return;
    };

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let icon = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("MyMusicServer.ico");
    let rc_file = out_dir.join("app.rc");
    let res_file = out_dir.join("app.res");
    let escaped_icon = icon.to_string_lossy().replace('\\', "\\\\");
    let script = format!("1 ICON \"{escaped_icon}\"\n");

    if let Err(error) = std::fs::write(&rc_file, script) {
        println!("cargo:warning=could not write app.rc: {error}");
        return;
    }

    let status = Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status();

    match status {
        Ok(status) if status.success() => {
            println!("cargo:rustc-link-arg={}", res_file.display());
        }
        Ok(status) => {
            println!("cargo:warning=rc.exe exited with {status}; icon was not embedded");
        }
        Err(error) => {
            println!("cargo:warning=could not run rc.exe: {error}; icon was not embedded");
        }
    }
}
