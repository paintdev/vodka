#!/usr/bin/env bash
# Offline unit tests for linux/lib/hwdetect.sh, linux/lib/fsr4.sh, --check, and --hdr.
# Adapted from Andbal23/RadeonVI scripts/tests/test_hw_fsr4.sh (GPL-3.0-or-later).
set -euo pipefail

scripts=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT

assert_eq() {
    local got=$1 want=$2 msg=$3
    if [[ $got != "$want" ]]; then
        printf 'FAIL: %s: got %q, want %q\n' "$msg" "$got" "$want" >&2
        exit 1
    fi
}

make_gpu() {
    local drm=$1 card=$2 vendor=$3 did=$4 vram_mb=$5 vis_mb=$6 maj=$7 min=$8 rev=$9
    local dev=$drm/$card/device
    mkdir -p "$dev/ip_discovery/die/0/GC/0"
    printf '%s\n' "$vendor" > "$dev/vendor"
    printf '0x%s\n' "$did" > "$dev/device"
    printf '%s\n' "$((vram_mb * 1048576))" > "$dev/mem_info_vram_total"
    printf '%s\n' "$((vis_mb * 1048576))" > "$dev/mem_info_vis_vram_total"
    printf '%s\n' "$maj" > "$dev/ip_discovery/die/0/GC/0/major"
    printf '%s\n' "$min" > "$dev/ip_discovery/die/0/GC/0/minor"
    printf '%s\n' "$rev" > "$dev/ip_discovery/die/0/GC/0/revision"
}

make_meminfo() {
    printf 'MemTotal:       %s kB\n' "$(($2 * 1024))" > "$1"
}

mem32=$tmp/mem32
make_meminfo "$mem32" 32768
mem16=$tmp/mem16
make_meminfo "$mem16" 16384

# 1. Non-AMD (NVIDIA/Intel) hosts must remain completely untouched.
drm_nv=$tmp/drm_nv
make_gpu "$drm_nv" card0 0x10de 2684 24576 24576 0 0 0
make_gpu "$drm_nv" card1 0x8086 56a0 16384 16384 0 0 0
(
    unset LARP_HW_TIER LARP_STREAM_THIN LARP_FSR_VERSION LARP_FSR_FG_VERSION LARP_RT_COPY_SRV LARP_BARRIER_PFP_SYNC LARP_FSR4 LARP_GPU_GC
    export HW_SYS_DRM_ROOT=$drm_nv HW_PROC_MEMINFO=$mem32
    source "$scripts/lib/hwdetect.sh"
    source "$scripts/lib/fsr4.sh"
    hw_detect
    hw_apply_defaults
    fsr4_resolve
    assert_eq "${HW_GPU_DEV:-}" "" "no AMD device selected on NVIDIA/Intel"
    assert_eq "${HW_GPU_GEN:-}" "non-amd" "non-amd gen"
    assert_eq "${LARP_HW_TIER:-unset}" "unset" "NVIDIA/Intel tier unset"
    assert_eq "${LARP_STREAM_THIN:-unset}" "unset" "NVIDIA/Intel stream_thin unset"
    assert_eq "${LARP_FSR_VERSION:-unset}" "unset" "NVIDIA/Intel FSR version unset"
    assert_eq "${LARP_RT_COPY_SRV:-unset}" "unset" "NVIDIA/Intel RT_COPY_SRV unset"
)

# 2. T1 RDNA2 dGPU (6800 XT 16G + 32G RAM + Mesa 26.3.2) + 0x164e iGPU present.
drm1=$tmp/drm1
make_gpu "$drm1" card0 0x1002 164e 512 512 10 3 6
make_gpu "$drm1" card1 0x1002 73bf 16368 16368 10 3 0
(
    unset LARP_HW_TIER LARP_STREAM_THIN LARP_FSR_VERSION LARP_FSR_FG_VERSION LARP_RT_COPY_SRV LARP_BARRIER_PFP_SYNC LARP_FSR4 LARP_CARD_BUDGET_MB
    export HW_SYS_DRM_ROOT=$drm1 HW_PROC_MEMINFO=$mem32 HW_MESA_VERSION=26.3.2 HW_NPROC_OVERRIDE=16
    source "$scripts/lib/hwdetect.sh"
    source "$scripts/lib/fsr4.sh"
    hw_detect
    hw_apply_defaults
    FSR4_DRY_RUN=1 fsr4_resolve
    assert_eq "$HW_GPU_DID" "73bf" "prefers dGPU over 164e iGPU"
    assert_eq "$HW_TIER" "t1" "16G+32G -> t1"
    assert_eq "$HW_GPU_GEN" "rdna2" "gc 10.3.0 -> rdna2"
    assert_eq "$LARP_CARD_BUDGET_MB" "14732" "t1 card budget"
    assert_eq "$LARP_STREAM_THIN" "off" "t1 stream thin"
    assert_eq "$LARP_RT_COPY_SRV" "1" "rdna2 RT_COPY_SRV"
    assert_eq "$LARP_BARRIER_PFP_SYNC" "1" "rdna2 + mesa 26.3 PFP_SYNC"
    assert_eq "$FSR4_MODE" "off" "rdna2 auto -> off"
    assert_eq "$LARP_FSR_VERSION" "3.1" "off sets 3.1"
    assert_eq "$LARP_FSR_FG_VERSION" "3.1" "FG always 3.1"
)

