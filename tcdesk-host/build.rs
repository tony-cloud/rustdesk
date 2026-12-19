fn main() {
    #[cfg(feature = "kvm")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        const SOURCE: &str = "src/kvm/encoder/avcodec.c";
        println!("cargo:rerun-if-changed={SOURCE}");
        let mut build = cc::Build::new();
        let libraries = ["libavcodec", "libswscale", "libavutil"];
        for library in libraries {
            let package = pkg_config::Config::new()
                .cargo_metadata(false)
                .probe(library)
                .unwrap_or_else(|err| {
                    panic!("Hardware KVM needs {library} development files: {err}")
                });
            build.includes(package.include_paths);
        }
        build.file(SOURCE).compile("kvm_encoder");
        // The linker drops unused shared libraries before it sees the static shim.
        for library in libraries {
            pkg_config::probe_library(library).unwrap_or_else(|err| panic!("{err}"));
        }
    }
}
