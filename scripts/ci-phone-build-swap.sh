#!/usr/bin/env bash
# Adds swap for the Android phone build on a GitHub runner (android.yml and release.yml).
#
# Linking the phone build's core (fat LTO, one codegen unit) takes about 14.7 GB in one
# rustc: with the runner's 16 GB and its 3 GB of swap that sometimes lost the runner.
# The swap file takes what the disk can spare, and always leaves 15 GB for the build.
set -euo pipefail

read -r free_gb disk < <(df --output=avail,target -BG / /mnt | tail -n +2 | sort -rn | head -n 1 | tr -d G)
size_gb=$((free_gb - 15 < 12 ? free_gb - 15 : 12))
echo "${free_gb} GB free on ${disk}"
if ((size_gb < 4)); then
  echo "::warning::No room for a swap file: the phone build may run out of memory"
  exit 0
fi
swap_file="${disk%/}/phone-build.swap"
sudo fallocate -l "${size_gb}G" "$swap_file"
sudo chmod 600 "$swap_file"
sudo mkswap "$swap_file"
sudo swapon "$swap_file"
swapon --show
free -m
df -h "$disk"
