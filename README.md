# Guestwright

A Rust hypervisor for Linux desktops, built on KVM. The goal: run Windows and Linux guests out of the box, with Windows applications appearing seamlessly on the Linux desktop and one clipboard shared between everything.

**Status: 1.0.** Guestwright runs Windows 11 and Linux VMs on KVM, and shows Windows apps as windows of their own on your Linux desktop (seamless mode), opened from your app menu or by double-clicking files. The VMM boots a Linux kernel directly, or UEFI firmware (OVMF) with Secure Boot's SMM, with ACPI (clean power-off, reboot, and power button), a PCI bus, virtio disks (direct boot) or a SATA controller with DVD drives (UEFI), a display, PS/2 keyboard and mouse, a USB tablet, a TPM 2.0, an Intel e1000 network card (through passt), and a serial console. Windows needs no VirtIO drivers: just Guestwright's own Guest Tools. Guestwright Manager is the desktop console for creating and running VMs, and a small background service with a tray icon looks after them day to day. See [ARCHITECTURE.md](ARCHITECTURE.md) for the design and the roadmap.

## Install

```
./install.sh
```

This copies `guestwright` and `guestwright-manager` to `~/.local/bin`, adds **Guestwright Manager** to your app launcher, and starts the Guestwright background service (and sets it to start when you log in). No sudo needed.

## Day to day

You don't need the Manager open to use your VMs' apps. A small background service (`guestwright-manager --session`, with a tray icon) starts when you log in. It:

- starts the VMs set to **Start when I log in** (in a VM's right-click menu, its Settings ▸ *Automatic start*, or the tray), out of sight, so their apps open quickly and their app lists stay up to date;
- opens apps from your Linux app menu, starting their VM first if need be (a notification says the app is waiting for Windows, and goes once it opens);
- shows each Windows app window as a window of its own on your desktop, and keeps their launchers up to date.

The tray icon opens the Manager, starts and shuts down VMs, and shows a Windows VM's desktop (to sign in, or install or update software). VMs with a screen run on their own: closing the Manager leaves them running, and opening it again picks them up. If Windows needs you to sign in when you open an app, its screen opens for that and closes again once you have. The service logs to `session.log` in the VM library (`~/.local/share/guestwright/vms`), and notes what it does with each VM in that VM's own `vm.log` too.

## Guestwright Manager

A management console in the style of Hyper-V Manager:

- **VM list** with state, CPU usage, assigned memory, uptime, and guest OS
- **Actions pane** and toolbar: New, Connect, Start, Shut Down, Turn Off, Reset, Settings, Delete
- **New Virtual Machine Wizard**: name and guest OS, processors, memory, boot and installation, virtual hard disk, summary. Picking Windows 11 sets up UEFI, Secure Boot, a TPM, and an 80 GB disk.
- **Settings**: firmware/boot, security (Secure Boot, TPM), memory, processor, hard drives (create, attach, reorder, detach), name and notes
- **Console**: the guest's terminal in the details pane, or in its own window with **Connect** (double-click a VM or press Enter). Click it to type; Ctrl+V pastes from the host clipboard.
- **Host Compatibility** check (Help menu, or the status bar), which opens on launch if this machine can't run VMs yet

VMs live in `~/.local/share/guestwright/vms`, one folder per VM with a readable `vm.toml`. Use `guestwright-manager --library <folder>` to point it somewhere else.

**Shut Down** presses the guest's ACPI power button, so a full Linux install shuts down cleanly; **Turn Off** pulls the plug. When a guest reboots itself, it starts again straight away (for serial-only VMs, the Manager restarts it and keeps the previous output on screen).

**UEFI VMs (preview):** Windows VMs, or any VM set to UEFI, boot the OVMF firmware (`sudo apt install ovmf`) with a screen, keyboard, mouse, and USB tablet. **Connect** shows the screen. Once the guest's USB driver is running (Windows Setup onwards), the pointer simply follows your mouse with nothing captured; click the screen to type into it, and press **Ctrl+Alt+G** if you want the mouse captured anyway. Before then, clicking the screen captures the mouse and **Ctrl+Alt** lets it go. The toolbar has Ctrl+Alt+Del, a Windows key, and *Type text…*, and you can switch to the serial console or the log. An install ISO is attached as a DVD on a SATA controller, there's a TPM 2.0 (`sudo apt install swtpm`), and the network card (an Intel e1000, which Windows and Linux have drivers for) reaches the outside world through passt (`sudo apt install passt`): the guest gets an address by DHCP and needs no set-up. Each VM keeps its own UEFI settings (boot entries, Secure Boot keys) in `uefi-vars.fd` in its folder. Secure Boot is on by default for Windows, using Microsoft's keys.

**Guest Tools (Windows):** Windows VMs get a second DVD drive with Guestwright Tools. Double-click *Install Guestwright Tools.exe* there once; from then on the clipboard (text) is shared between Windows and your Linux desktop. `GUESTWRIGHT_CLIPBOARD=0` turns sharing off.

**Your files in Windows:** *File ▸ Share Files with VMs…* shares your Linux files with Windows through Samba, reachable only by this computer and its VMs. Choose **Home folder only** (drive L:; the safer choice – Windows apps can't reach anything else) or **Home folder and everything else** (a second drive, M:, with everything your Linux account can reach – other drives, your NAS, USB sticks – so `/mnt/nas/data1/a.xlsx` is `M:\mnt\nas\data1\a.xlsx`; any Windows app can then read and change those files too). Both letters can be changed there, and switching between the two takes effect in running VMs straight away; a letter you've mapped yourself in Windows is left alone. Windows sees only what your Linux account can, and never your keys, passwords, browser and mail profiles, cloud credentials, or app settings and data (`.ssh`, `.gnupg`, `.mozilla`, `.aws`, `.config`, `.local` and the like, wherever they are), which keeps the VMs' own disks and TPMs out of reach too. Setting up asks for your password once, to change Samba's settings; the shares have their own random password, kept in `~/.config/guestwright/fileshare.toml` (readable only by you). Guest Tools map the drives at sign-in, and files opened from Linux open in place. Needs Samba (`sudo apt install samba`).

**Windows apps as Linux windows (seamless mode):** publish apps with *Apps…*, then start one from your Linux app menu. The VM starts in the background if it isn't running, and each window of the app opens as a window of its own on your desktop – no VM screen. Resize one and the Windows app follows as you drag; maximise or resize it in Windows and the window here follows. If Windows is waiting for you to sign in, the VM's screen opens for that and closes again once the Guest Tools start (set Windows to sign in automatically to skip it). Opening the VM's own window (*Connect*, or *Show Windows desktop* in the tray) switches back to the full Windows desktop; closing it returns to seamless windows. `GUESTWRIGHT_SEAMLESS=0` turns seamless mode off.

**Window pictures:** in seamless mode the Guest Tools capture each app window's own picture (Windows sees a window whole even where others cover it), so overlapping windows never show through each other. The pictures come over the fast link as the parts that changed, compressed. No driver is needed. (Windows VMs also get a shared-memory device, IVSHMEM as in QEMU: if a signed IVSHMEM driver is ever installed in Windows, pictures go through that instead. `GUESTWRIGHT_SHM=0` leaves the device out.) Without the fast link, windows are cut from the VM's screen as before.

**Fast link:** with networking on, the Guest Tools talk to Guestwright over a TCP connection through the VM's network (the serial port just hands over a one-time token), so window lists, the clipboard and app lists arrive in an instant. `GUESTWRIGHT_FASTLINK=0` keeps everything on the serial port.

**File types:** publishing an app gives it its usual file types straight away – Excel opens .xlsx, .xls, and .xlsm files on a double-click, Word .docx and .doc, and so on (not .txt, .csv, .pdf, or .rtf, which usually belong to Linux apps). *File Types…* (in a Windows VM's actions) changes any of that or adds others; a type you take off there stays off. Others are offered under *Open With*. Needs file sharing (below).

**DVD drives:** the 💿 DVD menu in a VM's window ejects a disc or puts an ISO in, while the VM runs. Changes to the VM's own drive are kept for its next start.

**Windows apps on the Linux desktop:** with Guest Tools installed, the VM reports its Start apps. In the Manager, choose the VM and **Apps…**, then tick the apps you want: each gets a launcher (with its Windows icon) in your Linux app grid. Opening one starts the VM if it isn't running and opens the app in a window of its own.

Closing the Manager leaves VMs with a screen running in the background (shut them down from the Manager or the tray). Serial-only VMs run inside the Manager, which turns them off when it closes (it asks first).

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

## Security

A VM is treated as untrusted: if Windows were compromised, it should get no further than it was let. [SECURITY.md](SECURITY.md) has the full review of 1.0, what 1.0.1 fixed, the remaining risks, and how to report a vulnerability.

- **Network.** A VM reaches the internet and your network through passt, as any program here would. On this computer itself it reaches only what Guestwright needs – the file shares (Samba), name lookups (DNS), and the Guest Tools' link – and not other services that listen only to this computer (databases, dev servers, admin pages), which usually trust their visitors to be your own programs. *Reach services on this computer* in a VM's security settings lifts that.
- **Files.** Shared only to this computer and its VMs, with a random password, and never your keys, passwords, profiles, or app data (above).
- **Clipboard.** Shared both ways by default; *Share the clipboard* in a VM's security settings turns it off, so nothing you copy here (a password, say) reaches that VM.
- **What a VM sends.** Window pictures, pointers, titles, app names and icons, and log lines from the Guest Tools are checked and bounded before use; launchers are written by Guestwright, never from text the VM chose.
- **On this computer.** VM disks, TPM state, logs, and the screen are readable only by you.
- **Samba.** Installing Samba starts its server on your network too. Guestwright's shares refuse anything but this computer, but if you don't use Samba for anything else, you can keep the server off your network altogether by adding `interfaces = lo` and `bind interfaces only = yes` under `[global]` in `/etc/samba/smb.conf`.

## Licence

MIT or Apache 2.0, at your option. See `LICENSE-MIT` and `LICENSE-APACHE`.
