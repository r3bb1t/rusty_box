# Rusty Box Workstation

Use the desktop app to start an [x86 PC](#start-an-x86-pc) or an
[Arm virtual machine](#start-an-arm-vm). To run code in your own Rust application,
use the [embedding guide](README.md).

## Quick start

From the repository root, launch the desktop app with stable Rust. On Linux,
install the [display development packages](../rusty_box/examples/README.md#linux-gui-dependencies) first.

```sh
cargo run --release -p rusty_box_gui
```

Choose **New VM** or a powered-off machine in the sidebar. Open **Hardware**
and choose the machine type **before** selecting boot media. A blank VM has
nothing to boot. Use **Summary → Keep in library** to save a temporary machine.

| What you have | Machine | Next step |
| --- | --- | --- |
| An x86 installer ISO or a PC disk image | PC (x86-64) | [Set the BIOS and attach media](#start-an-x86-pc) |
| An Arm64 bootable disk or ISO | Arm virt (AArch64) | [Boot through the built-in UEFI firmware](#start-an-arm-vm) |
| An arm64 kernel `Image` and initramfs | Arm virt (AArch64) | [Load the kernel directly](#start-an-arm-vm) |

[Use a VM file](#open-a-vm-file) · [Troubleshooting](#troubleshooting) · [Workstation reference](../rusty_box_gui/README.md)

## Start an Arm VM

While the VM is off, choose **Hardware → Machine → Arm virt (AArch64)**.
In **Boot**, choose the row that matches your guest files.

| Boot option | Files and settings |
| --- | --- |
| **UEFI firmware** | Leave **Firmware** blank for the built-in EDK2. Under **Hard Disk**, select a UEFI-bootable Arm64 image. Enable **Advanced → Read-only** for an ISO or to keep the image unchanged. |
| **Linux kernel** | Set **Kernel (Image)** to the arm64 kernel. Choose the matching initrd and set the command line. For a serial login use `console=ttyAMA0` and a guest that starts a login service there. |

Set memory to suit the guest, then select **Power on**. Open **Console** and
check the serial pane. EDK2 sends its menus there. For graphical Linux output,
enable **Display → virtio-gpu** and use a guest with a virtio GPU driver.

An attached writable image can change on disk. Use a copy when experimenting.
The [Arm controls reference](../rusty_box_gui/README.md#arm-vms) covers input,
the variable store and disk writes. For scripted boot use [Arm virt from Rust](aarch64-automation.md).

## Start an x86 PC

This walkthrough boots Alpine Linux from a CD image. You can try the shell
without creating a hard disk. Use a local copy of the **Virtual x86_64** ISO
from [Alpine Linux](https://alpinelinux.org/downloads/). The recorded run used
`alpine-virt-3.24.1-x86_64.iso`. Use your actual filename.

### Getting the firmware

Obtain the two PC ROMs from Bochs. From the repository root, run

```sh
git clone https://github.com/bochs-emu/Bochs cpp_orig/bochs
```

Choose **Hardware → Machine → PC (x86-64)** and set these fields.

| Hardware pane | Field | Value |
| --- | --- | --- |
| Display | BIOS path | `cpp_orig/bochs/bochs/bios/BIOS-bochs-latest` |
| Display | VGA BIOS path | `cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin` |
| CD/DVD | ISO path | The Alpine x86_64 ISO |
| Memory | Guest memory and Host memory | 256 MiB each |
| Processors | IPS target | `300000000` |
| Processors | Sockets, cores and threads | 1 each |

Leave **Engine** on **Interpreter**. The PC uses PCI VGA by default.
Press **Power on** and let the boot menu time out. Open **Console**.
When you see `localhost login:`, enter `root`. The live image needs no password.

The PC has no network adapter. For other guests see
[recorded PC boots](../rusty_box_gui/README.md#recorded-pc-boots).

## Use a QEMU disk image

Attach a QCOW2 file from **Hardware → Hard Disk** on a PC or Arm VM. To select a
saved disk view, add `--disk guest.qcow2 --disk-snapshot checkpoint` to the launch
command. The saved view opens read-only. On a PC, add `--disk-mode volatile` to
allow guest writes in a temporary journal while keeping the source image intact.

With the VM powered off, open **Hardware → Hard Disk → Snapshots…** to list
saved views or export one as a standalone QCOW2 image. **Disk image details**
shows the active virtual capacity, backing and data files, and filesystem
allocation where the host reports it. On Linux and Android you can create,
apply, and delete Workstation snapshots on standalone images. **Use saved view**
binds a standalone image to its selected snapshot generation. For a saved view
with backing or external data files, use **Export disk…** and attach the export.
Use **Use active disk** to leave a saved view.

A command-line `--disk` replaces the configured file and takes its format,
snapshot, and PC geometry from the command line or the replacement image.
For a raw image without an `.img` or `.raw` extension, choose **Raw** under
**Advanced → Image format**, set `--disk-format raw`, or choose `raw` in the VM
file before opening it for writing.

New disks default to **QCOW2**. From the command line, use
`--create-disk guest.qcow2 --create-disk-size 8G`. Unencrypted QCOW2 disks can be
opened for writing, including images with a local backing chain or external
data file. Writes to a backed disk go to the top image. Its backing files
remain read-only. Large images use a temporary index to
speed up verification. When temporary storage is unavailable, the writer uses
bounded verification. A saved disk view can boot from firmware, while
continuing a suspended QEMU guest with its CPU and device state requires QEMU.
Rusty Box's own machine checkpoints need disk-generation binding before they
can save or restore a machine with a QCOW2 attachment.

To relocate a library VM's disk, power it off and choose **Hardware → Hard Disk
→ Move Disk**. Pick a new location and filename. The move preserves the disk
image, including its internal snapshots, and updates the library VM's saved
path. For a QCOW2 image that uses backing or external data files, choose a
location where its references still resolve to the same files. Stop any
external VM using the image and account for any dependent disks outside the
library before moving it.

## Open a VM file

To repeat a setup, save one of the files below in the checkout and put its guest
image alongside it. Paths in a VM file are relative to that file. On the command
line they are relative to your working directory.

<details>
<summary>Arm · arm.toml with built-in UEFI and a read-only boot image</summary>

```toml
[vm]
name = "Arm live image"
machine = "arm-virt"

[virt]
memory_mib = 1024
builtin_firmware = true
disk = "arm64.iso"
disk_read_only = true
```

```sh
cargo run --release -p rusty_box_gui -- --config arm.toml
```

Use the serial console for this setup. Replace `arm64.iso` with the name of your Arm64 image.

</details>

<details>
<summary>x86 · alpine.toml for the PC above</summary>

```toml
[emulator]
memory_mib = 256
ips = 300000000

[rom]
bios = "cpp_orig/bochs/bochs/bios/BIOS-bochs-latest"
vga_bios = "cpp_orig/bochs/bochs/bios/VGABIOS-lgpl/VGABIOS-lgpl-latest.bin"

[cdrom]
path = "alpine-virt-3.24.1-x86_64.iso"
```

```sh
cargo run --release -p rusty_box_gui -- --config alpine.toml
```

Host memory follows guest memory by default. With only a CD attached, the BIOS boots it first.

</details>

An external configuration opens as a temporary VM. Use **Summary → Keep in library**
to save it. See the [launcher reference](../rusty_box_gui/README.md#configuration-file)
for all configuration keys.

## Troubleshooting

| Symptom | First check |
| --- | --- |
| Blank Arm display | Open the serial console. EDK2 puts its menus there even with a GPU attached. |
| No bootable media | Check the image architecture. Attach Arm UEFI media under **Hard Disk** and an x86 ISO under **CD/DVD**. |
| The PC stops immediately | Check `max_instructions`. In a file or on the command line a literal `0` runs nothing. Omit the limit for normal use. |
| PC services time out | Try the recorded IPS value above. [Clock settings](../rusty_box_gui/README.md#pc-timing-and-topology) explain what it changes. |
| Keys go to the launcher | Select **Console** and leave any text field. For PC mouse input click the guest display and use **Release mouse** when finished. |
| A disk is in use | Stop the other writer. A second launcher window cannot coordinate writes with the first. |

[Launcher and platform reference](../rusty_box_gui/README.md) · [Control an x86 PC from Rust](automation.md) · [Control Arm virt from Rust](aarch64-automation.md)
