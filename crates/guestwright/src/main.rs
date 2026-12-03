//! `guestwright` – command-line front end.
//!
//! Phase 0: `guestwright check` and `guestwright run` (Linux direct boot,
//! serial console). The desktop app and seamless mode come later.

mod agent;
mod check;
mod console;
mod input;
mod media;
mod signals;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use gw_vmm::layout::Machine;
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
    /// Add a USB controller with a tablet (absolute pointer).
    #[arg(long)]
    usb_tablet: bool,
    /// Add a network card (Intel e1000) connected through passt.
    #[arg(long)]
    net: bool,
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
    use gw_core::vmdef::{Boot, Chipset, VmDef};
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
        Boot::Uefi { iso, secure_boot, chipset } => {
            let (mut code, template) = gw_core::hostcheck::find_ovmf()
                .ok_or_else(|| anyhow::anyhow!("OVMF isn't installed: sudo apt install ovmf"))?;
            // Q35 unless the VM (or GUESTWRIGHT_MACHINE=pc) says otherwise.
            let q35 = chipset == Chipset::Q35 && std::env::var("GUESTWRIGHT_MACHINE").map_or(true, |v| v != "pc");
            config.machine = if q35 { Machine::Q35 } else { Machine::Pc };
            // Secure Boot: the distribution's Secure Boot firmware build,
            // which needs SMM (and so Q35) to protect its variables.
            let secboot_code = gw_core::hostcheck::secure_boot_code(&code);
            // The Microsoft-key template goes with the plain code image's name.
            let ms_template = gw_core::hostcheck::secure_boot_vars(&code);
            let secure_boot = match (secure_boot, q35, secboot_code) {
                (false, _, _) => false,
                (true, false, _) => {
                    log::warn!("Secure Boot needs the Q35 chipset; starting without it");
                    false
                }
                (true, true, None) => {
                    log::warn!("this OVMF has no Secure Boot build (OVMF_CODE…secboot.fd); starting without Secure Boot");
                    false
                }
                (true, true, Some(sb)) => {
                    code = sb;
                    config.smm = true;
                    true
                }
            };
            // Each VM gets its own variable store, copied from a template the
            // first time (and again if Secure Boot is switched on or off,
            // since that's a different template). A note beside it says which.
            let vars = dir.join(VmDef::VARS_FILE);
            let kind_file = dir.join("uefi-vars.kind");
            let (template, kind) = match (secure_boot, ms_template) {
                (true, Some(ms)) => (ms, "secure-boot"),
                (true, None) => {
                    log::warn!("Secure Boot is on but this OVMF has no Secure Boot template; starting without it");
                    (template, "plain")
                }
                (false, _) => (template, "plain"),
            };
            let current = std::fs::read_to_string(&kind_file).unwrap_or_else(|_| "plain".into());
            if vars.exists() && current.trim() != kind {
                log::info!("Secure Boot {}: resetting the UEFI settings", if kind == "plain" { "turned off" } else { "turned on" });
                let _ = std::fs::rename(&vars, dir.join("uefi-vars.fd.old"));
            }
            if !vars.exists() {
                std::fs::copy(&template, &vars)
                    .map_err(|e| anyhow::anyhow!("copying {}: {e}", template.display()))?;
                // Templates are installed read-only; the copy must be writable.
                let mut perm = std::fs::metadata(&vars)?.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perm.set_readonly(false);
                std::fs::set_permissions(&vars, perm)?;
                std::fs::write(&kind_file, kind)?;
            }
            log::info!(
                "Secure Boot: {} – firmware {}",
                if kind == "plain" { "off" } else { "on (Microsoft keys, SMM)" },
                code.display()
            );
            config.firmware = Some(Firmware { code, vars });
            // SATA: Windows (and OVMF) have inbox AHCI drivers, but Windows
            // has none for virtio.
            // GUESTWRIGHT_SATA=0 goes back to virtio, in case of trouble.
            config.sata = std::env::var("GUESTWRIGHT_SATA").map_or(true, |v| v != "0");
            // A USB tablet, so the pointer needn't be captured.
            // GUESTWRIGHT_USB=0 leaves it out, in case of trouble.
            config.usb_tablet = std::env::var("GUESTWRIGHT_USB").map_or(true, |v| v != "0");
            // A network card, with a MAC address that stays the same for this VM.
            // GUESTWRIGHT_NET=0 leaves it out.
            if std::env::var("GUESTWRIGHT_NET").map_or(true, |v| v != "0") {
                config.net = Some(gw_vmm::devices::net::mac_for(&dir.to_string_lossy()));
            }
            config.reach_host = def.reach_host || std::env::var("GUESTWRIGHT_REACH_HOST").is_ok_and(|v| v == "1");
            config.uuid = gw_vmm::devices::net::uuid_for(&dir.to_string_lossy());
            // UEFI guests get a display; the Manager tells us where to share it.
            config.display = Some(std::env::var_os("GUESTWRIGHT_DISPLAY").map(std::path::PathBuf::from));
            // The Manager passes the size of the screen it's on, so the guest
            // boots at it (GUESTWRIGHT_SCREEN=1920x1080).
            if let Some((w, h)) = std::env::var("GUESTWRIGHT_SCREEN").ok().and_then(|v| {
                let (w, h) = v.split_once('x')?;
                Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
            }) {
                config.screen = (w, h);
            }
            // The install ISO goes first, so firmware finds it before blank
            // disks. With none there's still a DVD drive, empty, after the
            // disks, so a disc can be put in while the VM runs.
            match iso {
                Some(iso) => disks.insert(0, DiskConfig { path: iso, read_only: true, cdrom: true }),
                None if config.sata => disks.push(DiskConfig { path: PathBuf::new(), read_only: true, cdrom: true }),
                None => {}
            }
            // The guest agent's serial line (COM2). GUESTWRIGHT_AGENT=0 leaves it out.
            config.agent = std::env::var("GUESTWRIGHT_AGENT").map_or(true, |v| v != "0");
            // Windows VMs get the Guest Tools disc too, last, so the other
            // drives keep their places.
            // Windows VMs on Q35 get shared memory for seamless windows'
            // pictures, beside the display file so the Manager finds it.
            // GUESTWRIGHT_SHM=0 leaves it out.
            if def.guest_os.is_windows() && q35 && std::env::var("GUESTWRIGHT_SHM").map_or(true, |v| v != "0") {
                if let Some(Some(fb)) = &config.display {
                    config.shm = Some((fb.with_extension("shm"), gw_seamless::surfaces::SHM_SIZE));
                }
            }
            if def.guest_os.is_windows() {
                if let Some(tools) = gw_core::library::guest_tools_iso() {
                    disks.push(DiskConfig { path: tools, read_only: true, cdrom: true });
                }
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
            usb_tablet: args.usb_tablet,
            net: args.net.then(|| gw_vmm::devices::net::mac_for("guestwright-cli")),
            reach_host: std::env::var("GUESTWRIGHT_REACH_HOST").is_ok_and(|v| v == "1"),
            machine: Machine::Pc,
            smm: false,
            uuid: [0; 16],
            agent: false,
            shm: None,
            screen: (1280, 800),
        },
    };

    // Handle SIGTERM/SIGINT on one thread: block them everywhere first, so
    // the VMM's own threads inherit the mask.
    let signals = signals::block_termination();
    let mut vm = Vm::new(&config, Box::new(std::io::stdout()))?;
    signals::spawn_handler(signals, vm.power_button_handle(), vm.control());
    let agent = vm.take_agent_port().map(|port| agent::spawn(port, vm.control(), args.vm.clone(), config.net.is_some()));
    let media = vm
        .sata_handle()
        .map(|sata| media::Media::new(sata, args.vm.clone(), gw_core::library::guest_tools_iso()));
    if let Some(sock) = std::env::var_os("GUESTWRIGHT_CONTROL") {
        input::spawn(
            sock.into(),
            vm.input_handle(),
            vm.tablet_handle(),
            vm.power_button_handle(),
            agent.clone(),
            media.clone(),
            vm.control(),
        )
            .map_err(|e| anyhow::anyhow!("control socket: {e}"))?;
    }

    let _raw = console::RawTerminal::enter();
    console::spawn_input(vm.serial_handle(), vm.control());
    vm.start()?;
    let reason = vm.wait();
    drop(_raw);
    if let Some(m) = &media {
        m.finish();
    }
    // vCPU threads may still be inside KVM_RUN; exiting the process tears them down.
    match reason {
        ExitReason::Reset => {
            // Run on our own (started in the background): start again in
            // this same process, so whoever watches our pid sees a VM that
            // just rebooted.
            if std::env::var("GUESTWRIGHT_RESTART_ON_RESET").is_ok_and(|v| v == "1") {
                eprintln!("[guestwright] guest reset – restarting");
                // Our helpers (network, TPM) would outlive the exec and
                // hold on to what the new run needs: end them first.
                stop_children();
                use std::os::unix::process::CommandExt;
                let mut args = std::env::args_os();
                let exe = std::env::current_exe().unwrap_or_else(|_| args.next().unwrap_or_default().into());
                let err = std::process::Command::new(exe).args(std::env::args_os().skip(1)).exec();
                eprintln!("[guestwright] couldn't restart: {err}");
            }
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
            start_with_desktop: false,
            reach_host: false,
            share_clipboard: true,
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

/// Stop our child processes (passt, swtpm) and wait (briefly) for them.
fn stop_children() {
    let me = std::process::id();
    let children: Vec<i32> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).ok().is_some_and(|st| {
                // ppid is the second field after the ')' that ends the name.
                st.rfind(')').and_then(|i| st[i + 1..].split_whitespace().nth(1)?.parse::<u32>().ok()) == Some(me)
            })
        })
        .collect();
    for pid in &children {
        // SAFETY: plain kill(2) on our own children.
        unsafe {
            libc::kill(*pid, libc::SIGTERM);
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    for pid in children {
        loop {
            // SAFETY: reaping our own child, without blocking.
            let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
            if r != 0 || std::time::Instant::now() > deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
