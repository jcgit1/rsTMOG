# Disk report

A one-file collector for machines where rsTMOG's disk read, write, or busy
figures are missing. The file to send that person is
[packaging/disk-report-kit/rstmog-disk-report-kit.tar.gz](../../packaging/disk-report-kit/rstmog-disk-report-kit.tar.gz).
The steps they follow are
[HOW-TO.txt](../../packaging/disk-report-kit/HOW-TO.txt). Nothing in the
report they send back is a serial number, a hostname, a home path, or a
raw UUID.

```sh
bash collect.sh
bash collect.sh --note "Summary shows a luks- name with dashes"
```

The script is read-only. It does not need root or a Rust toolchain. It
needs bash 4.3 or newer. It writes `rstmog-disk-report-<distro>-<kernel>-<utc>/`
and a `.tar.gz` of that directory in the current directory. Send the
tarball.

`--interval 2` waits two seconds between the two `/proc/diskstats`
samples, so the report can show which counters actually move. The default
is one second. Run it while the disk is doing something if the question
is a busy percentage that stays at zero.

## What the archive is for

`summary.txt` is the file to read first. It records:

- the distro, kernel, and the block modules that are loaded
- which of the kernel's disk interfaces exist (`/proc/diskstats`,
  `/sys/class/block`, pressure, cgroup `io.stat`, md, zfs, btrfs)
- how `/` is mounted, and which diskstats name that mount resolves to
- what the Summary page would print, using the same name rules as
  `crates/tmog-core/src/diskstats.rs`
- for each disk, whether the model and rotational files the reader opens
  are present, and whether the parent device has them one directory up
- two samples of the counters, and any device whose sector counts moved
  while its busy-time counter did not

`raw/` is the evidence: `diskstats.t0`, `diskstats.t1`, the mount table,
and one directory per block device with the sysfs attributes copied out.
Names such as `serial` are listed so we can see the file exists. The
contents of serial numbers, WWNs, and NQNs are not copied.

A `gap` line is a place the current reader and this kernel disagree.

Two layouts that rsTMOG 0.3.0 and earlier got wrong, and that this
collector (version 2) describes with the corrected rules:

- A LUKS or LVM root (`/dev/mapper/…`). diskstats calls that device
  `dm-N`. The Summary page follows `dm/name` and `slaves/` to the whole
  disk; older versions looked up the mapper name and printed dashes.
- A partition's model and type. sysfs keeps `device/model` and
  `queue/rotational` on the whole disk, one directory up. Older versions
  only looked at the partition and printed `-` and `?`.

A version 1 report shows both as `gap` lines.

## Check

```sh
bash scripts/disk-report/collect.sh --self-test
```

That builds a fake LUKS-on-NVMe tree, runs the collector against it, and
checks the gap lines and that the fake UUID, hostname, username, and
password did not land in the archive.
