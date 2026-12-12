//! Build script: embed `assets/sonora.ico` as the Windows executable
//! resource so File Explorer (and shortcuts) show the Sonora emerald
//! waveform mark instead of the default Rust icon. The runtime
//! window/taskbar icon (`ViewportBuilder::with_icon` in `main.rs`) stays
//! unchanged — this only adds the on-disk EXE resource.
//!
//! Toolchain note: rust-lld's GNU flavor does not merge `.rsrc` sections
//! out of `ar` archives, so winres's `ar`-based flow produces an exe
//! without resources. We instead compile the .rc to a COFF object with
//! windres (whose MSYS2 build needs a no-op preprocessor because `gcc`
//! is absent) and pass the object to the final link via
//! `cargo:rustc-link-arg` — rust-lld merges a directly-passed `.rsrc`
//! object correctly.
#[cfg(windows)]
fn main() {
    use std::path::Path;
    use std::process::Command;

    let out_dir = std::env::var("OUT_DIR").unwrap();
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let out = Path::new(&out_dir);

    // 1. Write the resource script: icon at id 1. windres resolves
    //    relative icon paths against the .rc file's directory (OUT_DIR),
    //    so reference the icon by absolute path with FORWARD slashes —
    //    backslash paths in quoted RC strings are rejected by the
    //    MSYS2 windres build.
    let icon_abs = Path::new(&manifest)
        .join("assets/sonora.ico")
        .display()
        .to_string()
        .replace("\\", "/");
    let rc = out.join("resource.rc");
    let rc_text = format!("#pragma code_page(65001)
1 ICON \"{}\"
", icon_abs);
    std::fs::write(&rc, rc_text).expect("write resource.rc");

    // 2. Write a no-op preprocessor .bat (the RC is plain; MSYS2 windres
    //    defaults to `gcc -E`, which is not installed). It emits the .rc
    //    verbatim, skipping windres's `-I<dir>` args.
    let pp = out.join("rc-pp.bat");
    std::fs::write(
        &pp,
        concat!(
            "@echo off\r\n",
            ":loop\r\n",
            "if \"%~1\"==\"-I\" (\r\n",
            "shift\r\n",
            "goto loop\r\n",
            ")\r\n",
            "if \"%~x1\"==\".rc\" (\r\n",
            "type \"%~1\"\r\n",
            "goto done\r\n",
            ")\r\n",
            "shift\r\n",
            "goto loop\r\n",
            ":done\r\n",
        ),
    )
    .expect("write rc preprocessor wrapper");

    // 3. windres: .rc -> COFF object with an .rsrc section.
    let obj = out.join("resource.o");
    // windres resolves the icon path relative to cwd, so point -I at the
    // manifest dir and run from there.
    let status = Command::new("windres.exe")
        .current_dir(&manifest)
        .arg(format!("--preprocessor={}", pp.display()))
        .arg("-O")
        .arg("coff")
        .arg("-I")
        .arg(&manifest)
        .arg(rc.display().to_string())
        .arg(obj.display().to_string())
        .status()
        .expect("spawn windres.exe (MSYS2 toolchain required)");
    if !status.success() {
        panic!("windres failed to compile assets/sonora.ico");
    }

    // 4. Link the object into the final binary. A directly-passed object
    // is required: rust-lld (GNU flavor) does not pull .rsrc sections out
    // of `ar` archives (`-l static=resource` links but the PE resource
    // directory ends up empty).
    println!("cargo:rustc-link-arg={}", obj.display());

    // Track the icon so the resource rebuilds when it changes.
    println!("cargo:rerun-if-changed=assets/sonora.ico");
}

#[cfg(not(windows))]
fn main() {}
