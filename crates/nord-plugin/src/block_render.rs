//! The plugin's block render: the serial per-frame path of `audio_out.rs`, or the block-parallel
//! path of `Stage4Engine::render_block_parallel` with a `RenderPool` (D251).
//!
//! The pool is built in `initialize` from the saved `render_threads` setting
//! (`ns4 render-threads set N`; the plugin has no command line) and dropped in `deactivate`.
//! Hosts send blocks of any length, often odd and changing (SoundCraft 256 and 512 on an ASIO
//! driver, 480 on WASAPI, shorter pieces between sample-accurate events): every length renders
//! bit-identically to the per-frame path, in chunks of at most `MAX_BLOCK_FRAMES`. The block
//! buffer is allocated with the pool, never in `process()`.

use crate::audio_out::{render_main, render_main_aux, render_mono};
use nord_core::engine::{RenderPool, Stage4Engine, MAX_BLOCK_FRAMES};

/// What renders the plugin's blocks.
pub struct BlockRenderer {
    pool: Option<RenderPool>,
    /// Four-output frames of one chunk (empty on the serial path).
    block: Vec<[f32; 4]>,
}

impl Default for BlockRenderer {
    fn default() -> Self {
        Self::serial()
    }
}

impl BlockRenderer {
    /// The per-frame path: no workers, nothing allocated.
    pub fn serial() -> Self {
        Self {
            pool: None,
            block: Vec::new(),
        }
    }

    /// `threads` render threads: the serial path for `1`, else `threads - 1` raised workers
    /// (`nord_gui::audio::threads::pool_for`). Spawns threads: call it from `initialize`.
    pub fn new(threads: usize) -> Self {
        match nord_gui::audio::threads::pool_for(threads) {
            Some(pool) => Self {
                pool: Some(pool),
                block: vec![[0.0; 4]; MAX_BLOCK_FRAMES],
            },
            None => Self::serial(),
        }
    }

    /// Threads that render: the host's audio thread plus the workers.
    pub fn threads(&self) -> usize {
        1 + self.pool.as_ref().map_or(0, RenderPool::workers)
    }

    /// Renders `frames` frames in chunks through the pool, handing every four-output frame with
    /// its index to `sink`.
    fn blocks(
        pool: &mut RenderPool,
        block: &mut [[f32; 4]],
        engine: &mut Stage4Engine,
        frames: usize,
        mut sink: impl FnMut(usize, [f32; 4]),
    ) {
        let step = block.len().max(1);
        let mut start = 0;
        while start < frames {
            let n = (frames - start).min(step);
            let out = &mut block[..n];
            engine.render_block_parallel(pool, out);
            for (i, q) in out.iter().enumerate() {
                sink(start + i, *q);
            }
            start += n;
        }
    }

    /// Outputs 1-2 into `main_l` / `main_r`.
    pub fn main(&mut self, engine: &mut Stage4Engine, main_l: &mut [f32], main_r: &mut [f32]) {
        match self.pool.as_mut() {
            None => render_main(engine, main_l, main_r),
            Some(pool) => {
                let frames = main_l.len().min(main_r.len());
                Self::blocks(pool, &mut self.block, engine, frames, |i, q| {
                    main_l[i] = q[0];
                    main_r[i] = q[1];
                });
            }
        }
    }

    /// Outputs 1-2 into the main pair and 3-4 into the aux pair; frames beyond the shortest
    /// slice are left untouched.
    pub fn main_aux(
        &mut self,
        engine: &mut Stage4Engine,
        main_l: &mut [f32],
        main_r: &mut [f32],
        aux_l: &mut [f32],
        aux_r: &mut [f32],
    ) {
        match self.pool.as_mut() {
            None => render_main_aux(engine, main_l, main_r, aux_l, aux_r),
            Some(pool) => {
                let frames = main_l
                    .len()
                    .min(main_r.len())
                    .min(aux_l.len())
                    .min(aux_r.len());
                Self::blocks(pool, &mut self.block, engine, frames, |i, q| {
                    main_l[i] = q[0];
                    main_r[i] = q[1];
                    aux_l[i] = q[2];
                    aux_r[i] = q[3];
                });
            }
        }
    }

