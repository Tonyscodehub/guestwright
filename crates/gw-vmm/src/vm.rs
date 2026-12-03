//! Assemble a VM: KVM objects, guest memory, firmware tables, devices, vCPUs.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use kvm_bindings::{kvm_pit_config, kvm_userspace_memory_region, KVM_PIT_SPEAKER_DUMMY};
use kvm_ioctls::{Cap, Kvm, VmFd};
use vm_memory::{
    Address, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion, GuestRegionMmap, MmapRegion,
};
use vmm_sys_util::eventfd::EventFd;

use crate::devices::bus::{Bus, SharedDevice};
use crate::devices::display::{BochsDisplay, SharedFb};
use crate::devices::fw_cfg::{self, DebugCon, FwCfg};
use crate::devices::irq::{spawn_resampler, LevelIrq};
use crate::devices::legacy::{spawn_rtc_timer, Cmos, HostClock, IrqTrigger, SerialPort};
use crate::devices::pci::ahci::{Ahci, Drive};
use crate::devices::pci::e1000::E1000;
use crate::devices::pci::piix::{IsaBridge, PmFunction};
use crate::devices::pci::q35::{self, Apm, Ecam, Lpc, Mch, SmiRegs, SmiState, SmramState};
use crate::devices::pci::virtio::VirtioPci;
use crate::devices::pci::PciRoot;
use crate::devices::pflash::{KvmMapper, Pflash};
use crate::devices::pm::PowerManagement;
use crate::devices::ps2::I8042;
use crate::devices::tpm::{Swtpm, TpmCrb};
use crate::devices::usb::tablet::{SharedTablet, Tablet};
use crate::devices::usb::uhci::Uhci;
use crate::devices::virtio::{block::Block, Interrupt};
use crate::layout::*;
use crate::vcpu::{Vcpu, VcpuSet, VcpuSignals};
use crate::x86::{boot, mptable, regs};
use crate::{acpi, Error, Result, VmControl};

const COM1_PORT: u64 = 0x3f8;
const COM1_IRQ: u32 = 4;
const COM2_PORT: u64 = 0x2f8;
const COM2_IRQ: u32 = 3;

/// The agent's serial output, a write at a time, to whoever listens.
struct ChannelWriter(std::sync::mpsc::Sender<Vec<u8>>);

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = self.0.send(buf.to_vec());
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// COM2 and what the guest writes to it.
pub type AgentPort = (Arc<Mutex<SerialDevice>>, std::sync::mpsc::Receiver<Vec<u8>>);

#[derive(Debug, Clone, Default)]
pub struct DiskConfig {
    /// Empty for a DVD drive with no disc in it (SATA only).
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
    /// A USB controller with a tablet (absolute pointer) plugged in.
    pub usb_tablet: bool,
    /// An Intel e1000 network card with this MAC address, on passt.
    pub net: Option<[u8; 6]>,
    /// Let the guest reach any service on this computer (otherwise only
    /// Samba, DNS and the Guest Tools' link: see `net::HostGuard`).
    pub reach_host: bool,
    /// A second serial port (COM2) for the guest agent; its bytes are
    /// handed out by `Vm::take_agent_port`.
    pub agent: bool,
    /// Shared memory for the guest (an IVSHMEM device, Q35 only): the file
    /// to back it with, and its size (a power of two).
    pub shm: Option<(PathBuf, usize)>,
    /// The machine's UUID (SMBIOS); keep it the same for a given VM.
    pub uuid: [u8; 16],
    /// The chipset: the 440FX PC, or Q35 (needed for SMM).
    pub machine: Machine,
    /// System Management Mode (Q35 and firmware only): SMRAM (TSEG) hidden
    /// from the guest OS, and the UEFI variable store only writable from SMM.
    /// This is what OVMF's Secure Boot build needs.
    pub smm: bool,
    /// Add a display. `Some(None)`: a display nobody is watching;
    /// `Some(Some(path))`: share its framebuffer through that file.
    pub display: Option<Option<PathBuf>>,
    /// The guest's screen size: the display describes a monitor this big,
    /// and the firmware (and so Windows) boots at it.
    pub screen: (u32, u32),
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
            usb_tablet: false,
            net: None,
            reach_host: false,
            machine: Machine::Pc,
            smm: false,
            uuid: [0; 16],
            agent: false,
            shm: None,
            screen: (1280, 800),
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
        if self.smm && (self.machine != Machine::Q35 || self.firmware.is_none()) {
            return Err(Error::Setup("SMM needs the Q35 chipset and UEFI firmware"));
        }
        if self.sata {
            if self.disks.len() > crate::devices::pci::ahci::MAX_PORTS {
                return Err(Error::Setup("a SATA controller takes at most 6 drives"));
            }
        } else if self.disks.len() + self.net.is_some() as usize
            > (PCI_SLOTS - PCI_FIRST_DEVICE_SLOT) as usize - 1
        {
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
        if let Some(extra) = self
            .extra_cmdline
            .as_deref()
            .filter(|e| !e.trim().is_empty())
        {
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
    tablet: Option<SharedTablet>,
    vcpus: Vec<Vcpu>,
    vcpu_set: Arc<VcpuSet>,
    agent_port: Option<AgentPort>,
    sata: Option<Arc<Mutex<Ahci>>>,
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
fn map_rom(vm: &VmFd, slots: &[u32], gpa: u64, data: &[u8]) -> Result<Rom> {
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
        return Err(Error::Io(
            "mapping firmware",
            std::io::Error::last_os_error(),
        ));
    }
    let rom = Rom { ptr, len };
    // SAFETY: the mapping is `len` ≥ data.len() bytes and exclusively ours.
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len()) };
    for &slot in slots {
        let region = kvm_userspace_memory_region {
            slot,
            flags: kvm_bindings::KVM_MEM_READONLY,
            guest_phys_addr: gpa,
            memory_size: len as u64,
            userspace_addr: ptr as u64,
        };
        // SAFETY: the mapping outlives the VM (Rom is dropped after the VM fd).
        unsafe { vm.set_user_memory_region(region) }.map_err(Error::Kvm)?;
    }
    Ok(rom)
}

