# Guestwright

A Rust hypervisor for Linux desktops, built on KVM. The goal: run Windows and Linux guests out of the box, with Windows applications appearing seamlessly on the Linux desktop and one clipboard shared between everything.

**Status: phase 2, step 3.** The VMM boots a Linux kernel directly, or UEFI firmware (OVMF, in preview), with ACPI (clean power-off, reboot, and power button), a PCI bus, virtio disks (direct boot) or a SATA controller with a DVD drive (UEFI), a display, PS/2 keyboard and mouse, and a serial console. Guestwright Manager is the desktop console for creating and running VMs. See [ARCHITECTURE.md](ARCHITECTURE.md) for the design and the roadmap.

## Install

```
./install.sh
```

This copies `guestwright` and `guestwright-manager` to `~/.local/bin` and adds **Guestwright Manager** to your app launcher. No sudo needed.

## Guestwright Manager

A management console in the style of Hyper-V Manager:

- **VM list** with state, CPU usage, assigned memory, uptime, and guest OS
- **Actions pane** and toolbar: New, Connect, Start, Shut Down, Turn Off, Reset, Settings, Delete
- **New Virtual Machine Wizard**: name and guest OS, processors, memory, boot and installation, virtual hard disk, summary. Picking Windows 11 sets up UEFI, Secure Boot, a TPM, and an 80 GB disk.
- **Settings**: firmware/boot, security (Secure Boot, TPM), memory, processor, hard drives (create, attach, reorder, detach), name and notes
- **Console**: the guest's terminal in the details pane, or in its own window with **Connect** (double-click a VM or press Enter). Click it to type; Ctrl+V pastes from the host clipboard.
- **Host Compatibility** check (Help menu, or the status bar), which opens on launch if this machine can't run VMs yet

VMs live in `~/.local/share/guestwright/vms`, one folder per VM with a readable `vm.toml`. Use `guestwright-manager --library <folder>` to point it somewhere else.

**Shut Down** presses the guest's ACPI power button, so a full Linux install shuts down cleanly; **Turn Off** pulls the plug. When a guest reboots itself, the Manager restarts it and keeps the previous output on screen.

**UEFI VMs (preview):** Windows VMs, or any VM set to UEFI, boot the OVMF firmware (`sudo apt install ovmf`) with a screen, PS/2 keyboard and mouse. **Connect** shows the screen; click it to send the keyboard and mouse to the guest, and press **Ctrl+Alt** to get the mouse back. The toolbar has Ctrl+Alt+Del and a Windows key, and you can switch to the serial console or the log. An install ISO is attached as a bootable CD. The NVMe disk, a CD drive Windows Setup can read, and the TPM are the next step. Each VM keeps its own UEFI variable store, `uefi-vars.fd`, in its folder. For now, variables reset when the VM powers off.

Closing the Manager turns off its running VMs (it asks first).

## Requirements

- x86_64 Linux with KVM (Intel VT-x or AMD-V enabled in firmware)
- Your user in the `kvm` group: `sudo usermod -aG kvm $USER`, then log out and in

```
./guestwright check
```

## Try it

You need a Linux kernel (`bzImage`) and either an initramfs or a root filesystem image. The quickest route on a Debian/Ubuntu/Pop!_OS host is to borrow your own kernel and initramfs:

```
./guestwright run \
  --kernel /boot/vmlinuz \
  --initrd /boot/initrd.img \
  --mem 2048 --cpus 2
```

The boot ends in the initramfs shell (no root disk), which is enough to prove the VMM works. With a raw root filesystem image:

```
./guestwright run --kernel bzImage --disk rootfs.ext4 --append "root=/dev/vda rw" --cpus 2
```

- Disks appear as `/dev/vda`, `/dev/vdb`, … (virtio-blk on PCI). Add `,ro` for read-only: `--disk data.img,ro`
- **Ctrl-A then X** stops the VM. Ctrl-A Ctrl-A sends a literal Ctrl-A.
- `poweroff` and `reboot` inside the guest work through ACPI.
- `kill -TERM <pid>` presses the guest's power button (a second one stops the VM).
- `RUST_LOG=info` (or `debug`) shows what the VMM is doing.

## Building

```
cargo build --release
cargo test
```

## Layout

```
crates/gw-vmm        the VMM (KVM, boot, devices)
crates/gw-seamless   seamless-mode and clipboard protocol, window model, clipboard broker
crates/guestwright   the host binary
```
