//! The job of one block: what every task needs, as raw pointers into the engine and the pool's
//! scratch, and the six task bodies (organ pair, two pianos, three synths).
//!
//! A [`Job`] is `Copy` so a worker takes its own copy out of the pool's slot. The pointers are
//! valid for the duration of [`super::RenderPool::run`] only; `Job::run` says what the caller
//! guarantees. The task bodies call the per-frame helpers the serial render uses
//! (`mix::setup_synth_frame`, `organ_trigger::tick`, `pedals::apply_swell_gains`, the racks'
//! `apply_morph` + `process_frame_with_bpm`), in the serial per-frame order of each layer.

use super::super::mix::setup_synth_frame;
use super::super::organ_trigger;
use super::super::pedals::apply_swell_gains;
use super::super::*;
use crate::synth_morph::SynthMorphSet;
use std::ptr;

/// Frames one job renders at most; longer blocks go in chunks (`render_block_parallel`).
pub const MAX_BLOCK_FRAMES: usize = 2048;

/// Tasks per block: the organ pair, two pianos, three synths.
pub(super) const TASKS: usize = 6;

/// Layers the tasks write post-FX frames for.
const LAYERS: usize = 7;

/// Post-FX stereo frames of the seven layers for one block. The pool owns one (112 KB on the heap).
pub(super) struct Scratch {
    /// `post[layer][frame]`.
    pub post: Box<[[[f32; 2]; MAX_BLOCK_FRAMES]]>,
}

impl Scratch {
    pub(super) fn new() -> Self {
        Self {
            post: vec![[[0.0; 2]; MAX_BLOCK_FRAMES]; LAYERS].into_boxed_slice(),
        }
    }
}

/// One block's work for the tasks: block-constant values by copy, layer state by pointer.
#[derive(Debug, Clone, Copy)]
pub(super) struct Job {
    pub frames: usize,
    ctrl: MorphControllers,
    bpm: f32,
    firmware_morph: bool,
    osc_env: bool,
    swell: [f32; 2],
    synth_cutoff: [MorphParameter; 3],
    organ: [*mut OrganLayer; 2],
    trigger: *mut OrganTrigger,
    piano: [*mut PianoLayer; 2],
    synth: [*mut SynthLayer; 3],
    synth_morph: [*mut SynthMorphSet; 3],
    /// The seven FX racks (`Stage4Engine::fx_chains`).
    fx: *mut LayerFxChain,
    /// The seven scratch rows (`Scratch::post`).
    post: *mut [[f32; 2]; MAX_BLOCK_FRAMES],
}

