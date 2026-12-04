#!/usr/bin/env bash
# cell-build.sh — Cell image builder.
#   cell-build.sh base-sync            build /var/lib/cell/base/skel-etc from a whitelist of host /etc
#   cell-build.sh build <Cellfile>     build image.tar.zst + manifest.json (only packages beyond the host)
set -euo pipefail
export LC_ALL=C

LIB=/var/lib/cell
SKEL=$LIB/base/skel-etc

die() { echo "cell-build: $*" >&2; exit 1; }
need_root() { [ "$(id -u)" = 0 ] || die "must run as root"; }

# Whitelisted /etc entries. pki is restricted to ca-trust, tls and rpm-gpg.
SKEL_COPY=(
  os-release redhat-release almalinux-release system-release system-release-cpe
  ld.so.conf ld.so.conf.d
  pki/ca-trust pki/tls pki/rpm-gpg ssl
  crypto-policies alternatives
  yum.repos.d dnf
  localtime locale.conf protocols services
  login.defs default/useradd
)
# Must never appear in skel-etc.
SKEL_FORBIDDEN=(ssh sudoers sudoers.d security sssd krb5.conf krb5.conf.d krb5.keytab NetworkManager)

base_sync() {
  need_root
  mkdir -p "$LIB/base"
  local tmp; tmp=$(mktemp -d "$LIB/base/.skel.XXXXXX")
  local p
  for p in "${SKEL_COPY[@]}"; do
    [ -e "/etc/$p" ] || [ -L "/etc/$p" ] || continue
    mkdir -p "$tmp/$(dirname "$p")"
    cp -a "/etc/$p" "$tmp/$p"
  done
  # Never carry private keys from the host.
  find "$tmp/pki" -type d -name private -prune -exec sh -c 'rm -rf "$1"/* "$1"/.[!.]* 2>/dev/null; true' _ {} \; 2>/dev/null || true

  cat > "$tmp/nsswitch.conf" <<'NSS'
passwd:     files
shadow:     files
group:      files
hosts:      files dns
services:   files
protocols:  files
NSS
  printf 'root:x:0:0:root:/root:/bin/bash\nnobody:x:65534:65534:Kernel Overflow User:/:/sbin/nologin\n' > "$tmp/passwd"
  printf 'root:x:0:\nnobody:x:65534:\n' > "$tmp/group"
  printf 'root:!*:19000:0:99999:7:::\nnobody:!*:19000::::::\n' > "$tmp/shadow"
  printf 'root:::\nnobody:::\n' > "$tmp/gshadow"
  chmod 0644 "$tmp/passwd" "$tmp/group" "$tmp/nsswitch.conf"
  chmod 0000 "$tmp/shadow" "$tmp/gshadow"
  printf '127.0.0.1   localhost localhost.localdomain\n::1         localhost localhost.localdomain\n' > "$tmp/hosts"
  chmod 0644 "$tmp/hosts"

  for p in "${SKEL_FORBIDDEN[@]}"; do
    [ ! -e "$tmp/$p" ] || { rm -rf "$tmp"; die "forbidden path copied: $p"; }
  done
  if grep -q '\$' "$tmp/shadow" "$tmp/gshadow"; then rm -rf "$tmp"; die "password hash found in generated shadow"; fi

  chmod 0755 "$tmp"
  rm -rf "$SKEL.old"
  [ ! -e "$SKEL" ] || mv "$SKEL" "$SKEL.old"
  mv "$tmp" "$SKEL"
  rm -rf "$SKEL.old"
  echo "skel-etc ready: $SKEL"
}

