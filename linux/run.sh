#!/usr/bin/env bash
set -euo pipefail
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
# shellcheck source=linux/common.sh
source "$script_dir/common.sh"
if [[ -f $script_dir/lib/hwdetect.sh ]]; then
    # shellcheck source=linux/lib/hwdetect.sh
    source "$script_dir/lib/hwdetect.sh"
fi
if [[ -f $script_dir/lib/fsr4.sh ]]; then
    # shellcheck source=linux/lib/fsr4.sh
    source "$script_dir/lib/fsr4.sh"
fi

mode=play
prepare_mode=
print_env=0
hdr_flag=
game=
game_dir=
while (($#)); do
    case $1 in
        --dry-run|--config|--prepare|--prepare-shaders|--translate|--check)
            [[ $mode == play ]] || die 'Choose only one of --dry-run, --config, --prepare or --check.'
            mode=${1#--}
            if [[ $mode == prepare ]]; then
                shift
                case ${1:-} in
                    full|balanced|fast) prepare_mode=$1 ;;
                    *) die '--prepare requires full, balanced or fast.' ;;
                esac
            fi ;;
        --print-env) print_env=1 ;;
        --hdr) hdr_flag=1 ;;
        --sdr) hdr_flag=0 ;;
        -h|--help)
            echo 'Usage: bash linux/run.sh [--print-env] [--hdr|--sdr] [--dry-run] GAME_EXE_OR_DIR [-- vodka run options...]'
            echo '       bash linux/run.sh [--print-env] --prepare full|balanced|fast GAME_EXE_OR_DIR'
            echo '       bash linux/run.sh [--print-env] --config'
            echo '       bash linux/run.sh --check [GAME_EXE_OR_DIR]'
            echo '       bash linux/run.sh [--print-env] --prepare-shaders|--translate GAME_DIR [-- options...]'
            echo 'Preparation scans the game directory without starting gameplay.'
            echo 'Only --print-env and --check skip Wine/Proton. --dry-run loads the title and stops after import binding.'
            echo '--hdr opts into native Wayland HDR10 (winewayland.drv + VkLayer_GE_hdr_colorspace).'
            exit 0 ;;
        --)
            [[ $mode != prepare && $mode != check ]] || die "--$mode takes no additional arguments."
            shift; break ;;
        -*) die "Unknown option $1. Put vodka run options after --." ;;
        *) [[ -z $game ]] || die 'Pass one game path.'; game=$1 ;;
    esac
    shift
done

