//! Embeds the icon, version information and application manifest (the MediaForm / FastTaskMgr pattern).
use std::{env, fs, path::PathBuf};

fn main() {
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());

    // VERSION (x.y.z.w) is the release version: build.ps1 sets it, releases are tagged v<it>, and the updater
    // compares it with GitHub's newest release.
    let version_file = dir.join("VERSION");
    println!("cargo:rerun-if-changed={}", version_file.display());
    let version = fs::read_to_string(&version_file).expect("VERSION").trim().to_string();
    let parts: Vec<u16> = version.split('.').map(|p| p.parse().expect("numeric VERSION part")).collect();
    assert_eq!(parts.len(), 4, "VERSION must be x.y.z.w");
    println!("cargo:rustc-env=APP_VERSION={version}");
    let comma = format!("{},{},{},{}", parts[0], parts[1], parts[2], parts[3]);

    let icon = dir.join("assets").join("SearchForm.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    let icon_line = if icon.is_file() {
        format!("1 ICON \"{}\"\n", icon.display().to_string().replace('\\', "/"))
    } else {
        String::new()
    };
    let script = format!(
        r#"#pragma code_page(65001)
{icon_line}1 VERSIONINFO
FILEVERSION {comma}
PRODUCTVERSION {comma}
FILEOS 0x40004L
FILETYPE 0x1L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "SearchForm"
            VALUE "FileDescription", "SearchForm file search"
            VALUE "FileVersion", "{version}"
            VALUE "InternalName", "SearchForm"
            VALUE "LegalCopyright", "MIT licence"
            VALUE "OriginalFilename", "SearchForm.exe"
            VALUE "ProductName", "SearchForm"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    );
    let rc = out.join("app.rc");
    fs::write(&rc, script).unwrap();
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_required()
        .unwrap();

    let manifest = dir.join("app.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", manifest.display());
    println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:NO");
}
