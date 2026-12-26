#!/usr/bin/env bash
# Package how this Linux exposes disk IO, for rsTMOG.
#
# Disk read/write/busy figures are missing on some machines because
# /proc/diskstats and /sys/class/block do not look the same on every
# kernel. LUKS roots show up under a mapper name, partitions often have
# no model or rotational file of their own, and older kernels publish
# fewer diskstats columns. This script samples those sources, records
# which files the current reader actually opens, and writes a tarball
# that can be sent back.
#
# Read-only. It never writes under /proc, /sys, or /dev. The only files
# it creates are the report directory and the tarball.
#
#   bash scripts/disk-report/collect.sh
#   bash scripts/disk-report/collect.sh --note "Summary disk line is dashes"
#   bash scripts/disk-report/collect.sh --self-test
#
# Requires bash 4.3 or newer. Nothing else (no Rust, no root).
if [ -z "${BASH_VERSION:-}" ]; then
  echo "This collector needs bash." >&2
  exit 1
fi
set -euo pipefail
shopt -s nullglob
export LC_ALL=C

COLLECTOR_VERSION=2
MAX_BYTES=262144
MAX_DETAIL=128
INTERVAL=1
ROOT=/
OUT=
NOTE=
SELF_TEST=0

# Populated by redact_line. Not written into the report.
declare -A ALIAS=()
IDN=0
REDACT_USER=
REDACT_HOME=
REDACT_HOST=

declare -A T0_RSEC=() T0_WSEC=() T0_TICKS=() T0_FIELDS=()
declare -A T1_RSEC=() T1_WSEC=() T1_TICKS=() T1_FIELDS=()
declare -a T0_ORDER=() T1_ORDER=()
declare -a SHORT_DROPPED=()
ELAPSED_MS=0

usage() {
  cat <<'EOF'
Usage: collect.sh [--interval SEC] [--out DIR] [--note TEXT] [--root DIR]

Write a tarball describing this machine's disk counters and the files
rsTMOG reads. Send the .tar.gz. Serial numbers, the hostname, home
paths, and UUIDs are removed before anything is written.

  --interval SEC   seconds between the two /proc/diskstats samples (default 1)
  --out DIR        report directory (default: ./rstmog-disk-report-<distro>-<kernel>-<utc>)
  --note TEXT      one line about what looks wrong; stored in the report
  --root DIR       read proc/sys from DIR instead of / (tests)
  --self-test      check the collector against a fake LUKS + NVMe tree
EOF
}

while [[ $# -gt 0 ]]; do
  case $1 in
    --interval)
      INTERVAL=${2:-}
      shift 2
      ;;
    --out)
      OUT=${2:-}
      shift 2
      ;;
    --note)
      NOTE=${2:-}
      shift 2
      ;;
    --root)
      ROOT=${2:-}
      shift 2
      ;;
    --self-test)
      SELF_TEST=1
      shift
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ ! $INTERVAL =~ ^[0-9]+([.][0-9]+)?$ ]]; then
  echo "Interval must be a number of seconds." >&2
  exit 2
fi

ROOT=${ROOT%/}
[[ -n $ROOT ]] || ROOT=/