if [[ $mode == check ]]; then
    [[ $# == 0 ]] || die '--check takes at most one optional game path.'
    preflight
    printf 'VODKA Linux readiness check (nothing is launched or changed)\n'
    printf '  [ ok ] %-18s %s (%s)\n' 'Runner' "$runner" "$command_path"
    if [[ $runner == proton ]]; then
        printf '  [ ok ] %-18s %s\n' 'Proton' "$PROTONPATH"
    fi
    if [[ -f $WINEPREFIX/system.reg || -f $WINEPREFIX/pfx/system.reg ]]; then
        printf '  [ ok ] %-18s %s (initialized)\n' 'Wine prefix' "$WINEPREFIX"
    else
        printf '  [info] %-18s %s (will initialize on first launch)\n' 'Wine prefix' "$WINEPREFIX"
    fi
    printf '  [ ok ] %-18s %s\n' 'vodka.exe' "$bin/vodka.exe"
    printf '  [ ok ] %-18s %s\n' 'Shaders' "$shaders"
    printf '  [ ok ] %-18s %s\n' 'd3dcompiler_47' 'verified native compiler present'
    if declare -F hw_detect >/dev/null 2>&1; then
        hw_detect
        if [[ -n ${HW_GPU_DEV:-} ]]; then
            hw_apply_defaults
            if declare -F fsr4_resolve >/dev/null 2>&1; then
                PROTON_DIR=${PROTONPATH:-} FSR4_DRY_RUN=1 fsr4_resolve
            fi
            printf '  [ ok ] %-18s %s\n' 'AMD GPU' "$HW_TIER_BANNER"
            if [[ -n ${FSR4_BANNER:-} ]]; then
                printf '  [info] %-18s %s (%s)\n' 'FSR 4' "$FSR4_BANNER" "${FSR4_AMDXC_OVR:-none}"
            fi
            if [[ ${LARP_GPU_PERF:-auto} =~ ^(0|off|no|false)$ ]]; then
                printf '  [info] %-18s %s\n' 'GPU power' "LARP_GPU_PERF=${LARP_GPU_PERF} (driver default 'auto')"
            else
                gpu_helper=''
                for candidate in /usr/lib/gamemode/gpuclockctl /usr/libexec/gpuclockctl /usr/lib/x86_64-linux-gnu/gamemode/gpuclockctl; do
                    [[ -x $candidate ]] && { gpu_helper=$candidate; break; }
                done
                if [[ -n $gpu_helper ]] && command -v pkexec >/dev/null 2>&1 && [[ " $(id -nG) " == *" gamemode "* ]]; then
                    printf '  [ ok ] %-18s %s\n' 'GPU power' "eligible for 'high' DPM during play (LARP_GPU_PERF=0 disables)"
                else
                    printf '  [info] %-18s %s\n' 'GPU power' "driver default 'auto' (join 'gamemode' group with gpuclockctl to enable)"
                fi
            fi
        else
            printf '  [info] %-18s %s\n' 'AMD GPU' 'not detected (using default Linux profile)'
        fi
    fi
    if [[ -c /dev/ntsync ]]; then
        if [[ -r /dev/ntsync && -w /dev/ntsync ]]; then
            printf '  [ ok ] %-18s %s\n' 'ntsync' '/dev/ntsync usable'
        else
            printf '  [warn] %-18s %s\n' 'ntsync' '/dev/ntsync present but not read/writable'
        fi
    fi
    if [[ -n $game ]]; then
        if [[ -d $game ]]; then
            [[ -f $game/game_scarlett_master.exe ]] || game=$game/game
            game=$game/game_scarlett_master.exe
        fi
        if [[ -f $game && -r $game ]]; then
            printf '  [ ok ] %-18s %s\n' 'Game' "$game"
        else
            printf '  [FAIL] %-18s %s\n' 'Game' "missing or unreadable: $game"
            exit 1
        fi
    fi
    exit 0
fi

if [[ $mode == config ]]; then
    [[ -z $game && $# == 0 ]] || die '--config takes no game path or additional arguments.'
    args=(config)
else
    game=${game:-${LARP_GAME_EXE:-}}
    [[ -n $game ]] || die 'Pass the game executable or folder, or set LARP_GAME_EXE.'
    [[ $game != *$'\r'* && $game != *$'\n'* ]] || die 'Invalid game path.'
    if [[ $mode == prepare-shaders || $mode == translate ]]; then
        [[ $game == /* ]] || die 'Use an absolute Linux path for the game.'
    fi
    if [[ -d $game ]]; then
        [[ -f $game/game_scarlett_master.exe ]] || game=$game/game
        game=$game/game_scarlett_master.exe
    fi
    [[ -f $game && -r $game ]] || die "Game executable missing or unreadable: $game"
    [[ ${game,,} == *.exe ]] || die 'Choose the game executable (.exe) or its folder.'
    game=$(linux_path "$game")
    game_dir=$(dirname -- "$game")
    export LARP_GAME_DIR
    LARP_GAME_DIR=$(wine_path "$game_dir")
    if [[ $mode == prepare-shaders || $mode == translate ]]; then
        args=("$mode" "$LARP_GAME_DIR" "$@")
    elif [[ $mode == prepare ]]; then
        # Scan the same directory the Windows launcher uses, including archives
        # alongside the executable, even when passed a parent or the file itself.
        args=(prepare-shaders "$(wine_path "$game_dir")" --prepare-mode "$prepare_mode")
    else
        # Only the wrapper controls execution. The second separator belongs to
        # clap and everything beyond it is a literal argument for the title.
        for arg in "$@"; do
            [[ $arg != -- ]] || break
            [[ $arg != --execute && $arg != --execute=* ]] || die 'Do not forward --execute. Omit --dry-run to play.'
        done
        args=(run "$(wine_path "$game")")
        if [[ $mode == play ]]; then args+=(--execute); fi
        args+=("$@")
    fi
fi

preflight
export LARP_DATA_DIR LARP_CACHE_DIR LARP_SHADER_REPLACE
LARP_DATA_DIR=$(wine_path "$data")
LARP_CACHE_DIR=$(wine_path "$cache")
LARP_SHADER_REPLACE=$(wine_path "$shaders")
# Some Proton builds lose the Windows process's stderr. An explicitly
# empty override disables the extra log, including under Proton.
if [[ $runner == proton ]]; then
    export LARP_LOG_FILE=${LARP_LOG_FILE-"$cache/last-run.log"}
fi
# Check before linux_path resolves links. A redirected log must not
# truncate an unrelated file or block launch on a pipe.
if [[ ${LARP_LOG_FILE:-} == /* && ( -L $LARP_LOG_FILE || ( -e $LARP_LOG_FILE && ! -f $LARP_LOG_FILE ) ) ]]; then
    printf 'Skipping non-regular VODKA log: %s\n' "$LARP_LOG_FILE" >&2
    export LARP_LOG_FILE=
fi
if ((!print_env)) && [[ -n ${LARP_LOG_FILE:-} ]]; then
    printf 'VODKA log: %s\n' "$LARP_LOG_FILE" >&2
fi
# Match the desktop launcher's FSR search order for direct and legacy launches.
# An explicit override (including an empty value) always wins.
if [[ ! -v LARP_FSR_PATH ]]; then
    fsr_loader=amd_fidelityfx_loader_dx12.dll
    if [[ -f $bin/fsr/$fsr_loader ]]; then
        export LARP_FSR_PATH="$bin/fsr"
    elif [[ -n $game_dir && -f $game_dir/bin/fsr/$fsr_loader ]]; then
        export LARP_FSR_PATH="$game_dir/bin/fsr"
    fi
fi
# Explicit optional runtime folders, bindings and logs use Windows paths
# inside the CLI. Keep already translated Windows overrides intact.
extra_paths=()
for key in LARP_FSR_PATH LARP_DLSS_PATH LARP_DLSS_INT8_DIR LARP_STREAMLINE_DIR LARP_XESS_PATH LARP_SDL_PATH LARP_MODS_DIR LARP_MNK_BINDINGS LARP_MFG_UNLOCKER LARP_LOG_FILE; do
    value=${!key:-}
    [[ -n $value ]] || continue
    [[ $value != *$'\n'* && $value != *$'\r'* ]] || die "Invalid path for $key"
    case $value in
        [a-zA-Z]:[\\/]*|\\\\*) continue ;;
        /*) ;;
        *) die "Use an absolute Linux or Windows path for $key." ;;
    esac
    path=$(linux_path "$value")
    if [[ $key == LARP_MNK_BINDINGS || $key == LARP_MFG_UNLOCKER || $key == LARP_LOG_FILE ]]; then
        extra_paths+=("$(dirname -- "$path")")
    else
        extra_paths+=("$path")
    fi
    mapped=$(wine_path "$path")
    export "$key=$mapped"
done
export VKD3D_CONFIG=${VKD3D_CONFIG-pipeline_library_app_cache}
if [[ $runner == proton ]]; then
    # MFG-Unlocker under Proton needs nvcuda exposed so Streamline's DLSS-G
    # wrapper can be patched (#3059). Respect an explicit override (including 0).
    if [[ -n ${LARP_MFG_UNLOCKER:-} && ${LARP_MFG_UNLOCKER} != 0 && ! -v PROTON_NVIDIA_NVCUDA ]]; then
        export PROTON_NVIDIA_NVCUDA=1
    fi
    export STEAM_COMPAT_INSTALL_PATH=${STEAM_COMPAT_INSTALL_PATH:-$bin}
    expose_paths "$bin" "$shaders" "$data" "$cache" "$WINEPREFIX" "${extra_paths[@]}"
    if [[ -n $game_dir ]]; then expose_paths "$game_dir"; fi
else
    export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:+$WINEDLLOVERRIDES;}d3d12,d3d12core,dxgi=n"
fi
export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:+$WINEDLLOVERRIDES;}d3dcompiler_47=n"

# AMD-gated hardware tier defaults and FSR 4 resolution (no-op on NVIDIA/Intel).
if declare -F hw_detect >/dev/null 2>&1; then
    hw_detect
    if [[ -n ${HW_GPU_DEV:-} ]]; then
        hw_apply_defaults
        if declare -F fsr4_resolve >/dev/null 2>&1; then
            PROTON_DIR=${PROTONPATH:-} FSR4_DRY_RUN=1 fsr4_resolve
            if [[ ${FSR4_PROVIDER:-} == driver && -n ${FSR4_AMDXC_OVR:-} ]]; then
                export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:+$WINEDLLOVERRIDES;}${FSR4_AMDXC_OVR}"
            fi
        fi
    fi
fi

# Opt-in Wayland HDR10 (--hdr or LARP_HDR=1; default OFF so SDR/X11/NVIDIA/Intel stay unchanged).
if [[ $hdr_flag == 0 ]]; then
    export LARP_HDR=0
elif [[ $hdr_flag == 1 || ${LARP_HDR:-0} == 1 ]]; then
    if [[ ${HW_GAMESCOPE:-0} != 1 && -n ${WAYLAND_DISPLAY:-} ]]; then
        wayland_drv=''
        hdr_layer_dir=''
        if [[ $runner == proton && -n ${PROTONPATH:-} ]]; then
            wayland_drv=$PROTONPATH/files/lib/wine/x86_64-windows/winewayland.drv
            hdr_layer_dir=$PROTONPATH/files/share/hdr-colorspace/explicit_layer.d
        fi
        if [[ -z $wayland_drv || -f $wayland_drv ]]; then
            export WINE_GRAPHICS_DRIVER=wayland
            export WINE_USE_EGL=1
            export WINE_DISABLE_FULLSCREEN_HACK=1
            export WINE_MOVE_HACK=1
            export DXVK_HDR=1
            export WAYLANDDRV_FORCE_HDR=${WAYLANDDRV_FORCE_HDR:-1}
            export LARP_HDR=1
            export LARP_HDR_PAPER_WHITE=${LARP_HDR_PAPER_WHITE:-150}
            export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:+$WINEDLLOVERRIDES;}winewayland.drv=b"
            if [[ -n $hdr_layer_dir && -d $hdr_layer_dir ]]; then
                export VK_ADD_LAYER_PATH="$hdr_layer_dir${VK_ADD_LAYER_PATH:+:$VK_ADD_LAYER_PATH}"
                export WINE_HDR_COLORSPACE_LAYER=1
            fi
        fi
    fi
fi

# Pass a Windows path to avoid GE-Proton routing the CLI via a GUI shim
# which loses stdout and the process exit status.
cmd=("$command_path" "$(wine_path "$bin/vodka.exe")" "${args[@]}")
if ((print_env)); then
    printf 'Runner=%s\nWINEPREFIX=%s\nLARP_DATA_DIR=%s\nLARP_CACHE_DIR=%s\nLARP_SHADER_REPLACE=%s\n' \
        "$runner" "$WINEPREFIX" "$LARP_DATA_DIR" "$LARP_CACHE_DIR" "$LARP_SHADER_REPLACE"
    if [[ $runner == proton ]]; then printf 'PROTONPATH=%s\n' "$PROTONPATH"; fi
    if [[ -n ${PROTON_NVIDIA_NVCUDA:-} ]]; then printf 'PROTON_NVIDIA_NVCUDA=%s\n' "$PROTON_NVIDIA_NVCUDA"; fi
    if [[ -n ${LARP_LOG_FILE:-} ]]; then printf 'LARP_LOG_FILE=%s\n' "$LARP_LOG_FILE"; fi
    if [[ -n ${LARP_FSR_PATH:-} ]]; then printf 'LARP_FSR_PATH=%s\n' "$LARP_FSR_PATH"; fi
    if [[ -n ${HW_GPU_DEV:-} ]]; then
        printf 'LARP_HW_TIER=%s\n' "${LARP_HW_TIER:-}"
        if [[ -n ${FSR4_MODE:-} ]]; then printf 'FSR4_MODE=%s\n' "$FSR4_MODE"; fi
    fi
    if [[ ${LARP_HDR:-0} == 1 ]]; then
        printf 'LARP_HDR=1\nWINE_GRAPHICS_DRIVER=%s\nDXVK_HDR=%s\n' "${WINE_GRAPHICS_DRIVER:-}" "${DXVK_HDR:-}"
    fi
    printf '%q ' "${cmd[@]}"
    printf '\n'
    exit 0
fi
mkdir -p -- "$data" "$cache" "$WINEPREFIX"
if [[ $mode == play && -n ${HW_GPU_DEV:-} ]]; then
    gpu_perf_raise
    if [[ -n $gpu_perf_note ]]; then
        printf 'VODKA GPU power: %s\n' "$gpu_perf_note" >&2
    fi
fi
cd -- "$data"
exec "${cmd[@]}"
