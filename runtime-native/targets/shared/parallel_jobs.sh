# SPDX-License-Identifier: GPL-3.0-or-later
# Bounded build parallelism shared by the four native build drivers and the runtime preparation.
#
# One source of truth for the effective worker count:
#
#   * the effective CPU count is the process affinity count (`nproc`), further capped by a
#     cgroup v2/v1 CPU quota when one is configured;
#   * one core is left for the shell/launcher, as the doctor does, unless only one is available;
#   * the memory budget is the smaller of 24 GiB, MemAvailable and a cgroup memory limit, at
#     2 GiB per compile job, capped at 32 jobs.
#
# Explicit user and automation overrides keep their meaning. An automation environment may export
# `XC2_AGENT_JOBS` (and `CMAKE_BUILD_PARALLEL_LEVEL`) to bound jobs it starts; an interactive
# shell normally has neither variable. The launcher passes its per-Setup count as
# `NXRT_LIFT_JOBS` / `NXRT_BUILD_JOBS`.
#
# Lift and boot compile precedence:
#   LIFT_JOBS > XC2_AGENT_JOBS > NXRT_LIFT_JOBS > automatic
# Runtime CMake precedence:
#   CMAKE_BUILD_PARALLEL_LEVEL > NXRT_BUILD_JOBS > XC2_AGENT_JOBS > automatic

nxrt_memory_budget_bytes() {
  local available="" cgroup=""
  if [[ -r /proc/meminfo ]]; then
    available="$(awk '/^MemAvailable:/ { printf "%.0f\n", $2 * 1024; exit }' /proc/meminfo 2>/dev/null || true)"
  fi
  local path value
  for path in /sys/fs/cgroup/memory.max /sys/fs/cgroup/memory/memory.limit_in_bytes; do
    [[ -r "$path" ]] || continue
    value="$(tr -d '[:space:]' <"$path" 2>/dev/null || true)"
    [[ -n "$value" && "$value" != "max" ]] || continue
    if [[ "$value" =~ ^[0-9]+$ ]] && ((value > 0 && value < (1 << 60))); then
      cgroup="$value"
      break
    fi
  done
  local budget=$((24 * 1024 * 1024 * 1024))
  if [[ -n "$available" ]] && ((available > 0 && available < budget)); then budget="$available"; fi
  if [[ -n "$cgroup" ]] && ((cgroup > 0 && cgroup < budget)); then budget="$cgroup"; fi
  printf '%s\n' "$budget"
}

nxrt_effective_cpus() {
  local cpus=""
  if command -v nproc >/dev/null 2>&1; then
    cpus="$(nproc 2>/dev/null || true)"
  fi
  if [[ ! "$cpus" =~ ^[0-9]+$ ]] || ((cpus < 1)); then
    cpus="$(getconf _NPROCESSORS_ONLN 2>/dev/null || true)"
  fi
  if [[ ! "$cpus" =~ ^[0-9]+$ ]] || ((cpus < 1)); then cpus=1; fi
  local quota period path
  for path in /sys/fs/cgroup/cpu.max /sys/fs/cgroup/cpu/cpu.cfs_quota_us; do
    [[ -r "$path" ]] || continue
    if [[ "$path" == */cpu.max ]]; then
      read -r quota period <"$path" 2>/dev/null || continue
      [[ "$quota" =~ ^[0-9]+$ && "$period" =~ ^[0-9]+$ && "$period" -gt 0 ]] || continue
    else
      quota="$(tr -d '[:space:]' <"$path" 2>/dev/null || true)"
      [[ "$quota" =~ ^[0-9]+$ && "$quota" -gt 0 ]] || continue
      period=100000
    fi
    local by_quota=$(((quota + period - 1) / period))
    ((by_quota < 1)) && by_quota=1
    ((by_quota < cpus)) && cpus="$by_quota"
    break
  done
  printf '%s\n' "$cpus"
}

nxrt_auto_jobs_count() {
  local cpus memory by_memory jobs
  cpus="$(nxrt_effective_cpus)"
  if ((cpus > 1)); then cpus=$((cpus - 1)); fi
  memory="$(nxrt_memory_budget_bytes)"
  by_memory=$((memory / (2 * 1024 * 1024 * 1024)))
  ((by_memory < 1)) && by_memory=1
  ((by_memory > 32)) && by_memory=32
  jobs="$cpus"
  ((by_memory < jobs)) && jobs="$by_memory"
  ((jobs < 1)) && jobs=1
  ((jobs > 32)) && jobs=32
  printf '%s\n' "$jobs"
}

nxrt_auto_jobs_reason() {
  local cpus memory gb
  cpus="$(nxrt_effective_cpus)"
  memory="$(nxrt_memory_budget_bytes)"
  gb="$(LC_ALL=C awk -v bytes="$memory" 'BEGIN { printf "%.1f", bytes / (1024 * 1024 * 1024) }')"
  LC_ALL=C printf 'auto: %s effective CPU(s), %.1f GiB memory budget at 2 GiB/job' "$cpus" "$gb"
}

# nxrt_resolve_jobs <label> <variable>... -> prints "<jobs>\t<reason>" on stdout.
# The first variable that is set to a positive integer wins. Anything else falls back to auto.
nxrt_resolve_jobs() {
  local label="$1"
  shift
  local name value
  for name in "$@"; do
    value="${!name:-}"
    if [[ -n "$value" ]]; then
      if [[ "$value" =~ ^[0-9]+$ ]] && ((value >= 1)); then
        if ((value > 32)); then value=32; fi
        printf '%s\t%s=%s (explicit)\n' "$value" "$name" "$value"
        return 0
      fi
      printf '%s\t%s=%s is not a positive integer; using %s\n' \
        "$(nxrt_auto_jobs_count)" "$name" "$value" "$(nxrt_auto_jobs_reason)" >&2
    fi
  done
  printf '%s\t%s\n' "$(nxrt_auto_jobs_count)" "$(nxrt_auto_jobs_reason)"
}

# Build one executable shell task script for a compile command. The arguments are quoted with
# `%q`, so paths with spaces and compiler flags containing quotes survive unchanged.
nxrt_write_task_script() {
  local out="$1"
  shift
  local q
  {
    printf '#!/usr/bin/env bash\n'
    printf 'set -euo pipefail\n'
    printf 'exec'
    for q in "$@"; do
      printf ' %q' "$q"
    done
    printf '\n'
  } >"$out"
  chmod +x "$out"
}

# As above, but a failed command prints MESSAGE to stderr before exiting non-zero.
nxrt_write_failing_task_script() {
  local out="$1" message="$2"
  shift 2
  local q
  {
    printf '#!/usr/bin/env bash\n'
    printf 'set -euo pipefail\n'
    printf 'if !'
    for q in "$@"; do
      printf ' %q' "$q"
    done
    printf '; then\n'
    printf '  printf "%%s\\n" %q >&2\n' "$message"
    printf '  exit 1\n'
    printf 'fi\n'
  } >"$out"
  chmod +x "$out"
}

# Run the given task scripts with at most JOBS concurrent bash processes. xargs waits for every
# child before returning and returns non-zero when any task failed; the caller's stage trap cleans
# the task files.
nxrt_run_task_scripts() {
  local jobs="$1"
  shift
  (($# > 0)) || return 0
  if [[ ! "$jobs" =~ ^[0-9]+$ ]] || ((jobs < 1)); then jobs=1; fi
  printf '%s\0' "$@" | xargs -0 -r -n 1 -P "$jobs" bash
}
