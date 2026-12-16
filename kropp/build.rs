fn main() {
    println!("cargo:rerun-if-changed=../assets/kropp.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../assets/kropp.ico");
    let _ = res.compile();
}
