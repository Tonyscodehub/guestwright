//! Is this host ready to run VMs? Shared by `guestwright check` and the manager.

use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub status: Status,
    pub what: String,
    pub detail: String,
}

fn item(status: Status, what: &str, detail: impl Into<String>) -> Item {
    Item { status, what: what.into(), detail: detail.into() }
}

pub fn cpu_flag(cpuinfo: &str, flag: &str) -> bool {
    cpuinfo
        .lines()
        .filter(|l| l.starts_with("flags"))
        .any(|l| l.split_whitespace().any(|f| f == flag))
}

pub const OVMF_PATHS: [&str; 4] = [
    "/usr/share/OVMF/OVMF_CODE_4M.fd",
    "/usr/share/OVMF/OVMF_CODE.fd",
    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
    "/usr/share/edk2/ovmf/OVMF_CODE.fd",
];

/// The OVMF code image and its matching variable-store template, if installed.
/// Secure Boot builds (`*.secboot.fd`) need SMM emulation, so they're not used.
pub fn find_ovmf() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    OVMF_PATHS.iter().find_map(|code| {
        let vars = code.replace("CODE", "VARS");
        (Path::new(code).is_file() && Path::new(&vars).is_file()).then(|| (code.into(), vars.into()))
    })
}

pub fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

pub fn run() -> Vec<Item> {
    let mut out = vec![];
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let in_vm = cpu_flag(&cpuinfo, "hypervisor");

    if cpu_flag(&cpuinfo, "vmx") {
        out.push(item(Status::Ok, "CPU virtualisation", "Intel VT-x"));
    } else if cpu_flag(&cpuinfo, "svm") {
        out.push(item(Status::Ok, "CPU virtualisation", "AMD-V"));
    } else if in_vm {
        out.push(item(
            Status::Fail,
            "CPU virtualisation",
            "this is a VM without nested virtualisation: turn it on in the outer hypervisor \
             (VMware: 'Virtualize Intel VT-x/EPT', which also needs Hyper-V off on Windows)",
        ));
    } else {
        out.push(item(Status::Fail, "CPU virtualisation", "no VT-x/AMD-V: enable it in the firmware setup"));
    }
    if in_vm {
        out.push(item(Status::Warn, "Running inside a VM", "nested virtualisation works but is slower"));
    }

    let kvm = Path::new("/dev/kvm");
    if !kvm.exists() {
        out.push(item(Status::Fail, "/dev/kvm", "missing: sudo modprobe kvm_intel (or kvm_amd)"));
    } else {
        match std::fs::OpenOptions::new().read(true).write(true).open(kvm) {
            Ok(_) => out.push(item(Status::Ok, "/dev/kvm", "readable and writable")),
            Err(_) => out.push(item(
                Status::Fail,
                "/dev/kvm",
                "permission denied: sudo usermod -aG kvm $USER, then log out and in",
            )),
        }
        match kvm_ioctls::Kvm::new() {
            Ok(k) => {
                out.push(item(Status::Ok, "KVM API", format!("version {}", k.get_api_version())));
                out.push(item(Status::Ok, "Max vCPUs per VM", k.get_max_vcpus().to_string()));
            }
            Err(e) => out.push(item(Status::Fail, "KVM API", e.to_string())),
        }
    }

    match OVMF_PATHS.into_iter().find(|p| Path::new(p).exists()) {
        Some(p) => out.push(item(Status::Ok, "UEFI firmware (OVMF)", p)),
        None => out.push(item(
            Status::Warn,
            "UEFI firmware (OVMF)",
            "not found; needed for Windows guests (sudo apt install ovmf)",
        )),
    }
    if which("swtpm") {
        out.push(item(Status::Ok, "swtpm", "TPM 2.0 for Windows 11"));
    } else {
        out.push(item(Status::Warn, "swtpm", "not found; needed for Windows 11 (sudo apt install swtpm)"));
    }

    match std::env::var("XDG_SESSION_TYPE").as_deref() {
        Ok("wayland") => out.push(item(Status::Ok, "Desktop session", "Wayland – seamless mode supported")),
        Ok("x11") => out.push(item(Status::Warn, "Desktop session", "X11 – seamless mode will use the X11 fallback")),
        _ => out.push(item(Status::Warn, "Desktop session", "none detected; seamless mode needs a desktop session")),
    }
    out
}

pub fn can_run_vms(items: &[Item]) -> bool {
    !items.iter().any(|i| i.status == Status::Fail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_flags_on_flags_line_only() {
        let c = "model name : vmx lookalike\nflags : fpu vme svm sse\n";
        assert!(cpu_flag(c, "svm"));
        assert!(!cpu_flag(c, "vmx"));
        assert!(!cpu_flag(c, "sv"));
    }

    #[test]
    fn report_always_covers_the_basics() {
        let r = run();
        assert!(r.iter().any(|i| i.what == "CPU virtualisation"));
        assert!(r.iter().any(|i| i.what == "/dev/kvm"));
    }
}
