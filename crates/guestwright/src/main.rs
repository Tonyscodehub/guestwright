//! `guestwright` – command-line front end.
//!
//! Phase 0: `guestwright check` and `guestwright run` (Linux direct boot,
//! serial console). The desktop app and seamless mode come later.

mod check;
mod console;
mod input;
mod signals;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use gw_vmm::{DiskConfig, ExitReason, Firmware, Vm, VmConfig};

#[derive(Parser)]
#[command(name = "guestwright", version, about = "Guestwright – a Rust hypervisor for Linux desktops")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check that this host can run Guestwright VMs.
    Check,
    /// Boot a Linux kernel directly, with its console on this terminal.
    ///
    /// Press Ctrl-A then X to stop the VM.
    Run(RunArgs),
}

#[derive(clap::Args)]
struct RunArgs {
    /// Run a saved VM: the folder containing its vm.toml.
    #[arg(long, value_name = "FOLDER", conflicts_with_all = ["kernel", "initrd", "disks", "append", "cmdline"])]
    vm: Option<PathBuf>,
    /// Kernel to boot: bzImage or uncompressed vmlinux (ELF).
    #[arg(long, required_unless_present = "vm")]
    kernel: Option<PathBuf>,
    /// Initial ramdisk.
    #[arg(long)]
    initrd: Option<PathBuf>,
    /// Guest memory in MiB.
    #[arg(long, default_value_t = 1024)]
    mem: u64,
    /// Number of vCPUs (1–32).
    #[arg(long, default_value_t = 1)]
    cpus: u8,
    /// Raw disk image, exposed as /dev/vda, /dev/vdb… Add ",ro" for read-only.
    /// Repeat for more disks.
    #[arg(long = "disk", value_name = "PATH[,ro]")]
    disks: Vec<String>,
    /// Extra kernel parameters, appended to the defaults (e.g. "root=/dev/vda rw").
    #[arg(long)]
    append: Option<String>,
    /// Replace the kernel command line entirely.
    #[arg(long, conflicts_with = "append")]
    cmdline: Option<String>,
    /// Attach the disks to an AHCI SATA controller (/dev/sda…) instead of virtio.
    #[arg(long)]
    sata: bool,
    /// Add a TPM 2.0 (needs swtpm), keeping its state in this folder.
    #[arg(long, value_name = "FOLDER")]
    tpm_state: Option<PathBuf>,
}

/// Exit status meaning "the guest rebooted": the manager restarts the VM.
const EXIT_GUEST_RESET: u8 = 3;

fn parse_disk(spec: &str) -> anyhow::Result<DiskConfig> {
    let (path, ro) = match spec.rsplit_once(',') {
        Some((p, "ro")) => (p, true),
        Some((p, "rw")) => (p, false),
        Some((_, other)) => anyhow::bail!("unknown disk option '{other}' (use ro or rw)"),
        None => (spec, false),
    };
    Ok(DiskConfig { path: path.into(), read_only: ro, cdrom: false })
}

/// Turn a saved VM definition into a VMM configuration.
fn config_from_def(dir: &std::path::Path) -> anyhow::Result<VmConfig> {
    use gw_core::vmdef::{Boot, VmDef};
    let def = VmDef::load(dir)?;
    def.validate()?;
    if let Some(why) = def.start_blocker() {
        anyhow::bail!("{} can't start: {why}", def.name);
    }
    let mut disks: Vec<DiskConfig> = def
        .disks
        .iter()
        .map(|d| DiskConfig { path: VmDef::resolve(dir, &d.path), read_only: d.read_only, cdrom: false })
        .collect();
    let mut config = VmConfig {
        mem_mib: def.memory_mib,
        vcpus: def.cpus,
        hyperv: def.guest_os.is_windows(),
        // The TPM's state stays with the VM.
        tpm: def.tpm.then(|| dir.join("tpm")),
        ..Default::default()
    };
    match def.boot {
        Boot::DirectKernel { kernel, initrd, append } => {
            config.kernel = kernel;
            config.initrd = initrd;
            config.extra_cmdline = (!append.trim().is_empty()).then_some(append);
        }
        Boot::Uefi { iso, .. } => {
            let (code, template) = gw_core::hostcheck::find_ovmf()
                .ok_or_else(|| anyhow::anyhow!("OVMF isn't installed: sudo apt install ovmf"))?;
            // Each VM gets its own variable store, copied from the template once.
            let vars = dir.join(VmDef::VARS_FILE);
            if !vars.exists() {
                std::fs::copy(&template, &vars)
                    .map_err(|e| anyhow::anyhow!("copying {}: {e}", template.display()))?;
            }
            config.firmware = Some(Firmware { code, vars });
            // SATA: Windows (and OVMF) have inbox AHCI drivers, but Windows
            // has none for virtio.
            // GUESTWRIGHT_SATA=0 goes back to virtio, in case of trouble.
            config.sata = std::env::var("GUESTWRIGHT_SATA").map_or(true, |v| v != "0");
            // UEFI guests get a display; the Manager tells us where to share it.
            config.display = Some(std::env::var_os("GUESTWRIGHT_DISPLAY").map(std::path::PathBuf::from));
            // The install ISO goes first, so firmware finds it before blank disks.
            if let Some(iso) = iso {
                disks.insert(0, DiskConfig { path: iso, read_only: true, cdrom: true });
            }
        }
    }
    config.disks = disks;
    Ok(config)
}

