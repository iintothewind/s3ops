//! Embeds the application icon and version info into `s3ops.exe` (NFR-4). No-op elsewhere.

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icon.ico")
            .set("ProductName", "s3ops")
            .set("FileDescription", "s3ops — S3 desktop client");
        res.compile().expect("compiling the Windows resource file");
    }
}
