Guestwright Tools for Windows
=============================

Version @VERSION@

Double-click "Install Guestwright Tools.exe" to install them for your
Windows account. They start automatically when you sign in and share the
clipboard (text, for now) between Windows and your Linux desktop.

If file sharing is turned on in Guestwright Manager (File > Share Files
with VMs), they also map your Linux home folder as drive L: ("Linux
home") and everything else on Linux - other drives, your NAS - as drive
M: ("Linux files"; both letters can be changed in the Manager) each
time you sign in, and open Linux files you
choose on the host with the right Windows app.

In seamless mode (apps started from your Linux app menu), they hide the
taskbar and report app windows to the host, which shows each as a window
of its own. Opening the VM's window in Guestwright Manager puts the
desktop back.

In seamless mode they also capture each app window's own picture and send
it to the host, so overlapping windows never show through each other.

To stop them starting at sign-in, run:
    "%LOCALAPPDATA%\Guestwright\gw-agent.exe" --uninstall