    /// A mono fold-down of outputs 1-2.
    pub fn mono(&mut self, engine: &mut Stage4Engine, mono: &mut [f32]) {
        match self.pool.as_mut() {
            None => render_mono(engine, mono),
            Some(pool) => {
                let frames = mono.len();
                Self::blocks(pool, &mut self.block, engine, frames, |i, q| {
                    mono[i] = 0.5 * (q[0] + q[1]);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nord_core::midi::MidiEvent;

    /// Seven sounding layers with a source on outputs 3-4, so every output carries signal.
    fn engine() -> Stage4Engine {
        let mut e = Stage4Engine::new(48_000.0);
        e.scene.scene_2_active = true;
        e.output_routing.global_out[2] = 1; // Piano A -> 3-4
        for note in [48u8, 55, 60, 64, 67] {
            e.handle_midi(MidiEvent::NoteOn {
                channel: 0,
                note,
                velocity: 100,
            });
        }
        e
    }

    /// Host block lengths: SoundCraft's ASIO sizes, the app's WASAPI size, odd pieces between
    /// sample-accurate events, one longer than a chunk.
    const HOST_BLOCKS: [usize; 7] = [256, 512, 480, 37, 1, 129, MAX_BLOCK_FRAMES + 100];

    fn bits(v: &[f32]) -> Vec<u32> {
        v.iter().map(|s| s.to_bits()).collect()
    }

    #[test]
    fn the_serial_renderer_has_one_thread_and_no_block_buffer() {
        let r = BlockRenderer::serial();
        assert_eq!(r.threads(), 1);
        assert!(r.block.is_empty());
        assert_eq!(BlockRenderer::new(1).threads(), 1);
        assert_eq!(BlockRenderer::default().threads(), 1);
    }

    #[test]
    fn main_and_aux_match_the_per_frame_path_for_every_host_block_length() {
        let (mut serial, mut parallel) = (engine(), engine());
        let mut r = BlockRenderer::new(3);
        assert_eq!(r.threads(), 3);
        let mut sounded = false;
        for &n in HOST_BLOCKS.iter().chain(&HOST_BLOCKS) {
            let (mut l1, mut r1, mut a1, mut b1) = (
                vec![0.0f32; n],
                vec![0.0f32; n],
                vec![0.0f32; n],
                vec![0.0f32; n],
            );
            let (mut l2, mut r2, mut a2, mut b2) = (l1.clone(), r1.clone(), a1.clone(), b1.clone());
            render_main_aux(&mut serial, &mut l1, &mut r1, &mut a1, &mut b1);
            r.main_aux(&mut parallel, &mut l2, &mut r2, &mut a2, &mut b2);
            assert_eq!(bits(&l1), bits(&l2), "{n} frames, main L");
            assert_eq!(bits(&r1), bits(&r2), "{n} frames, main R");
            assert_eq!(bits(&a1), bits(&a2), "{n} frames, aux L");
            assert_eq!(bits(&b1), bits(&b2), "{n} frames, aux R");
            sounded |= a2.iter().any(|&s| s != 0.0) && l2.iter().any(|&s| s != 0.0);
        }
        assert!(sounded, "main and aux both carry the chord");
    }

    #[test]
    fn main_only_and_mono_match_the_per_frame_path() {
        let (mut s1, mut p1) = (engine(), engine());
        let mut r = BlockRenderer::new(2);
        for &n in &HOST_BLOCKS {
            let (mut l1, mut r1) = (vec![0.0f32; n], vec![0.0f32; n]);
            let (mut l2, mut r2) = (l1.clone(), r1.clone());
            render_main(&mut s1, &mut l1, &mut r1);
            r.main(&mut p1, &mut l2, &mut r2);
            assert_eq!((bits(&l1), bits(&r1)), (bits(&l2), bits(&r2)), "{n} frames");
        }
        let (mut s2, mut p2) = (engine(), engine());
        for &n in &HOST_BLOCKS {
            let mut m1 = vec![0.0f32; n];
            let mut m2 = m1.clone();
            render_mono(&mut s2, &mut m1);
            r.mono(&mut p2, &mut m2);
            assert_eq!(bits(&m1), bits(&m2), "{n} frames mono");
        }
    }

    #[test]
    fn the_shortest_slice_bounds_the_frames_written_on_the_parallel_path_too() {
        let mut e = engine();
        let mut r = BlockRenderer::new(2);
        let (mut ml, mut mr, mut al, mut ar) = ([9.0f32; 8], [9.0f32; 8], [9.0f32; 4], [9.0f32; 8]);
        r.main_aux(&mut e, &mut ml, &mut mr, &mut al, &mut ar);
        assert!(
            ml[4..].iter().all(|&s| s == 9.0),
            "wrote past the aux length"
        );
        assert!(ml[..4].iter().all(|&s| s != 9.0));
    }
}
