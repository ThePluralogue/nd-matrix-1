//! The "render threads" setting shared by `ns4 render-threads ...`, the desktop app and the
//! DAW plugin (D251): how many threads render a block of audio. Stored as `render_threads` in
//! `<config dir>/ns4/config.json` (`user_config`); absent means `1`, the per-frame path on the
//! audio thread alone. The desktop app's `--render-threads N` overrides it for one run; the plugin
//! has no command line, so this command is how a DAW user opts in.

use crate::user_config;
use std::path::Path;

/// Most threads worth having: one per layer task of the block-parallel render (organ pair, two
/// pianos, three synths); the audio thread takes the task left over, so a seventh would idle.
pub const MAX_RENDER_THREADS: usize = 6;

/// Threads to render with: `flag` (the desktop app's `--render-threads`), else `saved`, else `1`;
/// never more than [`MAX_RENDER_THREADS`] or `cores`, never below `1`.
pub fn effective(flag: Option<u32>, saved: Option<u32>, cores: usize) -> usize {
    let n = flag.or(saved).unwrap_or(1) as usize;
    n.clamp(1, MAX_RENDER_THREADS.min(cores.max(1)))
}

/// The saved value, or `None` when nothing is saved or the file cannot be read.
pub fn saved(config: &Path) -> Option<u32> {
    user_config::load_or_default(config)
        .render_threads
        .filter(|&n| n > 0)
}

/// Saves `n` (clamped to `1..=MAX_RENDER_THREADS`; `1` removes the key, since it is the default),
/// keeping the other settings. Returns what was stored.
pub fn set(n: u32, config: &Path) -> Result<u32, String> {
    let n = n.clamp(1, MAX_RENDER_THREADS as u32);
    user_config::update(config, |c| c.render_threads = (n > 1).then_some(n))?;
    Ok(n)
}

/// Removes the setting.
pub fn clear(config: &Path) -> Result<(), String> {
    user_config::update(config, |c| c.render_threads = None)
}

/// Plain-language status for `cores` CPUs.
pub fn describe(saved: Option<u32>, cores: usize) -> String {
    let run = effective(None, saved, cores);
    let saved_text = match saved {
        None => "Render threads: not set (1, the audio thread alone).".to_string(),
        Some(n) => format!("Render threads: {n} saved."),
    };
    format!(
        "{saved_text} This computer has {cores} CPUs, so the desktop app, the VST3 and the CLAP render with {run} thread{} at their next start ({}). The app's --render-threads N overrides it for one run.",
        if run == 1 { "" } else { "s" },
        if run == 1 {
            "the per-frame path".to_string()
        } else {
            format!("the audio thread + {} workers", run - 1)
        }
    )
}

/// `ns4 render-threads set <n> | status | clear` on the config file at `config`.
pub fn run(args: &[String], config: &Path, cores: usize) -> Result<String, String> {
    const USAGE: &str = "usage: ns4 render-threads set <1..6> | status | clear";
    match args.first().map(String::as_str) {
        Some("set") => {
            let n: u32 = args
                .get(1)
                .and_then(|v| v.parse().ok())
                .filter(|&n| n > 0)
                .ok_or(USAGE)?;
            let stored = set(n, config)?;
            let note = if stored != n {
                format!(" ({n} asked, {MAX_RENDER_THREADS} is the most that helps)")
            } else {
                String::new()
            };
            Ok(format!(
                "Saved{note}. {}",
                describe((stored > 1).then_some(stored), cores)
            ))
        }
        Some("status") | None => Ok(describe(saved(config), cores)),
        Some("clear") => clear(config).map(|_| {
            format!(
                "Render threads setting forgotten. {}",
                describe(None, cores)
            )
        }),
        Some(_) => Err(USAGE.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn cfg(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ns4-threads-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("ns4").join("config.json")
    }

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn effective_prefers_the_flag_then_the_saved_value_and_clamps() {
        assert_eq!(effective(None, None, 12), 1);
        assert_eq!(effective(None, Some(3), 12), 3);
        assert_eq!(effective(Some(4), Some(3), 12), 4);
        assert_eq!(effective(Some(40), None, 12), MAX_RENDER_THREADS);
        assert_eq!(effective(None, Some(4), 2), 2, "never more than the CPUs");
        assert_eq!(
            effective(Some(4), None, 0),
            1,
            "unknown CPU count stays serial"
        );
    }

    #[test]
    fn set_status_and_clear_round_trip_and_keep_the_other_settings() {
        let c = cfg("roundtrip");
        user_config::save(
            &c,
            &user_config::UserConfig {
                engine: Some("hle".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(run(&a(&["status"]), &c, 8).unwrap().contains("not set"));
        let out = run(&a(&["set", "4"]), &c, 8).unwrap();
        assert!(
            out.starts_with("Saved.") && out.contains("4 threads"),
            "{out}"
        );
        assert_eq!(saved(&c), Some(4));
        assert_eq!(
            user_config::load(&c).unwrap().engine.as_deref(),
            Some("hle"),
            "the other settings survive"
        );
        let status = run(&[], &c, 2).unwrap();
        assert!(
            status.contains("4 saved") && status.contains("2 threads"),
            "{status}"
        );
        let out = run(&a(&["set", "9"]), &c, 8).unwrap();
        assert!(out.contains("9 asked, 6 is the most"), "{out}");
        assert_eq!(saved(&c), Some(6));
        let out = run(&a(&["set", "1"]), &c, 8).unwrap();
        assert!(out.contains("not set"), "{out}");
        assert_eq!(saved(&c), None, "1 is the default and is not stored");
        run(&a(&["set", "3"]), &c, 8).unwrap();
        let out = run(&a(&["clear"]), &c, 8).unwrap();
        assert!(out.starts_with("Render threads setting forgotten"), "{out}");
        assert_eq!(saved(&c), None);
    }

    #[test]
    fn bad_arguments_print_the_usage() {
        let c = cfg("usage");
        for bad in [&["set"][..], &["set", "0"], &["set", "many"], &["bump"]] {
            let err = run(&a(bad), &c, 8).unwrap_err();
            assert!(err.starts_with("usage:"), "{bad:?}: {err}");
        }
        assert_eq!(saved(&c), None, "nothing was written");
    }
}
