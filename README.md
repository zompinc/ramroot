# ramroot

Turns a board's ordinary Linux disk image into files that boot Linux entirely from RAM, loaded over USB: the kernel (gzipped), the board's device tree and a small initramfs with a shell, everyday tools, Wi-Fi and Bluetooth tools, and the board's radio modules and firmware.

It runs on Windows, Linux and macOS with no mount, no root and no Linux host: it reads the image's ext4 root filesystem (and, where needed, its FAT boot partition) in place. The use is a Linux reference on a bench board to compare bare-metal HAL work against, without writing SD cards.

ramroot only builds files. Loading them over USB stays in each HAL: `sunxi-run` (FEL), `rockchip-run` (MaskROM) or the Pi's own `rpiboot`.

## Install

```sh
cargo install --git https://github.com/zompinc/ramroot
```

Or from a clone: `cargo build --release`, then `target/release/ramroot`. The Rust version comes from `rust-toolchain.toml`.

## Use

```sh
ramroot boards                                   # the built-in profiles
ramroot build --board orangepi-zero2w <image.img.xz> <out-dir>
ramroot build --profile my-board.toml <image> <out-dir>
ramroot inspect <image>                          # partitions and kernels
ramroot inspect <image> /usr/lib/firmware        # a folder, or a text file
ramroot inspect <image> boot:/                   # the first FAT partition
ramroot print-profile rpi-zero2w                 # a profile to start from
ramroot --version
```