/// Load OVMF the way QEMU lays out split pflash: code at the very top of the
/// 4 GiB space, the variable store (a flash chip, saved to its file)
/// immediately below it.
fn load_firmware(
    vm: &Arc<VmFd>,
    first_slot: u32,
    fw: &Firmware,
    smm: bool,
) -> Result<(Vec<Rom>, Arc<Mutex<Pflash>>, u64)> {
    // With SMM, firmware is also mapped in the SMM address space.
    let both = |slot: u32| {
        if smm {
            vec![slot, slot | SMM_AS]
        } else {
            vec![slot]
        }
    };
    let code = std::fs::read(&fw.code).map_err(|e| Error::Io("reading UEFI firmware", e))?;
    let mut flash =
        Pflash::open(&fw.vars).map_err(|e| Error::Io("opening the UEFI variable store", e))?;
    if code.len() % 4096 != 0 || code.len() + flash.len() > 16 << 20 {
        return Err(Error::Setup("UEFI firmware files have unexpected sizes"));
    }
    let code_base = (1u64 << 32) - code.len() as u64;
    let vars_base = code_base - flash.len() as u64;
    log::info!(
        "UEFI firmware: code {} at {code_base:#x}, variables {} at {vars_base:#x} (saved)",
        fw.code.display(),
        fw.vars.display()
    );
    if smm {
        flash.set_secure(true);
    }
    let mapper = KvmMapper {
        vm: vm.clone(),
        slots: both(first_slot + 1),
        gpa: vars_base,
        host: flash.host_addr(),
        len: flash.len() as u64,
    };
    mapper.apply(true).map_err(Error::Kvm)?;
    flash.set_mapper(Box::new(mapper));
    let roms = vec![map_rom(vm, &both(first_slot), code_base, &code)?];
    Ok((roms, Arc::new(Mutex::new(flash)), vars_base))
}

/// Where the shared memory device goes (Q35's bus has room).
const SHM_PCI_SLOT: u8 = 0x10;

/// TSEG's slot in the normal address space: present while TSEG is open,
/// gone (so reads float and writes vanish) once firmware closes it.
struct TsegSlot {
    vm: Arc<VmFd>,
    slot: u32,
    base: u64,
    size: u64,
    host: u64,
    /// Whether the slot is there now (KVM refuses to remove it twice).
    visible: std::sync::atomic::AtomicBool,
}

impl TsegSlot {
    fn set(&self, visible: bool) -> Result<()> {
        let r = kvm_userspace_memory_region {
            slot: self.slot,
            flags: 0,
            guest_phys_addr: self.base,
            memory_size: if visible { self.size } else { 0 },
            userspace_addr: self.host,
        };
        // SAFETY: part of guest RAM, which outlives the VM fd.
        unsafe { self.vm.set_user_memory_region(r) }.map_err(Error::Kvm)
    }

    fn apply(&self, s: SmramState) {
        // Before firmware sets it up the size field reads as 1 MiB: only
        // complain about a TSEG that's actually in use.
        if s.tseg_closed && s.tseg_mb != q35::TSEG_MB {
            log::warn!(
                "SMM: firmware chose a {} MiB TSEG; only {} MiB is supported",
                s.tseg_mb,
                q35::TSEG_MB
            );
        }
        let want = !s.tseg_closed;
        if self.visible.load(std::sync::atomic::Ordering::SeqCst) == want {
            if s.locked {
                log::info!(
                    "SMM: TSEG {} and locked",
                    if s.tseg_closed { "closed" } else { "open" }
                );
            }
            return;
        }
        match self.set(want).inspect(|_| {
            self.visible
                .store(want, std::sync::atomic::Ordering::SeqCst)
        }) {
            Ok(()) => log::info!(
                "SMM: TSEG {}{}",
                if s.tseg_closed { "closed" } else { "open" },
                if s.locked { " and locked" } else { "" }
            ),
            Err(e) => log::error!("SMM: changing TSEG's mapping failed: {e}"),
        }
    }
}