under() {
  local rel=${1#/}
  if [[ $ROOT == / ]]; then
    printf '/%s' "$rel"
  else
    printf '%s/%s' "$ROOT" "$rel"
  fi
}

# --- redaction ---------------------------------------------------------------

sed_escape() {
  printf '%s' "$1" | sed -e 's/[.[\*^$()+?{|\\]/\\&/g'
}

host_is_generic() {
  case $1 in
    '' | localhost | localhost.localdomain | linux | fedora | ubuntu | debian | arch | cachyos)
      return 0
      ;;
  esac
  [[ ${#1} -lt 4 ]]
}

redact_line() {
  local s=$1 u a re
  re='[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}'
  while [[ $s =~ $re ]]; do
    u=${BASH_REMATCH[0]}
    a=${ALIAS[$u]:-}
    if [[ -z $a ]]; then
      IDN=$((IDN + 1))
      a="<id-$IDN>"
      ALIAS[$u]=$a
    fi
    s=${s//"$u"/$a}
  done
  re='(^|[^0-9A-Fa-f])([0-9A-Fa-f]{32})([^0-9A-Fa-f]|$)'
  while [[ $s =~ $re ]]; do
    u=${BASH_REMATCH[2]}
    a=${ALIAS[$u]:-}
    if [[ -z $a ]]; then
      IDN=$((IDN + 1))
      a="<hex-$IDN>"
      ALIAS[$u]=$a
    fi
    s=${s//"$u"/$a}
  done
  if [[ -n $REDACT_HOME && $REDACT_HOME != / ]]; then
    s=${s//"$REDACT_HOME"/<home>}
  fi
  if [[ ${#REDACT_USER} -ge 3 && $REDACT_USER != root ]]; then
    local eu
    eu=$(sed_escape "$REDACT_USER")
    s=$(printf '%s' "$s" | sed -E "s#(^|/)${eu}(/|$)#\\1<user>\\2#g")
  fi
  if ! host_is_generic "$REDACT_HOST"; then
    local eh
    eh=$(sed_escape "$REDACT_HOST")
    s=$(printf '%s' "$s" | sed -E "s#(^|[^[:alnum:]_-])${eh}([^[:alnum:]_-]|$)#\\1<host>\\2#g")
  fi
  # CIFS and similar mounts put the login in options: username=, password=, credentials=.
  s=$(printf '%s' "$s" | sed -E 's/([Uu]ser(name)?|[Pp]ass(word|wd)?|[Ss]ecret|[Tt]oken|[Cc]redentials|[Dd]omain)=[^ ,]+/\1=<redacted>/g')
  s=$(printf '%s' "$s" | sed -E 's/(^|[^0-9])([0-9]{1,3}\.){3}[0-9]{1,3}([^0-9]|$)/\1<ip>\3/g')
  printf '%s' "$s"
}

redact_stream() {
  local line
  while IFS= read -r line || [[ -n ${line:-} ]]; do
    printf '%s\n' "$(redact_line "$line")"
  done
}

read_oneline() {
  local f=$1 s
  [[ -f $f && -r $f ]] || return 1
  IFS= read -r s <"$f" || true
  s=${s#"${s%%[![:space:]]*}"}
  s=${s%"${s##*[![:space:]]}"}
  printf '%s' "$s"
}

# --- name rules (keep in step with crates/tmog-core/src/diskstats.rs) --------

is_physical_name() {
  case $1 in
    loop* | ram* | zram* | zd* | dm-*) return 1 ;;
    *) return 0 ;;
  esac
}

looks_like_partition() {
  local name=$1 rest tail head
  case $name in
    mmcblk*)
      rest=${name#mmcblk}
      [[ $rest == *p* ]]
      ;;
    nvme*)
      rest=${name#nvme}
      [[ $rest == *p* ]] || return 1
      tail=${rest##*p}
      [[ -n $tail && $tail =~ ^[0-9]+$ ]] || return 1
      head=${rest%"p$tail"}
      [[ -n $head ]]
      ;;
    sd* | vd* | hd*)
      if [[ $name == sd* ]]; then
        rest=${name#sd}
      elif [[ $name == vd* ]]; then
        rest=${name#vd}
      else
        rest=${name#hd}
      fi
      [[ $rest =~ ^[^0-9]+[0-9]+$ ]]
      ;;
    *) return 1 ;;
  esac
}

physical_disk_name() {
  local name=$1 tail head bare
  if ! looks_like_partition "$name"; then
    printf '%s\n' "$name"
    return
  fi
  case $name in
    nvme* | mmcblk*)
      tail=${name##*p}
      if [[ -n $tail && $tail =~ ^[0-9]+$ ]]; then
        head=${name%"p$tail"}
        if [[ -n $head ]]; then
          printf '%s\n' "$head"
          return
        fi
      fi
      ;;
  esac
  bare=$name
  while [[ $bare =~ [0-9]$ ]]; do
    bare=${bare%?}
  done
  if [[ -n $bare ]]; then
    printf '%s\n' "$bare"
  else
    printf '%s\n' "$name"
  fi
}

parent_disk_name() {
  local name=$1 p dir link
  p=$(physical_disk_name "$name")
  if [[ $p != "$name" ]]; then
    printf '%s\n' "$p"
    return
  fi
  dir=$(under "sys/class/block/$name")
  if [[ -L $dir ]]; then
    link=$(readlink "$dir")
    p=${link%/"$name"}
    p=${p##*/}
    if [[ -n $p && $p != "$name" && $p != . && $p != .. ]]; then
      printf '%s\n' "$p"
    fi
  fi
}

# --- diskstats ---------------------------------------------------------------

clear_map() {
  local -n _m=$1
  local k
  if ((${#_m[@]})); then
    for k in "${!_m[@]}"; do
      unset "_m[$k]"
    done
  fi
}

load_diskstats() {
  local file=$1
  local -n _rsec=$2 _wsec=$3 _ticks=$4 _fields=$5 _order=$6
  local line nf name
  SHORT_DROPPED=()
  _order=()
  clear_map "$2"
  clear_map "$3"
  clear_map "$4"
  clear_map "$5"
  [[ -f $file ]] || return 0
  while IFS= read -r line || [[ -n ${line:-} ]]; do
    [[ -n ${line//[[:space:]]/} ]] || continue
    local -a f=()
    read -r -a f <<<"$line"
    nf=${#f[@]}
    if ((nf < 3)); then
      SHORT_DROPPED+=("fields=$nf")
      continue
    fi
    name=${f[2]}
    if ((nf < 14)); then
      SHORT_DROPPED+=("$name fields=$nf")
      continue
    fi
    _order+=("$name")
    _fields[$name]=$nf
    _rsec[$name]=${f[5]}
    _wsec[$name]=${f[9]}
    _ticks[$name]=${f[12]}
  done <"$file"
}

emit_deltas() {
  local name dr dw di stuck any=0
  local -A seen=()
  for name in "${T0_ORDER[@]+"${T0_ORDER[@]}"}" "${T1_ORDER[@]+"${T1_ORDER[@]}"}"; do
    [[ -n $name ]] || continue
    [[ -z ${seen[$name]+x} ]] || continue
    seen[$name]=1
    [[ -n ${T0_RSEC[$name]+x} && -n ${T1_RSEC[$name]+x} ]] || continue
    if ((T1_RSEC[$name] < T0_RSEC[$name] || T1_WSEC[$name] < T0_WSEC[$name] || T1_TICKS[$name] < T0_TICKS[$name])); then
      printf 'delta %s: counter-reset\n' "$name"
      any=1
      continue
    fi
    dr=$((T1_RSEC[$name] - T0_RSEC[$name]))
    dw=$((T1_WSEC[$name] - T0_WSEC[$name]))
    di=$((T1_TICKS[$name] - T0_TICKS[$name]))
    if ((dr == 0 && dw == 0 && di == 0)); then
      continue
    fi
    any=1
    stuck=
    if ((di == 0 && (dr > 0 || dw > 0))); then
      stuck=' stuck-busy'
    fi
    printf 'delta %s: read_sectors=%s write_sectors=%s io_ticks=%s%s\n' \
      "$name" "$dr" "$dw" "$di" "$stuck"
  done
  if ((any == 0)); then
    printf 'counters-moved: none\n'
  fi
}

# --- sysfs helpers -----------------------------------------------------------

list_block_names() {
  local d p
  d=$(under sys/class/block)
  [[ -d $d ]] || return 0
  for p in "$d"/*; do
    basename "$p"
  done | sort
}

slaves_of() {
  local d p
  d=$(under "sys/class/block/$1/slaves")
  [[ -d $d ]] || return 0
  for p in "$d"/*; do
    basename "$p"
  done | sort
}

is_partition_node() {
  local f v
  f=$(under "sys/class/block/$1/partition")
  [[ -f $f && -r $f ]] || return 1
  v=$(read_oneline "$f") || return 1
  [[ $v != 0 ]]
}

partition_heuristic_yes() {
  looks_like_partition "$1"
}

sampled_name() {
  local name=$1
  [[ -n ${T1_FIELDS[$name]+x} ]] || return 1
  is_physical_name "$name" || return 1
  is_partition_node "$name" && return 1
  return 0
}

dm_kind() {
  local u=$1
  case $u in
    CRYPT-LUKS2-*) printf 'LUKS2' ;;
    CRYPT-LUKS1-*) printf 'LUKS1' ;;
    CRYPT-PLAIN-*) printf 'dm-plain' ;;
    CRYPT-*) printf 'dm-crypt' ;;
    LVM-*) printf 'LVM' ;;
    mpath-*) printf 'multipath' ;;
    *) printf 'dm' ;;
  esac
}

dev_link_basename() {
  local devpath=$1 p t
  p=$(under "$devpath")
  if [[ -L $p ]]; then
    t=$(readlink "$p")
    printf '%s\n' "${t##*/}"
    return 0
  fi
  if [[ $ROOT == / && -L $devpath ]]; then
    t=$(readlink "$devpath")
    printf '%s\n' "${t##*/}"
  fi
}

resolve_block_name() {
  local base=$1 d n found= linkname=
  RESOLVED=
  RESOLVED_VIA=
  local dir
  dir=$(under "sys/class/block/$base")
  if [[ -e $dir || -L $dir ]]; then
    RESOLVED=$base
    RESOLVED_VIA=sysfs
    return 0
  fi
  for d in "$(under sys/class/block)"/*/dm/name; do
    [[ -f $d ]] || continue
    n=$(read_oneline "$d")
    if [[ $n == "$base" ]]; then
      found=$(basename "$(dirname "$(dirname "$d")")")
      break
    fi
  done
  linkname=$(dev_link_basename "/dev/mapper/$base" || true)
  if [[ -z $linkname ]]; then
    linkname=$(dev_link_basename "/dev/$base" || true)
  fi
  if [[ -n $found && -n $linkname && $found != "$linkname" ]]; then
    RESOLVED_DISAGREE="$found $linkname"
  else
    RESOLVED_DISAGREE=
  fi
  if [[ -n $found ]]; then
    RESOLVED=$found
    RESOLVED_VIA=dm-name
    if [[ -n $linkname ]]; then
      RESOLVED_VIA=dm-name+symlink
    fi
    return 0
  fi
  if [[ -n $linkname ]]; then
    RESOLVED=$linkname
    RESOLVED_VIA=symlink
    return 0
  fi
  return 1
}

walk_whole_disks() {
  local name=$1
  case " $WALK_SEEN " in
    *" $name "*) return ;;
  esac
  WALK_SEEN+=" $name"
  if is_partition_node "$name" || partition_heuristic_yes "$name"; then
    local parent
    parent=$(parent_disk_name "$name")
    if [[ -n $parent && $parent != "$name" ]]; then
      WHOLE_DISKS+=("$parent")
    else
      WHOLE_DISKS+=("$name")
    fi
    return
  fi
  local slaves=() s
  mapfile -t slaves < <(slaves_of "$name")
  if ((${#slaves[@]} == 0)); then
    WHOLE_DISKS+=("$name")
    return
  fi
  for s in "${slaves[@]}"; do
    walk_whole_disks "$s"
  done
}

# Same rule as root_disk in crates/tmog-core/src/diskstats.rs: walk dm
# layers down to whole disks; a volume over several keeps its own name.
reader_root_name() {
  local READER_DISKS=()
  reader_walk "$1" 8
  if ((${#READER_DISKS[@]} == 1)); then
    printf '%s\n' "${READER_DISKS[0]}"
  else
    printf '%s\n' "$1"
  fi
}

reader_walk() {
  local name=$1 depth=$2 s
  local slaves=()
  if [[ $name == dm-* ]] && ((depth > 0)); then
    mapfile -t slaves < <(slaves_of "$name")
  fi
  if ((${#slaves[@]})); then
    for s in "${slaves[@]}"; do
      reader_walk "$s" $((depth - 1))
    done
    return
  fi
  name=$(reader_whole_disk "$name")
  case " ${READER_DISKS[*]-} " in
    *" $name "*) ;;
    *) READER_DISKS+=("$name") ;;
  esac
}

reader_whole_disk() {
  if is_partition_node "$1"; then
    basename "$(dirname "$(readlink -f "$(under "sys/class/block/$1")")")"
  else
    printf '%s\n' "$1"
  fi
}

# --- report body -------------------------------------------------------------

manifest() {
  printf '%-6s %10s  %s\n' "$1" "${3:-}" "$2" >>"$OUT/manifest.txt"
}

copy_text() {
  local rel=$1 dest=$OUT/raw/$2 src bytes
  src=$(under "$rel")
  mkdir -p "$(dirname "$dest")"
  if [[ ! -e $src && ! -L $src ]]; then
    manifest miss "$rel"
    return 1
  fi
  if [[ ! -r $src ]]; then
    manifest deny "$rel"
    return 1
  fi
  if [[ -d $src ]]; then
    manifest dir "$rel"
    return 1
  fi
  bytes=$(wc -c <"$src" | tr -d ' ')
  if ((bytes > MAX_BYTES)); then
    head -c "$MAX_BYTES" "$src" | redact_stream >"$dest"
    printf '\n' >>"$dest"
    manifest trunc "$rel" "$bytes"
  else
    redact_stream <"$src" >"$dest"
    manifest ok "$rel" "$bytes"
  fi
}

copy_if_present() {
  local rel=$1 dest=$2 src
  src=$(under "$rel")
  [[ -f $src && -r $src ]] || return 0
  copy_text "$rel" "$dest" || true
}

write_names() {
  local dir=$1 dest=$2 p
  [[ -d $dir ]] || return 0
  : >"$dest"
  for p in "$dir"/*; do
    basename "$p"
  done | sort >"$dest"
}

now_ms() {
  local t
  t=$(date +%s%3N 2>/dev/null || true)
  if [[ $t =~ ^[0-9]{13,}$ ]]; then
    printf '%s' "$t"
    return
  fi
  printf '%s000' "$(date +%s)"
}

check_space() {
  local dir=$1 avail
  mkdir -p "$dir"
  avail=$(df -Pk "$dir" | awk 'NR==2 {print $4}')
  if [[ ! $avail =~ ^[0-9]+$ ]]; then
    echo "Could not read free space on $dir" >&2
    exit 1
  fi
  if ((avail < 1048576)); then
    echo "Stopping: $dir has ${avail} KB free, under 1 GB." >&2
    exit 1
  fi
}

os_release_field() {
  local key=$1 file=$OUT/raw/os-release line
  [[ -f $file ]] || return 0
  line=$(grep -E "^${key}=" "$file" | head -n 1 || true)
  line=${line#${key}=}
  line=${line#\"}
  line=${line%\"}
  printf '%s' "$line"
}

probe_file() {
  local name=$1 rel=$2 role=$3 f v
  f=$(under "sys/class/block/$name/$rel")
  if [[ -f $f && -r $f ]]; then
    v=$(redact_line "$(read_oneline "$f")")
    printf 'probe %s %s: hit [%s] %s\n' "$name" "$rel" "$v" "$role"
  elif [[ -e $f || -L $f ]]; then
    printf 'probe %s %s: deny %s\n' "$name" "$rel" "$role"
  else
    printf 'probe %s %s: miss %s\n' "$name" "$rel" "$role"
  fi
}

mb_rate() {
  awk -v ds="$1" -v ms="$2" 'BEGIN {
    if (ms <= 0) { printf "-"; exit }
    rate = (ds * 512) / (ms / 1000) / 1000000
    printf "%.1f MB/s", rate
  }'
}

busy_pct() {
  awk -v d="$1" -v ms="$2" 'BEGIN {
    if (ms <= 0) { printf "-"; exit }
    p = d * 100 / ms
    if (p < 0) p = 0
    if (p > 100) p = 100
    printf "%.0f%%", p
  }'
}

type_word() {
  case $1 in
    1) printf 'HDD' ;;
    '') printf '?' ;;
    *) printf 'SSD' ;;
  esac
}

detail_one() {
  local name=$1 dest dir rel
  dest=$OUT/raw/devices/$name
  mkdir -p "$dest"
  dir=$(under "sys/class/block/$name")
  if [[ -L $dir ]]; then
    readlink "$dir" | redact_stream >"$dest/link.txt" || true
  fi
  write_names "$dir" "$dest/names.txt"
  write_names "$dir/queue" "$dest/queue-names.txt"
  write_names "$dir/device" "$dest/device-names.txt"
  write_names "$dir/dm" "$dest/dm-names.txt"
  write_names "$dir/md" "$dest/md-names.txt"
  write_names "$dir/slaves" "$dest/slaves.txt"
  write_names "$dir/holders" "$dest/holders.txt"
  local files=(
    size stat partition ro removable inflight
    queue/rotational queue/hw_sector_size queue/logical_block_size
    queue/physical_block_size queue/scheduler
    device/model device/vendor device/rev device/transport device/firmware_rev device/type
    dm/name dm/uuid dm/suspended
    md/level md/raid_disks md/array_state
  )
  for rel in "${files[@]}"; do
    copy_if_present "sys/class/block/$name/$rel" "devices/$name/${rel//\//__}"
  done
}

run() {
  : "${REDACT_USER:=${USER:-}}"
  : "${REDACT_HOME:=${HOME:-}}"
  if [[ -z ${REDACT_HOST:-} && -r $(under proc/sys/kernel/hostname) ]]; then
    REDACT_HOST=$(tr -d '\n' <"$(under proc/sys/kernel/hostname)")
  fi
  if host_is_generic "${REDACT_HOST:-}"; then
    REDACT_HOST=
  fi
  IDN=0
  if ((${#ALIAS[@]})); then
    local k
    for k in "${!ALIAS[@]}"; do
      unset "ALIAS[$k]"
    done
  fi

  local parent base
  if [[ -z $OUT ]]; then
    local id kern stamp
    id=$(grep -E '^ID=' "$(under etc/os-release)" 2>/dev/null | head -n 1 | cut -d= -f2 | tr -d '"' || true)
    [[ -n $id ]] || id=unknown
    kern=$(tr -d '\n' <"$(under proc/sys/kernel/osrelease)" 2>/dev/null || true)
    [[ -n $kern ]] || kern=unknown
    kern=${kern//\//-}
    stamp=$(date -u +%Y%m%dT%H%M%SZ)
    OUT=$PWD/rstmog-disk-report-${id}-${kern}-${stamp}
  fi
  parent=$(dirname "$OUT")
  base=$(basename "$OUT")
  check_space "$parent"
  parent=$(cd "$parent" && pwd)
  OUT=$parent/$base
  umask 077
  if [[ -e $OUT ]]; then
    echo "Refusing to overwrite $OUT" >&2
    exit 1
  fi
  mkdir -p "$OUT/raw/devices"
  : >"$OUT/manifest.txt"
  umask 077

  copy_text proc/mounts mounts || true
  copy_text proc/self/mountinfo mountinfo || true
  copy_text proc/cmdline cmdline || true
  copy_text etc/os-release os-release || true
  copy_text proc/sys/kernel/osrelease kernel-release || true
  copy_text proc/sys/kernel/ostype kernel-ostype || true
  copy_text proc/version proc-version || true
  copy_text proc/partitions partitions || true
  copy_text proc/pressure/io pressure-io || true
  copy_text proc/mdstat mdstat || true
  copy_text proc/1/comm pid1 || true
  copy_text proc/self/cgroup self-cgroup || true

  local t0 t1
  t0=$(now_ms)
  copy_text proc/diskstats diskstats.t0 || true
  sleep "$INTERVAL"
  t1=$(now_ms)
  copy_text proc/diskstats diskstats.t1 || true
  ELAPSED_MS=$((t1 - t0))
  if ((ELAPSED_MS < 0)); then
    ELAPSED_MS=0
  fi

  load_diskstats "$OUT/raw/diskstats.t0" T0_RSEC T0_WSEC T0_TICKS T0_FIELDS T0_ORDER
  local -a dropped_t0=("${SHORT_DROPPED[@]+"${SHORT_DROPPED[@]}"}")
  load_diskstats "$OUT/raw/diskstats.t1" T1_RSEC T1_WSEC T1_TICKS T1_FIELDS T1_ORDER

  # cgroup IO, when this process is in a v2 cgroup that publishes io.stat.
  if [[ -f $OUT/raw/self-cgroup ]]; then
    local cgpath
    cgpath=$(grep -E '^0::' "$OUT/raw/self-cgroup" | head -n 1 | cut -d: -f3 || true)
    if [[ -n $cgpath ]]; then
      local cgrel=sys/fs/cgroup${cgpath%/}/io.stat
      copy_text "$cgrel" cgroup-io.stat || true
    fi
  fi

  if [[ -d $(under proc/spl/kstat/zfs) ]]; then
    manifest ok proc/spl/kstat/zfs dir
  else
    manifest miss proc/spl/kstat/zfs
  fi
  if [[ -d $(under sys/fs/btrfs) ]]; then
    manifest ok sys/fs/btrfs dir
  else
    manifest miss sys/fs/btrfs
  fi
  if [[ -d $(under sys/block) ]]; then
    manifest ok sys/block dir
  else
    manifest miss sys/block
  fi
  if [[ -d $(under sys/class/block) ]]; then
    manifest ok sys/class/block dir
  else
    manifest miss sys/class/block
  fi

  local -a blocks=()
  mapfile -t blocks < <(list_block_names)

  # Resolve from the raw mount table so mapper symlinks still match.
  # summary.txt prints the redacted form.
  local root_dev= root_base= root_fstype= root_opts=
  local raw_mounts dev mnt fstype opts
  raw_mounts=$(under proc/mounts)
  if [[ -f $raw_mounts ]]; then
    while read -r dev mnt fstype opts _; do
      [[ $mnt == / ]] || continue
      root_dev=$dev
      root_fstype=$fstype
      root_opts=$opts
      root_base=${dev##*/}
      break
    done <"$raw_mounts"
  fi
  RESOLVED=
  RESOLVED_VIA=
  RESOLVED_DISAGREE=
  if [[ -n $root_base ]]; then
    resolve_block_name "$root_base" || true
  fi
  WALK_SEEN=
  WHOLE_DISKS=()
  if [[ -n $RESOLVED ]]; then
    walk_whole_disks "$RESOLVED"
  fi
  declare -A FORCE=()
  local w
  for w in "${WHOLE_DISKS[@]+"${WHOLE_DISKS[@]}"}"; do
    [[ -n $w ]] || continue
    FORCE[$w]=1
  done
  if [[ -n $RESOLVED ]]; then
    FORCE[$RESOLVED]=1
  fi

  local name detailed=0 skipped_detail=0 loop_n=0 ram_n=0
  for name in "${blocks[@]+"${blocks[@]}"}"; do
    case $name in
      loop*)
        loop_n=$((loop_n + 1))
        [[ -n ${FORCE[$name]+x} ]] || continue
        ;;
      ram*)
        ram_n=$((ram_n + 1))
        [[ -n ${FORCE[$name]+x} ]] || continue
        ;;
    esac
    if [[ -z ${FORCE[$name]+x} ]] && ((detailed >= MAX_DETAIL)); then
      skipped_detail=$((skipped_detail + 1))
      continue
    fi
    detail_one "$name"
    detailed=$((detailed + 1))
  done

  if [[ $ROOT == / ]]; then
    if command -v lsblk >/dev/null 2>&1; then
      if lsblk -o NAME,TYPE,SIZE,ROTA,TRAN,MODEL,FSTYPE,PKNAME,MOUNTPOINT --pairs >"$OUT/raw/lsblk.txt.tmp" 2>"$OUT/raw/lsblk.err"; then
        redact_stream <"$OUT/raw/lsblk.txt.tmp" >"$OUT/raw/lsblk.txt"
        rm -f "$OUT/raw/lsblk.txt.tmp" "$OUT/raw/lsblk.err"
        manifest ok lsblk
      else
        manifest fail lsblk
        rm -f "$OUT/raw/lsblk.txt.tmp"
      fi
    else
      manifest miss lsblk
    fi
    if command -v findmnt >/dev/null 2>&1; then
      if findmnt -rno TARGET,SOURCE,FSTYPE >"$OUT/raw/findmnt.txt.tmp" 2>"$OUT/raw/findmnt.err"; then
        redact_stream <"$OUT/raw/findmnt.txt.tmp" >"$OUT/raw/findmnt.txt"
        rm -f "$OUT/raw/findmnt.txt.tmp" "$OUT/raw/findmnt.err"
        manifest ok findmnt
      else
        manifest fail findmnt
        rm -f "$OUT/raw/findmnt.txt.tmp"
      fi
    else
      manifest miss findmnt
    fi
  fi

  write_summary "$root_dev" "$root_base" "$root_fstype" "$root_opts" \
    "$loop_n" "$ram_n" "$detailed" "$skipped_detail" \
    "${dropped_t0[@]+"${dropped_t0[@]}"}"

  if [[ -n $NOTE ]]; then
    printf '%s\n' "$(redact_line "$NOTE")" >"$OUT/user-note.txt"
  fi

  cat >"$OUT/ABOUT.txt" <<EOF
rsTMOG disk report v${COLLECTOR_VERSION}

This archive is how one Linux machine publishes disk IO, and which of
those files the current rsTMOG reader opens. summary.txt is the pass
to read first. raw/ holds the redacted copies (diskstats twice, mounts,
and one directory per block device).

Serial numbers, the hostname, home-directory paths, and UUIDs are
removed. Mapper names keep a stable alias (<id-N>) so a LUKS name can
still be matched to dm/name inside this archive.

Send the .tar.gz next to this directory. A one-line description of
what the Disks or Summary page got wrong can go in user-note.txt.
EOF

  local tarpath=$parent/$(basename "$OUT").tar.gz
  tar -C "$parent" -czf "$tarpath" "$(basename "$OUT")"
  echo "Wrote $OUT"
  echo "Archive $tarpath"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$tarpath"
  fi
  echo "Send the archive. Serial numbers, the hostname, home paths, and UUIDs are removed."
}

write_summary() {
  local root_dev=$1 root_base=$2 root_fstype=$3 root_opts=$4
  local loop_n=$5 ram_n=$6 detailed=$7 skipped_detail=$8
  shift 8
  local -a dropped=("$@")
  {
    printf 'collector-version: %s\n' "$COLLECTOR_VERSION"
    printf 'sample-interval-ms: %s\n' "$ELAPSED_MS"
    printf 'distro: %s\n' "$(os_release_field PRETTY_NAME)"
    printf 'id: %s\n' "$(os_release_field ID)"
    local ver
    ver=$(os_release_field VERSION_ID)
    [[ -n $ver ]] || ver=$(os_release_field VERSION)
    [[ -n $ver ]] || ver='(none)'
    printf 'version: %s\n' "$ver"
    if [[ -f $OUT/raw/kernel-release ]]; then
      printf 'kernel: %s\n' "$(tr -d '\n' <"$OUT/raw/kernel-release")"
    else
      printf 'kernel: missing\n'
    fi
    if [[ $ROOT == / ]]; then
      printf 'arch: %s\n' "$(uname -m)"
      if command -v systemd-detect-virt >/dev/null 2>&1; then
        printf 'virt: %s\n' "$(systemd-detect-virt || true)"
      else
        printf 'virt: unknown\n'
      fi
      if command -v getconf >/dev/null 2>&1; then
        printf 'libc: %s\n' "$(getconf GNU_LIBC_VERSION 2>/dev/null || echo unknown)"
      fi
    else
      printf 'arch: (fixture root)\n'
      printf 'virt: (not probed)\n'
    fi
    if [[ -f $OUT/raw/pid1 ]]; then
      printf 'pid1: %s\n' "$(tr -d '\n' <"$OUT/raw/pid1")"
    fi
    local mods=() p n
    for p in "$(under sys/module)"/*; do
      n=$(basename "$p")
      case $n in
        nvme | nvme_core | nvme_fabrics | sd_mod | sr_mod | ahci | libata | virtio_blk | xen_blkfront | loop | zram | md_mod | btrfs | xfs | ext4 | usb_storage | uas | rbd | nbd | dm_*)
          mods+=("$n")
          ;;
      esac
    done
    if ((${#mods[@]})); then
      printf 'modules:'
      local m
      for m in $(printf '%s\n' "${mods[@]}" | sort); do
        printf ' %s' "$m"
      done
      printf '\n'
    else
      printf 'modules: none\n'
    fi

    printf '\n'
    printf 'reader:\n'
    printf '  diskstats tokens: [3]=reads [5]=sectors-read [7]=writes [9]=sectors-written [12]=io-ticks\n'
    printf '  sectors are 512 bytes. io-ticks is field 10, milliseconds doing IO.\n'
    printf '  14 tokens: kernel before 4.18. 18 tokens: discard (4.18). 20 tokens: flush (5.5).\n'
    printf '  lines under 14 tokens are dropped.\n'
    printf '  identity files opened on the whole disk: device/model, then device/../device/model, then queue/rotational\n'
    printf '  partition test: sys/class/block/NAME/partition nonzero. The name heuristic is separate.\n'
    printf '  hidden prefixes: loop ram zram zd dm-\n'
    printf '  Summary rates follow the root mount through dm slaves to the whole disk. A volume over several disks keeps its dm name.\n'
    printf '  Disks page type uses queue/rotational of the whole disk: 1=HDD, any other number=SSD, missing=?\n'
    printf '  Disks page model uses the identity files only; missing prints -\n'
    printf '  busy - means no delta was available. busy 0%% means io-ticks did not move.\n'

    printf '\n'
    path_line() {
      local rel=$1 label=$2
      if [[ -e $(under "$rel") || -L $(under "$rel") ]]; then
        printf 'collection-path %s: present\n' "$label"
      else
        printf 'collection-path %s: missing\n' "$label"
      fi
    }
    path_line proc/diskstats proc/diskstats
    path_line sys/class/block sys/class/block
    path_line sys/block sys/block
    path_line proc/pressure/io proc/pressure/io
    path_line proc/mdstat proc/mdstat
    path_line proc/spl/kstat/zfs zfs-kstat
    path_line sys/fs/btrfs btrfs-sysfs
    if [[ -f $OUT/raw/cgroup-io.stat ]]; then
      printf 'collection-path cgroup-io.stat: present\n'
    else
      printf 'collection-path cgroup-io.stat: missing\n'
    fi

    local class_n block_n
    class_n=$(list_block_names | wc -l | tr -d ' ')
    if [[ -d $(under sys/block) ]]; then
      block_n=$( (cd "$(under sys/block)" && printf '%s\n' * | wc -l) | tr -d ' ')
    else
      block_n=missing
    fi
    printf 'block-nodes: class=%s sys/block=%s\n' "$class_n" "$block_n"
    if [[ $block_n != "$class_n" && $block_n != missing ]]; then
      printf 'block-nodes-note: sys/block lists whole disks; class/block also lists partitions\n'
    fi

    printf '\n'
    printf 'root-mount-source: %s\n' "$(redact_line "${root_dev:-missing}")"
    printf 'root-fstype: %s\n' "${root_fstype:-missing}"
    printf 'root-options: %s\n' "$(redact_line "${root_opts:-}")"
    printf 'root-basename: %s\n' "$(redact_line "${root_base:-missing}")"
    local shown_base=
    [[ -n $root_base ]] && shown_base=$(redact_line "$root_base")
    if [[ -n $shown_base && -n ${T1_FIELDS[$shown_base]+x} ]]; then
      printf 'basename-in-diskstats: yes\n'
    else
      printf 'basename-in-diskstats: no\n'
    fi
    if [[ -n $RESOLVED ]]; then
      printf 'resolved-diskstats-name: %s\n' "$RESOLVED"
      printf 'resolved-via: %s\n' "$RESOLVED_VIA"
    else
      printf 'resolved-diskstats-name: none\n'
      printf 'resolved-via: none\n'
    fi
    if [[ -n ${RESOLVED_DISAGREE:-} ]]; then
      printf 'gap root: dm/name and symlink disagree (%s)\n' "$RESOLVED_DISAGREE"
    fi
    if [[ -n $RESOLVED ]]; then
      local ufile ukind
      ufile=$(under "sys/class/block/$RESOLVED/dm/uuid")
      if [[ -f $ufile && -r $ufile ]]; then
        ukind=$(dm_kind "$(redact_line "$(read_oneline "$ufile")")")
        printf 'dm-uuid-kind: %s\n' "$ukind"
      fi
      if is_physical_name "$RESOLVED"; then
        printf 'dm-name-filter: kept\n'
      else
        printf 'dm-name-filter: excluded\n'
      fi
    fi
    if ((${#WHOLE_DISKS[@]})); then
      local wd
      for wd in "${WHOLE_DISKS[@]}"; do
        printf 'underlying-whole-disk: %s\n' "$wd"
      done
    else
      printf 'underlying-whole-disk: none\n'
    fi

    local rname= show_name= lookup=
    if [[ $root_dev == /dev/* && -n $RESOLVED ]]; then
      rname=$(reader_root_name "$RESOLVED")
    elif [[ $root_dev == /dev/* && ${root_dev#/dev/} == "$root_base" ]]; then
      if is_physical_name "$root_base"; then
        rname=$(physical_disk_name "$root_base")
      fi
    fi
    if [[ -n $rname ]]; then
      show_name=$(redact_line "$rname")
      lookup=$rname
      if [[ -n ${T1_FIELDS[$show_name]+x} ]]; then
        lookup=$show_name
      fi
      printf 'rstmog-root-name: %s\n' "$show_name"
    else
      printf 'rstmog-root-name: (none)\n'
    fi
    if [[ -n $lookup && -n ${T1_FIELDS[$lookup]+x} ]]; then
      printf 'rstmog-root-sampled: yes\n'
      local dr=0 dw=0 di=0
      if [[ -n ${T0_RSEC[$lookup]+x} && -n ${T1_RSEC[$lookup]+x} ]]; then
        dr=$((T1_RSEC[$lookup] - T0_RSEC[$lookup]))
        dw=$((T1_WSEC[$lookup] - T0_WSEC[$lookup]))
        di=$((T1_TICKS[$lookup] - T0_TICKS[$lookup]))
      fi
      printf 'summary-would-show: %s  read %s  write %s  busy %s\n' \
        "$show_name" "$(mb_rate "$dr" "$ELAPSED_MS")" "$(mb_rate "$dw" "$ELAPSED_MS")" "$(busy_pct "$di" "$ELAPSED_MS")"
    else
      printf 'rstmog-root-sampled: no\n'
      if [[ -n $show_name ]]; then
        printf 'summary-would-show: %s  read -  write -  busy -\n' "$show_name"
      else
        printf 'summary-would-show: (disk line hidden)\n'
      fi
    fi
    if [[ -n $shown_base && -z ${T1_FIELDS[$shown_base]+x} ]]; then
      printf 'gap root: basename not in diskstats\n'
    fi
    if [[ -n $show_name && -z ${T1_FIELDS[$lookup]+x} ]] && ((${#WHOLE_DISKS[@]})); then
      printf 'gap root: summary looks up %s; sampled whole disk is %s\n' \
        "$show_name" "${WHOLE_DISKS[0]}"
    fi

    printf '\n'
    local -A field_hist=()
    local fn fc
    for fn in "${T1_ORDER[@]+"${T1_ORDER[@]}"}"; do
      fc=${T1_FIELDS[$fn]}
      field_hist[$fc]=$((${field_hist[$fc]:-0} + 1))
    done
    if ((${#field_hist[@]})); then
      printf 'diskstats-fields:'
      local key
      for key in $(printf '%s\n' "${!field_hist[@]}" | sort -n); do
        printf ' %s x%s' "$key" "${field_hist[$key]}"
      done
      printf '\n'
    else
      printf 'diskstats-fields: none\n'
    fi
    if ((${#dropped[@]})); then
      local dline
      for dline in "${dropped[@]}"; do
        printf 'dropped-short: %s\n' "$dline"
      done
    else
      printf 'dropped-short: none\n'
    fi
    printf 'loop-devices: %s\n' "$loop_n"
    printf 'ram-devices: %s\n' "$ram_n"
    printf 'devices-detailed: %s\n' "$detailed"
    if ((skipped_detail > 0)); then
      printf 'devices-not-detailed: %s\n' "$skipped_detail"
    fi

    printf '\n'
    local -a names=()
    mapfile -t names < <(list_block_names)
    for name in "${names[@]+"${names[@]}"}"; do
      case $name in
        loop* | ram*) continue ;;
      esac
      local part=disk rota= model= sampled=no hidden=no
      if is_partition_node "$name" || partition_heuristic_yes "$name"; then
        part=part
      fi
      case $name in
        dm-*) part=dm ;;
        md*) part=md ;;
        zram* | zd*) part=hidden ;;
      esac
      if ! is_physical_name "$name"; then
        hidden=yes
      fi
      local rf
      local id_node=$name
      if is_partition_node "$name"; then
        id_node=$(reader_whole_disk "$name")
      fi
      rf=$(under "sys/class/block/$id_node/queue/rotational")
      if [[ -f $rf && -r $rf ]]; then
        rota=$(read_oneline "$rf")
      fi
      local mf
      mf=$(under "sys/class/block/$id_node/device/model")
      if [[ -f $mf && -r $mf ]]; then
        model=$(redact_line "$(read_oneline "$mf")")
      fi
      if sampled_name "$name"; then
        sampled=yes
      fi
      local tw
      tw=$(type_word "$rota")
      if [[ $hidden == yes ]]; then
        printf 'device %s: hidden-by-name type=%s model=[%s]\n' "$name" "$tw" "${model:--}"
      else
        printf 'device %s: kind=%s sampled=%s type=%s model=[%s]\n' \
          "$name" "$part" "$sampled" "$tw" "${model:--}"
      fi
      local heur=no sysfs_part=no
      partition_heuristic_yes "$name" && heur=yes
      is_partition_node "$name" && sysfs_part=yes
      if [[ $heur != "$sysfs_part" ]]; then
        printf 'gap %s: partition heuristic=%s sysfs-partition=%s\n' "$name" "$heur" "$sysfs_part"
      fi
      # The reader opens these on the whole disk: the parent directory for
      # a partition, the node itself otherwise.
      local own_tag=rstmog-reads parent_tag=unread
      if [[ $sysfs_part == yes ]]; then
        own_tag=unread
        parent_tag=rstmog-reads
      fi
      probe_file "$name" queue/rotational "$own_tag"
      probe_file "$name" device/model "$own_tag"
      probe_file "$name" device/../device/model "$own_tag"
      probe_file "$name" ../queue/rotational "$parent_tag"
      probe_file "$name" ../device/model "$parent_tag"
      local own_rot parent_rot own_model parent_model
      own_rot=$(probe_value "$name" queue/rotational || true)
      parent_rot=$(probe_value "$name" ../queue/rotational || true)
      own_model=$(probe_value "$name" device/model || true)
      parent_model=$(probe_value "$name" ../device/model || true)
      if [[ $sysfs_part == no && -z $own_rot && -n $parent_rot ]]; then
        printf 'gap %s: rotational parent=[%s]\n' "$name" "$parent_rot"
      fi
      if [[ $sysfs_part == no && -z $own_model && -n $parent_model ]]; then
        printf 'gap %s: model parent=[%s]\n' "$name" "$parent_model"
      fi
      local read_m=0 write_m=0 busy=-
      if [[ -n ${T1_RSEC[$name]+x} ]]; then
        read_m=$((T1_RSEC[$name] * 512 / 1000000))
        write_m=$((T1_WSEC[$name] * 512 / 1000000))
      fi
      if [[ -n ${T0_TICKS[$name]+x} && -n ${T1_TICKS[$name]+x} ]]; then
        busy=$(busy_pct "$((T1_TICKS[$name] - T0_TICKS[$name]))" "$ELAPSED_MS")
      fi
      printf 'disks-page %s: read_m=%s write_m=%s type=%s busy=%s\n' \
        "$name" "$read_m" "$write_m" "$tw" "$busy"
    done

    printf '\n'
    emit_deltas

    # stat file vs the first diskstats sample (stat is copied just after).
    printf '\n'
    for name in "${names[@]+"${names[@]}"}"; do
      local statf
      statf=$OUT/raw/devices/$name/stat
      [[ -f $statf ]] || continue
      [[ -n ${T0_FIELDS[$name]+x} ]] || continue
      local scount
      scount=$(awk '{print NF; exit}' "$statf")
      local expect=$((T0_FIELDS[$name] - 3))
      if [[ $scount == "$expect" ]]; then
        printf 'stat-fields %s: %s matches-diskstats\n' "$name" "$scount"
      else
        printf 'stat-fields %s: %s diskstats-tail=%s\n' "$name" "$scount" "$expect"
      fi
    done
  } >"$OUT/summary.txt"
}

probe_value() {
  local f
  f=$(under "sys/class/block/$1/$2")
  [[ -f $f && -r $f ]] || return 1
  redact_line "$(read_oneline "$f")"
}

# --- self-test ---------------------------------------------------------------

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

assert_eq() {
  [[ $1 == "$2" ]] || fail "${3:-assert}: got [$1] want [$2]"
}

assert_part() {
  if looks_like_partition "$1"; then
    [[ $2 == yes ]] || fail "$1 should not look like a partition"
  else
    [[ $2 == no ]] || fail "$1 should look like a partition"
  fi
}

assert_phys() {
  if is_physical_name "$1"; then
    [[ $2 == yes ]] || fail "$1 should be hidden"
  else
    [[ $2 == no ]] || fail "$1 should be a physical candidate"
  fi
}

self_test() {
  assert_eq "$(physical_disk_name nvme1n1p2)" nvme1n1 nvme-part
  assert_eq "$(physical_disk_name nvme0n1)" nvme0n1 nvme-disk
  assert_eq "$(physical_disk_name sda1)" sda sda
  assert_eq "$(physical_disk_name mmcblk0p2)" mmcblk0 mmc
  assert_eq "$(physical_disk_name nvme0c1n1p2)" nvme0c1n1 nvme-ctrl
  assert_part sda1 yes
  assert_part sdb12 yes
  assert_part nvme0n1p1 yes
  assert_part vda2 yes
  assert_part mmcblk0p2 yes
  assert_part sda no
  assert_part nvme0n1 no
  assert_part nvme1n1 no
  assert_part zram0 no
  assert_part xvd1 no
  assert_part xvda1 no
  assert_phys nvme0n1 yes
  assert_phys sda yes
  assert_phys loop0 no
  assert_phys zram0 no
  assert_phys zd0 no
  assert_phys dm-0 no

  local tmp uuid uuid2
  tmp=$(mktemp -d)
  # shellcheck disable=SC2064
  trap "rm -rf '$tmp'" RETURN
  uuid=11111111-2222-4333-8444-555555555555
  uuid2=aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee
  (
    load_one() {
      cat >"$1"
    }
    d0=$tmp/t0
    d1=$tmp/t1
    load_one "$d0" <<EOF
259 0 testdisk 1 0 1000 0 1 0 100 0 0 10 10 0 0 0 0 0 0
259 1 otherdisk 1 0 100 0 1 0 100 0 0 10 10 0 0 0 0 0 0
EOF
    load_one "$d1" <<EOF
259 0 testdisk 1 0 2000 0 1 0 100 0 0 10 10 0 0 0 0 0 0
259 1 otherdisk 1 0 110 0 1 0 100 0 0 60 60 0 0 0 0 0 0
EOF
    load_diskstats "$d0" T0_RSEC T0_WSEC T0_TICKS T0_FIELDS T0_ORDER
    load_diskstats "$d1" T1_RSEC T1_WSEC T1_TICKS T1_FIELDS T1_ORDER
    ELAPSED_MS=1000
    emit_deltas >"$tmp/deltas.txt"
  )
  grep -q -F 'delta testdisk: read_sectors=1000 write_sectors=0 io_ticks=0 stuck-busy' "$tmp/deltas.txt" \
    || fail "stuck busy counter not reported"
  grep -q -F 'delta otherdisk: read_sectors=10 write_sectors=0 io_ticks=50' "$tmp/deltas.txt" \
    || fail "moving counter not reported"

  local fx=$tmp/root
  mkdir -p \
    "$fx/proc/sys/kernel" "$fx/proc/1" "$fx/proc/self" "$fx/proc/pressure" \
    "$fx/etc" "$fx/dev/mapper" \
    "$fx/sys/module/nvme" "$fx/sys/module/dm_crypt" "$fx/sys/module/btrfs" \
    "$fx/sys/fs/cgroup/fixture.slice" \
    "$fx/sys/devices/pci/nvme0" \
    "$fx/sys/devices/pci/nvme0n1/queue" \
    "$fx/sys/devices/pci/nvme0n1/nvme0n1p1" \
    "$fx/sys/devices/pci/nvme0n1/nvme0n1p2" \
    "$fx/sys/devices/virtual/block/dm-0/dm" \
    "$fx/sys/devices/virtual/block/dm-0/slaves" \
    "$fx/sys/devices/virtual/block/loop0" \
    "$fx/sys/devices/virtual/block/zram0" \
    "$fx/sys/class/block"

  printf 'Test SSD 9900\n' >"$fx/sys/devices/pci/nvme0/model"
  printf '0\n' >"$fx/sys/devices/pci/nvme0n1/queue/rotational"
  printf '10 0 1000 0 5 0 500 0 0 40 40 0 0 0 0 0 0\n' >"$fx/sys/devices/pci/nvme0n1/stat"
  printf '1000\n' >"$fx/sys/devices/pci/nvme0n1/size"
  ln -s ../nvme0 "$fx/sys/devices/pci/nvme0n1/device"
  printf '1\n' >"$fx/sys/devices/pci/nvme0n1/nvme0n1p1/partition"
  printf '2\n' >"$fx/sys/devices/pci/nvme0n1/nvme0n1p2/partition"
  printf 'luks-%s\n' "$uuid" >"$fx/sys/devices/virtual/block/dm-0/dm/name"
  printf 'CRYPT-LUKS2-%s-%s\n' "$uuid" "$uuid2" >"$fx/sys/devices/virtual/block/dm-0/dm/uuid"
  printf '90 0 1900 0 50 0 800 0 0 30 30 0 0 0 0 0 0\n' >"$fx/sys/devices/virtual/block/dm-0/stat"
  : >"$fx/sys/devices/virtual/block/dm-0/slaves/nvme0n1p2"
  ln -s ../../devices/pci/nvme0n1 "$fx/sys/class/block/nvme0n1"
  ln -s ../../devices/pci/nvme0n1/nvme0n1p1 "$fx/sys/class/block/nvme0n1p1"
  ln -s ../../devices/pci/nvme0n1/nvme0n1p2 "$fx/sys/class/block/nvme0n1p2"
  ln -s ../../devices/virtual/block/dm-0 "$fx/sys/class/block/dm-0"
  ln -s ../../devices/virtual/block/loop0 "$fx/sys/class/block/loop0"
  ln -s ../../devices/virtual/block/zram0 "$fx/sys/class/block/zram0"
  ln -s ../dm-0 "$fx/dev/mapper/luks-$uuid"

  cat >"$fx/proc/diskstats" <<EOF
259 0 nvme0n1 10 0 1000 0 5 0 500 0 0 40 40 0 0 0 0 0 0
259 1 nvme0n1p1 1 0 100 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
259 2 nvme0n1p2 9 0 900 0 5 0 500 0 0 40 40 0 0 0 0 0 0
253 0 dm-0 9 0 900 0 5 0 500 0 0 30 30 0 0 0 0 0 0
7 0 loop0 1 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
252 0 zram0 1 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
1 0 weirdshort 1 2
EOF
  cat >"$fx/proc/mounts" <<EOF
/dev/mapper/luks-$uuid / btrfs rw,relatime,subvol=/@ 0 0
/dev/nvme0n1p1 /boot ext4 rw 0 0
//10.1.2.3/share /home/fixtureuser cifs rw,username=fixtureuser,password=s3cret 0 0
EOF
  printf 'root=UUID=%s quiet\n' "$uuid" >"$fx/proc/cmdline"
  printf 'Linux version 9.9.9-fixture (builder@secret-host)\n' >"$fx/proc/version"
  printf '9.9.9-fixture\n' >"$fx/proc/sys/kernel/osrelease"
  printf 'Linux\n' >"$fx/proc/sys/kernel/ostype"
  printf 'secret-host\n' >"$fx/proc/sys/kernel/hostname"
  printf 'systemd\n' >"$fx/proc/1/comm"
  printf '0::/fixture.slice\n' >"$fx/proc/self/cgroup"
  printf 'some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=1\n' >"$fx/proc/pressure/io"
  printf '259:0 rbytes=10 wbytes=20\n' >"$fx/sys/fs/cgroup/fixture.slice/io.stat"
  cat >"$fx/etc/os-release" <<EOF
NAME="FixtureOS"
ID=fixtureos
VERSION_ID=1
PRETTY_NAME="FixtureOS 1 (secret-host)"
EOF

  REDACT_USER=fixtureuser
  REDACT_HOME=/home/fixtureuser
  REDACT_HOST=
  ROOT=$fx
  OUT=$tmp/report
  INTERVAL=0
  NOTE=
  run

  local sum=$OUT/summary.txt
  need() { grep -q -F -- "$1" "$sum" || fail "summary missing: $1"; }
  need 'collector-version: 2'
  need 'basename-in-diskstats: no'
  need 'resolved-diskstats-name: dm-0'
  need 'dm-uuid-kind: LUKS2'
  need 'dm-name-filter: excluded'
  need 'underlying-whole-disk: nvme0n1'
  need 'rstmog-root-name: nvme0n1'
  need 'rstmog-root-sampled: yes'
  need 'summary-would-show: nvme0n1  read '
  need 'gap root: basename not in diskstats'
  need 'probe nvme0n1p1 queue/rotational: miss unread'
  need 'probe nvme0n1p1 ../queue/rotational: hit [0] rstmog-reads'
  need 'probe nvme0n1p1 ../device/model: hit [Test SSD 9900] rstmog-reads'
  need 'device nvme0n1p1: kind=part sampled=no type=SSD model=[Test SSD 9900]'
  need 'probe nvme0n1 device/model: hit [Test SSD 9900] rstmog-reads'
  need 'probe nvme0n1 device/../device/model: miss rstmog-reads'
  need 'dropped-short: weirdshort fields=5'
  need 'diskstats-fields: 20 x'
  need 'counters-moved: none'
  need 'loop-devices: 1'
  grep -q -F 'hidden-by-name' "$sum" || fail "hidden devices not listed"
  grep -q -F 'device zram0: hidden-by-name' "$sum" || fail "zram not hidden"
  need 'collection-path cgroup-io.stat: present'
  need 'modules: btrfs dm_crypt nvme'

  if grep -R -a -F -q "$uuid" "$OUT"; then
    fail "uuid leaked into the report directory"
  fi
  if grep -R -a -F -q "$uuid2" "$OUT"; then
    fail "second uuid leaked"
  fi
  if grep -R -a -F -q 'secret-host' "$OUT"; then
    fail "hostname leaked"
  fi
  if grep -R -a -F -q 'fixtureuser' "$OUT"; then
    fail "username leaked"
  fi
  if grep -R -a -F -q 's3cret' "$OUT"; then
    fail "password leaked"
  fi
  if grep -R -a -F -q '10.1.2.3' "$OUT"; then
    fail "ip leaked"
  fi
  grep -q -F 'username=<redacted>' "$OUT/raw/mounts" || fail "cifs username not redacted"
  if tar -xOzf "$OUT.tar.gz" | grep -F -q "$uuid"; then
    fail "uuid leaked into the tarball"
  fi
  echo "disk-report self-test passed"
}

if ((SELF_TEST)); then
  self_test
else
  run
fi
