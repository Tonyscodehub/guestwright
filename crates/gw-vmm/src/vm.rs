//! Assemble a VM: KVM objects, guest memory, firmware tables, devices, vCPUs.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use kvm_bindings::{kvm_pit_config, kvm_userspace_memory_region, KVM_PIT_SPEAKER_DUMMY};
use kvm_ioctls::{Cap, Kvm, VmFd};
use vm_memory::{Address, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vmm_sys_util::eventfd::EventFd;

use crate::devices::bus::{Bus, SharedDevice};
use crate::devices::irq::{spawn_resampler, LevelIrq};
use crate::devices::display::{BochsDisplay, SharedFb};
use crate::devices::legacy::{spawn_rtc_timer, Cmos, HostClock, IrqTrigger, SerialPort};
use crate::devices::ps2::I8042;
use crate::devices::fw_cfg::{self, DebugCon, FwCfg};
use crate::devices::pci::ahci::{Ahci, Drive};
use crate::devices::tpm::{Swtpm, TpmCrb};
use crate::devices::pci::piix::{IsaBridge, PmFunction};
use crate::devices::pci::virtio::VirtioPci;
use crate::devices::pci::PciRoot;
use crate::devices::pm::PowerManagement;
use crate::devices::virtio::{block::Block, Interrupt};
use crate::layout::*;
use crate::vcpu::Vcpu;
use crate::x86::{boot, mptable, regs};
use crate::{acpi, Error, Result, VmControl};

const COM1_PORT: u64 = 0x3f8;
const COM1_IRQ: u32 = 4;

#[derive(Debug, Clone, Default)]
pub struct DiskConfig {
    pub path: PathBuf,
    pub read_only: bool,
    /// An ISO image: read-only, with 2048-byte blocks so firmware can boot it.
    pub cdrom: bool,
}

/// UEFI firmware in the OVMF split layout: read-only code plus a variable
/// store template.
#[derive(Debug, Clone)]
pub struct Firmware {
    pub code: PathBuf,
    pub vars: PathBuf,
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
    /// Boot this firmware instead of a kernel.
    pub firmware: Option<Firmware>,
    /// Present Hyper-V enlightenments (for Windows guests).
    pub hyperv: bool,
    /// Put the disks on an AHCI SATA controller (DVD drives become ATAPI)
    /// instead of virtio. Windows can install to these with no extra drivers.
    pub sata: bool,
    /// A TPM 2.0 (swtpm) keeping its state in this folder.
    pub tpm: Option<PathBuf>,
    /// Add a display. `Some(None)`: a display nobody is watching;
    /// `Some(Some(path))`: share its framebuffer through that file.
    pub display: Option<Option<PathBuf>>,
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
            firmware: None,
            display: None,
            hyperv: false,
            sata: false,
            tpm: None,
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
        if self.sata {
            if self.disks.len() > crate::devices::pci::ahci::MAX_PORTS {
                return Err(Error::Setup("a SATA controller takes at most 6 drives"));
            }
        } else if self.disks.len() > (PCI_SLOTS - PCI_FIRST_DEVICE_SLOT) as usize {
            return Err(Error::Setup("too many disks"));
        }
        Ok(())
    }

    /// The kernel command line the guest will see.
    pub fn effective_cmdline(&self) -> String {
        if let Some(c) = &self.cmdline {
            return c.clone();
        }
        let mut c = boot::default_cmdline();
        if let Some(extra) = self.extra_cmdline.as_deref().filter(|e| !e.trim().is_empty()) {
            c.push(' ');
            c.push_str(extra.trim());
        }
        c
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// Guest rebooted or triple-faulted.
    Reset,
    /// Guest powered off, or the host stopped it.
    Stopped,
}

type SerialDevice = SerialPort<Box<dyn Write + Send>>;

pub struct Vm {
    _kvm: Kvm,
    _vm: Arc<VmFd>,
    _mem: GuestMemoryMmap,
    control: Arc<VmControl>,
    serial: Arc<Mutex<SerialDevice>>,
    pm: Arc<Mutex<PowerManagement>>,
    ps2: Arc<Mutex<I8042>>,
    vcpus: Vec<Vcpu>,
    threads: Vec<JoinHandle<()>>,
    _roms: Vec<Rom>,
}

/// Host memory backing a read-only region of guest physical memory (the
/// firmware flash). Unmapped on drop, after the VM fd is gone.
struct Rom {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Drop for Rom {
    fn drop(&mut self) {
        // SAFETY: ptr/len came from mmap in map_rom.
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

/// Map `data` read-only at guest address `gpa` using memory slot `slot`.
/// Guest writes there exit to us as MMIO and are ignored, so firmware sees
/// ROM (OVMF then keeps UEFI variables in RAM).
fn map_rom(vm: &VmFd, slot: u32, gpa: u64, data: &[u8]) -> Result<Rom> {
    let len = data.len().next_multiple_of(4096);
    // SAFETY: anonymous private mapping, checked for failure.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(Error::Io("mapping firmware", std::io::Error::last_os_error()));
    }
    let rom = Rom { ptr, len };
    // SAFETY: the mapping is `len` ≥ data.len() bytes and exclusively ours.
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len()) };
    let region = kvm_userspace_memory_region {
        slot,
        flags: kvm_bindings::KVM_MEM_READONLY,
        guest_phys_addr: gpa,
        memory_size: len as u64,
        userspace_addr: ptr as u64,
    };
    // SAFETY: the mapping outlives the VM (Rom is dropped after the VM fd).
    unsafe { vm.set_user_memory_region(region) }.map_err(Error::Kvm)?;
    Ok(rom)
}

/// Load OVMF the way QEMU lays out split pflash: code at the very top of the
/// 4 GiB space, the variable store immediately below it.
fn load_firmware(vm: &VmFd, first_slot: u32, fw: &Firmware) -> Result<Vec<Rom>> {
    let code = std::fs::read(&fw.code).map_err(|e| Error::Io("reading UEFI firmware", e))?;
    let vars = std::fs::read(&fw.vars).map_err(|e| Error::Io("reading UEFI variable store", e))?;
    if code.len() % 4096 != 0 || vars.len() % 4096 != 0 || code.len() + vars.len() > 16 << 20 {
        return Err(Error::Setup("UEFI firmware files have unexpected sizes"));
    }
    let code_base = (1u64 << 32) - code.len() as u64;
    let vars_base = code_base - vars.len() as u64;
    log::info!(
        "UEFI firmware: code {} at {code_base:#x}, variables {} at {vars_base:#x}",
        fw.code.display(),
        fw.vars.display()
    );
    Ok(vec![map_rom(vm, first_slot, code_base, &code)?, map_rom(vm, first_slot + 1, vars_base, &vars)?])
}

fn eventfd() -> Result<EventFd> {
    EventFd::new(0).map_err(|e| Error::Io("eventfd", e))
}

impl Vm {
    pub fn new(config: &VmConfig, serial_out: Box<dyn Write + Send>) -> Result<Self> {
        config.validate()?;
        let kvm = Kvm::new().map_err(|e| match e.errno() {
            libc::ENOENT => Error::Setup("KVM isn't available on this host (/dev/kvm is missing) – run `guestwright check`"),
            libc::EACCES => Error::Setup("no permission to use /dev/kvm – add yourself to the kvm group and log in again"),
            _ => Error::Kvm(e),
        })?;
        for cap in [Cap::Irqchip, Cap::UserMemory, Cap::SetTssAddr, Cap::Irqfd, Cap::Pit2, Cap::IrqfdResample] {
            if !kvm.check_extension(cap) {
                return Err(Error::Setup("host KVM lacks a required capability"));
            }
        }
        let vm = Arc::new(kvm.create_vm().map_err(Error::Kvm)?);
        vm.set_tss_address(KVM_TSS_ADDRESS as usize).map_err(Error::Kvm)?;
        vm.set_identity_map_address(KVM_IDENTITY_MAP_ADDRESS).map_err(Error::Kvm)?;
        vm.create_irq_chip().map_err(Error::Kvm)?;
        vm.create_pit2(kvm_pit_config { flags: KVM_PIT_SPEAKER_DUMMY, ..Default::default() })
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

        let window = pci_window(mem_bytes);
        let blobs = acpi::build_blobs(config.vcpus, PCI_SLOTS, window, config.tpm.is_some());
        let mut roms = vec![];
        let mut fw_cfg = None;
        let entry = match &config.firmware {
            None => {
                // Direct kernel boot: we play firmware and write the tables.
                regs::write_boot_tables(&mem)?;
                mptable::write(&mem, config.vcpus)?;
                let rsdp = acpi::write(&mem, &blobs)?;
                let cmdline = config.effective_cmdline();
                log::info!("kernel command line: {cmdline}");
                Some(boot::load_linux(
                    &mem,
                    &boot::KernelSpec {
                        kernel: &config.kernel,
                        initrd: config.initrd.as_deref(),
                        cmdline: &cmdline,
                        rsdp: Some(rsdp),
                    },
                    mem_bytes,
                )?)
            }
            Some(fw) => {
                if !kvm.check_extension(Cap::ReadonlyMem) {
                    return Err(Error::Setup("host KVM can't map read-only memory for firmware"));
                }
                roms = load_firmware(&vm, mem.num_regions() as u32, fw)?;
                // Hand firmware the memory map, CPUs and ACPI tables via fw_cfg.
                let mut f = FwCfg::new();
                f.add_item(fw_cfg::NB_CPUS, (config.vcpus as u16).to_le_bytes().to_vec());
                f.add_item(fw_cfg::MAX_CPUS, (config.vcpus as u16).to_le_bytes().to_vec());
                f.add_item(fw_cfg::RAM_SIZE, mem_bytes.to_le_bytes().to_vec());
                f.add_item(fw_cfg::BOOT_MENU, 0u16.to_le_bytes().to_vec());
                let low_end = mem_bytes.min(MMIO_HOLE_START);
                let mut e820 = vec![(0, low_end, E820_RAM)];
                if mem_bytes > MMIO_HOLE_START {
                    e820.push((HIGH_RAM_START, mem_bytes - MMIO_HOLE_START, E820_RAM));
                }
                f.add_file("etc/e820", fw_cfg::e820_file(&e820));
                f.add_file("etc/acpi/rsdp", blobs.rsdp.clone());
                f.add_file("etc/acpi/tables", blobs.tables.clone());
                f.add_file("etc/table-loader", blobs.loader_commands());
                fw_cfg = Some(f);
                None
            }
        };

        let control = Arc::new(VmControl::new().map_err(|e| Error::Io("eventfd", e))?);
        let io_bus = Bus::new();
        let mmio_bus = Bus::new();
        let dev_err = |e: crate::devices::bus::BusError| Error::Device(e.to_string());

        // Legacy devices.
        let serial_irq = eventfd()?;
        vm.register_irqfd(&serial_irq, COM1_IRQ).map_err(Error::Kvm)?;
        let serial = Arc::new(Mutex::new(SerialPort::new(IrqTrigger(serial_irq), serial_out)));
        io_bus.insert(serial.clone() as SharedDevice, COM1_PORT, 8).map_err(dev_err)?;
        // PS/2 keyboard (IRQ 1) and mouse (IRQ 12): edge-triggered ISA lines.
        let edge_irq = |gsi: u32| -> Result<Arc<LevelIrq>> {
            let evt = eventfd()?;
            vm.register_irqfd(&evt, gsi).map_err(Error::Kvm)?;
            Ok(Arc::new(LevelIrq::new(evt)))
        };
        let ps2 = Arc::new(Mutex::new(I8042::new(control.clone(), edge_irq(1)?, edge_irq(12)?)));
        io_bus.insert(ps2.clone(), 0x60, 5).map_err(dev_err)?;
        {
            // Re-signal input the guest missed, and report input flow.
            let ps2 = ps2.clone();
            let control = control.clone();
            std::thread::Builder::new()
                .name("ps2-watchdog".into())
                .spawn(move || {
                    let mut last = crate::devices::ps2::Ps2Stats::default();
                    let mut since = std::time::Instant::now();
                    while !control.should_exit() {
                        std::thread::sleep(std::time::Duration::from_millis(15));
                        ps2.lock().unwrap().tick();
                        if since.elapsed().as_secs() >= 10 {
                            let s = ps2.lock().unwrap().stats();
                            if s.reads != last.reads || s.mouse_packets != last.mouse_packets || s.key_bytes != last.key_bytes {
                                log::info!(
                                    "health: PS/2 – {} key bytes and {} mouse packets in, {} bytes read by the guest, {} re-signalled, {} dropped",
                                    s.key_bytes - last.key_bytes,
                                    s.mouse_packets - last.mouse_packets,
                                    s.reads - last.reads,
                                    s.rescued - last.rescued,
                                    s.dropped - last.dropped
                                );
                            }
                            last = s;
                            since = std::time::Instant::now();
                        }
                    }
                })
                .map_err(|e| Error::Io("starting the PS/2 watchdog", e))?;
        }
        let cmos = Cmos::new(mem_bytes, Box::new(HostClock));
        // RTC interrupts on IRQ 8: Windows' clock tick when there's no HPET.
        spawn_rtc_timer(cmos.rtc(), edge_irq(8)?, control.clone()).map_err(|e| Error::Io("starting the RTC", e))?;
        io_bus.insert(Arc::new(Mutex::new(cmos)), 0x70, 2).map_err(dev_err)?;

        io_bus.insert(Arc::new(Mutex::new(DebugCon::default())), 0x402, 1).map_err(dev_err)?;
        if let Some(f) = fw_cfg {
            io_bus.insert(Arc::new(Mutex::new(f)), fw_cfg::PORT, fw_cfg::LEN).map_err(dev_err)?;
        }

        // ACPI power management, with the SCI as a level-triggered line. Its
        // I/O block is placed by the PIIX4 PM function below.
        let (sci_line, sci_resample) = Self::level_irq(&vm, SCI_IRQ)?;
        let pm = Arc::new(Mutex::new(PowerManagement::new(sci_line.clone(), control.clone())));
        {
            let pm = pm.clone();
            spawn_resampler("sci-resample".into(), sci_resample, sci_line, move || pm.lock().unwrap().sci_pending())
                .map_err(|e| Error::Io("spawning interrupt thread", e))?;
        }

        // PCI: i440FX host bridge, PIIX ISA + PM at 00:01, disks from 00:03.
        let mut root = PciRoot::new(mmio_bus.clone(), PCI_SLOTS, window, control.clone())
            .map_err(|e| Error::Device(e.to_string()))?;
        let pci_err = |e: crate::devices::pci::PciError| Error::Device(e.to_string());
        root.add_function(PCI_SLOT_PIIX, 0, Arc::new(Mutex::new(IsaBridge::new()))).map_err(pci_err)?;
        let pm_fn = PmFunction::new(io_bus.clone(), pm.clone(), PM_BASE);
        root.add_function(PCI_SLOT_PIIX, 3, Arc::new(Mutex::new(pm_fn))).map_err(pci_err)?;
        if let Some(shm) = &config.display {
            let fb = Arc::new(SharedFb::create(shm.as_deref()).map_err(|e| Error::Io("creating the display", e))?);
            // Memory slot after RAM and the two firmware ROMs.
            let slot = mem.num_regions() as u32 + 2;
            let display = BochsDisplay::new(fb, Some((vm.clone(), slot)), window);
            root.add(PCI_SLOT_DISPLAY, Arc::new(Mutex::new(display))).map_err(pci_err)?;
            if let Some(p) = shm {
                log::info!("display shared at {}", p.display());
            }
        }
        if config.sata && !config.disks.is_empty() {
            let slot = PCI_FIRST_DEVICE_SLOT;
            let mut drives = Vec::new();
            for (i, disk) in config.disks.iter().enumerate() {
                let d = Drive::open(&disk.path, disk.read_only, disk.cdrom, i)
                    .map_err(|e| Error::Io("opening disk image", e))?;
                log::info!(
                    "SATA port {i}: {} {}",
                    if disk.cdrom { "DVD" } else { "disk" },
                    disk.path.display()
                );
                drives.push(d);
            }
            let (line, resample) = Self::level_irq(&vm, pci_intx_gsi(slot))?;
            let dev = Arc::new(Mutex::new(Ahci::new(drives, mem.clone(), line.clone())));
            {
                let dev = dev.clone();
                spawn_resampler(format!("pci{slot}-resample"), resample, line, move || {
                    dev.lock().unwrap().interrupt_pending()
                })
                .map_err(|e| Error::Io("spawning interrupt thread", e))?;
            }
            root.add(slot, dev).map_err(pci_err)?;
            log::info!("AHCI SATA controller on PCI 00:{slot:02x}.0");
        }
        let virtio_disks = if config.sata { &[][..] } else { &config.disks[..] };
        for (i, disk) in virtio_disks.iter().enumerate() {
            let slot = PCI_FIRST_DEVICE_SLOT + i as u8;
            let mut blk = Block::open(&disk.path, disk.read_only || disk.cdrom)
                .map_err(|e| Error::Io("opening disk image", e))?;
            if disk.cdrom {
                blk = blk.with_block_size(2048);
            }
            let (line, resample) = Self::level_irq(&vm, pci_intx_gsi(slot))?;
            // Interrupt::signal raises the line; the resampler re-raises it
            // after EOI for as long as ISR is still set.
            let interrupt = Interrupt::new_level(line.clone());
            let dev = Arc::new(Mutex::new(VirtioPci::new(Box::new(blk), mem.clone(), interrupt)));
            {
                let dev = dev.clone();
                spawn_resampler(format!("pci{slot}-resample"), resample, line, move || {
                    dev.lock().unwrap().interrupt_pending()
                })
                .map_err(|e| Error::Io("spawning interrupt thread", e))?;
            }
            root.add(slot, dev).map_err(pci_err)?;
            log::info!("{} {} on PCI 00:{slot:02x}.0", if disk.cdrom { "CD" } else { "disk" }, disk.path.display());
        }
        io_bus.insert(Arc::new(Mutex::new(root)), PCI_CONFIG_PORT as u64, 8).map_err(dev_err)?;

        if let Some(dir) = &config.tpm {
            let swtpm = Swtpm::spawn(dir).map_err(|e| Error::Io("starting the TPM (swtpm)", e))?;
            let tpm = Arc::new(Mutex::new(TpmCrb::new(Box::new(swtpm))));
            mmio_bus.insert(tpm, TPM_CRB_BASE, TPM_CRB_SIZE).map_err(dev_err)?;
        }

        // vCPUs.
        let supported = kvm.get_supported_cpuid(kvm_bindings::KVM_MAX_CPUID_ENTRIES).map_err(Error::Kvm)?;
        if config.hyperv {
            log::info!("presenting Hyper-V enlightenments (reference TSC, relaxed timing, APIC MSRs)");
        }
        let mut vcpus = Vec::new();
        for id in 0..config.vcpus {
            let fd = vm.create_vcpu(id as u64).map_err(Error::Kvm)?;
            let v = Vcpu::new(id, fd, io_bus.clone(), mmio_bus.clone(), control.clone());
            match entry {
                Some(entry) => v.configure(&supported, config.vcpus, entry)?,
                None => v.configure_firmware(&supported, config.vcpus, config.hyperv)?,
            }
            vcpus.push(v);
        }

        Ok(Self { _kvm: kvm, _vm: vm, _mem: mem, control, serial, pm, ps2, vcpus, threads: vec![], _roms: roms })
    }

    /// A level-triggered line on `gsi`: (line to raise, resample eventfd).
    fn level_irq(vm: &VmFd, gsi: u32) -> Result<(Arc<LevelIrq>, EventFd)> {
        let trigger = eventfd()?;
        let resample = eventfd()?;
        vm.register_irqfd_with_resample(&trigger, &resample, gsi).map_err(Error::Kvm)?;
        Ok((Arc::new(LevelIrq::new(trigger)), resample))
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

    /// Press the virtual power button. Returns false if the guest has no
    /// ACPI driver listening (e.g. still in early boot).
    pub fn power_button(&self) -> bool {
        self.pm.lock().unwrap().press_power_button()
    }

    /// The PS/2 controller, for feeding host keyboard and mouse input.
    pub fn input_handle(&self) -> Arc<Mutex<I8042>> {
        self.ps2.clone()
    }

    /// A handle that can press the power button from another thread.
    pub fn power_button_handle(&self) -> Arc<Mutex<PowerManagement>> {
        self.pm.clone()
    }

    pub fn start(&mut self) -> Result<()> {
        crate::vcpu::install_kick_handler();
        for vcpu in self.vcpus.drain(..) {
            let name = format!("vcpu{}", vcpu.id);
            let h = std::thread::Builder::new()
                .name(name)
                .spawn(move || vcpu.run())
                .map_err(|e| Error::Io("spawning vCPU thread", e))?;
            self.threads.push(h);
        }
        // Every 10 s, kick each vCPU out of the guest for a one-line report.
        use std::os::unix::thread::JoinHandleExt;
        let threads: Vec<libc::pthread_t> = self.threads.iter().map(|h| h.as_pthread_t()).collect();
        let control = self.control.clone();
        std::thread::Builder::new()
            .name("health".into())
            .spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(10));
                if control.should_exit() {
                    return;
                }
                for t in &threads {
                    // SAFETY: the vCPU threads outlive this loop (the process
                    // exits when the VM stops).
                    unsafe {
                        libc::pthread_kill(*t, crate::vcpu::kick_signal());
                    }
                }
            })
            .map_err(|e| Error::Io("spawning health thread", e))?;
        Ok(())
    }

    /// Block until the guest resets, powers off, or the host stops it.
    ///
    /// vCPU threads still inside KVM_RUN are not joined; exiting the
    /// process tears them down.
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
    fn explicit_cmdline_wins() {
        let c = VmConfig {
            cmdline: Some("console=hvc0".into()),
            extra_cmdline: Some("quiet".into()),
            ..Default::default()
        };
        assert_eq!(c.effective_cmdline(), "console=hvc0");
    }

    #[test]
    fn extra_cmdline_is_appended_after_defaults() {
        let c = VmConfig { extra_cmdline: Some(" root=/dev/vda rw ".into()), ..Default::default() };
        assert_eq!(c.effective_cmdline(), "console=ttyS0 root=/dev/vda rw");
    }

    #[test]
    fn validation() {
        assert!(VmConfig { vcpus: 0, ..Default::default() }.validate().is_err());
        assert!(VmConfig { vcpus: 33, ..Default::default() }.validate().is_err());
        assert!(VmConfig { mem_mib: 64, ..Default::default() }.validate().is_err());
        let disks = (0..14).map(|i| DiskConfig { path: format!("{i}").into(), ..Default::default() }).collect();
        assert!(VmConfig { disks, ..Default::default() }.validate().is_err());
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
