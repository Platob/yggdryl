//! Build script for `yggdryl-daemon`: on Windows, stages `duckdb.dll` from `libduckdb-sys`'s build
//! output directory directly next to `yggdryl-daemon.exe` (`target/<profile>/duckdb.dll`) so
//! standalone daemon invocations outside `cargo run` work out-of-the-box without `PATH` edits.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Ok(out_dir) = env::var("OUT_DIR").map(PathBuf::from) else {
        return;
    };
    // `OUT_DIR` is `<target>/<profile>/build/yggdryl-daemon-<hash>/out`
    // -> 3 ancestors up is `<target>/<profile>`!
    let Some(profile_dir) = out_dir
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
    else {
        return;
    };

    let build_root = profile_dir.join("build");
    let mut found_dll: Option<PathBuf> = None;

    if let Ok(entries) = fs::read_dir(&build_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("libduckdb-sys-") {
                let candidate = entry.path().join("out").join("duckdb.dll");
                if candidate.is_file() {
                    found_dll = Some(candidate);
                    break;
                }
            }
        }
    }

    if found_dll.is_none() {
        if let Some(target_root) = profile_dir.parent() {
            let dl_root = target_root.join("duckdb-download");
            if let Ok(arch_dirs) = fs::read_dir(&dl_root) {
                'outer: for ad in arch_dirs.flatten() {
                    if let Ok(ver_dirs) = fs::read_dir(ad.path()) {
                        for vd in ver_dirs.flatten() {
                            let candidate = vd.path().join("duckdb.dll");
                            if candidate.is_file() {
                                found_dll = Some(candidate);
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(src_dll) = found_dll {
        let dst_main = profile_dir.join("duckdb.dll");
        if !dst_main.is_file() {
            let _ = fs::copy(&src_dll, &dst_main);
        }
        let deps_dir = profile_dir.join("deps");
        if deps_dir.is_dir() {
            let dst_deps = deps_dir.join("duckdb.dll");
            if !dst_deps.is_file() {
                let _ = fs::copy(&src_dll, &dst_deps);
            }
        }
    }
}
