//! AMD-only built-in replacement shaders carried inside the binary (`shaders/rdna/`):
//! 4 strand-simulation hair compute shaders (`STRAND_SIM`, opt-out `LARP_SMH_OPT=0`)
//! and 1 depth-of-field pixel shader (`RDNA_OPT`, opt-out `LARP_RDNA_OPT=0`).
//!
//! Ported from `VGLALALA/vodka-rdna` `apps/larp/src/guarded.rs` (GPL-3.0-or-later).
//! Kept separate from `shaders/replace/` so the shipped replacement pack and
//! NVIDIA/Intel caches stay unchanged.

use larp_gpu::shader_replace;

// STRAND_SIM and RDNA_OPT: (`<hash>.<stage>`, the container, its `.views`), made by build.rs.
include!(concat!(env!("OUT_DIR"), "/rdna_builtins.rs"));

fn built_in_all() -> Vec<(&'static str, &'static [u8], &'static str)> {
    STRAND_SIM.iter().chain(RDNA_OPT.iter()).copied().collect()
}

/// Opens the replacement shaders: AMD built-ins first, then the folder's.
pub fn open() -> anyhow::Result<()> {
    shader_replace::built_in(&built_in_all());
    shader_replace::open().map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_built_in_replacement_is_usable() {
        assert_eq!(STRAND_SIM.len(), 4);
        assert_eq!(RDNA_OPT.len(), 1);
        let all = built_in_all();
        assert_eq!(all.len(), 5);
        assert_eq!(shader_replace::built_in(&all), all.len());
    }
}
