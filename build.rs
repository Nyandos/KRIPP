fn main() {
    println!("cargo:rerun-if-changed=assets/kripp.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/kripp.ico");
    let _ = res.compile();
}
