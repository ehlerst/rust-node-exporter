#!/usr/bin/env bash
set -euo pipefail

# Fleet rollout script for rust-node-exporter (.deb, Debian/Ubuntu/Raspberry Pi OS).
# Tries root@<host> first, then falls back to tim@<host> with sudo.
#
# Usage:
#   ./scripts/deploy-deb.sh --endpoint http://otel-collector:4317 host1 host2 ...
#   ./scripts/deploy-deb.sh --endpoint http://otel-collector:4317 --hosts-file hosts.txt
#   ./scripts/deploy-deb.sh --endpoint http://otel-collector:4317 --version 0.4.2 --dry-run host1 host2

REPO="ehlerst/rust-node-exporter"
VERSION="0.4.2"
ENDPOINT=""
INTERVAL="30"
FALLBACK_USER="tim"
PURGE_OLD=0
DRY_RUN=0
USE_MUSL=0
HOSTS_FILE=""
HOSTS=()

usage() {
  cat <<'EOF'
Usage: deploy-deb.sh --endpoint <URL> [OPTIONS] [HOST...]

Options:
  -e, --endpoint <URL>        OTLP/gRPC endpoint to configure in the systemd unit (required)
  -i, --interval <SECS>       Collection interval in seconds [default: 30]
  -v, --version <VER>         Release version without leading 'v' [default: 0.4.1]
  -u, --fallback-user <USER>  SSH user to try if root login fails [default: tim]
  -f, --hosts-file <FILE>     File with one hostname/IP per line (# comments allowed)
      --purge-old             Purge prometheus-node-exporter apt package after stopping
      --musl                   Prefer static musl-linked .deb (auto-detected when glibc < 2.39)
      --dry-run               Check SSH auth, detected arch, and old service without changing hosts
  -h, --help                  Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -e|--endpoint) ENDPOINT="$2"; shift 2 ;;
    -i|--interval) INTERVAL="$2"; shift 2 ;;
    -v|--version) VERSION="${2#v}"; shift 2 ;;
    -u|--fallback-user) FALLBACK_USER="$2"; shift 2 ;;
    -f|--hosts-file) HOSTS_FILE="$2"; shift 2 ;;
    --purge-old) PURGE_OLD=1; shift ;;
    --musl) USE_MUSL=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    --) shift; HOSTS+=("$@"); break ;;
    -*) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    *) HOSTS+=("$1"); shift ;;
  esac
done

if [[ -z "$ENDPOINT" ]]; then
  echo "Error: --endpoint is required" >&2
  usage >&2
  exit 2
fi

if [[ -n "$HOSTS_FILE" ]]; then
  while IFS= read -r line; do
    line="${line%%#*}"
    line="$(echo "$line" | xargs)"
    [[ -n "$line" ]] && HOSTS+=("$line")
  done < "$HOSTS_FILE"
fi

if [[ ${#HOSTS[@]} -eq 0 ]]; then
  echo "Error: no hosts specified" >&2
  usage >&2
  exit 2
fi

CACHE_DIR="$(mktemp -d -t rne-debs-XXXXXX)"
trap 'rm -rf "$CACHE_DIR"' EXIT

arch_to_suffix() {
  case "$1" in
    x86_64)  echo "amd64" ;;
    aarch64) echo "arm64" ;;
    armv7l)  echo "armv7-armhf" ;;
    armv6l)  echo "armv6-armhf" ;;
    *)       return 1 ;;
  esac
}

fetch_deb() {
  local suffix="$1"
  local file="rust-node-exporter_${VERSION}_${suffix}.deb"
  local dest="${CACHE_DIR}/${file}"
  if [[ -f "$dest" ]]; then
    echo "$dest"
    return 0
  fi
  local url="https://github.com/${REPO}/releases/download/v${VERSION}/${file}"
  echo "  Downloading ${file}..." >&2
  curl -fsSL "$url" -o "$dest"
  echo "$dest"
}

SSH_OPTS=(-o ConnectTimeout=5 -o BatchMode=yes)
SUCCEEDED=()
FAILED=()

