//! Opt-in block-parallel render of [`Stage4Engine`] (D251, spec `docs/specs/gui-audio.md`).
//!
//! [`Stage4Engine::render_frame_multi`] renders the seven layers, their FX racks and the buses one
//! frame at a time on the calling thread. [`Stage4Engine::render_block_parallel`] renders a block
//! of frames in three steps instead:
//!
//! 1. **Pre-pass** (calling thread, per frame, in the serial order): master clock, triple pedal
//!    tap age, synth clock sync. Within a block the layers read none of it except the tempo, which
//!    nothing in a render changes, so the block takes it once.
//! 2. **Layer tasks** (the workers of a [`RenderPool`] and the calling thread; six tasks): Organ
//!    A and B together (B borrows A's tonewheel cache and the trigger delays start notes on both),
//!    Piano A, Piano B, Synth A, Synth B, Synth C. A task renders its layers frame by frame
//!    (trigger tick and swell for the organs, the morph set-up for a synth) and runs its FX racks,
//!    writing post-FX stereo frames into the pool's scratch. Tasks are claimed from a counter, so
//!    the calling thread renders whatever no worker has taken: with workers asleep or late the
//!    block still completes, on this thread alone at worst.
//! 3. **Post-pass** (calling thread, per frame, in layer order): faders, output routing, rotary
//!    bus, shared reverb, volume pedal, master bus and trims (`route_layer` / `finish_frame`).
//!
//! Each step runs the serial code (`mix.rs` helpers, `organ_trigger::tick`,
//! `pedals::apply_swell_gains`); the layers never read each other's state; the controller, pedal
//! and tempo values a frame reads change only between blocks (MIDI and commands run between
//! callbacks). So the block output is bit-identical to the serial path (`tests`). The calling
//! thread allocates nothing and takes no lock: the scratch and the workers exist before the first
//! block, the hand-over is atomics and `unpark`.

mod job;
mod pool;

pub use job::MAX_BLOCK_FRAMES;
pub use pool::{PoolStats, RenderPool};

use super::*;
use job::Job;

impl Stage4Engine {
    /// Renders `out.len()` frames of all four physical outputs (see
    /// [`Self::render_frame_multi`]) with the layer renders and FX racks spread over `pool` and
    /// this thread. Bit-identical to calling `render_frame_multi` once per frame. Blocks longer than
    /// [`MAX_BLOCK_FRAMES`] are rendered in chunks. Allocation and lock free on this thread.
    pub fn render_block_parallel(&mut self, pool: &mut RenderPool, out: &mut [[f32; 4]]) {
        for chunk in out.chunks_mut(MAX_BLOCK_FRAMES) {
            self.render_chunk_parallel(pool, chunk);
        }
    }

