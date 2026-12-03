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

/// The variable-store template with Secure Boot already on (distribution PK,
/// Microsoft KEK and db keys) that goes with `code`, if the distribution
/// ships one (Debian and Ubuntu do: `OVMF_VARS_4M.ms.fd`). It works with
/// the non-SMM code image, which is the one we use.
pub fn secure_boot_vars(code: &Path) -> Option<std::path::PathBuf> {
    let vars = code.to_string_lossy().replace("CODE", "VARS");
    let ms = vars.strip_suffix(".fd").map(|s| format!("{s}.ms.fd"))?;
    Path::new(&ms).is_file().then(|| ms.into())
}

/// The Secure Boot build of `code` (`OVMF_CODE_4M.secboot.fd` beside
/// `OVMF_CODE_4M.fd`): it has the Secure Boot code and requires SMM.
pub fn secure_boot_code(code: &Path) -> Option<std::path::PathBuf> {
    let p = code.to_string_lossy();
    let sb = p.strip_suffix(".fd").map(|s| format!("{s}.secboot.fd"))?;
    Path::new(&sb).is_file().then(|| sb.into())
}

/// Can ordinary users send pings? passt needs this to pass on a guest's pings.
pub fn ping_allowed() -> Option<bool> {
    let range = std::fs::read_to_string("/proc/sys/net/ipv4/ping_group_range").ok()?;
    let mut it = range.split_whitespace().filter_map(|v| v.parse::<i64>().ok());
    let (lo, hi) = (it.next()?, it.next()?);
    // SAFETY: getgid has no failure mode.
    let gid = unsafe { libc::getgid() } as i64;
    Some(lo <= gid && gid <= hi)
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
        Some(p) => {
            out.push(item(Status::Ok, "UEFI firmware (OVMF)", p));
            if secure_boot_vars(Path::new(p)).is_none() || secure_boot_code(Path::new(p)).is_none() {
                out.push(item(
                    Status::Warn,
                    "Secure Boot",
                    "this OVMF lacks its Secure Boot build or Microsoft-key template, so VMs can't use Secure Boot",
                ));
            }
        }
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
    if which("passt") {
        out.push(item(Status::Ok, "passt", "networking for VMs"));
        if ping_allowed() == Some(false) {
            out.push(item(
                Status::Warn,
                "Ping from VMs",
                "blocked by net.ipv4.ping_group_range; to allow it: echo 'net.ipv4.ping_group_range = 0 2147483647' | sudo tee /etc/sysctl.d/99-ping.conf && sudo sysctl --system",
            ));
        }
    } else {
        out.push(item(Status::Warn, "passt", "not found; VMs will have no network (sudo apt install passt)"));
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
