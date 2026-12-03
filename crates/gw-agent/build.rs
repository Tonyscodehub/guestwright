//! Windows resources for the Guest Tools: an icon, version details, and a
//! manifest. Unsigned programs without them look much more like malware
//! to antivirus scanners (Defender flagged 0.15.7 as a trojan).

fn main() {
    println!("cargo:rerun-if-changed=res");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let version = env!("CARGO_PKG_VERSION");
    let mut parts: Vec<u16> = version.split('.').map(|p| p.parse().unwrap_or(0)).collect();
    parts.resize(4, 0);
    let commas = parts.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let res = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("res");
    let fwd = |p: std::path::PathBuf| p.display().to_string().replace('\\', "/");
    let rc = format!(
        r#"#include <winver.h>
1 ICON "{icon}"
1 24 "{manifest}"
VS_VERSION_INFO VERSIONINFO
FILEVERSION {commas}
PRODUCTVERSION {commas}
FILEOS VOS_NT_WINDOWS32
FILETYPE VFT_APP
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "080904B0"
    BEGIN
      VALUE "CompanyName", "Guestwright"
      VALUE "FileDescription", "Guestwright Guest Tools: clipboard, shared files, and app windows for a Guestwright VM"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "gw-agent"
      VALUE "LegalCopyright", "Tony Johncock. MIT or Apache-2.0"
      VALUE "OriginalFilename", "gw-agent.exe"
      VALUE "ProductName", "Guestwright"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0809, 1200
  END
END
"#,
        icon = fwd(res.join("guestwright.ico")),
        manifest = fwd(res.join("gw-agent.manifest")),
    );
    let rc_path = out.join("gw-agent.rc");
    std::fs::write(&rc_path, rc).unwrap();
    embed_resource::compile(&rc_path, embed_resource::NONE).manifest_required().unwrap();
}