json_str() { python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$1"; }

build() {
  need_root
  local cellfile=${1:-}
  [ -n "$cellfile" ] && [ -f "$cellfile" ] || die "usage: cell-build.sh build <Cellfile>"
  [ -d "$SKEL" ] || die "$SKEL missing: run 'cell-build.sh base-sync' first"
  command -v zstd >/dev/null || die "zstd is required"
  [ "$(getenforce 2>/dev/null || echo Disabled)" != Enforcing ] || echo "cell-build: warning: SELinux is enforcing; Cell currently expects permissive mode" >&2

  local NAME="" BASE="" MODULES=() PKGS=() RUNS=() PROCS=() ENVS=() n=0 line kw rest
  while IFS= read -r line || [ -n "$line" ]; do
    n=$((n + 1))
    line=${line%$'\r'}
    line="${line#"${line%%[![:space:]]*}"}"
    [ -z "$line" ] || [ "${line:0:1}" = "#" ] && continue
    kw=${line%%[[:space:]]*}
    rest=${line#"$kw"}
    rest="${rest#"${rest%%[![:space:]]*}"}"
    rest="${rest%"${rest##*[![:space:]]}"}"
    [ -n "$rest" ] || die "line $n: '$kw' needs a value"
    case $kw in
      name)   NAME=$rest ;;
      base)   BASE=$rest ;;
      module) MODULES+=("$rest") ;;
      pkg)    read -ra _p <<<"$rest"; PKGS+=("${_p[@]}") ;;
      run)    RUNS+=("$rest") ;;
      proc)   PROCS+=("$(python3 -c 'import json,shlex,sys; a=shlex.split(sys.argv[1]); print(json.dumps({"id":a[0],"argv":a[1:]}))' "$rest")") \
                || die "line $n: cannot parse proc" ;;
      env)    [[ $rest == ?*=* ]] || die "line $n: env must be KEY=VALUE"; ENVS+=("$rest") ;;
      *)      die "line $n: unknown directive '$kw'" ;;
    esac
  done < "$cellfile"
  [ -n "$NAME" ] || die "missing required directive: name"
  [ -n "$BASE" ] || die "missing required directive: base"
  [ "$BASE" = host ] || die "unsupported base '$BASE': only 'base host' is supported"
  [ ${#PKGS[@]} -gt 0 ] || die "missing required directive: pkg"
  [ ${#PROCS[@]} -gt 0 ] || die "missing required directive: proc"
  [[ $NAME =~ ^[a-z0-9][a-z0-9_-]{0,31}$ ]] || die "invalid image name '$NAME'"

  local DBPATH; DBPATH=$(rpm --eval %_dbpath)
  [ -d "$DBPATH" ] || die "rpm dbpath $DBPATH not found"
  local B=$LIB/build/$NAME
  rm -rf "$B"
  mkdir -p "$B"/{root,empty,out} "$B"/up/{usr,etc,var,rpm} "$B"/wk/{usr,etc,var,rpm}
  printf '%s\n' "${MODULES[@]}" > "$B/modules.txt"
  printf '%s\n' "${PKGS[@]}" > "$B/pkgs.txt"
  printf '%s\n' "${RUNS[@]}" > "$B/runs.txt"

  cat > "$B/inner.sh" <<'INNER'
set -euo pipefail
R=$B/root
mount -t tmpfs tmpfs "$R"
mkdir -p "$R"/{usr,etc,var,proc,dev,sys,tmp,run}
ln -s usr/bin "$R/bin"; ln -s usr/sbin "$R/sbin"; ln -s usr/lib "$R/lib"; ln -s usr/lib64 "$R/lib64"
mount -t overlay overlay -o "lowerdir=/usr,upperdir=$B/up/usr,workdir=$B/wk/usr" "$R/usr"
mount -t overlay overlay -o "lowerdir=$SKEL,upperdir=$B/up/etc,workdir=$B/wk/etc" "$R/etc"
mount -t overlay overlay -o "lowerdir=$B/empty,upperdir=$B/up/var,workdir=$B/wk/var" "$R/var"
mkdir -p "$R$DBPATH"
mount -t overlay overlay -o "lowerdir=$DBPATH,upperdir=$B/up/rpm,workdir=$B/wk/rpm" "$R$DBPATH"
mount -t proc proc "$R/proc"
mount --rbind /dev "$R/dev"; mount --make-rslave "$R/dev"
mount -o bind,ro /sys "$R/sys"
mount -t tmpfs tmpfs "$R/tmp"; mount -t tmpfs tmpfs "$R/run"
cp /etc/resolv.conf "$R/etc/resolv.conf"
while IFS= read -r m; do [ -z "$m" ] || chroot "$R" dnf -y module enable "$m"; done < "$B/modules.txt"
mapfile -t P < "$B/pkgs.txt"
chroot "$R" dnf -y --setopt=install_weak_deps=False --setopt=tsflags=nodocs install "${P[@]}"
while IFS= read -r c; do [ -z "$c" ] || chroot "$R" /bin/sh -c "$c"; done < "$B/runs.txt"
chroot "$R" ldconfig
chroot "$R" rpm -qa --qf '%{NEVRA}\n' | sort > "$B/after.txt"
INNER
  export B SKEL DBPATH
  unshare --mount --pid --fork --propagation private bash "$B/inner.sh" \
    || die "build failed (see output above)"

  rpm -qa --qf '%{NEVRA}\n' | sort > "$B/before.txt"
  comm -13 "$B/before.txt" "$B/after.txt" > "$B/packages.txt"

  # Build-only files are not part of the image.
  rm -f "$B/up/etc/resolv.conf"
  rm -rf "$B/up/var/cache/dnf" "$B/up/var/lib/dnf" "$B/up/var/log/dnf"* "$B/up/var/log/hawkey.log" "$B/up/rpm"
  rmdir -p --ignore-fail-on-non-empty "$B/up/var$DBPATH" 2>/dev/null || true
  mkdir -p "$B/up/var"

  # Whiteouts (char 0/0) and opaque dirs cannot be represented as an added layer.
  if find "$B/up/usr" "$B/up/etc" -type c | grep -q .; then die "whiteout found"; fi
  if getfattr -R -m trusted.overlay.opaque "$B/up/usr" "$B/up/etc" 2>/dev/null | grep -q opaque; then
    die "opaque dir found"
  fi

  local OUT=${CELL_BUILD_OUT:-$B/out}
  mkdir -p "$OUT"
  tar --numeric-owner --xattrs --xattrs-include='user.*' --xattrs-include='security.capability' --acls \
      -C "$B/up" -I 'zstd -19 -T0 -q' -cf "$OUT/image.tar.zst" usr etc var
  cp "$B/packages.txt" "$OUT/packages.txt"

  local layer_sha rpm_set
  layer_sha=$(sha256sum "$OUT/image.tar.zst" | cut -d' ' -f1)
  rpm_set=$(sha256sum "$B/before.txt" | cut -d' ' -f1)
  local os_id os_ver
  os_id=$(. /etc/os-release && echo "$ID")
  os_ver=$(. /etc/os-release && echo "$VERSION_ID")
  ( NAME="$NAME" LAYER_SHA="$layer_sha" RPM_SET="$rpm_set" OS_ID="$os_id" VERSION_ID="$os_ver" \
    KERNEL="$(uname -r)" PKGFILE="$B/packages.txt" \
    PROCS="$(printf '%s\n' "${PROCS[@]}")" ENVS="$(printf '%s\n' "${ENVS[@]+"${ENVS[@]}"}")" \
    python3 - "$OUT/manifest.json" <<'PY'
import hashlib, json, os, sys, time
procs = [json.loads(l) for l in os.environ["PROCS"].splitlines() if l]
env = [l for l in os.environ["ENVS"].splitlines() if l]
pkgs = [l for l in open(os.environ["PKGFILE"]).read().splitlines() if l]
cfg = json.dumps({"name": os.environ["NAME"], "procs": procs, "env": env, "layer": os.environ["LAYER_SHA"]}, sort_keys=True)
m = {
    "schema": 1,
    "name": os.environ["NAME"],
    "id": "sha256:" + hashlib.sha256(cfg.encode()).hexdigest(),
    "created": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    "base": {
        "os": os.environ["OS_ID"],
        "version_id": os.environ["VERSION_ID"],
        "major": int(os.environ["VERSION_ID"].split(".")[0]),
        "kernel_built_on": os.environ["KERNEL"],
        "rpm_set_sha256": os.environ["RPM_SET"],
    },
    "packages": pkgs,
    "env": env,
    "procs": procs,
    "layer": {"file": "image.tar.zst", "sha256": os.environ["LAYER_SHA"]},
}
with open(sys.argv[1], "w") as f:
    json.dump(m, f, indent=2)
    f.write("\n")
PY
  )
  echo "built $NAME: $OUT/image.tar.zst ($(du -h "$OUT/image.tar.zst" | cut -f1)), $(wc -l < "$B/packages.txt") package(s)"
  echo "import with: cell image import $OUT"
}

case ${1:-} in
  base-sync) base_sync ;;
  build) shift; build "$@" ;;
  *) echo "usage: cell-build.sh base-sync | build <Cellfile>" >&2; exit 2 ;;
esac
