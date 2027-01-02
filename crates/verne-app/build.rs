//! Gives the Windows program its icon: `packaging/verne.ico` is compiled into the executable
//! as a resource, which is where Explorer and the taskbar look for it. Does nothing on other
//! systems (Linux takes the icon from the installed theme, macOS from the app bundle).

fn main() {
    println!("cargo:rerun-if-changed=../../packaging/verne.ico");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../packaging/verne.ico");
        // A program without its icon still works: say why and carry on.
        if let Err(e) = res.compile() {
            println!("cargo:warning=the icon was not added to the program: {e}");
        }
    }
}
