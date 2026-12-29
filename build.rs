fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");

    // gpui takes the window icon from the resource with id 1, which is what winresource uses
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .set("ProductName", "PDF Search")
            .set("FileDescription", "PDF Search")
            .compile()
            .expect("could not embed the icon");
    }
}
