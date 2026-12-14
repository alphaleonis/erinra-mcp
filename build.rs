use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=web/package.json");
    println!("cargo:rerun-if-changed=web/package-lock.json");
    println!("cargo:rerun-if-changed=web/src");
    println!("cargo:rerun-if-changed=web/static");
    println!("cargo:rerun-if-changed=web/svelte.config.js");
    println!("cargo:rerun-if-changed=web/vite.config.ts");

    link_clang_runtime_on_macos();

    let web_build = Path::new("web/build");
    if web_build.exists() {
        return;
    }

    let web_dir = Path::new("web");
    if !web_dir.join("package.json").exists() {
        return;
    }

    eprintln!("web/build not found — building frontend SPA...");

    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };

    let status = Command::new(npm)
        .args(["ci"])
        .current_dir(web_dir)
        .status()
        .expect("failed to run `npm ci` — is Node.js installed?");
    assert!(status.success(), "`npm ci` failed");

    let status = Command::new(npm)
        .args(["run", "build"])
        .current_dir(web_dir)
        .status()
        .expect("failed to run `npm run build`");
    assert!(status.success(), "`npm run build` failed");
}

/// Links clang's runtime library into macOS builds.
///
/// The prebuilt ONNX Runtime needs `__isPlatformVersionAtLeast`. Rust's std defines it too, but
/// link-time optimization drops that definition: <https://github.com/rust-lang/rust/issues/164915>.
fn link_clang_runtime_on_macos() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let output = Command::new("clang")
        .arg("-print-resource-dir")
        .output()
        .expect("failed to run `clang` — are the Xcode command line tools installed?");
    assert!(
        output.status.success(),
        "`clang -print-resource-dir` failed"
    );

    let resource_dir = String::from_utf8(output.stdout).expect("clang printed a non-UTF-8 path");
    let lib_dir = Path::new(resource_dir.trim()).join("lib/darwin");
    let library = lib_dir.join("libclang_rt.osx.a");
    assert!(library.exists(), "{} not found", library.display());

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=clang_rt.osx");
}
