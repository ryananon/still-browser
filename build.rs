fn main() {
    println!("cargo:rerun-if-changed=assets/still.rc");
    println!("cargo:rerun-if-changed=assets/still.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("assets/still.rc", embed_resource::NONE)
            .manifest_required()
            .expect("could not embed the Still icon");
    }
}
