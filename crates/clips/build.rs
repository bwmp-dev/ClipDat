fn main() {
    embed_resource::compile("app.rc", embed_resource::NONE)
        .manifest_required()
        .expect("embedding the application icon");
}
