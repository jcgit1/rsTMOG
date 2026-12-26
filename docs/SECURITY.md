# Security posture of the dependency tree

Audited 2026-11-05 with `cargo audit` + `cargo deny check advisories`
(the GitHub Dependabot "moderate" alert was one of these).

## Unsound: glib (RUSTSEC-2024-0429) — removed

**What:** `glib::VariantStrIter`'s `Iterator` impls passed a C out-argument
behind `&`, which optimizations could drop → NULL deref/UB. Vulnerable
range is glib 0.15.0 through 0.19.x. Advisory:
https://rustsec.org/advisories/RUSTSEC-2024-0429

**Resolution (2026-11-15):** the crate is gone from the tree. The Linux
tray now uses `tray-icon` 0.26 with the `ksni` feature (StatusNotifier
over the session bus) and no longer depends on `gtk` or `glib`. No
patched 0.18.x exists, and `gtk` 0.18 cannot take `glib` 0.20, so the
upgrade path was to leave that stack. `deny.toml` no longer ignores the
advisory.

## Unmaintained (warnings) — ttf-parser, zbus / zvariant

`ttf-parser`, `zbus_names`, `zvariant` and `zvariant_derive` carry
unmaintained advisories. `ttf-parser` comes from egui; the other three come
with `zbus`, which the tray (ksni) and `dark-light` (OS dark-mode detection)
use to talk to the desktop. `cargo audit` treats unmaintained as warnings;
`deny.toml` sets `unmaintained = "workspace"`, so `cargo deny check` fails
only if a *direct* dependency becomes unmaintained (vulnerabilities always
fail). Nothing here can be dropped without giving up the tray or egui.

Gone since 2026-12-26: `dark-light` 3 no longer uses `async-std`
(discontinued), which also brought in `pin-utils`.

## Yanked: async-executor 1.14.0

Fixed: `cargo update -p async-executor` → 1.14.1 (2026-11-05); the
committed `Cargo.lock` now pins it.

## Yanked: serde 1.0.229, pin-project-lite 0.2.17, owned_ttf_parser 0.25.1

Fixed 2026-12-26 by moving `Cargo.lock` to serde 1.0.230 (with serde_core
and serde_derive), pin-project-lite 0.2.19 and owned_ttf_parser 0.25.3.
The last one needs ab_glyph 0.2.33 with it: 0.2.32 allows it but does not
compile against it.
`cargo audit` then lists no yanked crates; only the unmaintained ones above
remain.

## Release build tools

linuxdeploy, appimagetool and the AppImage runtime are pinned to tagged
releases and SHA-256 verified before they run
(`packaging/appimage/tools.sh`); nothing is fetched from a `continuous`
tag.

## Releases

Releases are built on the maintainer's machine with
`packaging/appimage/build.sh`, in a container with the pinned tools above,
and uploaded by hand with their `.sha256`. GitHub Actions is not used.

Two workflow files remain in the repo for anyone who wants to build there.
They differ in how far they trust the code they build:

`.github/workflows/release.yml` (disabled on GitHub) runs on a version tag
and does everything in one job, whose token may write releases. Checkout does
not store that token and only the last step is given it, but there is no
separate read-only build job.

`.github/workflows/appimage.yml` (started by hand) builds the tagged source (and refuses a
tag that doesn't match `Cargo.toml`) in a job with a read-only token that
is not left in `.git/config`, so dependency build scripts can't write to
the repo. A separate publish job, which runs no project code, attaches the
files and never replaces existing assets. Actions are pinned to commit
SHAs.

## Disk tools and administrator rights

The app itself never runs as root. The disk checks that need it start
`pkexec /bin/sh -s`, so polkit asks for the password each time and nothing
is remembered. The script (`crates/tmog-core/src/disktools/run.rs`) is a
constant sent over stdin, not a file someone could swap. The device and
mount point are positional arguments and are never pasted into it. It sets
its own `PATH` and calls only report-only tool modes;
`tests/disktools_images.rs` checks that the images are byte-identical
afterwards. Closing the pipe stops the running tool, so cancelling a check or
quitting the app leaves nothing running as root.

## Memory dumps

A dump runs `gdb` through the same constant-script path
(`crates/tmog-core/src/memdump.rs`). The app creates the output file itself,
owner-only, and root writes to that open file through `/proc/<app>/fd/<n>`,
so root never opens a path another program could swap. The file has no name
until the dump is complete, so quitting midway leaves nothing on disk. gdb is told not to
load init files, auto-load scripts or symbols, or to contact debuginfod. The
pid is checked against the start time of the process that was clicked, and a
process left stopped by a cancelled dump is resumed.