An `.img.xz` is decompressed once, into `--cache` (by default the output folder for `build`, the image's folder for `inspect`), and reused after that. A decompressed image takes 1.5 to 8 GB.

`build` writes:

| File                | What                                                                                   |
| ------------------- | -------------------------------------------------------------------------------------- |
| `Image.gz`          | The arm64 kernel, gzipped (copied if the image's already is).                          |
| `board.dtb`         | The board's device tree.                                                               |
| `initramfs.cpio.gz` | The root filesystem, a gzipped newc cpio.                                              |
| `cmdline.txt`       | The kernel command line: the console and `rdinit=/init`.                               |
| per profile         | Files the loader wants, such as the Pi's `bootcode.bin`, `start.elf` and `config.txt`. |

The initramfs's `/init` mounts proc, sys, devtmpfs, devpts and tmpfs, runs the profile's lines (loading the radio drivers, say), prints

```text
RAMROOT ready: <board>, Linux <version>, CPUs 0-3
```

and keeps a root shell on the serial console. A loader can wait for `RAMROOT ready` (or `Kernel panic`) on the console.

The programs come with their interpreter and every shared library they need (`PT_INTERP`, `DT_NEEDED`), modules with what they depend on (`modules.dep`) and the module indexes, and every path with the symlinks on the way to it, followed one component at a time.

## Boards

| Board                 | `--board`         | Worked out from                                  | Console            | Loader                   |
| --------------------- | ----------------- | ------------------------------------------------ | ------------------ | ------------------------ |
| Orange Pi Zero 2W     | `orangepi-zero2w` | Armbian 26.11.0-trunk.120 (trixie, 6.18.60)      | `ttyS0`, 115200    | `sunxi-run` over FEL     |
| Radxa ZERO 3W         | `radxa-zero3`     | Radxa rsdk b1 (bookworm, 6.1.84-10-rk2410-nocsf) | `ttyFIQ0`, 1500000 | `rockchip-run` (not yet) |
| Raspberry Pi Zero 2 W | `rpi-zero2w`      | Raspberry Pi OS Lite arm64 2026-12-05 (6.18.65)  | `ttyS0`, 115200    | `rpiboot`                |

Each profile in `profiles/` says what it found in the image and why each entry is there.

- **Orange Pi Zero 2W** (H618, UWE5622): tested with ramroot 0.1.1 over FEL; boots with four CPUs, Wi-Fi scans, Bluetooth comes up with `hciattach_opi -s 1500000 /dev/ttyBT0 sprd` and `hciconfig hci0 up`. Never `rmmod` and reload `sprdbt_tty`: the kernel oopses.
- **Radxa ZERO 3W** (RK3566, AIC8800D80): files build; not booted yet. Radxa's image rather than Armbian's, because it supports the D80 radio. `/init` resets the Bluetooth controller with `bt_test` and attaches it on `ttyS1` with `hciattach`, as Radxa's `rsetup` units do; the image leaves those units for `rsetup` to enable, so the UART comes from its device tree: UART1, alias `serial1`. Not yet checked on the board. The console is Rockchip's FIQ debugger at 1.5 Mbaud, which a CP2102 adapter cannot follow.
- **Raspberry Pi Zero 2 W** (BCM2710, CYW43436): files build; not booted yet. The output folder is a complete `rpiboot` boot folder.

## How each HAL uses it

### sunxi-hal (Orange Pi Zero 2W, FEL)

`scripts/fel-linux.ps1` in [zompinc/sunxi-hal](https://github.com/zompinc/sunxi-hal) builds TF-A's BL31 and a U-Boot whose boot command starts the kernel from memory, runs ramroot, then loads everything into DRAM with `sunxi-run`:

```powershell
ramroot build --board orangepi-zero2w $Image $out
sunxi-run bl31.elf `
  --data 49fffffc=u-boot.bin --data 4f9ffffc=$out/board.dtb `
  --data 43fffffc=$out/Image.gz --data 4ffffffc=$out/initramfs.cpio.gz `
  --until 'RAMROOT ready|Kernel panic' --timeout 400
```

`sunxi-run --data` puts a 32-bit length before each file; U-Boot's boot command reads the initramfs's length from there. FEL writes about 320 KB/s, so loading takes about 100 s.

### rockchip-hal (Radxa ZERO 3W, MaskROM)

`rockchip-run` in [zompinc/rockchip-hal](https://github.com/zompinc/rockchip-hal) sends rkbin's DDR blob and then one binary that the boot ROM runs at EL3. Linux needs more: BL31 (TF-A) resident for PSCI, then the kernel entered at EL2 with the device tree's address in `x0`, or U-Boot to do that. Until `rockchip-run` can load several files at given addresses, the Radxa files are ready but nothing loads them.

### rpi-hal (Raspberry Pi Zero 2 W, rpiboot)

With no SD card in the Zero 2 W, plug its USB data port into the host and run the Pi's own [`rpiboot`](https://github.com/raspberrypi/usbboot) on the output folder:

```sh
ramroot build --board rpi-zero2w 2026-12-05-raspios-trixie-arm64-lite.img.xz out/rpi-zero2w
rpiboot -d out/rpi-zero2w
```

`rpiboot` sends `bootcode.bin`; the GPU firmware then reads `config.txt` (written by ramroot: `kernel=Image.gz`, `device_tree=board.dtb`, `initramfs initramfs.cpio.gz followkernel`, `enable_uart=1`) and `cmdline.txt` from the same folder.

## Profiles

A profile is TOML. Start from a built-in one (`ramroot print-profile <board>`). The keys:

| Key             | What                                                                                                                     |
| --------------- | ------------------------------------------------------------------------------------------------------------------------ |
| `name`          | The board's name, also its hostname.                                                                                     |
| `description`   | One line, for `ramroot boards`.                                                                                          |
| `kernel-suffix` | Picks the kernel when `/lib/modules` has several: the one whose version ends with this.                                  |
| `kernel`, `dtb` | Paths in the root filesystem, or `boot:/...` in the first FAT partition. `{version}` is the kernel's version.            |
| `console`       | The serial console's device, such as `ttyS0`. `/init` runs its shell there.                                              |
| `baud`          | The console's rate.                                                                                                      |
| `cmdline`       | The kernel command line. Default: `console={console},{baud} rdinit=/init loglevel=7`.                                    |
| `binaries`      | Programs on top of the base list (in `src/profile.rs`), from `/usr/bin` or `/usr/sbin`.                                  |
| `modules`       | Kernel modules by name. Without udev nothing loads modules for devices, so list what `/init` or you will load.           |
| `files`         | Files or folders, such as firmware. A `*` in the last component matches any run of characters.                           |
| `init`          | Shell lines `/init` runs before it prints the ready line.                                                                |
| `[[copy]]`      | `from` (a path as for `kernel`) and `to` (a name in the output folder): files a loader wants as they are.                |
| `[[write]]`     | `to` and `text`: text files for the loader, with `{version}`, `{console}`, `{baud}`, `{cmdline}` and `{name}` filled in. |

Missing programs, files and modules are warnings, not errors, so one profile can serve images that differ a little. A module the kernel has built in shows up as one.

## Licenses

ramroot is licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

The files it builds are made of the image's own software: the kernel, GNU and other userland, and vendor firmware, under the GPL and other licenses. Keep them in a gitignored folder (`artifacts/` here) and never commit or publish them.
