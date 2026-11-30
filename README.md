# Guestwright

A Rust hypervisor for Linux desktops, built on KVM. The goal: run Windows and Linux guests out of the box, with Windows applications appearing seamlessly on the Linux desktop and one clipboard shared between everything.

**Status: phase 0.** The VMM boots a Linux kernel directly, with a serial console and virtio disks. See [ARCHITECTURE.md](ARCHITECTURE.md) for the design and the roadmap.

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

- Disks appear as `/dev/vda`, `/dev/vdb`, … Add `,ro` for read-only: `--disk data.img,ro`
- **Ctrl-A then X** stops the VM. Ctrl-A Ctrl-A sends a literal Ctrl-A.
- Inside the guest, use `reboot` to shut down (there is no ACPI power-off until phase 1).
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
