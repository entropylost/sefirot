use std::env;
use std::path::{Path, PathBuf};

/// Environment variables that may point at a CUDA toolkit installation, in priority order.
/// `CUDA_PATH` is set by the official Windows installer; the others are common on Linux.
const ROOT_ENV_VARS: &[&str] = &[
    "CUDA_PATH",
    "CUDA_HOME",
    "CUDA_ROOT",
    "CUDA_TOOLKIT_ROOT_DIR",
];

fn main() {
    for var in ROOT_ENV_VARS {
        println!("cargo:rerun-if-env-changed={var}");
    }
    println!("cargo:rerun-if-env-changed=CUDA_INCLUDE_DIR");
    println!("cargo:rerun-if-env-changed=CUDA_LIB_DIR");
    println!("cargo:rerun-if-changed=wrapper.h");

    // Build scripts run on the host, so query the *target* through cargo's env vars.
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();

    let roots = candidate_roots(&target_os);

    let include_dir = env::var_os("CUDA_INCLUDE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            roots
                .iter()
                .map(|root| root.join("include"))
                .find(|dir| dir.join("cuda.h").is_file())
        })
        .unwrap_or_else(|| {
            panic!(
                "Could not find `cuda.h`. Searched: {roots:?}. Set one of {ROOT_ENV_VARS:?} to \
                 the CUDA toolkit root, or set `CUDA_INCLUDE_DIR` directly."
            )
        });

    let lib_dirs = match env::var_os("CUDA_LIB_DIR") {
        Some(dir) => vec![PathBuf::from(dir)],
        None => library_dirs(&roots, &target_os, &target_arch),
    };
    if lib_dirs.is_empty() {
        println!(
            "cargo:warning=Could not find the CUDA driver library (`cuda.lib` / `libcuda.so`); \
             relying on the default linker search path. Set `CUDA_LIB_DIR` if linking fails."
        );
    }
    for dir in &lib_dirs {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }
    println!("cargo:rustc-link-lib=dylib=cuda");

    let bindings = bindgen::Builder::default()
        .header("wrapper.h")
        .clang_arg(format!("-I{}", include_dir.display()))
        // Only emit the driver API; everything else (libc declarations etc.) differs between
        // platforms and isn't needed. Dependencies of allowlisted items are still pulled in.
        .allowlist_item("^(cu|CU|cuda).*")
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("unable to generate bindings");

    let out_path = PathBuf::from(env::var("OUT_DIR").unwrap());
    bindings
        .write_to_file(out_path.join("bindings.rs"))
        .expect("Couldn't write bindings!");
}

/// Possible toolkit roots: explicit environment variables first, then standard install locations.
fn candidate_roots(target_os: &str) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = ROOT_ENV_VARS
        .iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .collect();

    if target_os == "windows" {
        // The installer sets `CUDA_PATH_V<major>_<minor>` for every installed version.
        let mut versioned: Vec<(String, PathBuf)> = env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, PathBuf::from(v))))
            .filter(|(k, _)| k.starts_with("CUDA_PATH_V"))
            .collect();
        versioned.sort_by_key(|(k, _)| std::cmp::Reverse(version_key(k)));
        roots.extend(versioned.into_iter().map(|(_, v)| v));

        let program_files =
            env::var_os("ProgramFiles").map_or_else(|| "C:\\Program Files".into(), PathBuf::from);
        let toolkit_dir = program_files
            .join("NVIDIA GPU Computing Toolkit")
            .join("CUDA");
        if let Ok(entries) = toolkit_dir.read_dir() {
            let mut versions: Vec<PathBuf> =
                entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
            versions.sort_by_key(|p| std::cmp::Reverse(version_key(&p.to_string_lossy())));
            roots.extend(versions);
        }
    } else {
        roots.push("/usr/local/cuda".into());
        roots.push("/opt/cuda".into());
        // Newest versioned install first (e.g. `/usr/local/cuda-12.5`).
        if let Ok(entries) = Path::new("/usr/local").read_dir() {
            let mut versions: Vec<PathBuf> = entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("cuda-"))
                })
                .collect();
            versions.sort_by_key(|p| std::cmp::Reverse(version_key(&p.to_string_lossy())));
            roots.extend(versions);
        }
        // Distro packages (e.g. `nvidia-cuda-toolkit`) install headers into `/usr/include`.
        roots.push("/usr".into());
    }
    roots
}

/// Directories that contain the driver API import library, most specific first.
fn library_dirs(roots: &[PathBuf], target_os: &str, target_arch: &str) -> Vec<PathBuf> {
    let (lib_name, subdirs): (&str, Vec<String>) = if target_os == "windows" {
        let arch_dir = match target_arch {
            "x86" => "Win32",
            "aarch64" => "arm64",
            _ => "x64",
        };
        ("cuda.lib", vec![format!("lib/{arch_dir}"), "lib".into()])
    } else {
        // Directory names used under `targets/` by the toolkit for each architecture.
        let target_dirs: &[&str] = match target_arch {
            "x86_64" => &["x86_64-linux"],
            // Server ARM (SBSA) and Jetson / embedded.
            "aarch64" => &["sbsa-linux", "aarch64-linux"],
            "powerpc64" => &["ppc64le-linux"],
            _ => &[],
        };
        // Multiarch triplets used by Debian-based distro packages.
        let multiarch = match target_arch {
            "x86_64" => "x86_64-linux-gnu",
            "aarch64" => "aarch64-linux-gnu",
            "powerpc64" => "powerpc64le-linux-gnu",
            _ => "",
        };

        let mut subdirs = vec![];
        for base in ["lib64", "lib"]
            .into_iter()
            .map(String::from)
            .chain(target_dirs.iter().map(|t| format!("targets/{t}/lib")))
        {
            subdirs.push(base.clone());
            subdirs.push(format!("{base}/stubs"));
        }
        if !multiarch.is_empty() {
            subdirs.push(format!("lib/{multiarch}"));
        }
        ("libcuda.so", subdirs)
    };

    let mut found: Vec<PathBuf> = vec![];
    for root in roots {
        for sub in &subdirs {
            let dir = root.join(sub);
            if !dir.join(lib_name).is_file() {
                continue;
            }
            // Dedup paths reached through symlinks (e.g. `lib64` -> `targets/x86_64-linux/lib`).
            let dir = dir.canonicalize().unwrap_or(dir);
            if !found.contains(&dir) {
                found.push(dir);
            }
        }
        // Stop at the first root that has the library so versions aren't mixed.
        if !found.is_empty() {
            break;
        }
    }
    found
}

/// Extracts the numeric components of a version string such as `CUDA_PATH_V12_5` or `v12.5`.
fn version_key(s: &str) -> Vec<u32> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter_map(|p| p.parse().ok())
        .collect()
}