    /// One chunk of at most [`MAX_BLOCK_FRAMES`] frames: pre-pass, layer tasks, post-pass.
    fn render_chunk_parallel(&mut self, pool: &mut RenderPool, out: &mut [[f32; 4]]) {
        let frames = out.len();
        for _ in 0..frames {
            self.master_clock.advance(self.sample_rate);
            self.pedals.triple.tick();
            self.sync_synth_clock();
        }
        let ctrl = self.frame_controllers();
        let job = Job::new(self, pool.scratch_mut(), frames, ctrl);
        pool.run(job);
        let scratch = pool.scratch();
        for (f, frame) in out.iter_mut().enumerate() {
            let mut bus = self.layer_bus();
            for (i, row) in scratch.post.iter().enumerate() {
                self.route_layer(&mut bus, i, row[f], &ctrl);
            }
            *frame = self.finish_frame(bus, &ctrl);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fx::AmpCabinet;
    use crate::midi::MidiEvent;

    const FRAMES: usize = 128;

    /// An engine with every path the parallel render splits: seven sounding layers, a synth routed
    /// `TO ROTARY`, the global reverb, level and cutoff morphs with the wheel half way, swell and
    /// volume pedals off their defaults, the `Low` organ trigger (pending note-ons), KB Sync.
    fn busy_engine() -> Stage4Engine {
        let mut e = Stage4Engine::new(48_000.0);
        e.scene.scene_2_active = true;
        e.organ_b.model = crate::organ::OrganModel::Vox;
        e.organ_trigger.point = TriggerPoint::Low;
        e.fx_chains[4].amp_cabinet = AmpCabinet::ToRotary;
        e.fx_sharing.reverb_global = Some(2);
        e.apply_fx_sharing();
        e.layer_levels[2].delta_wheel = -0.4;
        e.layer_levels[5].delta_aftertouch = 0.3;
        e.synth_cutoff_morph[0].delta_wheel = 0.5;
        e.synth_morph[1].slot_mut(1).delta_wheel = 0.4;
        e.synth_osc_env_morph = true;
        e.synth_a.perf.kb_sync = true;
        e.synth_a.perf.arp_clock_sync = true;
        e.morph_controllers.mod_wheel = 0.5;
        e.morph_controllers.aftertouch = 0.25;
        e.pedals.swell = 0.6;
        e.pedals.volume = 0.8;
        e.master_clock.bpm = 97.0;
        e
    }

    fn midi(e: &mut Stage4Engine, block: usize) {
        let on = |note| MidiEvent::NoteOn {
            channel: 0,
            note,
            velocity: 100,
        };
        match block {
            0 => {
                for n in [48, 52, 55, 60, 64] {
                    e.handle_midi(on(n));
                }
            }
            2 => e.handle_midi(MidiEvent::ControlChange {
                channel: 0,
                controller: 1,
                value: 96,
            }),
            3 => e.handle_midi(MidiEvent::NoteOff {
                channel: 0,
                note: 55,
                velocity: 0,
            }),
            4 => e.handle_midi(on(67)),
            _ => {}
        }
    }

    fn serial_block(e: &mut Stage4Engine, frames: usize) -> Vec<[f32; 4]> {
        (0..frames).map(|_| e.render_frame_multi()).collect()
    }

    fn assert_parallel_matches_serial(workers: usize, frames: usize, blocks: usize) {
        let mut serial = busy_engine();
        let mut parallel = serial.clone();
        let mut pool = RenderPool::new(workers);
        let mut out = vec![[0.0f32; 4]; frames];
        let mut sounded = false;
        for block in 0..blocks {
            midi(&mut serial, block);
            midi(&mut parallel, block);
            let want = serial_block(&mut serial, frames);
            parallel.render_block_parallel(&mut pool, &mut out);
            assert_eq!(want, out, "block {block}, {workers} workers");
            sounded |= out.iter().any(|f| f.iter().any(|&s| s != 0.0));
        }
        assert!(sounded, "the chord is audible");
        let s = pool.stats();
        assert_eq!(s.main_tasks + s.worker_tasks, 6 * s.blocks);
    }

    #[test]
    fn three_workers_render_the_serial_output_bit_for_bit() {
        assert_parallel_matches_serial(3, FRAMES, 8);
    }

    #[test]
    fn a_pool_without_workers_renders_the_serial_output_on_the_caller() {
        assert_parallel_matches_serial(0, FRAMES, 6);
    }

    #[test]
    fn long_blocks_are_rendered_in_chunks_and_odd_sizes_work() {
        assert_parallel_matches_serial(2, MAX_BLOCK_FRAMES + 300, 2);
        assert_parallel_matches_serial(1, 37, 3);
    }

    #[test]
    fn an_empty_block_renders_nothing_and_advances_nothing() {
        let mut e = busy_engine();
        let before = e.clone();
        let mut pool = RenderPool::new(1);
        e.render_block_parallel(&mut pool, &mut []);
        assert_eq!(
            e.master_clock.beat_phase, before.master_clock.beat_phase,
            "no frame, no clock step"
        );
        assert_eq!(pool.stats().blocks, 0);
    }

    #[test]
    fn the_rotary_bus_and_global_reverb_are_exercised_by_the_fixture() {
        let mut e = busy_engine();
        midi(&mut e, 0);
        let mut quiet = e.clone();
        quiet.fx_chains[4].amp_cabinet = AmpCabinet::Off;
        quiet.fx_sharing.reverb_global = None;
        let a = serial_block(&mut e, 2048);
        let b = serial_block(&mut quiet, 2048);
        assert_ne!(a, b, "routing and the shared reverb change the output");
    }
}
