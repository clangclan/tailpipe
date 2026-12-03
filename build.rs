//! Windows builds get the Tailpipe icon and version information in both exes.

fn main() {
    println!("cargo:rerun-if-changed=assets/tailpipe.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/tailpipe.ico")
        .set("ProductName", "Tailpipe")
        .set("FileDescription", "Tailpipe file transfer")
        .set("LegalCopyright", "");
    if let Err(e) = res.compile() {
        panic!("could not embed the Windows resources (icon, version): {e}");
    }
}
