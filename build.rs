//! On Windows the app icon and its name live inside the `.exe`: Explorer,
//! the taskbar and Task Manager read them from there, and gpui loads the
//! window icon from the same resource. Other systems need nothing here
//! (the macOS bundle and the Linux desktop entry carry their own icons).
fn main() {
    println!("cargo:rerun-if-changed=resources/windows/pi-gpui.ico");
    #[cfg(target_os = "windows")]
    {
        let mut resource = winresource::WindowsResource::new();
        // Resource id 1 by default, which is the one gpui asks for.
        resource.set_icon("resources/windows/pi-gpui.ico");
        resource.set("ProductName", "Pi GPUI");
        resource.set("FileDescription", "Pi GPUI");
        if let Err(error) = resource.compile() {
            panic!("could not put the icon into the .exe: {error}");
        }
    }
}
