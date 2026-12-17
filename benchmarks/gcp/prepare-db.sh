#!/usr/bin/env bash
# Runs on the VM: puts local SSDs in RAID 0 at /data and streams the snapshot
# there. zstd checks the content checksum as it goes.
#
# Usage: prepare-db.sh <snapshot-url> <output>
set -euo pipefail

sudo apt-get update -q
sudo apt-get install -yq mdadm xfsprogs zstd

disks=(/dev/disk/by-id/google-local-nvme-ssd-*)
sudo mdadm --create /dev/md0 --level=0 --raid-devices="${#disks[@]}" --force --run "${disks[@]}"
# XFS, so the harness can copy the database per binary with --reflink.
sudo mkfs.xfs -q /dev/md0
sudo mkdir -p /data
sudo mount /dev/md0 /data
sudo chown "$USER" /data

time curl -fsS "$1" | zstd -dq -o "$2"
ls -l /data
