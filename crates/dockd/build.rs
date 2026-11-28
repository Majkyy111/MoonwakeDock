fn main() {
    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico").set("ProductName", "MoonwakeDock").set("FileDescription", "MoonwakeDock").set("CompanyName", "Moonwake Society");
        resource.compile().expect("the exe resources");
    }
}
