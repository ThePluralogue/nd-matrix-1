//! The per-frame render of `Stage4Engine`: layers, FX racks, rotary bus, output routing, master.
//!
//! Split out of `mod.rs` so the four-output mix (see `output_routing.rs`) has room. The per-frame
//! steps are helpers (`setup_synth_frame`, `layer_bus` / `route_layer` / `finish_frame`) so the
//! opt-in block-parallel render (`parallel/`, D251) runs the very same arithmetic. With the default
//! routing every source feeds outputs 1-2 in the order of the previous stereo mix, so the Main
//! pair is bit-identical (`output_routing::tests::default_routing_is_bit_identical_to_the_stereo_mix`
//! and the render hash tests).

use super::output_routing::{OutChoice, LAYER_SOURCE};
use super::*;

/// Per-layer post-FX signals summed into the four outputs and the shared rotary of one frame.
/// Built by [`Stage4Engine::layer_bus`], fed by [`Stage4Engine::route_layer`] in layer order and
/// finished by [`Stage4Engine::finish_frame`]; the serial path and the block-parallel path
/// (`parallel/`) share these three steps, which keeps them bit-identical.
pub(super) struct LayerBus {
    dest: [OutChoice; super::output_routing::OUTPUT_SOURCES],
    acc: [f32; 4],
    rot_in: f32,
    rot_used: bool,
}

/// Per-frame morph work of one Synth layer before its render (Morphing Matrix cutoff through the
/// OS v1.66 14 Hz .. 32 kHz curve, Osc Env pitch flag, the D159 synth morph slots). Shared by the
/// serial render and the block-parallel synth tasks.
pub(super) fn setup_synth_frame(
    synth: &mut SynthLayer,
    cutoff: &MorphParameter,
    morph: &mut crate::synth_morph::SynthMorphSet,
    ctrl: &MorphControllers,
    firmware_morph: bool,
    osc_env: bool,
) {
    if cutoff.delta_wheel.abs() > 1e-5
        || cutoff.delta_pedal.abs() > 1e-5
        || cutoff.delta_aftertouch.abs() > 1e-5
    {
        let norm = cutoff.evaluate(ctrl);
        let norm = if firmware_morph {
            crate::synth_morph::sender_norm(norm)
        } else {
            norm
        };
        synth.cutoff_hz = crate::cbin::cutoff_norm_to_hz(norm);
    }
    synth.osc_env_fw_pitch = osc_env;
    if firmware_morph {
        morph.apply_with(ctrl, synth, osc_env);
    }
}

impl Stage4Engine {
    /// Renders one frame of all four physical outputs `[1, 2, 3, 4]`. Outputs 1-2 are the Main
    /// pair that [`Self::render_frame`] returns. Allocation free.
    pub fn render_frame_multi(&mut self) -> [f32; 4] {
        self.master_clock.advance(self.sample_rate);
        self.pedals.triple.tick();
        self.tick_organ_trigger();
        self.sync_synth_clock();

        let ctrl = self.frame_controllers();
        let osc_env = self.synth_osc_env_morph && self.firmware_morph;
        for i in 0..3 {
            let synth = match i {
                0 => &mut self.synth_a,
                1 => &mut self.synth_b,
                _ => &mut self.synth_c,
            };
            setup_synth_frame(
                synth,
                &self.synth_cutoff_morph[i],
                &mut self.synth_morph[i],
                &ctrl,
                self.firmware_morph,
                osc_env,
            );
        }

        let mut raw_layers = [
            self.organ_a.render_frame(),
            // Organ B takes A's tonewheel waveforms while their phases are bit-identical.
            self.organ_b
                .render_frame_sharing(Some(self.organ_a.wheel_cache())),
            self.piano_a.render_frame(),
            self.piano_b.render_frame(),
            self.synth_a.render_frame(),
            self.synth_b.render_frame(),
            self.synth_c.render_frame(),
        ];
        self.apply_organ_swell(&mut raw_layers);
        self.mix_outputs(raw_layers, &ctrl)
    }