# 3. 0x164e Raphael iGPU alone -> T3, never gets RDNA2 dGPU modifiers.
drm2=$tmp/drm2
make_gpu "$drm2" card0 0x1002 164e 512 512 10 3 6
(
    unset LARP_HW_TIER LARP_RT_COPY_SRV LARP_BARRIER_PFP_SYNC LARP_FSR4
    export HW_SYS_DRM_ROOT=$drm2 HW_PROC_MEMINFO=$mem32 HW_MESA_VERSION=26.3.2
    source "$scripts/lib/hwdetect.sh"
    source "$scripts/lib/fsr4.sh"
    hw_detect
    hw_apply_defaults
    FSR4_DRY_RUN=1 fsr4_resolve
    assert_eq "$HW_GPU_IS_APU" "1" "164e is APU"
    assert_eq "$HW_TIER" "t3" "164e -> t3"
    assert_eq "${LARP_RT_COPY_SRV:-unset}" "unset" "164e skips RDNA2 RT_COPY_SRV"
    assert_eq "${LARP_BARRIER_PFP_SYNC:-unset}" "unset" "164e skips RDNA2 PFP_SYNC"
    assert_eq "$FSR4_MODE" "off" "APU auto -> off"
)

# 4. T2 RDNA3 12GB + 16GB RAM -> FSR4 int8 sdk; fp8 guarded.
drm3=$tmp/drm3
make_gpu "$drm3" card0 0x1002 747e 12272 12272 11 0 1
(
    unset LARP_HW_TIER LARP_STREAM_THIN LARP_FSR_VERSION LARP_FSR4 LARP_CARD_BUDGET_MB
    export HW_SYS_DRM_ROOT=$drm3 HW_PROC_MEMINFO=$mem16 HW_MESA_VERSION=26.1.0
    source "$scripts/lib/hwdetect.sh"
    source "$scripts/lib/fsr4.sh"
    hw_detect
    hw_apply_defaults
    FSR4_DRY_RUN=1 fsr4_resolve
    assert_eq "$HW_TIER" "t2" "12G+16G -> t2"
    assert_eq "$HW_GPU_GEN" "rdna3" "11.0.1 -> rdna3"
    assert_eq "$LARP_CARD_BUDGET_MB" "11045" "t2 card budget"
    assert_eq "$LARP_STREAM_THIN" "pool" "t2 stream thin"
    assert_eq "$FSR4_MODE" "int8" "rdna3 dGPU auto -> int8"
    assert_eq "$FSR4_PROVIDER" "sdk" "int8 default provider -> sdk"
    assert_eq "$LARP_FSR_VERSION" "4" "sdk sets 4"

    LARP_FSR4=fp8 FSR4_DRY_RUN=1 fsr4_resolve 2>/dev/null
    assert_eq "$FSR4_MODE" "int8" "fp8 guarded on rdna3"
)

# 5. RDNA4 + Proton driver DLL -> fp8 driver provider; RDNA3 driver sets wmma_rdna3_workaround.
drm4=$tmp/drm4
make_gpu "$drm4" card0 0x1002 7550 16384 16384 12 0 0
proton_ok=$tmp/proton_ok
mkdir -p "$proton_ok/files/lib/wine/x86_64-windows"
printf 'UpdateFfxApiProviderEx\0int8_rdna2\0' > "$proton_ok/files/lib/wine/x86_64-windows/amdxc64.dll"
(
    unset LARP_HW_TIER LARP_FSR_VERSION LARP_FSR4 DXIL_SPIRV_CONFIG
    export HW_SYS_DRM_ROOT=$drm4 HW_PROC_MEMINFO=$mem32 PROTON_DIR=$proton_ok
    source "$scripts/lib/hwdetect.sh"
    source "$scripts/lib/fsr4.sh"
    hw_detect
    hw_apply_defaults
    FSR4_DRY_RUN=1 fsr4_resolve
    assert_eq "$HW_GPU_GEN" "rdna4" "12.0.0 -> rdna4"
    assert_eq "$FSR4_MODE" "fp8" "rdna4 auto -> fp8"
    assert_eq "$FSR4_PROVIDER" "driver" "fp8 forces driver"
    assert_eq "$FSR4_AMDXC_OVR" "amdxc64=b" "driver sets amdxc64=b"
    assert_eq "$FSR4_UPGRADE" "1" "driver sets FSR4_UPGRADE=1"
    assert_eq "${FSR4_MODEL:-unset}" "unset" "fp8 leaves FSR4_MODEL unset"

    LARP_GPU_GC=11.0.0 LARP_FSR4=int8 LARP_FSR4_PROVIDER=driver FSR4_DRY_RUN=1 fsr4_resolve
    assert_eq "$FSR4_MODEL" "int8" "int8 driver sets FSR4_MODEL=int8"
    [[ $DXIL_SPIRV_CONFIG == *wmma_rdna3_workaround* ]]
)

echo "ALL_LINUX_AMD_HELPER_TESTS_PASSED"
