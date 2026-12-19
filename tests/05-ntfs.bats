#!/usr/bin/env bats
# 05-ntfs.bats — NTFS filesystem mount/unmount tests
#
# Tests:
#   1. Mount raw NTFS image using the ntfs3 in-kernel driver, file I/O, unmount
#   2. Mount using ntfs-3g FUSE driver
#   3. Names written by ntfs3 remain Unicode-correct when read by ntfs-3g
#   4. User-provided ownership options are preserved
#   5. --remount takes over a macOS read-only native NTFS mount for read-write access
#   6–9. Attached MBR partitions survive writable opens and ntfs3 writes (issue #173)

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

check_ntfs_mbr_partition() {
  if [[ "$HOST_OS" != "Darwin" ]]; then
    skip "exercises the macOS raw partition device path"
  fi

  local img="${BATS_TEST_TMPDIR}/ntfs-mbr.img"
  local label="alfs05ntfsmbr"
  local layout="$1" mode="${2:-mount}" start_sector="$1"
  local disk_size=512M first_end=65535 last_sector=100% format_first=:
  if [[ "$layout" == reported ]]; then
    # Reported whole-disk size, partition 2 start and inclusive last sector.
    # Partition 1's start wasn't reported. Use the usual 1 MiB boundary.
    start_sector=1953515520
    disk_size=2000398934016
    first_end=$((start_sector - 1))
    last_sector=3907028991s
    format_first="mkfs.btrfs -K /dev/vda1"
  fi
  local boot_before="${BATS_TEST_TMPDIR}/boot-before"
  local boot_after="${BATS_TEST_TMPDIR}/boot-after"
  local boot_shifted="${BATS_TEST_TMPDIR}/boot-shifted"
  local dev part_dev mount_point operation_status
  local filename=".ntfs-write-check"
  local payload="NTFS partition write check for issue #173"

  create_sparse_image "$img" "$disk_size"
  vm_exec "$img" \
    "parted -s -a none /dev/vda mklabel msdos \
       mkpart primary btrfs 2048s ${first_end}s \
       mkpart primary ntfs ${start_sector}s ${last_sector} \
     && $format_first && mkfs.ntfs -f -L ${label} --sectors-per-track 63 /dev/vda2"
  dd if="$img" of="$boot_before" bs=512 skip="$start_sector" count=8
  [[ "$(dd if="$boot_before" bs=1 skip=3 count=8 2>/dev/null)" == "NTFS    " ]]

  local mbr_before="${BATS_TEST_TMPDIR}/mbr-before"
  dd if="$img" of="$mbr_before" bs=512 count=1

  dev="$(attach_image "$img")"
  ATTACH_DEV="$dev"
  NTFS_PARTITION_NUMBER=2
  export NTFS_PARTITION_NUMBER
  record_attached_dev "$dev"
  part_dev="$(partition_dev "$dev" 2)"
  local device info block_size offset
  for device in "$dev" "$part_dev"; do
    info="$(diskutil info -plist "$device")"
    block_size="$(plutil -extract DeviceBlockSize raw -o - - <<< "$info")"
    printf '# macOS %s logical block size: %s bytes\n' "$device" "$block_size" >&3
    [[ "$block_size" -eq 512 ]]
    if [[ "$layout" == reported ]]; then
      local expected_size="$disk_size"
      [[ "$device" == "$dev" ]] || expected_size=1000198897664
      [[ "$(plutil -extract TotalSize raw -o - - <<< "$info")" == "$expected_size" ]]
    fi
  done
  offset="$(plutil -extract PartitionMapPartitionOffset raw -o - - <<< "$info")"
  printf '# macOS %s partition offset: %s bytes (expected %s)\n' "$part_dev" "$offset" "$((start_sector * 512))" >&3
  [[ "$offset" -eq $((start_sector * 512)) ]]

  # The reporter saw no mount. Check the disk even if the mount command fails.
  if [[ "$mode" == open ]]; then
    run vm_exec "$part_dev" 'test "$(cat /sys/block/vda/ro)" = 0'
  else
    run do_mount "$part_dev" -t ntfs3
  fi
  operation_status="$status"
  printf '%s\n' "$output"
  if [[ "$mode" == mount && "$operation_status" -eq 0 ]]; then
    mount_point="$(mounted_path_for "$part_dev" "$label")"
    run env ANYLINUXFS="$ANYLINUXFS" VM_TARGET="$mount_point" expect -c '
      set timeout 30
      log_user 0
      spawn -noecho $env(ANYLINUXFS) vm exec $env(VM_TARGET) -- lsblk -dnbo NAME,LOG-SEC,PHY-SEC /dev/vda
      expect {
        -re {vda\s+([0-9]+)\s+([0-9]+)} {
          puts "# guest vda logical/physical block sizes: $expect_out(1,string)/$expect_out(2,string) bytes"
        }
        timeout { exit 124 }
        eof { exit 1 }
      }
      expect {
        eof {}
        timeout { exit 124 }
      }
      lassign [wait] _ _ _ exit_status
      exit $exit_status
    '
    local geometry_status="$status"
    printf '%s\n' "$output" >&3
    printf '%s\n' "$payload" > "${mount_point}/${filename}"
    do_unmount "$part_dev"
  elif [[ "$mode" == mount ]]; then
    do_unmount "$part_dev" || true
  fi
  diskutil eject "$dev"
  ATTACH_DEV=""
  ATTACHED_DEVS=""

  dd if="$img" bs=512 count=1 | cmp "$mbr_before" -
  dd if="$img" of="$boot_after" bs=512 skip="$start_sector" count=8
  if ! cmp -s "$boot_before" "$boot_after"; then
    dd if="$img" of="$boot_shifted" bs=512 skip="$((start_sector + 2))" count=1
    if dd if="$boot_before" bs=512 count=1 2>/dev/null | cmp -s - "$boot_shifted"; then
      echo "NTFS boot sector moved forward by 1024 bytes (issue #173)" >&2
    else
      echo "First 4 KiB of the NTFS partition changed" >&2
    fi
    return 1
  fi
  [[ "$operation_status" -eq 0 ]]
  [[ "$mode" != open ]] || return 0
  [[ "$geometry_status" -eq 0 ]]

  # Read the persisted file with the other NTFS driver after the VM exits.
  NTFS_MBR_IMAGE_PARTITION="${img}@s2"
  export NTFS_MBR_IMAGE_PARTITION
  do_mount "$NTFS_MBR_IMAGE_PARTITION" -t ntfs-3g -o ro
  mount_point="$(mounted_path_for "$NTFS_MBR_IMAGE_PARTITION" "$label")"
  [[ "$(cat "${mount_point}/${filename}")" == "$payload" ]]
  do_unmount "$NTFS_MBR_IMAGE_PARTITION"
  NTFS_MBR_IMAGE_PARTITION=""
}

@test "ntfs: ntfs3 writes preserve a 4 KiB-aligned MBR partition (issue #173)" {
  check_ntfs_mbr_partition 65536
}

@test "ntfs: ntfs3 writes preserve an MBR partition one sector past 4 KiB alignment (issue #173)" {
  check_ntfs_mbr_partition 65537
}

@test "ntfs: writable open preserves the reported 2 TB MBR layout (issue #173)" {
  check_ntfs_mbr_partition reported open
}

@test "ntfs: ntfs3 writes preserve the reported 2 TB MBR layout (issue #173)" {
  check_ntfs_mbr_partition reported
}