for host in "${HOSTS[@]}"; do
  echo "==> ${host}"
  login_user=""
  use_sudo=0

  if ssh "${SSH_OPTS[@]}" "root@${host}" true 2>/dev/null; then
    login_user="root"
    use_sudo=0
    echo "  Auth: root"
  elif ssh "${SSH_OPTS[@]}" "${FALLBACK_USER}@${host}" true 2>/dev/null; then
    login_user="${FALLBACK_USER}"
    use_sudo=1
    echo "  Auth: ${FALLBACK_USER} (sudo)"
  else
    echo "  FAIL: SSH login failed for both root and ${FALLBACK_USER}" >&2
    FAILED+=("${host} (ssh-auth)")
    continue
  fi

  remote_arch="$(ssh "${SSH_OPTS[@]}" "${login_user}@${host}" 'uname -m' 2>/dev/null || true)"
  if ! suffix="$(arch_to_suffix "$remote_arch")"; then
    echo "  FAIL: unsupported arch '${remote_arch}'" >&2
    FAILED+=("${host} (arch:${remote_arch})")
    continue
  fi
  echo "  Arch: ${remote_arch} -> ${suffix}"

  # Detect glibc version and auto-select musl if < 2.39
  glibc_ver="$(ssh "${SSH_OPTS[@]}" "${login_user}@${host}" \
    'ldd --version 2>&1 | head -1 | awk "{print \$NF}" || echo "0.0"' \
    2>/dev/null || echo "0.0")"
  echo "  glibc: ${glibc_ver}"

  use_musl="${USE_MUSL}"
  if [[ "$use_musl" -eq 0 ]]; then
    # Auto-detect: if glibc < 2.39, fall back to musl .deb
    if printf '%s\n' "2.39" "$glibc_ver" | sort -V -C 2>/dev/null; then
      : # glibc_ver >= 2.39, keep gnu
    else
      echo "  glibc ${glibc_ver} < 2.39 — falling back to musl .deb"
      use_musl=1
    fi
  fi

  if [[ "$use_musl" -eq 1 ]]; then
    suffix="${suffix}-musl"
    echo "  Using musl suffix: ${suffix}"
  fi

  old_units="$(ssh "${SSH_OPTS[@]}" "${login_user}@${host}" \
    'for u in prometheus-node-exporter.service node_exporter.service nodeexporter.service; do systemctl list-unit-files "$u" --no-legend 2>/dev/null | grep -q . && echo "$u"; done || true' \
    2>/dev/null | tr '\n' ' ' | xargs || true)"
  echo "  Existing units: ${old_units:-none}"

  if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "  [dry-run] would install v${VERSION} (${suffix}) -> ${ENDPOINT} (${INTERVAL}s)"
    SUCCEEDED+=("${host} (dry-run)")
    continue
  fi

  if ! deb_path="$(fetch_deb "$suffix")"; then
    echo "  FAIL: could not download .deb for ${suffix}" >&2
    FAILED+=("${host} (download)")
    continue
  fi

  remote_deb="/tmp/$(basename "$deb_path")"
  if ! scp -q "${SSH_OPTS[@]}" "$deb_path" "${login_user}@${host}:${remote_deb}"; then
    echo "  FAIL: scp failed" >&2
    FAILED+=("${host} (scp)")
    continue
  fi

  remote_cmd="set -e
for u in prometheus-node-exporter.service node_exporter.service nodeexporter.service; do
  if systemctl list-unit-files \"\$u\" --no-legend 2>/dev/null | grep -q .; then
    systemctl disable --now \"\$u\" || true
  fi
done
if [ \"${PURGE_OLD}\" = \"1\" ] && dpkg -s prometheus-node-exporter >/dev/null 2>&1; then
  DEBIAN_FRONTEND=noninteractive apt-get purge -y prometheus-node-exporter || true
fi
dpkg -i '${remote_deb}'
rm -f '${remote_deb}'
mkdir -p /etc/systemd/system/rust-node-exporter.service.d
printf '%s\n' '[Service]' 'ExecStart=' 'ExecStart=/usr/bin/rust-node-exporter --endpoint ${ENDPOINT} --interval ${INTERVAL} --collectors all' > /etc/systemd/system/rust-node-exporter.service.d/override.conf
systemctl daemon-reload
systemctl enable --now rust-node-exporter.service
sleep 1
systemctl is-active --quiet rust-node-exporter.service
PID=\$(systemctl show -p MainPID --value rust-node-exporter.service)
RSS=\$(ps -p \"\$PID\" -o rss= 2>/dev/null | xargs || echo '?')
echo \"ACTIVE pid=\$PID rss=\${RSS}KiB\""

  if [[ "$use_sudo" -eq 1 ]]; then
    # Try passwordless sudo first; fall back to interactive ssh -t prompt if needed.
    if ssh "${SSH_OPTS[@]}" "${login_user}@${host}" 'sudo -n true' 2>/dev/null; then
      out="$(ssh "${SSH_OPTS[@]}" "${login_user}@${host}" "sudo bash -c $(printf '%q' "$remote_cmd")" 2>&1)" && rc=0 || rc=$?
    else
      out="$(ssh -t -o ConnectTimeout=5 "${login_user}@${host}" "sudo bash -c $(printf '%q' "$remote_cmd")" 2>&1)" && rc=0 || rc=$?
    fi
  else
    out="$(ssh "${SSH_OPTS[@]}" "root@${host}" "bash -c $(printf '%q' "$remote_cmd")" 2>&1)" && rc=0 || rc=$?
  fi

  if [[ "$rc" -eq 0 ]]; then
    echo "  OK: $(echo "$out" | tail -n1)"
    SUCCEEDED+=("${host}")
  else
    echo "  FAIL (rc=${rc}):" >&2
    echo "$out" | tail -n 10 >&2
    FAILED+=("${host} (install)")
  fi
done

echo ""
echo "=== Summary ==="
echo "Succeeded (${#SUCCEEDED[@]}): ${SUCCEEDED[*]:-none}"
echo "Failed (${#FAILED[@]}): ${FAILED[*]:-none}"
[[ ${#FAILED[@]} -eq 0 ]]
