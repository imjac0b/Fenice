fn main() {
    println!("cargo:rerun-if-changed=assets/Fenice.ico");
    // Give Fenice.exe its icon and version info in Explorer and the taskbar.
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/Fenice.ico");
        resource.set("FileDescription", "Fenice");
        resource.set("ProductName", "Fenice");
        resource.compile().expect("Could not embed the Windows icon.");
    }
}
