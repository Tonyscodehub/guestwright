//! Assemble a VM: KVM objects, guest memory, devices, vCPUs.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use kvm_bindings::{kvm_pit_config, kvm_userspace_memory_region, KVM_PIT_SPEAKER_DUMMY};
use kvm_ioctls::{Cap, Kvm, VmFd};
use vm_memory::{Address, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vmm_sys_util::eventfd::EventFd;

use crate::devices::bus::{Bus, SharedDevice};
use crate::devices::legacy::{Cmos, HostClock, I8042, IrqTrigger, SerialPort};
use crate::devices::virtio::{block::Block, mmio::MmioTransport, Interrupt};
use crate::layout::*;
use crate::vcpu::Vcpu;
use crate::x86::{boot, mptable, regs};
use crate::{Error, Result, VmControl};

const COM1_PORT: u64 = 0x3f8;
const COM1_IRQ: u32 = 4;

#[derive(Debug, Clone)]
pub struct DiskConfig {
    pub path: PathBuf,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub struct VmConfig {
    pub mem_mib: u64,
    pub vcpus: u8,
    pub kernel: PathBuf,
    pub initrd: Option<PathBuf>,
    /// Replaces the generated command line entirely when set.
    pub cmdline: Option<String>,
    /// Appended to the generated command line.
    pub extra_cmdline: Option<String>,
    pub disks: Vec<DiskConfig>,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            mem_mib: 1024,
            vcpus: 1,
            kernel: PathBuf::new(),
            initrd: None,
            cmdline: None,
            extra_cmdline: None,
            disks: vec![],
        }
    }
}

impl VmConfig {
    pub fn validate(&self) -> Result<()> {
        if self.vcpus == 0 || self.vcpus > mptable::MAX_CPUS {
            return Err(Error::Setup("vCPUs must be between 1 and 32"));
        }
        if self.mem_mib < 128 {
            return Err(Error::Setup("give the guest at least 128 MiB"));
        }
        Ok(())
    }

    /// The kernel command line the guest will see, given the virtio windows.
    pub fn effective_cmdline(&self, virtio: &[(u64, u32)]) -> String {
        if let Some(c) = &self.cmdline {
            return c.clone();
        }
        let mut c = boot::default_cmdline(virtio);
        if let Some(extra) = &self.extra_cmdline {
            c.push(' ');
            c.push_str(extra);
        }
        c
    }

