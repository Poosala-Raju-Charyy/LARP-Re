#!/usr/bin/env bash
# linux/run.sh exposes LARP_LINUX_FSR_DIR (and any symlinked FidelityFX DLL
# targets) to Pressure Vessel via PRESSURE_VESSEL_FILESYSTEMS_RW, matching
# linux/setup.sh and LARP_LINUX_DLSS_DIR.
# Run: linux/tests/fsr-pressure-vessel.sh   (exit status 0 when every case passes)
set -euo pipefail

linux_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

mkdir -p "$tmp/package/linux" "$tmp/package/bin" "$tmp/proton" "$tmp/fsr"
cp "$linux_dir/run.sh" "$linux_dir/common.sh" "$tmp/package/linux/"
touch "$tmp/package/bin/larp.exe" "$tmp/game.exe" "$tmp/proton/proton"

fsr_mount="/mnt/larp-fsr-pv-test-$$"
dlss_mount="/mnt/larp-dlss-pv-test-$$"

extract_pv_rw() {
  local output="$1" line
  if ! line="$(grep -m1 '^PRESSURE_VESSEL_FILESYSTEMS_RW=' <<<"$output")"; then
    printf 'Missing PRESSURE_VESSEL_FILESYSTEMS_RW in --print-env output\n' >&2
    exit 1
  fi
  printf '%s\n' "${line#PRESSURE_VESSEL_FILESYSTEMS_RW=}"
}

# 1. External LARP_LINUX_FSR_DIR mount is included in PRESSURE_VESSEL_FILESYSTEMS_RW
#    alongside LARP_LINUX_DLSS_DIR (matching linux/setup.sh).
out="$(
  env -i PATH="$PATH" HOME="$tmp" LARP_LINUX_CONFIG=/dev/null \
    PROTONPATH="$tmp/proton" \
    LARP_LINUX_DLSS_DIR="$dlss_mount" \
    LARP_LINUX_FSR_DIR="$fsr_mount" \
    LARP_PRELOAD_THREADS=1 \
    bash "$tmp/package/linux/run.sh" --print-env --gpu amd "$tmp/game.exe"
)"
mounts=":$(extract_pv_rw "$out"):"
if [[ "$mounts" != *":$dlss_mount:"* ]]; then
  printf 'Control failed: expected %s in PRESSURE_VESSEL_FILESYSTEMS_RW=%s\n' "$dlss_mount" "$mounts" >&2
  exit 1
fi
if [[ "$mounts" != *":$fsr_mount:"* ]]; then
  printf 'Expected %s in PRESSURE_VESSEL_FILESYSTEMS_RW=%s\n' "$fsr_mount" "$mounts" >&2
  exit 1
fi

# 2. Symlinked FidelityFX DLLs inside LARP_LINUX_FSR_DIR also expose their
#    resolved target directory to Pressure Vessel.
mkdir -p "$tmp/helpers" "$tmp/target_dir"
touch "$tmp/target_dir/amd_fidelityfx_loader_dx12.dll" \
  "$tmp/target_dir/amd_fidelityfx_upscaler_dx12.dll" \
  "$tmp/target_dir/amd_fidelityfx_framegeneration_dx12.dll"

# Exercise the file-target -> parent-directory decision with a real file,
# independently of the PV path filter (which intentionally excludes /tmp).
target_file="$tmp/target_dir/amd_fidelityfx_loader_dx12.dll"
target_parent="$(
  # The test sources a temporary package copy created at runtime.
  # shellcheck disable=SC1091
  source "$tmp/package/linux/common.sh"
  larp_pv_symlink_mount_path "$target_file"
)"
if [[ "$target_parent" != "$tmp/target_dir" || "$target_parent" == "$target_file" ]]; then
  printf 'Expected symlink file target to mount its parent directory: %s (file %s)\n' "$target_parent" "$target_file" >&2
  exit 1
fi
ln -s "$tmp/target_dir/amd_fidelityfx_loader_dx12.dll" "$tmp/fsr/amd_fidelityfx_loader_dx12.dll"
ln -s "$tmp/target_dir/amd_fidelityfx_upscaler_dx12.dll" "$tmp/fsr/amd_fidelityfx_upscaler_dx12.dll"
ln -s "$tmp/target_dir/amd_fidelityfx_framegeneration_dx12.dll" "$tmp/fsr/amd_fidelityfx_framegeneration_dx12.dll"

target_mount="/mnt/larp-fsr-symlink-target-${BASHPID}"
real_realpath="$(command -v realpath)"
cat > "$tmp/helpers/realpath" <<STUB
#!/usr/bin/env bash
if [[ "\${1:-}" == "-e" && "\${2:-}" == "$tmp/fsr/amd_fidelityfx_"*.dll ]]; then
  printf '%s\n' "$target_mount"
  exit 0
fi
exec "$real_realpath" "\$@"
STUB
chmod +x "$tmp/helpers/realpath"

out_sym="$(
  env -i PATH="$tmp/helpers:$PATH" HOME="$tmp" LARP_LINUX_CONFIG=/dev/null \
    PROTONPATH="$tmp/proton" \
    LARP_LINUX_FSR_DIR="$tmp/fsr" \
    LARP_PRELOAD_THREADS=1 \
    bash "$tmp/package/linux/run.sh" --print-env --gpu amd "$tmp/game.exe"
)"
mounts_sym=":$(extract_pv_rw "$out_sym"):"
for dll in amd_fidelityfx_loader_dx12.dll amd_fidelityfx_upscaler_dx12.dll amd_fidelityfx_framegeneration_dx12.dll; do
  if [[ "$mounts_sym" != *":$target_mount:"* || "$mounts_sym" == *":$target_mount/$dll:"* ]]; then
    printf 'Expected symlink target directory (not its file path) for %s in PRESSURE_VESSEL_FILESYSTEMS_RW=%s\n' "$dll" "$mounts_sym" >&2
    exit 1
  fi
done

printf 'FSR Pressure Vessel mount checks passed.\n'
