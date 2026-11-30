//! `guestwright` – command-line front end.
//!
//! Phase 0: `guestwright check` and `guestwright run` (Linux direct boot,
//! serial console). The desktop app and seamless mode come later.

mod check;
mod console;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use gw_vmm::{DiskConfig, ExitReason, Vm, VmConfig};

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
    /// Kernel to boot: bzImage or uncompressed vmlinux (ELF).
    #[arg(long)]
    kernel: PathBuf,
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
}

fn parse_disk(spec: &str) -> anyhow::Result<DiskConfig> {
    let (path, ro) = match spec.rsplit_once(',') {
        Some((p, "ro")) => (p, true),
        Some((p, "rw")) => (p, false),
        Some((_, other)) => anyhow::bail!("unknown disk option '{other}' (use ro or rw)"),
        None => (spec, false),
    };
    Ok(DiskConfig {
        path: path.into(),
        read_only: ro,
    })
}

fn run(args: RunArgs) -> anyhow::Result<ExitCode> {
    let config = VmConfig {
        mem_mib: args.mem,
        vcpus: args.cpus,
        kernel: args.kernel,
        initrd: args.initrd,
        cmdline: args.cmdline,
        extra_cmdline: args.append,
        disks: args
            .disks
            .iter()
            .map(|d| parse_disk(d))
            .collect::<anyhow::Result<_>>()?,
    };

    let mut vm = Vm::new(&config, Box::new(std::io::stdout()))?;
    let _raw = console::RawTerminal::enter();
    console::spawn_input(vm.serial_handle(), vm.control());
    vm.start()?;
    let reason = vm.wait();
    drop(_raw);
    match reason {
        ExitReason::Reset => eprintln!("\r\n[guestwright] guest reset – VM stopped"),
        ExitReason::Stopped => eprintln!("\r\n[guestwright] VM stopped"),
    }
    // vCPU threads may still be inside KVM_RUN; exiting the process tears them down.
    Ok(ExitCode::SUCCESS)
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
    }
}