fn run(args: RunArgs) -> anyhow::Result<ExitCode> {
    let config = match &args.vm {
        Some(dir) => config_from_def(dir)?,
        None => VmConfig {
            mem_mib: args.mem,
            vcpus: args.cpus,
            kernel: args.kernel.expect("clap requires --kernel without --vm"),
            initrd: args.initrd,
            cmdline: args.cmdline,
            extra_cmdline: args.append,
            disks: args
                .disks
                .iter()
                .map(|d| parse_disk(d))
                .collect::<anyhow::Result<_>>()?,
            firmware: None,
            display: None,
            hyperv: false,
            sata: args.sata,
            tpm: args.tpm_state,
        },
    };

    // Handle SIGTERM/SIGINT on one thread: block them everywhere first, so
    // the VMM's own threads inherit the mask.
    let signals = signals::block_termination();
    let mut vm = Vm::new(&config, Box::new(std::io::stdout()))?;
    signals::spawn_handler(signals, vm.power_button_handle(), vm.control());
    if let Some(sock) = std::env::var_os("GUESTWRIGHT_CONTROL") {
        input::spawn(sock.into(), vm.input_handle(), vm.power_button_handle())
            .map_err(|e| anyhow::anyhow!("control socket: {e}"))?;
    }
    let _raw = console::RawTerminal::enter();
    console::spawn_input(vm.serial_handle(), vm.control());
    vm.start()?;
    let reason = vm.wait();
    drop(_raw);
    // vCPU threads may still be inside KVM_RUN; exiting the process tears them down.
    match reason {
        ExitReason::Reset => {
            eprintln!("\r\n[guestwright] guest reset – VM stopped");
            Ok(ExitCode::from(EXIT_GUEST_RESET))
        }
        ExitReason::Stopped => {
            eprintln!("\r\n[guestwright] VM stopped");
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Check => Ok(check::run()),
        Command::Run(args) => run(args),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("guestwright: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_specs() {
        let d = parse_disk("/tmp/a.img").unwrap();
        assert!(!d.read_only);
        let d = parse_disk("/tmp/a.img,ro").unwrap();
        assert!(d.read_only);
        assert_eq!(d.path, PathBuf::from("/tmp/a.img"));
        let d = parse_disk("/tmp/with,comma.img,rw").unwrap();
        assert_eq!(d.path, PathBuf::from("/tmp/with,comma.img"));
        assert!(parse_disk("/tmp/a.img,fast").is_err());
    }

    #[test]
    fn cli_parses() {
        Cli::try_parse_from([
            "guestwright", "run", "--kernel", "bzImage", "--cpus", "2", "--disk", "root.img",
            "--append", "root=/dev/vda rw",
        ])
        .unwrap();
        assert!(Cli::try_parse_from([
            "guestwright", "run", "--kernel", "k", "--append", "a", "--cmdline", "b"
        ])
        .is_err());
        assert!(Cli::try_parse_from(["guestwright", "run"]).is_err(), "needs --kernel or --vm");
        Cli::try_parse_from(["guestwright", "run", "--vm", "/tmp/x"]).unwrap();
        assert!(Cli::try_parse_from(["guestwright", "run", "--vm", "/tmp/x", "--kernel", "k"]).is_err());
    }

    #[test]
    fn saved_vm_becomes_config() {
        use gw_core::vmdef::*;
        let d = std::env::temp_dir().join(format!("gw-cli-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        VmDef {
            name: "t".into(),
            id: "1".into(),
            guest_os: GuestOs::Linux,
            cpus: 3,
            memory_mib: 1536,
            boot: Boot::DirectKernel { kernel: "/k".into(), initrd: None, append: "quiet".into() },
            disks: vec![Disk { path: "disk0.img".into(), read_only: true }],
            tpm: false,
            notes: String::new(),
            created: 0,
        }
        .save(&d)
        .unwrap();
        let c = config_from_def(&d).unwrap();
        assert_eq!((c.vcpus, c.mem_mib), (3, 1536));
        assert_eq!(c.disks[0].path, d.join("disk0.img"));
        assert!(c.disks[0].read_only);
        assert_eq!(c.extra_cmdline.as_deref(), Some("quiet"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