/// A view of guest RAM without TSEG (low RAM cut off at `tseg_base`),
/// sharing the same host memory.
fn dma_view(mem: &GuestMemoryMmap, tseg_base: u64) -> Result<GuestMemoryMmap> {
    let mut regions = vec![];
    for (i, r) in mem.iter().enumerate() {
        let len = if i == 0 {
            tseg_base as usize
        } else {
            r.len() as usize
        };
        // SAFETY: a sub-range of a mapping `mem` owns; the view doesn't own
        // it (no unmap on drop), and the Vm keeps `mem` alive for longer.
        let m = unsafe {
            MmapRegion::<()>::build_raw(
                r.as_ptr(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            )
        }
        .map_err(|e| Error::Memory(e.to_string()))?;
        regions
            .push(GuestRegionMmap::new(m, r.start_addr()).ok_or(Error::Setup("DMA view of RAM"))?);
    }
    GuestMemoryMmap::from_regions(regions).map_err(|e| Error::Memory(e.to_string()))
}

/// Memory slots in KVM's second address space are what a vCPU sees in SMM.
const SMM_AS: u32 = 1 << 16;

fn eventfd() -> Result<EventFd> {
    EventFd::new(0).map_err(|e| Error::Io("eventfd", e))
}

impl Vm {
    pub fn new(config: &VmConfig, serial_out: Box<dyn Write + Send>) -> Result<Self> {
        config.validate()?;
        let kvm = Kvm::new().map_err(|e| match e.errno() {
            libc::ENOENT => Error::Setup(
                "KVM isn't available on this host (/dev/kvm is missing) – run `guestwright check`",
            ),
            libc::EACCES => Error::Setup(
                "no permission to use /dev/kvm – add yourself to the kvm group and log in again",
            ),
            _ => Error::Kvm(e),
        })?;
        for cap in [
            Cap::Irqchip,
            Cap::UserMemory,
            Cap::SetTssAddr,
            Cap::Irqfd,
            Cap::Pit2,
            Cap::IrqfdResample,
        ] {
            if !kvm.check_extension(cap) {
                return Err(Error::Setup("host KVM lacks a required capability"));
            }
        }
        let vm = Arc::new(kvm.create_vm().map_err(Error::Kvm)?);
        vm.set_tss_address(KVM_TSS_ADDRESS as usize)
            .map_err(Error::Kvm)?;
        vm.set_identity_map_address(KVM_IDENTITY_MAP_ADDRESS)
            .map_err(Error::Kvm)?;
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
        if config.smm
            && (!kvm.check_extension(Cap::X86Smm)
                || kvm.check_extension_raw(
                    kvm_bindings::KVM_CAP_MULTI_ADDRESS_SPACE as libc::c_ulong,
                ) < 2)
        {
            return Err(Error::Setup(
                "host KVM can't emulate System Management Mode (needed for Secure Boot); turn Secure Boot off in Settings",
            ));
        }
        // With SMM, the top TSEG_MB of low RAM (TSEG) gets a slot of its own
        // in the normal address space, so it can vanish when firmware closes
        // it; KVM can't resize a slot, so low RAM's slot stops short of it.
        let tseg_size = (q35::TSEG_MB as u64) << 20;
        let tseg_base = match mem.iter().next() {
            Some(low) if config.smm => {
                if low.len() < 4 * tseg_size {
                    return Err(Error::Setup("too little memory for SMM"));
                }
                Some(low.len() - tseg_size)
            }
            _ => None,
        };
        for (slot, region) in mem.iter().enumerate() {
            let r = kvm_userspace_memory_region {
                slot: slot as u32,
                flags: 0,
                guest_phys_addr: region.start_addr().raw_value(),
                memory_size: region.len(),
                userspace_addr: region.as_ptr() as u64,
            };
            let normal = match tseg_base {
                Some(base) if slot == 0 => kvm_userspace_memory_region {
                    memory_size: base,
                    ..r
                },
                _ => r,
            };
            // SAFETY: the region is a live mmap owned by `mem`, which the Vm
            // keeps alive for as long as the VM fd exists.
            unsafe { vm.set_user_memory_region(normal) }.map_err(Error::Kvm)?;
            if config.smm {
                // SMM sees all of RAM, TSEG included, always.
                // SAFETY: as above.
                unsafe {
                    vm.set_user_memory_region(kvm_userspace_memory_region {
                        slot: slot as u32 | SMM_AS,
                        ..r
                    })
                }
                .map_err(Error::Kvm)?;
            }
        }
        // What devices may reach with DMA: all of RAM except TSEG, so a guest
        // can't have a disk or network card write into SMRAM for it.
        let dma_mem = match tseg_base {
            Some(base) => dma_view(&mem, base)?,
            None => mem.clone(),
        };
        let tseg = if let Some(base) = tseg_base {
            let host = mem.iter().next().map(|r| r.as_ptr() as u64).unwrap_or(0);
            let t = TsegSlot {
                vm: vm.clone(),
                slot: mem.num_regions() as u32 + 3,
                base,
                size: tseg_size,
                host: host + base,
                visible: std::sync::atomic::AtomicBool::new(false),
            };
            t.set(true)?;
            log::info!("SMM: TSEG {} MiB at {base:#x}", q35::TSEG_MB);
            Some(t)
        } else {
            None
        };

        let q35 = config.machine == Machine::Q35;
        let (window, pci_slots) = if q35 {
            ((pci_window(mem_bytes).0, q35::ECAM_BASE), Q35_PCI_SLOTS)
        } else {
            (pci_window(mem_bytes), PCI_SLOTS)
        };
        let blobs = acpi::build_blobs_for(
            config.vcpus,
            pci_slots,
            window,
            config.tpm.is_some(),
            q35.then_some(q35::ECAM_BASE),
            config.agent,
        );
        let mut roms = vec![];
        let mut vars_flash = None;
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
                    return Err(Error::Setup(
                        "host KVM can't map read-only memory for firmware",
                    ));
                }
                let (r, flash, base) =
                    load_firmware(&vm, mem.num_regions() as u32, fw, config.smm)?;
                roms = r;
                vars_flash = Some((flash, base));
                // Hand firmware the memory map, CPUs and ACPI tables via fw_cfg.
                let mut f = FwCfg::new();
                f.add_item(
                    fw_cfg::NB_CPUS,
                    (config.vcpus as u16).to_le_bytes().to_vec(),
                );
                f.add_item(
                    fw_cfg::MAX_CPUS,
                    (config.vcpus as u16).to_le_bytes().to_vec(),
                );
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
                // SMBIOS: system maker and model, the processor, the memory.
                let mut host = kvm
                    .get_supported_cpuid(kvm_bindings::KVM_MAX_CPUID_ENTRIES)
                    .map_err(Error::Kvm)?;
                crate::x86::cpuid::ensure_brand(&mut host);
                let (cpu_vendor, cpu_brand, cpu_id, cpu_mhz) =
                    crate::smbios::cpu_details(host.as_slice());
                let tables = crate::smbios::tables(&crate::smbios::SmbiosInfo {
                    uuid: config.uuid,
                    vcpus: config.vcpus,
                    cpu_vendor,
                    cpu_brand,
                    cpu_id,
                    cpu_mhz,
                    ram: e820.iter().map(|e| (e.0, e.1)).collect(),
                });
                f.add_file(
                    "etc/smbios/smbios-anchor",
                    crate::smbios::anchor(tables.len()),
                );
                f.add_file("etc/smbios/smbios-tables", tables);
                if config.smm {
                    // SMI feature negotiation. We always broadcast SMIs to every
                    // vCPU (what OVMF asks for), so the answer is always yes.
                    f.add_file("etc/smi/supported-features", 1u64.to_le_bytes().to_vec());
                    f.add_file("etc/smi/requested-features", 1u64.to_le_bytes().to_vec());
                    f.add_file("etc/smi/features-ok", vec![1]);
                }
                fw_cfg = Some(f);
                None
            }
        };

        let control = Arc::new(VmControl::new().map_err(|e| Error::Io("eventfd", e))?);
        let vcpu_set = Arc::new(VcpuSet {
            signals: (0..config.vcpus)
                .map(|_| Arc::new(VcpuSignals::default()))
                .collect(),
            ..Default::default()
        });
        let io_bus = Bus::new();
        let mmio_bus = Bus::new();
        let dev_err = |e: crate::devices::bus::BusError| Error::Device(e.to_string());
        if let Some((flash, base)) = vars_flash.take() {
            let len = flash.lock().unwrap().len() as u64;
            mmio_bus.insert(flash, base, len).map_err(dev_err)?;
        }

        // Legacy devices.
        let serial_irq = eventfd()?;
        vm.register_irqfd(&serial_irq, COM1_IRQ)
            .map_err(Error::Kvm)?;
        let serial = Arc::new(Mutex::new(SerialPort::new(
            IrqTrigger(serial_irq),
            serial_out,
        )));
        io_bus
            .insert(serial.clone() as SharedDevice, COM1_PORT, 8)
            .map_err(dev_err)?;
        let agent_port = if config.agent {
            let irq = eventfd()?;
            vm.register_irqfd(&irq, COM2_IRQ).map_err(Error::Kvm)?;
            let (tx, rx) = std::sync::mpsc::channel();
            let out: Box<dyn Write + Send> = Box::new(ChannelWriter(tx));
            let port = Arc::new(Mutex::new(SerialPort::new(IrqTrigger(irq), out)));
            io_bus
                .insert(port.clone() as SharedDevice, COM2_PORT, 8)
                .map_err(dev_err)?;
            Some((port, rx))
        } else {
            None
        };
        // PS/2 keyboard (IRQ 1) and mouse (IRQ 12): edge-triggered ISA lines.
        let edge_irq = |gsi: u32| -> Result<Arc<LevelIrq>> {
            let evt = eventfd()?;
            vm.register_irqfd(&evt, gsi).map_err(Error::Kvm)?;
            Ok(Arc::new(LevelIrq::new(evt)))
        };
        let ps2 = Arc::new(Mutex::new(I8042::new(
            control.clone(),
            edge_irq(1)?,
            edge_irq(12)?,
        )));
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
        spawn_rtc_timer(cmos.rtc(), edge_irq(8)?, control.clone())
            .map_err(|e| Error::Io("starting the RTC", e))?;
        io_bus
            .insert(Arc::new(Mutex::new(cmos)), 0x70, 2)
            .map_err(dev_err)?;

        io_bus
            .insert(Arc::new(Mutex::new(DebugCon::default())), 0x402, 1)
            .map_err(dev_err)?;
        if let Some(f) = fw_cfg {
            io_bus
                .insert(Arc::new(Mutex::new(f)), fw_cfg::PORT, fw_cfg::LEN)
                .map_err(dev_err)?;
        }

        // ACPI power management, with the SCI as a level-triggered line. Its
        // I/O block is placed by the PIIX4 PM function below.
        let (sci_line, sci_resample) = Self::level_irq(&vm, SCI_IRQ)?;
        let pm = Arc::new(Mutex::new(PowerManagement::new(
            sci_line.clone(),
            control.clone(),
        )));
        {
            let pm = pm.clone();
            spawn_resampler("sci-resample".into(), sci_resample, sci_line, move || {
                pm.lock().unwrap().sci_pending()
            })
            .map_err(|e| Error::Io("spawning interrupt thread", e))?;
        }

        let pci_err = |e: crate::devices::pci::PciError| Error::Device(e.to_string());
        let mut root = if q35 {
            // Q35: MCH at 00:00, ICH9 LPC at 00:1f, the PM block where OVMF
            // puts it, and the SMI registers.
            let mut mch = Mch::new();
            if let Some(t) = tseg {
                mch.set_hook(Box::new(move |s: SmramState| t.apply(s)));
            }
            let mut root = PciRoot::with_host(
                mmio_bus.clone(),
                pci_slots,
                window,
                control.clone(),
                Arc::new(Mutex::new(mch)),
            )
            .map_err(pci_err)?;
            let smi = SmiState::new(vcpu_set.clone());
            root.add_function(
                Q35_SLOT_LPC,
                0,
                Arc::new(Mutex::new(Lpc::new(PM_BASE, Some(smi.clone())))),
            )
            .map_err(pci_err)?;
            io_bus
                .insert(pm.clone(), PM_BASE as u64, PM_LEN as u64)
                .map_err(dev_err)?;
            io_bus
                .insert(Arc::new(Mutex::new(Apm(smi.clone()))), APM_PORT as u64, 2)
                .map_err(dev_err)?;
            io_bus
                .insert(
                    Arc::new(Mutex::new(SmiRegs(smi))),
                    (PM_BASE + SMI_EN_OFFSET) as u64,
                    8,
                )
                .map_err(dev_err)?;
            log::info!("chipset: Q35{}", if config.smm { " with SMM" } else { "" });
            root
        } else {
            // PC: i440FX host bridge, PIIX ISA + PM at 00:01.
            let mut root = PciRoot::new(mmio_bus.clone(), pci_slots, window, control.clone())
                .map_err(pci_err)?;
            root.add_function(PCI_SLOT_PIIX, 0, Arc::new(Mutex::new(IsaBridge::new())))
                .map_err(pci_err)?;
            let pm_fn = PmFunction::new(io_bus.clone(), pm.clone(), PM_BASE);
            root.add_function(PCI_SLOT_PIIX, 3, Arc::new(Mutex::new(pm_fn)))
                .map_err(pci_err)?;
            root
        };
        let (usb_slot, usb_fn) = if q35 {
            (Q35_SLOT_USB, 0)
        } else {
            (PCI_SLOT_PIIX, 2)
        };
        let mut tablet = None;
        if config.usb_tablet {
            let gsi = pci_intx_gsi(usb_slot);
            let (line, resample) = Self::level_irq(&vm, gsi)?;
            let state = SharedTablet::default();
            let mut uhci = Uhci::new(dma_mem.clone(), line.clone());
            uhci.attach(0, Box::new(Tablet::new(state.clone())));
            let uhci = Arc::new(Mutex::new(uhci));
            {
                let dev = uhci.clone();
                spawn_resampler("usb-resample".into(), resample, line, move || {
                    dev.lock().unwrap().interrupt_pending()
                })
                .map_err(|e| Error::Io("spawning interrupt thread", e))?;
            }
            root.add_function(usb_slot, usb_fn, uhci.clone())
                .map_err(pci_err)?;
            tablet = Some((uhci, state));
            log::info!("USB (UHCI) on PCI 00:{usb_slot:02x}.{usb_fn} with a tablet on port 1");
        }
        let mut shared_fb = None;
        let mut sata = None;
        if let Some(shm) = &config.display {
            let fb = Arc::new(
                SharedFb::create(shm.as_deref())
                    .map_err(|e| Error::Io("creating the display", e))?,
            );
            shared_fb = Some(fb.clone());
            // Memory slot after RAM and the two firmware ROMs.
            let slot = mem.num_regions() as u32 + 2;
            let display = BochsDisplay::new(fb, Some((vm.clone(), slot)), window, config.screen);
            let (w, h) = gw_core::display::fit_screen(config.screen);
            log::info!("display: a {w}×{h} monitor (as the guest is told)");
            root.add(PCI_SLOT_DISPLAY, Arc::new(Mutex::new(display)))
                .map_err(pci_err)?;
            if let Some(p) = shm {
                log::info!("display shared at {}", p.display());
            }
        }
        if config.sata && !config.disks.is_empty() {
            let slot = PCI_FIRST_DEVICE_SLOT;
            let mut drives = Vec::new();
            for (i, disk) in config.disks.iter().enumerate() {
                let d = if disk.cdrom && disk.path.as_os_str().is_empty() {
                    log::info!("SATA port {i}: DVD (empty)");
                    Drive::empty_dvd(i)
                } else {
                    log::info!(
                        "SATA port {i}: {} {}",
                        if disk.cdrom { "DVD" } else { "disk" },
                        disk.path.display()
                    );
                    Drive::open(&disk.path, disk.read_only, disk.cdrom, i)
                        .map_err(|e| Error::Io("opening disk image", e))?
                };
                drives.push(d);
            }
            let (line, resample) = Self::level_irq(&vm, pci_intx_gsi(slot))?;
            let dev = Arc::new(Mutex::new(Ahci::new(drives, dma_mem.clone(), line.clone())));
            // Disk I/O off the vCPUs: see `Outcome::Io`.
            Ahci::start_worker(&dev);
            {
                let dev = dev.clone();
                spawn_resampler(format!("pci{slot}-resample"), resample, line, move || {
                    dev.lock().unwrap().interrupt_pending()
                })
                .map_err(|e| Error::Io("spawning interrupt thread", e))?;
            }
            sata = Some(dev.clone());
            root.add(slot, dev).map_err(pci_err)?;
            log::info!("AHCI SATA controller on PCI 00:{slot:02x}.0");
        }
        let virtio_disks: Vec<&DiskConfig> = if config.sata {
            vec![]
        } else {
            config
                .disks
                .iter()
                .filter(|d| !d.path.as_os_str().is_empty())
                .collect()
        };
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
            let dev = Arc::new(Mutex::new(VirtioPci::new(
                Box::new(blk),
                dma_mem.clone(),
                interrupt,
            )));
            {
                let dev = dev.clone();
                spawn_resampler(format!("pci{slot}-resample"), resample, line, move || {
                    dev.lock().unwrap().interrupt_pending()
                })
                .map_err(|e| Error::Io("spawning interrupt thread", e))?;
            }
            root.add(slot, dev).map_err(pci_err)?;
            log::info!(
                "{} {} on PCI 00:{slot:02x}.0",
                if disk.cdrom { "CD" } else { "disk" },
                disk.path.display()
            );
        }
        // The network card goes in the first slot after the disks.
        if let Some(mac) = config.net {
            let slot = PCI_FIRST_DEVICE_SLOT
                + if config.sata {
                    (!config.disks.is_empty()) as u8
                } else {
                    virtio_disks.len() as u8
                };
            let (line, resample) = Self::level_irq(&vm, pci_intx_gsi(slot))?;
            let nic = Arc::new(Mutex::new(E1000::new(mac, dma_mem.clone(), line.clone())));
            {
                let dev = nic.clone();
                spawn_resampler(format!("pci{slot}-resample"), resample, line, move || {
                    dev.lock().unwrap().interrupt_pending()
                })
                .map_err(|e| Error::Io("spawning interrupt thread", e))?;
            }
            let rx = nic.clone();
            let down = nic.clone();
            if config.reach_host {
                log::info!("network: the guest may reach any service on this computer");
            }
            match crate::devices::net::Passt::spawn(
                Arc::new(crate::devices::net::HostGuard::new(config.reach_host)),
                move |frame| rx.lock().unwrap().receive(frame),
                move || down.lock().unwrap().set_link(false),
            ) {
                Ok(p) => nic.lock().unwrap().connect(Box::new(p)),
                // The card is still there, with its cable unplugged.
                Err(e) => log::warn!("network: {e}; the network card has no connection"),
            }
            Self::spawn_net_health(nic.clone(), control.clone())?;
            root.add(slot, nic).map_err(pci_err)?;
            let m = mac.map(|b| format!("{b:02x}")).join(":");
            log::info!("network card (Intel e1000, MAC {m}) on PCI 00:{slot:02x}.0");
        }
        if let (Some((path, size)), true) = (&config.shm, q35) {
            match crate::devices::ivshmem::SharedMem::create(Some(path), *size) {
                Ok(m) => {
                    let slot = mem.num_regions() as u32 + 4;
                    let dev = crate::devices::ivshmem::Ivshmem::new(
                        Arc::new(m),
                        Some((vm.clone(), slot)),
                        window,
                    );
                    root.add(SHM_PCI_SLOT, Arc::new(Mutex::new(dev)))
                        .map_err(pci_err)?;
                    log::info!(
                        "shared memory ({} MiB, IVSHMEM) on PCI 00:{SHM_PCI_SLOT:02x}.0, file {}",
                        size >> 20,
                        path.display()
                    );
                }
                Err(e) => {
                    log::warn!("shared memory: {e}; seamless windows will use the screen instead")
                }
            }
        }
        let tablet = match tablet {
            Some((uhci, state)) => {
                // Let the Manager know when the guest is reading the tablet.
                let st = state.clone();
                let fb = shared_fb.clone();
                let report = move || {
                    if let Some(fb) = &fb {
                        let on = st.lock().unwrap().in_use();
                        fb.set_pointer_flags(if on {
                            gw_core::display::POINTER_ABSOLUTE
                        } else {
                            0
                        });
                    }
                };
                Self::spawn_usb_frames(uhci, control.clone(), report)?;
                Some(state)
            }
            None => None,
        };
        root.attach_io(&io_bus).map_err(pci_err)?;
        let root = Arc::new(Mutex::new(root));
        io_bus
            .insert(root.clone(), PCI_CONFIG_PORT as u64, 8)
            .map_err(dev_err)?;
        if q35 {
            mmio_bus
                .insert(
                    Arc::new(Mutex::new(Ecam { root })),
                    q35::ECAM_BASE,
                    q35::ECAM_SIZE,
                )
                .map_err(dev_err)?;
        }

        if let Some(dir) = &config.tpm {
            let swtpm = Swtpm::spawn(dir).map_err(|e| Error::Io("starting the TPM (swtpm)", e))?;
            let tpm = Arc::new(Mutex::new(TpmCrb::new(Box::new(swtpm))));
            mmio_bus
                .insert(tpm, TPM_CRB_BASE, TPM_CRB_SIZE)
                .map_err(dev_err)?;
        }

        // vCPUs.
        let mut supported = kvm
            .get_supported_cpuid(kvm_bindings::KVM_MAX_CPUID_ENTRIES)
            .map_err(Error::Kvm)?;
        crate::x86::cpuid::ensure_brand(&mut supported);
        let (vendor, brand, _, _) = crate::smbios::cpu_details(supported.as_slice());
        log::info!("processor: {brand} ({vendor}), {} vCPUs", config.vcpus);
        if config.hyperv {
            log::info!(
                "presenting Hyper-V enlightenments (reference TSC, relaxed timing, APIC MSRs)"
            );
        }
        let mut vcpus = Vec::new();
        for id in 0..config.vcpus {
            let fd = vm.create_vcpu(id as u64).map_err(Error::Kvm)?;
            let v = Vcpu::new(
                id,
                fd,
                io_bus.clone(),
                mmio_bus.clone(),
                control.clone(),
                vcpu_set.signals[id as usize].clone(),
            );
            match entry {
                Some(entry) => v.configure(&supported, config.vcpus, entry)?,
                None => v.configure_firmware(&supported, config.vcpus, config.hyperv)?,
            }
            vcpus.push(v);
        }

        Ok(Self {
            _kvm: kvm,
            _vm: vm,
            _mem: mem,
            control,
            serial,
            pm,
            ps2,
            tablet,
            vcpus,
            vcpu_set,
            agent_port,
            sata,
            threads: vec![],
            _roms: roms,
        })
    }

    /// Log network traffic every 10 s while there is some.
    fn spawn_net_health(nic: Arc<Mutex<E1000>>, control: Arc<VmControl>) -> Result<()> {
        std::thread::Builder::new()
            .name("net-health".into())
            .spawn(move || {
                let mut last = nic.lock().unwrap().stats;
                while !control.should_exit() {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    let s = nic.lock().unwrap().stats;
                    if s.rx_frames != last.rx_frames || s.tx_frames != last.tx_frames {
                        log::info!(
                            "health: network – {} frames in, {} out, {} dropped, {} interrupts in 10s",
                            s.rx_frames - last.rx_frames,
                            s.tx_frames - last.tx_frames,
                            s.rx_dropped - last.rx_dropped,
                            s.interrupts - last.interrupts
                        );
                    }
                    last = s;
                }
            })
            .map_err(|e| Error::Io("starting the network monitor", e))?;
        Ok(())
    }

    /// Run the USB controller's 1 ms frames on a thread of their own.
    fn spawn_usb_frames(
        uhci: Arc<Mutex<Uhci>>,
        control: Arc<VmControl>,
        report: impl Fn() + Send + 'static,
    ) -> Result<()> {
        use std::time::{Duration, Instant};
        std::thread::Builder::new()
            .name("usb-frames".into())
            .spawn(move || {
                let frame = Duration::from_millis(1);
                let mut next = Instant::now();
                let mut since = Instant::now();
                let (mut last_frames, mut last_done) = (0u64, 0u64);
                let mut last_report = Instant::now();
                while !control.should_exit() {
                    if last_report.elapsed() >= Duration::from_millis(100) {
                        report();
                        last_report = Instant::now();
                    }
                    let running = uhci.lock().unwrap().running();
                    if !running {
                        std::thread::sleep(Duration::from_millis(5));
                        next = Instant::now();
                        continue;
                    }
                    // Catch up if we fell behind, but never by more than a few frames.
                    let now = Instant::now();
                    if now.saturating_duration_since(next) > frame * 8 {
                        next = now;
                    }
                    uhci.lock().unwrap().run_frame();
                    next += frame;
                    if let Some(wait) = next.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    if since.elapsed().as_secs() >= 10 {
                        let u = uhci.lock().unwrap();
                        if u.completions != last_done {
                            log::info!(
                                "health: USB – {} frames, {} transfers in the last {}s",
                                u.frames - last_frames,
                                u.completions - last_done,
                                since.elapsed().as_secs()
                            );
                        }
                        (last_frames, last_done) = (u.frames, u.completions);
                        since = Instant::now();
                    }
                }
            })
            .map_err(|e| Error::Io("starting the USB frame timer", e))?;
        Ok(())
    }

    /// A level-triggered line on `gsi`: (line to raise, resample eventfd).
    fn level_irq(vm: &VmFd, gsi: u32) -> Result<(Arc<LevelIrq>, EventFd)> {
        let trigger = eventfd()?;
        let resample = eventfd()?;
        vm.register_irqfd_with_resample(&trigger, &resample, gsi)
            .map_err(Error::Kvm)?;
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

    /// COM2 and the guest's output on it, for the agent link (once).
    /// The SATA controller, for changing DVDs while the VM runs.
    pub fn sata_handle(&self) -> Option<Arc<Mutex<Ahci>>> {
        self.sata.clone()
    }

    pub fn take_agent_port(&mut self) -> Option<AgentPort> {
        self.agent_port.take()
    }

    /// The USB tablet, for absolute pointer input (if the VM has one).
    pub fn tablet_handle(&self) -> Option<SharedTablet> {
        self.tablet.clone()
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
        let _ = self.vcpu_set.threads.set(threads);
        let set = self.vcpu_set.clone();
        let control = self.control.clone();
        std::thread::Builder::new()
            .name("health".into())
            .spawn(move || {
                let mut stuck = 0;
                loop {
                std::thread::sleep(std::time::Duration::from_secs(10));
                if control.should_exit() {
                    return;
                }
                // A boot stuck on a CPU that never started doesn't come
                // back by itself: after 20 seconds of it, start again.
                if set.stuck_on_a_cpu() {
                    stuck += 1;
                    if stuck >= 2 {
                        log::warn!("health: the boot is stuck waiting for a CPU that never started; restarting the VM");
                        control.request_reset();
                        return;
                    }
                } else {
                    stuck = 0;
                }
                for s in &set.signals {
                    s.report.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                set.kick_all();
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
    #[test]
    fn devices_cannot_reach_tseg() {
        use super::*;
        use vm_memory::{Bytes, GuestAddress};
        let mem = GuestMemoryMmap::<()>::from_ranges(&[
            (GuestAddress(0), 64 << 20),
            (GuestAddress(1 << 32), 1 << 20),
        ])
        .unwrap();
        let tseg = (64 << 20) - (16 << 20);
        let dma = dma_view(&mem, tseg).unwrap();
        dma.write_obj(0x1234u32, GuestAddress(tseg - 4)).unwrap();
        assert_eq!(
            mem.read_obj::<u32>(GuestAddress(tseg - 4)).unwrap(),
            0x1234,
            "same memory"
        );
        assert!(
            dma.write_obj(1u32, GuestAddress(tseg)).is_err(),
            "TSEG is out of reach"
        );
        assert!(dma.write_obj(1u32, GuestAddress((64 << 20) - 4)).is_err());
        dma.write_obj(7u32, GuestAddress(1 << 32)).unwrap();
        assert_eq!(
            mem.read_obj::<u32>(GuestAddress(1 << 32)).unwrap(),
            7,
            "high RAM untouched"
        );
    }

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
        let c = VmConfig {
            extra_cmdline: Some(" root=/dev/vda rw ".into()),
            ..Default::default()
        };
        assert_eq!(c.effective_cmdline(), "console=ttyS0 root=/dev/vda rw");
    }

    #[test]
    fn validation() {
        assert!(VmConfig {
            vcpus: 0,
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(VmConfig {
            vcpus: 33,
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(VmConfig {
            mem_mib: 64,
            ..Default::default()
        }
        .validate()
        .is_err());
        let disks = (0..14)
            .map(|i| DiskConfig {
                path: format!("{i}").into(),
                ..Default::default()
            })
            .collect();
        assert!(VmConfig {
            disks,
            ..Default::default()
        }
        .validate()
        .is_err());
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