    /// The morph controller weights of this frame: opt-in firmware weights `v / 128` (D159); the
    /// default keeps `v / 127`.
    pub(super) fn frame_controllers(&self) -> MorphControllers {
        if self.firmware_morph {
            self.morph_controllers.firmware_weighted()
        } else {
            self.morph_controllers
        }
    }

    /// FX racks, faders, rotary bus, routing, shared reverb, volume pedal and the Main master bus.
    fn mix_outputs(&mut self, raw_layers: [[f32; 2]; 7], ctrl: &MorphControllers) -> [f32; 4] {
        let mut bus = self.layer_bus();
        for (i, raw) in raw_layers.into_iter().enumerate() {
            self.fx_chains[i].apply_morph(ctrl);
            let fx = self.fx_chains[i].process_frame_with_bpm(raw, self.master_clock.bpm);
            self.route_layer(&mut bus, i, fx, ctrl);
        }
        self.finish_frame(bus, ctrl)
    }

    /// An empty [`LayerBus`] with this frame's output destinations.
    pub(super) fn layer_bus(&self) -> LayerBus {
        LayerBus {
            dest: self
                .output_routing
                .destinations(self.rotary_follow_source()),
            acc: [0.0; 4],
            rot_in: 0.0,
            rot_used: false,
        }
    }

    /// Fader of layer `i` (morphed level through its level law) times the Program Level gain.
    fn layer_gain(&self, i: usize, ctrl: &MorphControllers) -> f32 {
        let level = self.layer_levels[i].evaluate(ctrl);
        // organ layers follow the firmware level law `(v / 127)^2` when it is selected
        let level = match i {
            0 => self.organ_a.level_law().layer_gain(level),
            1 => self.organ_b.level_law().layer_gain(level),
            2 => crate::piano::downstream::layer_gain(level, self.piano_a.firmware_layer_law),
            3 => crate::piano::downstream::layer_gain(level, self.piano_b.firmware_layer_law),
            _ => crate::piano::downstream::layer_gain(level, self.synth_layer_law),
        };
        level * self.program_gain
    }

    /// Adds the post-FX frame of layer `i` to `bus` after its fader: to the outputs it is routed
    /// to, or to the shared rotary input (`TO ROTARY`, Piano / Synth layers only).
    pub(super) fn route_layer(
        &self,
        bus: &mut LayerBus,
        i: usize,
        [fx_l, fx_r]: [f32; 2],
        ctrl: &MorphControllers,
    ) {
        let gain = self.layer_gain(i, ctrl);
        // TO ROTARY (Piano / Synth layers): the mono sum after the fader feeds the shared rotary.
        if i >= 2 && self.fx_chains[i].amp_cabinet == AmpCabinet::ToRotary {
            bus.rot_in += 0.5 * (fx_l + fx_r) * gain;
            bus.rot_used = true;
            return;
        }
        bus.dest[LAYER_SOURCE[i]].add(&mut bus.acc, fx_l * gain, fx_r * gain);
    }

