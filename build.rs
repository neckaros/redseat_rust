use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Need this for CoreML. See: https://ort.pyke.io/perf/execution-providers#coreml
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" && env::var_os("DOCS_RS").is_none() {
        pkg_config::Config::new()
            .cargo_metadata(false)
            .statik(true)
            .atleast_version("1.23.3")
            .probe("libheif")
            .unwrap_or_else(|error| {
                panic!(
                    "static libheif 1.23.3 or newer is required; install it with scripts/install-libheif.sh: {error}"
                )
            });
    }

    // The ONNX Runtime of the `gpu` feature comes with a library of its own. Loaded
    // on first use rather than at startup, the server starts without it and embeds
    // on the CPU: see `gpu_library_present` in crates/redseat-onnx/src/onnx.rs.
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if env::var_os("CARGO_FEATURE_GPU").is_some() {
        if target_os == "windows" && target_env == "msvc" {
            println!("cargo:rustc-link-arg-bin=redseat-rust=/DELAYLOAD:webgpu_dawn.dll");
            println!("cargo:rustc-link-arg-bin=redseat-rust=delayimp.lib");
        }
        if env::var_os("DOCS_RS").is_none() {
            place_ort_gpu_dylibs();
        }
    }
}

/// Places the ONNX Runtime WebGPU shared libraries (`webgpu_dawn.dll` / `dxcompiler.dll`
/// on Windows, `libwebgpu_dawn.so` on Linux, `libwebgpu_dawn.dylib` on macOS) into
/// `target/<profile>/` when `--features gpu` is enabled.
///
/// This replaces `ort`'s `copy-dylibs` feature, which in `ort-sys 2.0.0-rc.15` emits
/// `cargo:rerun-if-changed=target/<profile>/deps/...` even though Cargo 1.100 no longer
/// creates `deps/`, causing Cargo to rebuild `ort-sys`, `ort`, and `redseat-rust` on
/// every invocation.
fn place_ort_gpu_dylibs() {
    println!("cargo:rerun-if-env-changed=ORT_LIB_PATH");
    println!("cargo:rerun-if-env-changed=ORT_LIB_LOCATION");
    println!("cargo:rerun-if-env-changed=ORT_CACHE_DIR");

    let Some(lib_dir) = find_ort_gpu_lib_dir() else {
        return;
    };
    let Some(target_dir) = cargo_profile_dir() else {
        return;
    };

    let Ok(entries) = fs::read_dir(&lib_dir) else {
        return;
    };
    let dylibs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
        .map(|e| e.path())
        .filter(|p| {
            let name = p.to_string_lossy();
            [".dll", ".so", ".dylib"]
                .iter()
                .any(|ext| name.contains(ext))
        })
        .collect();

    for out_dir in [target_dir.clone(), target_dir.join("examples")] {
        if !out_dir.exists() {
            continue;
        }
        let mut copied = false;
        for src in &dylibs {
            let Some(file_name) = src.file_name() else {
                continue;
            };
            let dst = out_dir.join(file_name);
            if link_or_copy_if_needed(src, &dst, &mut copied) && dst.exists() {
                println!("cargo:rerun-if-changed={}", dst.display());
            }
        }
        // Avoid duplicating full file copies across multiple directories if symlinks failed.
        if copied {
            break;
        }
    }
}

fn find_ort_gpu_lib_dir() -> Option<PathBuf> {
    for var in ["ORT_LIB_PATH", "ORT_LIB_LOCATION"] {
        if let Some(dir) = env::var_os(var).map(PathBuf::from)
            && dir.is_dir()
        {
            return Some(dir);
        }
    }

    let target = env::var("TARGET").ok()?;
    let cache_root = env::var_os("ORT_CACHE_DIR")
        .map(PathBuf::from)
        .or_else(default_ort_cache_dir)?;
    let target_cache = cache_root.join("dfbin").join(&target);

    // Pinned `ort-sys =2.0.0-rc.15` WebGPU distribution hashes (see ort-sys dist.tsv).
    let pinned_hash = match target.as_str() {
        "x86_64-pc-windows-msvc" => {
            Some("e52287a4339c2a443c7d8880a91b41fa92114ec37ba5ad99f1f1054a4fb89b66")
        }
        "x86_64-unknown-linux-gnu" => {
            Some("28903773a7a8fcde725f3f599d406692e947a0c1356e3d39d6dae41d6452f959")
        }
        "aarch64-apple-darwin" => {
            Some("4cbf336142a0a62e44c8b06ded597e4e791abf206193ba6997be905e8b178194")
        }
        _ => None,
    };
    if let Some(hash) = pinned_hash {
        let pinned = target_cache.join(hash);
        if pinned.is_dir() {
            return Some(pinned);
        }
    }

    // Fallback if `ort-sys` is upgraded: pick the newest cached dir containing a webgpu dylib.
    fs::read_dir(&target_cache)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|dir| {
            dir.is_dir()
                && fs::read_dir(dir).ok().is_some_and(|entries| {
                    entries.filter_map(|f| f.ok()).any(|f| {
                        let name = f.file_name().to_string_lossy().to_ascii_lowercase();
                        name.contains("webgpu")
                            && [".dll", ".so", ".dylib"]
                                .iter()
                                .any(|ext| name.contains(ext))
                    })
                })
        })
        .max_by_key(|dir| fs::metadata(dir).and_then(|m| m.modified()).ok())
}

fn default_ort_cache_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("ort.pyke.io"))
    }
    #[cfg(target_os = "macos")]
    {
        env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Caches/ort.pyke.io"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .map(|c| c.join("ort.pyke.io"))
    }
}

fn cargo_profile_dir() -> Option<PathBuf> {
    let out_dir = PathBuf::from(env::var_os("OUT_DIR")?);
    // Cargo 1.100+: target/<profile>/build/redseat-rust/<fingerprint>/out
    // Older Cargo:  target/<profile>/build/redseat-rust-<fingerprint>/out
    let mut ancestors = out_dir.ancestors().skip(2);
    let profile_dir = if ancestors
        .next()
        .is_some_and(|p| p.ends_with("redseat-rust"))
    {
        ancestors.nth(1)
    } else {
        ancestors.next()
    };
    profile_dir.map(Path::to_path_buf)
}

fn link_or_copy_if_needed(src: &Path, dst: &Path, copied: &mut bool) -> bool {
    let abs_src = std::path::absolute(src).unwrap_or_else(|_| src.to_path_buf());
    if dst.is_symlink() {
        if fs::read_link(dst).ok().as_deref() == Some(abs_src.as_path()) && dst.exists() {
            return true;
        }
        let _ = fs::remove_file(dst);
    } else if dst.exists() {
        let same_size = fs::metadata(&abs_src)
            .ok()
            .zip(fs::metadata(dst).ok())
            .is_some_and(|(s, d)| s.len() == d.len());
        if same_size {
            return true;
        }
        let _ = fs::remove_file(dst);
    }

    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_file(&abs_src, dst).is_ok() {
            return true;
        }
        *copied = true;
        fs::copy(&abs_src, dst).is_ok()
    }
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(&abs_src, dst).is_ok() {
            return true;
        }
        *copied = true;
        fs::copy(&abs_src, dst).is_ok()
    }
}
