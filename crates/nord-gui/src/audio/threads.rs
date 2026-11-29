//! `--render-threads <n>` and the saved `render_threads` setting: how many threads render a
//! block of the audio callback (D251, spec `docs/specs/gui-audio.md`).
//!
//! `1` (the default) is the per-frame path on the audio thread alone. `n` renders each device
//! buffer through [`nord_core::engine::Stage4Engine::render_block_parallel`] with `n - 1` worker
//! threads next to the audio thread, each raised like the callback thread (`priority.rs`). The
//! flag wins over the saved setting; both are clamped to `1..=MAX_THREADS` and to the CPU count.
//! The Studio Settings > Audio & MIDI tab edits the saved value ([`ThreadsUi`]), as does
//! `ns4 render-threads set N`; it applies at the next start, since the callback owns its pool for
//! the life of the stream. The DAW plugin reads the same saved value ([`from_config`]).

use super::priority::boost_current_thread;
use nord_core::engine::RenderPool;
use nord_core::render_threads_setting;
use nord_core::user_config;
use std::path::Path;

/// The command line flag.
pub const FLAG: &str = "--render-threads";

/// Most threads worth having: one per layer task (organ pair, two pianos, three synths); the
/// audio thread takes the task left over, so a seventh would idle.
pub const MAX_THREADS: usize = render_threads_setting::MAX_RENDER_THREADS;

/// Title and description of the settings card (Studio Settings > Audio & MIDI).
pub const CARD_TITLE: &str = "Render Threads";
pub const CARD_DESC: &str = "Spread the seven layers and their FX racks over several CPU cores. \
1 renders everything on the audio thread (the default and the lightest on a laptop); 3 or 4 \
helps big chords on layered programs that the meter shows as late blocks. The sound is identical. \
The saved value applies at the next start of this app and of the VST3 / CLAP plugin (also set with \
ns4 render-threads set N); the flag --render-threads N overrides it for one run of this app.";

/// `--render-threads <n>`: `None` when absent or not a positive whole number.
pub fn from_args(args: &[String]) -> Option<u32> {
    let i = args.iter().position(|a| a == FLAG)?;
    args.get(i + 1)?.parse().ok().filter(|&n| n > 0)
}

/// The saved `render_threads` value, or `None` when the config file has none or cannot be read.
pub fn saved(config: Option<&Path>) -> Option<u32> {
    render_threads_setting::saved(config?)
}

/// Threads to render with: the flag, else the saved value, else `1`; never more than
/// [`MAX_THREADS`] or `cores`, never below `1` (`render_threads_setting::effective`).
pub fn resolve(flag: Option<u32>, saved: Option<u32>, cores: usize) -> usize {
    render_threads_setting::effective(flag, saved, cores)
}

/// CPUs the OS reports (`1` when it does not say).
pub fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// What this start renders with: [`resolve`] of the flag in `args`, the user's config file and
/// the CPU count.
pub fn from_start(args: &[String]) -> usize {
    let config = user_config::default_config_path();
    resolve(from_args(args), saved(config.as_deref()), cores())
}

/// What a process without a command line (the DAW plugin) renders with: the saved value and the
/// CPU count.
pub fn from_config() -> usize {
    let config = user_config::default_config_path();
    resolve(None, saved(config.as_deref()), cores())
}

/// One line for the log and the settings card.
pub fn describe(threads: usize) -> String {
    match threads {
        0 | 1 => "render threads 1 (audio thread only)".into(),
        n => format!("render threads {n} (audio thread + {} workers)", n - 1),
    }
}

/// Raises a worker like the callback thread (`priority.rs`); the report is not kept.
fn boost_worker() {
    let _ = boost_current_thread();
}

/// The pool for `threads` render threads: `None` for the per-frame path, else `threads - 1`
/// raised workers. Spawns threads; call it when the stream is built, never in the callback.
pub fn pool_for(threads: usize) -> Option<RenderPool> {
    (threads > 1).then(|| RenderPool::with_start_hook(threads - 1, Some(boost_worker)))
}

/// Settings card state: the saved value under edit and what this start runs with.
#[derive(Debug, Default)]
pub struct ThreadsUi {
    loaded: bool,
    /// The saved value shown in the control (`1` when nothing is saved).
    pub value: u32,
    /// Threads this start renders with (flag, saved value and CPU count at start).
    pub this_run: usize,
    /// Why a save failed, if it did.
    pub error: Option<String>,
}

