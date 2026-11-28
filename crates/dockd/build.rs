use std::{env, fs, path::PathBuf};

fn main() {
    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico").set("ProductName", "MoonwakeDock").set("FileDescription", "MoonwakeDock").set("CompanyName", "Moonwake Society");
        resource.compile().expect("the exe resources");
    }
    let loader = fs::read("assets/WebView2Loader.dll").expect("assets/WebView2Loader.dll");
    let profile = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).ancestors().nth(3).map(PathBuf::from).expect("the target folder");
    for folder in [profile.clone(), profile.join("deps")] {
        let target = folder.join("WebView2Loader.dll");
        if fs::read(&target).ok().as_deref() != Some(loader.as_slice()) {
            let _ = fs::write(target, &loader);
        }
    }
}
