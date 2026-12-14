fn main() {
    let icon = "assets/icon-chatgpt.ico";
    tauri_winres::WindowsResource::new()
        .set("ProductName", "CodexPro")
        .set("FileDescription", "CodexPro · 用量状态栏")
        .set("OriginalFilename", "CodexPro.exe")
        .set_icon(icon)
        .compile()
        .unwrap();
    println!("cargo:rerun-if-changed={icon}");
    println!("cargo:rerun-if-changed=build.rs");
}