    /// virtio-mmio window and IRQ for each disk, in order.
    pub fn virtio_slots(&self) -> Vec<(u64, u32)> {
        (0..self.disks.len())
            .map(|i| {
                (
                    VIRTIO_MMIO_BASE + i as u64 * VIRTIO_MMIO_SIZE,
                    VIRTIO_IRQ_BASE + i as u32,
                )
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// Guest rebooted or triple-faulted.
    Reset,
    /// Host asked to stop (console escape, signal, error).
    Stopped,
}

type SerialDevice = SerialPort<Box<dyn Write + Send>>;

pub struct Vm {
    _kvm: Kvm,
    _vm: VmFd,
    _mem: GuestMemoryMmap,
    control: Arc<VmControl>,
    serial: Arc<Mutex<SerialDevice>>,
    vcpus: Vec<Vcpu>,
    threads: Vec<JoinHandle<()>>,
}

impl Vm {
    pub fn new(config: &VmConfig, serial_out: Box<dyn Write + Send>) -> Result<Self> {
        config.validate()?;
        let kvm = Kvm::new().map_err(|e| match e.errno() {
            libc::ENOENT => Error::Setup("KVM isn't available on this host (/dev/kvm is missing) – run `guestwright check`"),
            libc::EACCES => Error::Setup("no permission to use /dev/kvm – add yourself to the kvm group and log in again"),
            _ => Error::Kvm(e),
        })?;
        for cap in [Cap::Irqchip, Cap::UserMemory, Cap::SetTssAddr, Cap::Irqfd, Cap::Pit2] {
            if !kvm.check_extension(cap) {
                return Err(Error::Setup("host KVM lacks a required capability"));
            }
        }
        let vm = kvm.create_vm().map_err(Error::Kvm)?;
        vm.set_tss_address(KVM_TSS_ADDRESS as usize).map_err(Error::Kvm)?;
        vm.set_identity_map_address(KVM_IDENTITY_MAP_ADDRESS).map_err(Error::Kvm)?;
        vm.create_irq_chip().map_err(Error::Kvm)?;
        vm.create_pit2(kvm_pit_config {
            flags: KVM_PIT_SPEAKER_DUMMY,
            ..Default::default()
        })
        .map_err(Error::Kvm)?;

        // Guest RAM.
        let mem_bytes = config.mem_mib << 20;
        let mem = GuestMemoryMmap::<()>::from_ranges(&ram_regions(mem_bytes))
            .map_err(|e| Error::Memory(e.to_string()))?;
        for (slot, region) in mem.iter().enumerate() {
            let r = kvm_userspace_memory_region {
                slot: slot as u32,
                flags: 0,
                guest_phys_addr: region.start_addr().raw_value(),
                memory_size: region.len(),
                userspace_addr: region.as_ptr() as u64,
            };
            // SAFETY: the region is a live mmap owned by `mem`, which the Vm
            // keeps alive for as long as the VM fd exists.
            unsafe { vm.set_user_memory_region(r) }.map_err(Error::Kvm)?;
        }

        // Firmware-ish tables and the kernel.
        regs::write_boot_tables(&mem)?;
        mptable::write(&mem, config.vcpus)?;
        let slots = config.virtio_slots();
        let cmdline = config.effective_cmdline(&slots);
        log::info!("kernel command line: {cmdline}");
        let entry = boot::load_linux(
            &mem,
            &boot::KernelSpec {
                kernel: &config.kernel,
                initrd: config.initrd.as_deref(),
                cmdline: &cmdline,
            },
            mem_bytes,
        )?;

        let control = Arc::new(VmControl::new().map_err(|e| Error::Io("eventfd", e))?);

        // Port I/O devices.
        let mut io_bus = Bus::new();
        let serial_irq = EventFd::new(libc::EFD_NONBLOCK).map_err(|e| Error::Io("eventfd", e))?;
        vm.register_irqfd(&serial_irq, COM1_IRQ).map_err(Error::Kvm)?;
        let serial = Arc::new(Mutex::new(SerialPort::new(IrqTrigger(serial_irq), serial_out)));
        io_bus
            .insert(serial.clone() as SharedDevice, COM1_PORT, 8)
            .map_err(|e| Error::Device(e.to_string()))?;
        io_bus
            .insert(Arc::new(Mutex::new(I8042::new(control.clone()))), 0x60, 5)
            .map_err(|e| Error::Device(e.to_string()))?;
        io_bus
            .insert(
                Arc::new(Mutex::new(Cmos::new(mem_bytes, Box::new(HostClock)))),
                0x70,
                2,
            )
            .map_err(|e| Error::Device(e.to_string()))?;

        // MMIO devices.
        let mut mmio_bus = Bus::new();
        for (disk, (addr, irq)) in config.disks.iter().zip(&slots) {
            let blk = Block::open(&disk.path, disk.read_only)
                .map_err(|e| Error::Io("opening disk image", e))?;
            let evt = EventFd::new(libc::EFD_NONBLOCK).map_err(|e| Error::Io("eventfd", e))?;
            vm.register_irqfd(&evt, *irq).map_err(Error::Kvm)?;
            let transport = MmioTransport::new(Box::new(blk), mem.clone(), Interrupt::new(Some(evt)));
            mmio_bus
                .insert(Arc::new(Mutex::new(transport)), *addr, VIRTIO_MMIO_SIZE)
                .map_err(|e| Error::Device(e.to_string()))?;
        }

        // vCPUs.
        let supported = kvm
            .get_supported_cpuid(kvm_bindings::KVM_MAX_CPUID_ENTRIES)
            .map_err(Error::Kvm)?;
        let mut vcpus = Vec::new();
        for id in 0..config.vcpus {
            let fd = vm.create_vcpu(id as u64).map_err(Error::Kvm)?;
            let v = Vcpu::new(id, fd, io_bus.clone(), mmio_bus.clone(), control.clone());
            v.configure(&supported, config.vcpus, entry)?;
            vcpus.push(v);
        }

        Ok(Self {
            _kvm: kvm,
            _vm: vm,
            _mem: mem,
            control,
            serial,
            vcpus,
            threads: vec![],
        })
    }

    pub fn control(&self) -> Arc<VmControl> {
        self.control.clone()
    }

    /// Feed bytes to COM1 as if typed at the guest's console.
    pub fn serial_input(&self, bytes: &[u8]) {
        self.serial.lock().unwrap().enqueue(bytes);
    }

    /// A cloneable handle for a console input thread.
    pub fn serial_handle(&self) -> Arc<Mutex<SerialPort<Box<dyn Write + Send>>>> {
        self.serial.clone()
    }

    pub fn start(&mut self) -> Result<()> {
        for vcpu in self.vcpus.drain(..) {
            let name = format!("vcpu{}", vcpu.id);
            let h = std::thread::Builder::new()
                .name(name)
                .spawn(move || vcpu.run())
                .map_err(|e| Error::Io("spawning vCPU thread", e))?;
            self.threads.push(h);
        }
        Ok(())
    }

    /// Block until the guest resets or the host stops it.
    ///
    /// vCPU threads still inside KVM_RUN are not joined: phase 1 adds a
    /// signal-based kick so they can be torn down without exiting the process.
    pub fn wait(&self) -> ExitReason {
        self.control.wait();
        if self.control.stop_requested() {
            ExitReason::Stopped
        } else {
            ExitReason::Reset
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtio_slots_follow_disks() {
        let c = VmConfig {
            disks: vec![
                DiskConfig { path: "a".into(), read_only: false },
                DiskConfig { path: "b".into(), read_only: true },
            ],
            ..Default::default()
        };
        let s = c.virtio_slots();
        assert_eq!(s, vec![(0xd000_0000, 5), (0xd000_1000, 6)]);
        let line = c.effective_cmdline(&s);
        assert!(line.contains("virtio_mmio.device=4K@0xd0001000:6"));
    }

    #[test]
    fn explicit_cmdline_wins() {
        let c = VmConfig {
            cmdline: Some("console=hvc0".into()),
            extra_cmdline: Some("quiet".into()),
            ..Default::default()
        };
        assert_eq!(c.effective_cmdline(&[]), "console=hvc0");
    }

    #[test]
    fn extra_cmdline_is_appended() {
        let c = VmConfig {
            extra_cmdline: Some("root=/dev/vda rw".into()),
            ..Default::default()
        };
        assert!(c.effective_cmdline(&[]).ends_with(" root=/dev/vda rw"));
    }

    #[test]
    fn validation() {
        assert!(VmConfig { vcpus: 0, ..Default::default() }.validate().is_err());
        assert!(VmConfig { vcpus: 33, ..Default::default() }.validate().is_err());
        assert!(VmConfig { mem_mib: 64, ..Default::default() }.validate().is_err());
        assert!(VmConfig::default().validate().is_ok());
    }

    #[test]
    fn missing_kvm_is_a_clean_error() {
        if std::path::Path::new("/dev/kvm").exists() {
            return;
        }
        let r = Vm::new(&VmConfig::default(), Box::new(std::io::sink()));
        assert!(matches!(r, Err(Error::Setup(m)) if m.contains("/dev/kvm")));
    }
}
