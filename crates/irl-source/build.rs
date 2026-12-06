//! Link arguments for the plugin cdylib and test binaries.

fn main() -> Result<(), String> {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    match os.as_str() {
        "macos" => {
            println!("cargo::rustc-cdylib-link-arg=-Wl,-undefined,dynamic_lookup");
            println!("cargo::rustc-cdylib-link-arg=-Wl,-install_name,@rpath/obs-irl-source");
            println!("cargo::rustc-link-arg-tests=-Wl,-undefined,dynamic_lookup");
        }
        "linux" => {
            println!("cargo::rustc-cdylib-link-arg=-Wl,--exclude-libs,ALL");
            println!("cargo::rustc-link-arg-tests=-lobs");
            println!("cargo::rustc-link-arg-tests=-Wl,--unresolved-symbols=ignore-all");
        }
        _ => {}
    }
    let version = std::env::var("CARGO_PKG_VERSION").map_err(|e| e.to_string())?;
    println!("cargo::rustc-env=IRL_PLUGIN_VERSION={version}");
    Ok(())
}
