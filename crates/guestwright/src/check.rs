//! `guestwright check`: is this host ready?

use std::path::Path;
use std::process::ExitCode;

struct Report {
    failed: bool,
}

impl Report {
    fn ok(&self, what: &str, detail: &str) {
        println!("  [ok]   {what}{}", fmt_detail(detail));
    }
    fn warn(&self, what: &str, detail: &str) {
        println!("  [warn] {what}{}", fmt_detail(detail));
    }
    fn fail(&mut self, what: &str, detail: &str) {
        self.failed = true;
        println!("  [FAIL] {what}{}", fmt_detail(detail));
    }
}

fn fmt_detail(d: &str) -> String {
    if d.is_empty() {
        String::new()
    } else {
        format!(" – {d}")
    }
}

fn cpu_flag(cpuinfo: &str, flag: &str) -> bool {
    cpuinfo
        .lines()
        .filter(|l| l.starts_with("flags"))
        .any(|l| l.split_whitespace().any(|f| f == flag))
}

pub fn run() -> ExitCode {
    println!("Guestwright host check\n");
    let mut r = Report { failed: false };

    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let vendor = if cpu_flag(&cpuinfo, "vmx") {
        Some("Intel VT-x")
    } else if cpu_flag(&cpuinfo, "svm") {
        Some("AMD-V")
    } else {
        None
    };
    match vendor {
        Some(v) => r.ok("CPU virtualisation", v),
        None => r.fail(
            "CPU virtualisation",
            "no vmx/svm flag: enable VT-x/AMD-V in firmware, or nested virtualisation if this is a VM",
        ),
    }
    if cpu_flag(&cpuinfo, "hypervisor") {
        r.warn("Running inside a VM", "nested virtualisation works but is slower");
    }

    let kvm = Path::new("/dev/kvm");
    if !kvm.exists() {
        r.fail("/dev/kvm", "missing: load kvm_intel or kvm_amd (sudo modprobe kvm_intel)");
    } else {
        match std::fs::OpenOptions::new().read(true).write(true).open(kvm) {
            Ok(_) => r.ok("/dev/kvm", "readable and writable"),
            Err(_) => r.fail(
                "/dev/kvm",
                "permission denied: sudo usermod -aG kvm $USER, then log out and in",
            ),
        }
        match kvm_ioctls::Kvm::new() {
            Ok(k) => {
                r.ok("KVM API", &format!("version {}", k.get_api_version()));
                let vcpus = k.get_max_vcpus();
                r.ok("Max vCPUs per VM", &vcpus.to_string());
            }
            Err(e) => r.fail("KVM API", &e.to_string()),
        }
    }

    // Looked for now; needed from phase 2 (Windows guests).
    let ovmf = [
        "/usr/share/OVMF/OVMF_CODE_4M.fd",
        "/usr/share/OVMF/OVMF_CODE.fd",
        "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
        "/usr/share/edk2/ovmf/OVMF_CODE.fd",
    ]
    .into_iter()
    .find(|p| Path::new(p).exists());
    match ovmf {
        Some(p) => r.ok("UEFI firmware (OVMF)", p),
        None => r.warn("UEFI firmware (OVMF)", "not found; needed for Windows guests (apt install ovmf)"),
    }
    if which("swtpm") {
        r.ok("swtpm", "TPM 2.0 for Windows 11");
    } else {
        r.warn("swtpm", "not found; needed for Windows 11 guests (apt install swtpm)");
    }

    match std::env::var("XDG_SESSION_TYPE").as_deref() {
        Ok("wayland") => r.ok("Desktop session", "Wayland – seamless mode supported"),
        Ok("x11") => r.warn("Desktop session", "X11 – seamless mode will use the X11 fallback"),
        _ => r.warn("Desktop session", "none detected; seamless mode needs a desktop session"),
    }

    println!();
    if r.failed {
        println!("This host cannot run VMs yet. Fix the FAIL items above.");
        ExitCode::FAILURE
    } else {
        println!("This host can run Guestwright VMs.");
        ExitCode::SUCCESS
    }
}

fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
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
}
