# Security

## Reporting a vulnerability

Please don't open a public issue for a security problem. Use **Report a vulnerability** on this repository's Security tab, so it can be fixed before it's public.

## Supported versions

| Version | Supported |
|---|---|
| 1.0.2 | Yes |
| 1.0.1 | Yes |
| 1.0 | No – please update; 1.0.1 fixes the findings below |

## Threat model

A VM is untrusted: assume Windows, or a program in it, is compromised and hostile. Other local Linux users are untrusted too. Your own Linux account and the programs it runs are trusted.

## Review of 1.0 (December 2026)

A review of all of Guestwright 1.0 – the VMM's device emulation, the Guest Tools protocol and what the host does with guest data, the session service, Manager and window processes, the Samba helper that runs as root, the Debian package, and all 511 dependencies (`cargo audit`).

No path from a VM to running code on the host was found. The two serious gaps were what a compromised VM could *reach*: services on the host that listen only to localhost, and the keys and app data in the shared home folder. Both are closed in 1.0.1.

### Findings

| # | Severity | Finding | Status |
|---|---|---|---|
| 1 | High | A VM could reach every host service listening only on localhost (passt maps the VM's gateway to the host's loopback) | Fixed in 1.0.1 |
| 2 | High | The file shares exposed `~/.ssh`, `~/.gnupg`, browser profiles, keyrings, and other secrets | Fixed in 1.0.1 |
| 3 | Medium | A guest could make the host allocate huge amounts of memory with oversized or numerous window pictures | Fixed in 1.0.1 |
| 4 | Medium | Runtime files (console, logs, display, and shared memory) in `/tmp` were readable by other local users | Fixed in 1.0.1 |
| 5 | Medium | Disk images, the library folder, and TPM state were readable by other local users | Fixed in 1.0.1 |
| 6 | Medium | Samba, once installed, listens on the local network as well as loopback | Recommendation (below) |
| 7 | Low | The clipboard was always shared, with no way to turn it off | Fixed in 1.0.1 (new setting) |
| 8 | Low | The Guest Tools token could fall back to a weak value, and was compared in a way that leaks timing | Fixed in 1.0.1 |
| 9 | Low | Log text from the guest was written to host logs unfiltered (log injection, terminal escapes) | Fixed in 1.0.1 |
| 10 | Low | postcard pulled in a heapless version with published advisories | Fixed in 1.0.1 |
| 11 | Low | The swtpm control socket was created with default permissions | Fixed in 1.0.1 |

### What changed in 1.0.1

1. **Host guard.** Traffic from a VM to the host's own addresses is dropped unless it's file sharing (TCP 445), DNS (53), ICMP, or the Guest Tools link. Gateways are learned from the routing tables, DHCP, and router advertisements, so it follows network changes. The internet and LAN are unaffected. *Reach services on this computer* in a VM's security settings turns it off.
2. **Vetoed names.** Both shares hide `.ssh`, `.gnupg`, `.pki`, `.password-store`, keyrings, browser profiles, `.aws`, `.azure`, `.kube`, `.docker`, `.netrc`, and the Guestwright library. Installing 1.0.2 or later applies the new rules to existing shares automatically; with 1.0.1, the Manager shows **Update Sharing** until they're applied.
3. **Picture limits.** Sides over 8,192 pixels and more than 256 pictures per update are refused, and the claimed decompressed size is checked before any memory is reserved.
4. **Private runtime folder.** Without `XDG_RUNTIME_DIR`, runtime files go to `/tmp/guestwright-<uid>` (0700, refused if someone else owns it), then `~/.cache/guestwright/run`. Console, log, display, and shared-memory files are 0600.
5. **Private library.** The library is 0700, disks 0600, and TPM state 0700.
6. **Clipboard setting.** *Share the clipboard* (on by default).
7. **Token.** From `getrandom` only – if that fails, the link isn't offered – and compared in constant time.
8. **Guest log text** is cut to 2,000 characters and stripped of control characters.
9. **postcard 1.2** without default features, which drops heapless.
10. **swtpm socket** created 0600 inside the 0700 state folder.

### Checked and found sound

- Display copies are bounds-checked before every unsafe copy; fw_cfg has no DMA interface; AHCI command tables and PRDs are validated against guest memory, including on the I/O worker thread.
- Guest Tools frames are capped at 64 MB on the network link and 16 MB on the serial link. The fast link binds to loopback only and needs a 128-bit token.
- Launchers strip control characters from guest-supplied names, and the `Exec` line is built only from host values. Icon filenames are host-side hashes.
- `xdg-open` is only given paths the host built. No shell is used outside tests.
- The pkexec Samba helper takes the user from `PKEXEC_UID`, reads the password from stdin, and checks the configuration with `testparm` before reloading.
- The share password is 24 characters from a 56-character alphabet, unbiased (about 139 bits).
- The session and Manager sockets live in the 0700 runtime folder.
- `cargo audit`: 0 vulnerabilities across 511 crates.

### Remaining risks

- **Samba on the network.** Installing Samba starts its server on every interface. Guestwright's shares allow only loopback, but the server itself is reachable from the LAN. If you don't use Samba for anything else, add `interfaces = lo` and `bind interfaces only = yes` under `[global]` in `/etc/samba/smb.conf`, or block ports 139 and 445.
- **The whole-computer share is broad by design.** It exposes everything your account can read, including names under `/dev` and `/proc`. Vetoes work by name, so a secret kept somewhere unusual isn't covered. Prefer the home-only option.
- **Guest icons are decoded on the host** by the Rust image crates – memory-safe and size-capped, but still guest data parsed by host code.
- **A guest can stall its own VMM** with very large virtio descriptors. Only that VM is affected.
- **The fast-link accept loop is single-threaded.** Another local program could hold it up briefly, but can't get in without the token.
- **Guest Tools are unsigned,** so Microsoft Defender may flag them as a false positive.
- **The share password reaches the guest,** as Windows needs it to map the drives. It's random and used only for these shares.
- **Four unmaintained crates** (ttf-parser, zbus_names, zvariant, zvariant_derive) come in through the tray and font libraries. No known vulnerabilities.