// SAFETY: the pointers are dereferenced only inside `Job::run`, whose contract (below) makes the
// pointed-to state exclusive to the task that touches it for the duration of the call.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    /// The job of no block: zero frames, no state. `run` does nothing with it.
    pub(super) fn idle() -> Self {
        Self {
            frames: 0,
            ctrl: MorphControllers::default(),
            bpm: 0.0,
            firmware_morph: false,
            osc_env: false,
            swell: [1.0; 2],
            synth_cutoff: [MorphParameter::new(0.0); 3],
            organ: [ptr::null_mut(); 2],
            trigger: ptr::null_mut(),
            piano: [ptr::null_mut(); 2],
            synth: [ptr::null_mut(); 3],
            synth_morph: [ptr::null_mut(); 3],
            fx: ptr::null_mut(),
            post: ptr::null_mut(),
        }
    }

    /// The job that renders the next `frames` (at most [`MAX_BLOCK_FRAMES`]) of `engine` into
    /// `scratch`, with the controllers `ctrl` of this block.
    pub(super) fn new(
        engine: &mut Stage4Engine,
        scratch: &mut Scratch,
        frames: usize,
        ctrl: MorphControllers,
    ) -> Self {
        debug_assert!(engine.fx_chains.len() >= LAYERS && scratch.post.len() >= LAYERS);
        let e = engine;
        Self {
            frames: frames.min(MAX_BLOCK_FRAMES),
            ctrl,
            bpm: e.master_clock.bpm,
            firmware_morph: e.firmware_morph,
            osc_env: e.synth_osc_env_morph && e.firmware_morph,
            swell: e.organ_swell_gains(),
            synth_cutoff: e.synth_cutoff_morph,
            organ: [&mut *e.organ_a, &mut *e.organ_b],
            trigger: &mut e.organ_trigger,
            piano: [&mut *e.piano_a, &mut *e.piano_b],
            synth: [&mut *e.synth_a, &mut *e.synth_b, &mut *e.synth_c],
            synth_morph: {
                let [a, b, c] = &mut e.synth_morph;
                [a, b, c]
            },
            fx: e.fx_chains.as_mut_ptr(),
            post: scratch.post.as_mut_ptr(),
        }
    }

    /// Runs task `idx` (`0` the organ pair, `1`-`2` the pianos, `3`-`5` the synths) for the whole
    /// block; other indices do nothing.
    ///
    /// # Safety
    ///
    /// The job must come from [`Self::new`] on an engine and a scratch that outlive this call and
    /// that nothing reads or writes meanwhile other than the tasks of this same job, each on its
    /// own state: a task touches only its layers, its FX racks and its scratch rows, and those sets
    /// are disjoint between tasks, so the six tasks may run on different threads at once. Each
    /// `idx` runs at most once per job.
    pub(super) unsafe fn run(&self, idx: usize) {
        if self.frames == 0 {
            return;
        }
        // SAFETY: the contract above; every pointer is non-null and exclusive to this task.
        unsafe {
            match idx {
                0 => self.organ_pair(),
                1 | 2 => self.piano(idx - 1),
                3..=5 => self.synth(idx - 3),
                _ => {}
            }
        }
    }

    /// The post-FX row of layer `i`, `frames` long, as a raw slice (the task derefs it).
    fn row(&self, i: usize) -> *mut [[f32; 2]] {
        // SAFETY: pointer arithmetic only; `post` points at `LAYERS` rows of `MAX_BLOCK_FRAMES`
        // frames and `frames` is at most that, so the slice stays inside row `i`.
        let first = unsafe { self.post.add(i) }.cast::<[f32; 2]>();
        ptr::slice_from_raw_parts_mut(first, self.frames)
    }

    /// The post-FX frame of one layer: morph, then the rack at the block's tempo.
    fn fx_frame(&self, rack: &mut LayerFxChain, raw: [f32; 2]) -> [f32; 2] {
        rack.apply_morph(&self.ctrl);
        rack.process_frame_with_bpm(raw, self.bpm)
    }

    unsafe fn organ_pair(&self) {
        // SAFETY: the `run` contract; A, B, the trigger, racks 0-1 and rows 0-1 are this task's.
        unsafe {
            let a = &mut *self.organ[0];
            let b = &mut *self.organ[1];
            let trigger = &mut *self.trigger;
            let rack_a = &mut *self.fx;
            let rack_b = &mut *self.fx.add(1);
            let (row_a, row_b) = (&mut *self.row(0), &mut *self.row(1));
            for f in 0..self.frames {
                organ_trigger::tick(trigger, a, b);
                let mut raw = [
                    a.render_frame(),
                    // Organ B takes A's tonewheel waveforms while their phases are bit-identical.
                    b.render_frame_sharing(Some(a.wheel_cache())),
                ];
                apply_swell_gains(&mut raw, self.swell);
                row_a[f] = self.fx_frame(rack_a, raw[0]);
                row_b[f] = self.fx_frame(rack_b, raw[1]);
            }
        }
    }

    unsafe fn piano(&self, k: usize) {
        // SAFETY: the `run` contract; piano `k`, rack and row `2 + k` are this task's.
        unsafe {
            let piano = &mut *self.piano[k];
            let rack = &mut *self.fx.add(2 + k);
            let row = &mut *self.row(2 + k);
            for out in row.iter_mut() {
                *out = self.fx_frame(rack, piano.render_frame());
            }
        }
    }

    unsafe fn synth(&self, k: usize) {
        // SAFETY: the `run` contract; synth `k`, its morph set, rack and row `4 + k` are this task's.
        unsafe {
            let synth = &mut *self.synth[k];
            let morph = &mut *self.synth_morph[k];
            let rack = &mut *self.fx.add(4 + k);
            let row = &mut *self.row(4 + k);
            for out in row.iter_mut() {
                setup_synth_frame(
                    synth,
                    &self.synth_cutoff[k],
                    morph,
                    &self.ctrl,
                    self.firmware_morph,
                    self.osc_env,
                );
                *out = self.fx_frame(rack, synth.render_frame());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_captures_the_block_constants_and_clamps_the_length() {
        let mut e = Stage4Engine::new(48_000.0);
        e.master_clock.bpm = 133.0;
        e.pedals.swell = 0.5;
        let mut s = Scratch::new();
        let ctrl = e.frame_controllers();
        let j = Job::new(&mut e, &mut s, MAX_BLOCK_FRAMES + 5, ctrl);
        assert_eq!(j.frames, MAX_BLOCK_FRAMES);
        assert_eq!(j.bpm, 133.0);
        assert_eq!(j.swell, e.organ_swell_gains());
        assert!(j.swell[0] < 1.0, "B3 swell at half travel");
        assert!(!j.fx.is_null() && !j.post.is_null() && !j.trigger.is_null());
        assert_eq!(s.post.len(), LAYERS);
    }

    #[test]
    fn the_idle_job_runs_nothing_and_a_silent_engine_leaves_the_scratch_silent() {
        for idx in 0..TASKS + 1 {
            // SAFETY: zero frames, `run` touches no pointer.
            unsafe { Job::idle().run(idx) };
        }
        let mut e = Stage4Engine::new(48_000.0);
        let mut s = Scratch::new();
        let ctrl = e.frame_controllers();
        let j = Job::new(&mut e, &mut s, 64, ctrl);
        for idx in 0..TASKS {
            // SAFETY: `e` and `s` live past the loop and nothing else touches them meanwhile.
            unsafe { j.run(idx) };
        }
        assert!(s
            .post
            .iter()
            .all(|row| row[..64].iter().all(|f| *f == [0.0; 2])));
    }
}
