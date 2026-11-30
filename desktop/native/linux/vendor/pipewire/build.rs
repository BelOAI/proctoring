fn main() {
    println!("cargo:rerun-if-changed=compat/buffer_requested.c");
    println!("cargo:rustc-check-cfg=cfg(pw_has_buffer_requested)");

    let pipewire = pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("libpipewire-0.3")
        .expect("Cannot find libpipewire-0.3");

    // `pw_buffer.requested` first appeared in PipeWire 0.3.49. Compile a
    // syntax-only probe against the installed headers so the wrapper uses the
    // field only when it exists; this keeps the binary compatible with older
    // runtimes and avoids enabling newer symbols through Cargo feature unification.
    let mut probe = cc::Build::new();
    probe
        .file("compat/buffer_requested.c")
        .includes(pipewire.include_paths);
    let has_requested = probe
        .get_compiler()
        .to_command()
        .arg("-fsyntax-only")
        .arg("compat/buffer_requested.c")
        .output()
        .is_ok_and(|output| output.status.success());

    if has_requested {
        println!("cargo:rustc-cfg=pw_has_buffer_requested");
    }
}