    /// Rotary bus, shared reverb, volume pedal, master bus, Mono Output and output trims of one
    /// frame whose layers were all routed into `bus`.
    pub(super) fn finish_frame(&mut self, bus: LayerBus, ctrl: &MorphControllers) -> [f32; 4] {
        let LayerBus {
            dest,
            mut acc,
            rot_in,
            rot_used,
        } = bus;
        if rot_used {
            self.rotary_bus.mirror_rotary_settings(&self.organ_a);
            let [rl, rr] = self.rotary_bus.process_external_rotary(rot_in);
            dest[super::output_routing::SRC_ROTARY].add(&mut acc, rl, rr);
        }
        if self.fx_sharing.reverb_global.is_some() {
            self.global_reverb.apply_morph(ctrl);
            [acc[0], acc[1]] = self.global_reverb.process_reverb_frame([acc[0], acc[1]]);
        }

        let volume = self.pedals.volume_gain();
        if volume != 1.0 {
            for a in &mut acc {
                *a *= volume;
            }
        }
        // The master bus (compressor, EQ) and Mono Output act on the Main pair (ASSUMED).
        let main = self.master_bus.process_frame([acc[0], acc[1]]);
        let main = if self.settings.mono_output {
            let mid = 0.5 * (main[0] + main[1]);
            [mid, mid]
        } else {
            main
        };
        let trim = self.output_routing.trim_gains();
        [
            main[0] * trim[0],
            main[1] * trim[1],
            acc[2] * trim[2],
            acc[3] * trim[3],
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_engine_renders_four_silent_outputs() {
        let mut e = Stage4Engine::new(48_000.0);
        for _ in 0..16 {
            assert_eq!(e.render_frame_multi(), [0.0; 4]);
        }
    }

    #[test]
    fn mono_output_acts_on_the_main_pair_only() {
        let mut e = Stage4Engine::new(44_100.0);
        e.scene.scene_1_mask = 1 << LayerId::PianoA as u8;
        e.output_routing.global_out[2] = 6; // 12+34
        e.set_global_settings(GlobalSettings {
            mono_output: true,
            ..GlobalSettings::default()
        });
        e.handle_midi(MidiEvent::NoteOn {
            channel: 0,
            note: 60,
            velocity: 100,
        });
        let mut sub_differs = false;
        for _ in 0..4096 {
            let f = e.render_frame_multi();
            assert_eq!(f[0], f[1]);
            sub_differs |= f[2] != f[3];
        }
        assert!(sub_differs, "the sub pair keeps its stereo image");
    }

    #[test]
    fn synth_layer_law_squares_the_fader_only_when_selected() {
        let rms = |law: bool| {
            let mut e = Stage4Engine::new(44_100.0);
            e.scene.scene_1_mask = 1 << LayerId::SynthA as u8;
            e.synth_layer_law = law;
            e.layer_levels[LayerId::SynthA as usize] = MorphParameter::new(0.5);
            e.handle_midi(MidiEvent::NoteOn {
                channel: 0,
                note: 60,
                velocity: 100,
            });
            let mut sum = 0.0f64;
            for _ in 0..8192 {
                let f = e.render_frame_multi();
                sum += f64::from(f[0]) * f64::from(f[0]) + f64::from(f[1]) * f64::from(f[1]);
            }
            sum.sqrt()
        };
        let (linear, squared) = (rms(false), rms(true));
        assert!(linear > 0.0, "the synth sounds");
        assert!(
            (squared / linear - 0.5).abs() < 0.02,
            "{}",
            squared / linear
        );
    }

    #[test]
    fn piano_layer_law_squares_the_fader_only_when_selected() {
        let rms = |law: bool| {
            let mut e = Stage4Engine::new(44_100.0);
            e.scene.scene_1_mask = 1 << LayerId::PianoA as u8;
            e.piano_a.firmware_layer_law = law;
            e.layer_levels[LayerId::PianoA as usize] = MorphParameter::new(0.5);
            e.handle_midi(MidiEvent::NoteOn {
                channel: 0,
                note: 60,
                velocity: 100,
            });
            let mut sum = 0.0f64;
            for _ in 0..8192 {
                let f = e.render_frame_multi();
                sum += f64::from(f[0]) * f64::from(f[0]) + f64::from(f[1]) * f64::from(f[1]);
            }
            sum.sqrt()
        };
        let (linear, squared) = (rms(false), rms(true));
        assert!(linear > 0.0, "the piano sounds");
        // level 0.5: linear 0.5, firmware law 0.25 (the engine path is linear after the fader)
        assert!(
            (squared / linear - 0.5).abs() < 0.02,
            "{}",
            squared / linear
        );
    }
}
