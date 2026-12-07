#!/usr/bin/env bats
# 05-ntfs.bats — NTFS filesystem mount/unmount tests
#
# Tests:
#   1. Mount raw NTFS image using the ntfs3 in-kernel driver, file I/O, unmount
#   2. Mount using ntfs-3g FUSE driver
#   3. Names written by ntfs3 remain Unicode-correct when read by ntfs-3g
#   4. User-provided ownership options are preserved
#   5. --remount takes over a macOS read-only native NTFS mount for read-write access
#   6. ntfs3 preserves an attached MBR partition after writes (issue #173)

load 'test_helper/common'

LABEL="alfs05ntfs"
REMOUNT_LABEL="alfs05ntfsrm"

setup_file() {
  # Raw whole-disk NTFS — used by the driver tests.
  create_sparse_image "${BATS_FILE_TMPDIR}/ntfs.img" 512M
  vm_exec "${BATS_FILE_TMPDIR}/ntfs.img" \
    "mkfs.ntfs -f -L ${LABEL} --sectors-per-track 63 \
      /dev/vda"

  # GPT-partitioned NTFS — used by the --remount test.
  # macOS's diskarbitrationd only auto-mounts volumes that sit inside a
  # recognised partition table, so we need GPT here.
  # parted assigns the "Microsoft Basic Data" GUID to an ntfs-typed partition
  # on GPT, which is what macOS uses to identify and auto-mount NTFS volumes.
  create_sparse_image "${BATS_FILE_TMPDIR}/ntfs-remount.img" 512M
  vm_exec "${BATS_FILE_TMPDIR}/ntfs-remount.img" \
    "parted -s /dev/vda mklabel gpt mkpart primary ntfs 1MiB 100% \
     && mkfs.ntfs -f -L ${REMOUNT_LABEL} --sectors-per-track 63 /dev/vda1"
}

teardown() {
  local targets=("${BATS_FILE_TMPDIR}/ntfs.img" "${BATS_FILE_TMPDIR}/ntfs-remount.img")
  if [[ -n "${ATTACH_DEV:-}" ]]; then
    targets+=("$(partition_dev "$ATTACH_DEV" "${NTFS_PARTITION_NUMBER:-1}")")
  fi
  if [[ -n "${NTFS_MBR_IMAGE_PARTITION:-}" ]]; then
    targets+=("$NTFS_MBR_IMAGE_PARTITION")
  fi
  safe_teardown "${targets[@]}"
}

# ---------------------------------------------------------------------------

@test "ntfs: mount with ntfs3 driver, file roundtrip, unmount" {
  local img="${BATS_FILE_TMPDIR}/ntfs.img"
  do_mount "$img" -t ntfs3

  assert_file_roundtrip "$(mounted_path_for "$img" "$LABEL")"

  do_unmount "$img"
}

@test "ntfs: mount with ntfs-3g driver, file roundtrip, unmount" {
  local img="${BATS_FILE_TMPDIR}/ntfs.img"
  do_mount "$img" -t ntfs-3g

  assert_file_roundtrip "$(mounted_path_for "$img" "$LABEL")"

  do_unmount "$img"
}

@test "ntfs: ntfs3 filenames remain Unicode-correct under ntfs-3g" {
  local img="${BATS_FILE_TMPDIR}/ntfs.img"
  local mount_point
  local dirname="中文目录"
  local filename="繁體中文-𠀀.txt"

  do_mount "$img" -t ntfs3
  mount_point="$(mounted_path_for "$img" "$LABEL")"
  mkdir "${mount_point}/${dirname}"
  echo "Unicode filename roundtrip" > "${mount_point}/${dirname}/${filename}"
  do_unmount "$img"

  do_mount "$img" -t ntfs-3g
  mount_point="$(mounted_path_for "$img" "$LABEL")"
  [[ -f "${mount_point}/${dirname}/${filename}" ]]
  [[ "$(cat "${mount_point}/${dirname}/${filename}")" == "Unicode filename roundtrip" ]]
  do_unmount "$img"
}

@test "ntfs: preserves user-provided ownership options" {
  local img="${BATS_FILE_TMPDIR}/ntfs.img"
  local custom_uid=123
  local default_uid="${SUDO_UID:-$(id -u)}"
  local expected_gid="${SUDO_GID:-$(id -g)}"

  do_mount "$img" -t ntfs3 -o "uid=${custom_uid}"

  run "$ANYLINUXFS" status
  [ "$status" -eq 0 ]
  [[ "$output" == *"uid=${custom_uid}"* ]]
  [[ "$output" == *"gid=${expected_gid}"* ]]
  if [[ "$default_uid" != "$custom_uid" ]]; then
    [[ "$output" != *"uid=${default_uid}"* ]]
  fi

  do_unmount "$img"
}

