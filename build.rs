fn main() {
    println!("cargo:rerun-if-changed=assets/rustmon.rc");
    println!("cargo:rerun-if-changed=assets/rustmon.ico");
    embed_resource::compile("assets/rustmon.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
