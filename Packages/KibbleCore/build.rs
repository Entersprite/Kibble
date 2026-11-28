fn main() {
    #[cfg(feature = "service-host")]
    {
        use std::{env, fs, path::PathBuf};

        let include = "../GChatBridgeCore/Protos";
        let source = format!("{include}/googlechat.proto");
        println!("cargo:rerun-if-changed={source}");
        let mut compiler =
            protox::Compiler::new([include]).expect("initialize Google Chat schema compiler");
        compiler
            .include_source_info(false)
            .open_file(&source)
            .expect("compile Google Chat protobuf schema");
        let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
        fs::write(
            output.join("googlechat.pb"),
            compiler.encode_file_descriptor_set(),
        )
        .expect("write compiled Google Chat schema");
    }
}