@test "ntfs: --remount takes over macOS read-only native mount for read-write access" {
  if [[ "$HOST_OS" != "Darwin" ]]; then
    skip "diskarbitrationd-driven auto-mount has no Linux equivalent"
  fi

  local img="${BATS_FILE_TMPDIR}/ntfs-remount.img"

  # Attach without -nomount so macOS's diskarbitrationd auto-mounts the NTFS
  # partition read-only at /Volumes/<REMOUNT_LABEL>.
  local dev
  dev="$(attach_image_automount "$img")"
  ATTACH_DEV="$dev"
  export ATTACH_DEV
  record_attached_dev "$dev"
  local part_dev="$(partition_dev "$dev" 1)"

  # Poll until macOS completes the auto-mount (usually instant, but be safe).
  local retries=15
  while [[ ! -d "/Volumes/${REMOUNT_LABEL}" && $retries -gt 0 ]]; do
    sleep 1
    (( retries-- ))
  done
  [[ -d "/Volumes/${REMOUNT_LABEL}" ]]

  # Without -r: anylinuxfs should refuse because the disk is already mounted.
  run do_mount "$part_dev"
  [ "$status" -ne 0 ]

  # With -r: anylinuxfs unmounts the macOS read-only mount first, then mounts
  # the volume read-write via the Linux VM.
  do_mount "$part_dev" -r

  assert_file_roundtrip "$(mounted_path_for "$part_dev" "$REMOUNT_LABEL")"

  do_unmount "$part_dev"
  detach_image "$dev"
  ATTACH_DEV=""
}

@test "ntfs: ntfs3 writes preserve an attached MBR partition (issue #173)" {
  if [[ "$HOST_OS" != "Darwin" ]]; then
    skip "exercises the macOS raw partition device path"
  fi

  local img="${BATS_TEST_TMPDIR}/ntfs-mbr.img"
  local label="alfs05ntfsmbr"
  local start_sector=65536 # 32 MiB at 512 bytes per sector
  local boot_before="${BATS_TEST_TMPDIR}/boot-before"
  local boot_after="${BATS_TEST_TMPDIR}/boot-after"
  local boot_shifted="${BATS_TEST_TMPDIR}/boot-shifted"
  local dev part_dev mount_point mount_status
  local filename=".ntfs-write-check"
  local payload="NTFS partition write check for issue #173"

  create_sparse_image "$img" 512M
  vm_exec "$img" \
    "parted -s /dev/vda mklabel msdos \
       mkpart primary ext4 1MiB 32MiB \
       mkpart primary ntfs ${start_sector}s 100% \
     && mkfs.ntfs -f -L ${label} --sectors-per-track 63 /dev/vda2"
  dd if="$img" of="$boot_before" bs=512 skip="$start_sector" count=1
  [[ "$(dd if="$boot_before" bs=1 skip=3 count=8 2>/dev/null)" == "NTFS    " ]]

  dev="$(attach_image "$img")"
  ATTACH_DEV="$dev"
  NTFS_PARTITION_NUMBER=2
  export NTFS_PARTITION_NUMBER
  record_attached_dev "$dev"
  part_dev="$(partition_dev "$dev" 2)"

  # The reporter saw no mount. Check the disk even if the mount command fails.
  run do_mount "$part_dev" -t ntfs3
  mount_status="$status"
  printf '%s\n' "$output"
  if [[ "$mount_status" -eq 0 ]]; then
    mount_point="$(mounted_path_for "$part_dev" "$label")"
    printf '%s\n' "$payload" > "${mount_point}/${filename}"
    do_unmount "$part_dev"
  else
    do_unmount "$part_dev" || true
  fi
  diskutil eject "$dev"
  ATTACH_DEV=""
  ATTACHED_DEVS=""

  dd if="$img" of="$boot_after" bs=512 skip="$start_sector" count=1
  if ! cmp -s "$boot_before" "$boot_after"; then
    dd if="$img" of="$boot_shifted" bs=512 skip="$((start_sector + 2))" count=1
    if cmp -s "$boot_before" "$boot_shifted"; then
      echo "NTFS boot sector moved forward by 1024 bytes (issue #173)" >&2
    else
      echo "NTFS boot sector changed at partition start" >&2
    fi
    return 1
  fi
  [[ "$mount_status" -eq 0 ]]

  # Read the persisted file with the other NTFS driver after the VM exits.
  NTFS_MBR_IMAGE_PARTITION="${img}@s2"
  export NTFS_MBR_IMAGE_PARTITION
  do_mount "$NTFS_MBR_IMAGE_PARTITION" -t ntfs-3g -o ro
  mount_point="$(mounted_path_for "$NTFS_MBR_IMAGE_PARTITION" "$label")"
  [[ "$(cat "${mount_point}/${filename}")" == "$payload" ]]
  do_unmount "$NTFS_MBR_IMAGE_PARTITION"
  NTFS_MBR_IMAGE_PARTITION=""
}
