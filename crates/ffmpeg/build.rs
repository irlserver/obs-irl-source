//! Replays transitive link lines from `deps/.build/prefix/irl-deps.env`.

use std::collections::HashMap;
use std::path::PathBuf;

fn main() -> Result<(), String> {
    println!("cargo::rerun-if-env-changed=IRL_DEPS_PREFIX");
    let prefix = match std::env::var_os("IRL_DEPS_PREFIX") {
        Some(p) => PathBuf::from(p),
        None => workspace_root()?.join("deps/.build/prefix"),
    };
    let env_file = prefix.join("irl-deps.env");
    println!("cargo::rerun-if-changed={}", env_file.display());

    let text = std::fs::read_to_string(&env_file).map_err(|err| {
        format!(
            "Bundled media stack not found ({}: {err}). \
             Run ./deps/build-deps.sh first, or set IRL_DEPS_PREFIX.",
            env_file.display()
        )
    })?;
    let deps = parse(&text);

    let get = |k: &str| deps.get(k).cloned().unwrap_or_default();
    let list = |k: &str| -> Vec<String> {
        get(k)
            .split(';')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };

    println!("cargo::rustc-link-search=native={}", get("IRL_DEPS_LIBDIR"));
    for lib in list("IRL_DEPS_TRANSITIVE_LIBS") {
        println!("cargo::rustc-link-lib=static={lib}");
    }
    for lib in list("IRL_DEPS_SYSTEM_LIBS") {
        println!("cargo::rustc-link-lib=dylib={lib}");
    }
    for fw in list("IRL_DEPS_FRAMEWORKS") {
        println!("cargo::rustc-link-lib=framework={fw}");
    }
    for key in [
        "IRL_DEPS_FFMPEG_VERSION",
        "IRL_DEPS_SRT_VERSION",
        "IRL_DEPS_LIBRIST_VERSION",
        "IRL_DEPS_MBEDTLS_VERSION",
    ] {
        println!("cargo::rustc-env={key}={}", get(key));
    }
    println!("cargo::metadata=PREFIX={}", prefix.display());
    Ok(())
}

fn parse(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect()
}

fn workspace_root() -> Result<PathBuf, String> {
    let manifest =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR not set")?);
    manifest
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .ok_or_else(|| "expected crates/<name>/ layout".into())
}
