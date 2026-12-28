# rsTMOG

Task Manager OG, rewritten in Rust. Linux-only by design.

A from-scratch Rust reimplementation of the TMOG concept (Dave Plummer's
Task Manager OG), inspired by the behavioral design of
[evildojo-tmog](https://github.com/mikedesu/evildojo-tmog) (MIT, Michael
Bell). No C++ code is ported line-by-line; the Rust is written idiomatically.

![rsTMOG open on the GPU page](docs/screenshot-gpu.png)

## What you get

- **Ten pages**: Summary (live CPU/temperature trend graphs + readouts),
  CPU (aggregate history graph, per-core bars, topology + freq/governor),
  GPU (busy, VRAM, temperature, and power graphs for the integrated and
  discrete GPUs), Memory (used% graph, ARC-aware stacked composition bar, PSI), Disks
  (per-device read/write rate graphs + identity, capacity and free space,
  disk tools), Network (per-iface
  rx/tx graphs, totals, speed/MAC), Thermals (CPU trend + grouped hwmon
  sensors), Processes (sortable/filterable table with command lines, tree view, follow mode,
  right-click End/Force-kill/Suspend/priority/memory dump/Copy-cmdline), GPU Processes
  (see below), System.
- **Disk tools**: filesystem scan, fragmentation check, a map and lookup of
  what each block is used for, and bad-block reporting in plain words. See
  [Disk tools](#disk-tools).
- **ZFS ARC-aware memory accounting** (the btop view): reclaimable ARC
  folds back into available so a big ARC doesn't fake a full machine.
- **GPUs**: NVIDIA via NVML (dlopen'd — no build-time driver dependency),
  plus integrated and discrete AMD/Intel devices from DRM sysfs (busy,
  VRAM, temperature, clocks, power).
- **GPU Processes**: who is using each GPU, with load, GPU memory, encoder and
  decoder use, CPU and RAM. The tab is hidden until you double-click a GPU
  graph; the × next to it hides it again. Double-clicking a CPU graph opens
  Processes. For AMD and Intel GPUs the kernel shows only your own processes.
- **Six themes** (dark + green/amber/blue phosphor + mono + light), live
  switching, persisted — with theme-aware window and tray icons.
- **System tray**: Open / poll-rate (500/1000/2000 ms) / Quit.
- **Status bar**: uptime, load, process count, GPU load and temperature, CPU
  temperature. Right-click it to choose what it shows.
- **Settings dialog**: theme, poll rate, process-table defaults; saved to
  TOML immediately.
- **Headless mode**: `rstmog --capture <page> out.png` renders any page
  through the real egui pipeline with a software rasterizer — no GPU or
  window server needed. `--smoke` runs it across all pages as a CI gate.

![Processes page](docs/screenshot-processes.png)
![CPU page](docs/screenshot-cpu.png)
![Memory page](docs/screenshot-memory.png)

## Layout

```
crates/tmog-core/   metrics library: /proc + /sys + NVML collectors,
                    pure parsers, fixture-tested, zero GUI deps
src/                rstmog bin: egui frontend (gui/, graph widget,
                    processes table), sampler (+ background thread),
                    tray/icons, headless capture, CLI
assets/icons/       app icons (dark/light, 16-1024 px + SVG)
packaging/          .desktop entry + installer for KDE/GNOME menus
docs/               README screenshots and headless page captures
```

## Install

The Linux x86_64 build is [rstmog 0.5.7](https://github.com/jcgit1/rsTMOG/releases/tag/v0.5.7). No Rust toolchain is required. Vulkan, the NVIDIA driver, and libxkbcommon stay on your machine. The tray talks to the desktop over the session bus and does not bundle GTK. It needs glibc 2.35 and Linux 3.2 or newer (Ubuntu 22.04 and later).

```sh
cd /tmp
curl -fLO https://github.com/jcgit1/rsTMOG/releases/download/v0.5.7/rstmog-0.5.7-x86_64.AppImage
curl -fLO https://github.com/jcgit1/rsTMOG/releases/download/v0.5.7/rstmog-0.5.7-x86_64.AppImage.sha256
sha256sum -c rstmog-0.5.7-x86_64.AppImage.sha256

mkdir -p "$HOME/.local/bin" \
  "$HOME/.local/share/applications" \
  "$HOME/.local/share/icons/hicolor/256x256/apps"
install -m 755 rstmog-0.5.7-x86_64.AppImage "$HOME/.local/bin/rstmog"

tmp=$(mktemp -d)
( cd "$tmp" && "$HOME/.local/bin/rstmog" --appimage-extract usr/share/icons/hicolor/256x256/apps/rstmog.png )
install -m 644 "$tmp/squashfs-root/usr/share/icons/hicolor/256x256/apps/rstmog.png" \
  "$HOME/.local/share/icons/hicolor/256x256/apps/rstmog.png"
rm -rf "$tmp"

cat > "$HOME/.local/share/applications/rstmog.desktop" << EOF
[Desktop Entry]
Type=Application
Name=rsTMOG
GenericName=Task Manager
Comment=Task Manager OG, rewritten in Rust
Exec=$HOME/.local/bin/rstmog
Icon=rstmog
Terminal=false
Categories=System;Monitor;
Keywords=task;manager;process;monitor;cpu;memory;
EOF
update-desktop-database "$HOME/.local/share/applications" 2>/dev/null || true
```

Open a new terminal and run `rstmog`, or launch rsTMOG from the application menu. If the file reports that FUSE is missing, start it with `APPIMAGE_EXTRACT_AND_RUN=1 rstmog`.

To rebuild the AppImage (Docker, Ubuntu 22.04): `bash packaging/appimage/build.sh`.

## Building

Rust stable (edition 2024; CI pins 1.99.1). The window uses X11 or
Wayland through winit, and the tray is a StatusNotifier item over the
session bus, so the build does not need GTK or libayatana. Install the
packages below and rebuild. The window still opens when the session has
no StatusNotifier watcher; the tray is the only thing that needs one.

Debian / Ubuntu (the same packages the AppImage build installs):

```sh
sudo apt-get install --no-install-recommends \
  build-essential pkg-config \
  libx11-dev libxcursor-dev libxi-dev libxrandr-dev \
  libxkbcommon-dev libwayland-dev
```

Arch / CachyOS:

```sh
sudo pacman -S --needed base-devel pkgconf \
  libx11 libxcursor libxi libxrandr libxkbcommon wayland
```

Fedora:

```sh
sudo dnf install gcc pkgconf-pkg-config \
  libX11-devel libXcursor-devel libXi-devel libXrandr-devel \
  libxkbcommon-devel wayland-devel
```

```sh
cargo build            # debug
cargo run              # GUI
cargo test --workspace # 100 tests, no root, no live-proc deps
bash scripts/ci.sh     # fmt + clippy + tests + self-test + smoke + deny
```

Desktop launcher:

```sh
cargo build --release
BINDIR=$PWD/target/release bash packaging/install-desktop.sh
```

## Releasing

Releases are built locally, not by GitHub Actions:

```sh
# 1. bump `version` in Cargo.toml (e.g. 0.2.1), run scripts/ci.sh, merge to main
# 2. build the AppImage in the Ubuntu 22.04 container, into packaging/appimage/dist/
bash packaging/appimage/build.sh
# 3. check that it starts, then tag that commit and publish both files
git tag -a v0.2.1 -m "rsTMOG 0.2.1" && git push origin v0.2.1
gh release create v0.2.1 --verify-tag packaging/appimage/dist/rstmog-0.2.1-x86_64.AppImage*
```

Update the version in the Install section above afterwards.

## CLI

```
rstmog                     GUI
rstmog --self-test         live sanity pass over every collector
rstmog --snapshot          one-shot terminal dashboard
rstmog --capture <page> <out.png>   headless page render (no GPU/X)
                           (disk-tools renders the Tools window)
rstmog --smoke             render every page headless; non-zero on failure
rstmog --version
```

## Disk tools

Each disk has a graph, with its partitions below as cards. With many drives,
choose single lines under Settings, Disks: every disk and partition then takes
one line. "Graphs only" leaves the partitions out.

On the Disks page, the circled "i" on a disk's line shows its capacity and,
for each filesystem, the free space and what is left for new files: inodes
on ext4 and xfs, metadata space on btrfs, which has no set number of inodes.
When that drops below 10%, a window says so. It can be silenced for 30 days,
or turned off under Settings, separately for each disk. The choice is kept in
`~/.config/rstmog/config.toml` under the disk's hardware ID. **Tools** opens four checks. All of them only read; repairs are described, never run.

| Tab | What it does | Uses |
| --- | --- | --- |
| Filesystem scan | Looks for errors in the filesystem | `e2fsck -fn`, `btrfs scrub start -B -r` (`btrfs check --readonly` when unmounted), `xfs_scrub -n` / `xfs_repair -n`, `fsck.fat -n` |
| Fragmentation | Counts the pieces each file is stored in | the kernel's FIEMAP call, no password |
| Block types | Superblocks, GDT, bitmaps, inode tables, journal, data, free: totals, a map, and lookup by block number | `dumpe2fs`, `debugfs`, `btrfs inspect-internal`, `xfs_db -r`, `fsck.fat -n` |
| Bad blocks | Explains what the drive and filesystem report, with an optional read of every block | `smartctl`, `badblocks` (read-only mode) |

ext2/3/4, btrfs, xfs and FAT are supported, including inside LUKS and LVM.
The tools come from your distribution (`e2fsprogs`, `btrfs-progs`,
`xfsprogs`, `dosfstools`, `smartmontools`); a missing one is named. Checks
that read the disk directly ask for the administrator password through
polkit. Scanning a filesystem that is in use can report differences that are
only files changing mid-scan, and the result says so.

## Memory dumps

Right-click a process and choose **Create memory dump...** to save its memory,
registers and threads as a core file for a debugger (`gdb -c file.core`). It
needs `gdb`, and on most systems the administrator password. The process is
paused while the dump is written, then carries on. Dumps go to
`~/rstmog-dumps` unless you pick another folder, and only you can read them:
they can hold passwords and other private data, so take care when sharing one.

**Open in gdb** opens the finished dump in a terminal window. rsTMOG uses the
terminal named in `$TERMINAL`, then `xdg-terminal-exec`, then your desktop's
own, then any other common one it finds.

## Disk report

Read and write rates come from `/proc/diskstats`. The model and SSD/HDD
flag come from a couple of files under `/sys/class/block`. Those files
are not laid out the same way on every kernel. A LUKS or LVM root is
followed down to the disk it sits on, and a partition is listed under its
disk, which is where sysfs keeps the model and type.
When a machine shows dashes or `?` for a disk, send that person
[packaging/disk-report-kit/rstmog-disk-report-kit.tar.gz](packaging/disk-report-kit/rstmog-disk-report-kit.tar.gz).
The steps inside it are written for someone who does not use a terminal
often. From a checkout of this repo, the same collector is:

```sh
bash scripts/disk-report/collect.sh
```

It writes `rstmog-disk-report-*.tar.gz` in the current directory. Serial
numbers, the hostname, home paths, and UUIDs are removed first. Details
are in [scripts/disk-report/README.md](scripts/disk-report/README.md).

## Credits

TMOG (Task Manager OG) was created by David W. Plummer, known as Dave
Plummer ([GitHub](https://github.com/davepl), [X](https://x.com/davepl1968)).
rsTMOG is an independent, from-scratch Rust reimplementation of his
original concept and includes none of his code or assets. For the original
TMOG on Linux, see [tmog.org](https://www.tmog.org/rtm/linux.html).

## License

MIT — see [LICENSE](LICENSE). "Task Manager OG"/TMOG is Dave Plummer's
product; this project is not affiliated with or endorsed by him, and no
upstream code or assets are included.