impl ThreadsUi {
    /// Reads the saved value and the flag once.
    pub fn load(&mut self, config: Option<&Path>, args: &[String]) {
        if self.loaded {
            return;
        }
        let saved = saved(config);
        self.value = saved.unwrap_or(1);
        self.this_run = resolve(from_args(args), saved, cores());
        self.loaded = true;
    }

    /// Writes `self.value` to the config file (`1` removes the key), keeping the other settings.
    pub fn save(&mut self, config: Option<&Path>) {
        let Some(path) = config else {
            self.error = Some("no settings file on this platform".into());
            return;
        };
        let value = (self.value > 1).then_some(self.value);
        self.error = user_config::update(path, |c| c.render_threads = value).err();
    }

    /// The card body: a 1 to [`MAX_THREADS`] control that saves on change, and this start's value.
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let config = user_config::default_config_path();
        let args: Vec<String> = std::env::args().collect();
        self.load(config.as_deref(), &args);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Threads at next start").size(crate::text_scale::px(11.0)),
            );
            let max = MAX_THREADS.min(cores()) as u32;
            let r = ui.add(egui::DragValue::new(&mut self.value).range(1..=max.max(1)));
            if r.changed() {
                self.save(config.as_deref());
            }
            ui.label(
                egui::RichText::new(format!("(1 to {max} on this computer)"))
                    .size(crate::text_scale::px(10.5))
                    .color(egui::Color32::from_gray(140)),
            );
        });
        ui.label(
            egui::RichText::new(format!("This start: {}", describe(self.this_run)))
                .size(crate::text_scale::px(10.5))
                .color(egui::Color32::from_gray(160)),
        );
        if let Some(e) = &self.error {
            ui.label(
                egui::RichText::new(format!("Not saved: {e}"))
                    .size(crate::text_scale::px(10.5))
                    .color(egui::Color32::from_rgb(240, 90, 80)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir()
            .join("ns4-threads-tests")
            .join(format!("{name}-{}.json", std::process::id()))
    }

    #[test]
    fn the_flag_parses_positive_whole_numbers_only() {
        assert_eq!(from_args(&a(&["x"])), None);
        assert_eq!(from_args(&a(&["x", FLAG, "3"])), Some(3));
        for bad in ["0", "-2", "two", "2.5"] {
            assert_eq!(from_args(&a(&["x", FLAG, bad])), None, "{bad}");
        }
        assert_eq!(from_args(&a(&["x", FLAG])), None);
    }

    #[test]
    fn the_flag_wins_over_the_saved_value_and_both_are_clamped() {
        assert_eq!(resolve(None, None, 12), 1);
        assert_eq!(resolve(None, Some(3), 12), 3);
        assert_eq!(resolve(Some(4), Some(3), 12), 4);
        assert_eq!(resolve(Some(40), None, 12), MAX_THREADS, "one per task");
        assert_eq!(resolve(Some(4), None, 2), 2, "never more than the CPUs");
        assert_eq!(
            resolve(Some(4), None, 0),
            1,
            "an unknown CPU count stays serial"
        );
        assert_eq!(describe(1), "render threads 1 (audio thread only)");
        assert_eq!(describe(4), "render threads 4 (audio thread + 3 workers)");
    }

    #[test]
    fn the_saved_value_round_trips_through_the_settings_card_and_one_removes_it() {
        let path = tmp("roundtrip");
        let _ = std::fs::remove_file(&path);
        assert_eq!(saved(Some(&path)), None, "no file, no value");
        let mut ui = ThreadsUi::default();
        ui.load(Some(&path), &a(&["x", FLAG, "2"]));
        assert_eq!(ui.value, 1);
        assert_eq!(ui.this_run, resolve(Some(2), None, cores()));
        ui.value = 4;
        ui.save(Some(&path));
        assert_eq!(ui.error, None);
        assert_eq!(saved(Some(&path)), Some(4));
        let mut again = ThreadsUi::default();
        again.load(Some(&path), &a(&["x"]));
        assert_eq!(again.value, 4);
        assert_eq!(again.this_run, resolve(None, Some(4), cores()));
        again.value = 1;
        again.save(Some(&path));
        assert_eq!(
            saved(Some(&path)),
            None,
            "1 is the default and is not stored"
        );
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("render_threads"));
        let mut none = ThreadsUi {
            value: 3,
            ..Default::default()
        };
        none.save(None);
        assert!(none.error.is_some(), "no config path is reported");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_pool_exists_only_above_one_thread_and_its_workers_count() {
        assert!(pool_for(1).is_none());
        let pool = pool_for(3).expect("two workers");
        assert_eq!(pool.workers(), 2);
    }
}
