# Guestwright architecture

Guestwright is a type-2 hypervisor for Linux desktops, written in Rust. Its headline feature is **seamless mode**: Windows (and later Linux) applications running in a guest appear as ordinary windows on the host desktop, with no guest desktop visible, and one clipboard shared between the host and every guest.

## Layers

```
 Host desktop (Wayland: COSMIC, KDE; X11 fallback)
 ┌──────────────────────────────────────────────────────────────┐
 │ guestwright (desktop app + CLI)                              │
 │   ├─ seamless presenter: one host window per guest window    │
 │   ├─ clipboard broker: host ⇄ guest ⇄ guest                  │
 │   └─ VM library, new-VM wizard                               │
 ├──────────────────────────────────────────────────────────────┤
 │ gw-vmm: the VMM                                              │
 │   x86 boot · buses · legacy devices · virtio · PCI · ACPI    │
 │   UEFI (OVMF) · NVMe · display · TPM (swtpm) · vsock · shm   │
 ├──────────────────────────────────────────────────────────────┤
 │ Linux KVM (in-kernel: vCPUs, EPT/NPT, LAPIC, IOAPIC, PIT)    │
 └──────────────────────────────────────────────────────────────┘
 Guest: Windows 10/11 + Guestwright Tools (agent service + drivers)
```

### Crates

| Crate | Purpose |
|---|---|
| `gw-vmm` | The virtual machine monitor on KVM. |
| `gw-seamless` | Platform-neutral protocol, framing, window model, and clipboard broker shared by host and guest agent. |
| `guestwright` | The host binary: CLI now, desktop app later. |
| `gw-agent` *(phase 3)* | The Windows guest agent service, built for `x86_64-pc-windows-msvc`. |

## Why these device choices

Windows has to install with no extra drivers, so the first devices are ones it supports in-box:

- **NVMe** for the system disk (in-box `stornvme`), rather than virtio-blk, which needs a driver disk.
- **UEFI GOP framebuffer** from OVMF for the installer and recovery console (Microsoft Basic Display Adapter).
- **PS/2 keyboard and mouse**, then **xHCI + USB HID** for absolute pointing.
- **TPM 2.0 (CRB)** backed by `swtpm`, plus Secure Boot variables, so Windows 11 installs unmodified.
- **CMOS RTC, HPET, ACPI PM timer** and full **ACPI tables** (Windows will not boot from MP tables).

Once Guestwright Tools is installed, the guest switches to virtio-net, virtio-vsock, and the shared-memory frame device for performance.

## Seamless mode

Seamless mode does not use RDP RemoteApp, so it works on Windows Home and needs no network stack between host and guest.

1. The **agent** (a Windows service plus a per-session helper) watches top-level windows with `SetWinEventHook`, and captures each one with `Windows.Graphics.Capture`.
2. Pixels go into a **shared-memory region** the VMM maps into both the guest (as a PCI BAR) and the host. Only `FrameReady { damage }` notifications cross vsock.
3. The host creates one **`xdg_toplevel`** per guest window (`xdg_popup` for menus and tooltips) with the app's `app_id`, so the dock groups and pins Windows apps like native ones.
4. Host input on a guest window is translated to guest desktop coordinates and injected with `SendInput`.
5. The guest's virtual desktop is configured to match the host's monitor layout and scaling (`DisplayConfig`), so windows open where you expect them.

Linux guests get the same treatment later with a small Wayland compositor inside the guest that forwards surfaces instead of drawing a desktop.

## Clipboard

One broker on the host. Every participant (the host desktop and each guest) is an endpoint:

- Copying sends an **offer** (just the list of formats). The broker gives it a global serial and tells every other endpoint, which advertises it on its own native clipboard.
- **Data moves only on paste**: the paster's request is routed to the owner and the reply routed back. So host→guest, guest→host, and guest→guest are all the same path.
- Echoes (an endpoint re-announcing what the broker just gave it) are dropped using the `origin` serial.
- Formats are mapped between Windows (`CF_UNICODETEXT`, `HTML Format`, `Rich Text Format`, `PNG`, `CF_DIB`, `CF_HDROP`) and MIME types, including CF_HTML header conversion and line endings.
- On Wayland the host side uses `ext-data-control` (COSMIC, KDE) so it sees clipboard changes without focus.

## Phases

| Phase | Outcome | Status |
|---|---|---|
| 0 | Boot a Linux kernel to a serial console | **Done – boots Ubuntu's kernel to its initramfs, 2 vCPUs** |
| 1 | PCI bus, ACPI tables (power-off, reset, power button, PM timer), virtio-pci block | **Done – tested on Ubuntu's kernel** |
| 2a | i440FX/PIIX machine identity, fw_cfg (CPUs, E820, ACPI table-loader), OVMF boot from ROM, ISO as a CD | **Done – Windows Boot Manager loads from the ISO** |
| 2b | Display (bochs-display + framebuffer in the Manager), PS/2 keyboard and mouse | **Done – Windows Setup runs; mouse verified under X11** (Wayland pointer lock in 0.6.0) |
| 2c | AHCI SATA controller: ATA disks and an ATAPI DVD drive, used by UEFI guests (inbox drivers in Windows and OVMF) | **Built; awaiting install test** |
| 2d | TPM 2.0: CRB interface (ACPI TPM2 table, MSFT0101 device) backed by swtpm, state in the VM folder | **Built; awaiting install test** |
| 2e | Persistent UEFI variables and Secure Boot, NVMe | Next |
| 1b | ioeventfd worker threads, MSI-X, virtio-net, vsock | Next |
| 3 | Guestwright Tools for Windows: agent service, installer with virtio drivers | |
| 4 | Seamless windows on Wayland, X11 fallback | Protocol and window model done |
| 5 | Clipboard broker wired to Wayland and Windows | Broker and format mapping done |
| 6 | Desktop app, VM library, new-VM wizard with unattended Windows install, `.deb` | |

## Testing

Everything that doesn't need `/dev/kvm` is unit-tested: page tables, GDT, MP tables, CPUID patching, E820, the device buses, CMOS/RTC, the 16550 UART, the ACPI tables (walked from the RSDP with every checksum verified, and the DSDT parsed back by an AML walker), the ACPI PM block, PCI configuration space, BAR sizing and relocation, virtio-pci and virtio-mmio (each driven end to end through a real split ring to a disk read), plus the seamless protocol, codec, window model, and clipboard broker.

Booting needs a Linux machine with KVM: bare metal, or a VM with nested virtualisation turned on. Run `guestwright check` first.
