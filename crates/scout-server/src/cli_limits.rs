use scout_core::config::{LoadLevel, ScoutConfig};
use std::time::{Duration, Instant};

/// Process-level overrides, reapplied after each workspace config is read.
#[derive(Debug, Clone, Default)]
pub(crate) struct CliLimits {
    pub find_budget_ms: Option<u64>,
    pub parse_cap: Option<usize>,
    pub take_max: Option<usize>,
    pub load: Option<LoadLevel>,
}

impl CliLimits {
    pub fn apply(&self, config: &mut ScoutConfig) {
        if let Some(value) = self.find_budget_ms {
            config.limits.find_budget_ms = value;
        }
        if let Some(value) = self.parse_cap {
            config.limits.structural_parse_cap = value;
        }
        if let Some(value) = self.take_max {
            config.limits.take_max = value;
        }
        if let Some(value) = self.load {
            config.load = value;
        }
    }

    pub fn parse(&mut self, flag: &str, value: &str) -> Result<(), String> {
        match flag {
            "--find-budget" => {
                let (digits, factor) = if let Some(n) = value.strip_suffix("ms") {
                    (n, 1)
                } else if let Some(n) = value.strip_suffix('s') {
                    (n, 1000)
                } else {
                    (value, 1)
                };
                let millis = unsigned(digits)
                    .and_then(|n| n.checked_mul(factor))
                    .ok_or_else(|| {
                        format!("{flag} requires integer milliseconds, ms, or s; use 0 to disable")
                    })?;
                if millis != 0 && deadline(millis).is_none() {
                    return Err(format!("{flag} exceeds the supported duration"));
                }
                set_once(&mut self.find_budget_ms, millis, flag)
            }
            "--parse-cap" | "--take-max" => {
                let n = unsigned(value)
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("{flag} requires a positive integer"))?;
                set_once(
                    if flag == "--parse-cap" {
                        &mut self.parse_cap
                    } else {
                        &mut self.take_max
                    },
                    n,
                    flag,
                )
            }
            "--load" => {
                let level = match value {
                    "low" => LoadLevel::Low,
                    "medium" => LoadLevel::Medium,
                    "high" => LoadLevel::High,
                    "full" => LoadLevel::Full,
                    _ => return Err("--load requires low, medium, high, or full".into()),
                };
                set_once(&mut self.load, level, flag)
            }
            _ => Err(format!("unknown limit flag '{flag}'")),
        }
    }
}

fn unsigned(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("pass {flag} only once"));
    }
    *slot = Some(value);
    Ok(())
}

pub(crate) fn deadline(millis: u64) -> Option<Instant> {
    if millis == 0 {
        None
    } else {
        Instant::now().checked_add(Duration::from_millis(millis))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_accept_integer_units_and_zero() {
        for (value, expected) in [("500", 500), ("500ms", 500), ("10s", 10000), ("0", 0)] {
            let mut limits = CliLimits::default();
            limits.parse("--find-budget", value).unwrap();
            assert_eq!(limits.find_budget_ms, Some(expected));
        }
        assert!(deadline(0).is_none());
        assert!(deadline(1000).is_some());
    }

    #[test]
    fn invalid_values_and_duplicates_are_rejected() {
        for value in [
            "",
            "ms",
            "s",
            "-1",
            "+1",
            "1.5s",
            "1m",
            "18446744073709551615s",
        ] {
            assert!(CliLimits::default().parse("--find-budget", value).is_err());
        }
        for flag in ["--parse-cap", "--take-max"] {
            for value in ["0", "-1", "1s", "18446744073709551616"] {
                assert!(CliLimits::default().parse(flag, value).is_err());
            }
        }
        for (flag, value) in [
            ("--find-budget", "0"),
            ("--parse-cap", "1"),
            ("--take-max", "1"),
            ("--load", "low"),
        ] {
            let mut limits = CliLimits::default();
            limits.parse(flag, value).unwrap();
            assert!(limits.parse(flag, value).is_err());
        }
        assert!(CliLimits::default().parse("--load", "maximum").is_err());
    }

    #[test]
    fn absent_overrides_preserve_config() {
        let mut config = ScoutConfig::default();
        config.limits.take_max = 7;
        config.load = LoadLevel::Low;
        CliLimits::default().apply(&mut config);
        assert_eq!(config.limits.take_max, 7);
        assert_eq!(config.load, LoadLevel::Low);
    }

    #[test]
    fn overrides_survive_repoint_and_unload() {
        let _lexical = crate::lexical_test_guard();
        use crate::{
            feedback::Feedback, state::AppState, telemetry::Telemetry, workspace::Workspace,
        };
        use std::sync::Arc;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for root in [first.path(), second.path()] {
            std::fs::create_dir_all(root.join(".glider/scout")).unwrap();
            std::fs::write(root.join(".glider/scout/config.toml"), "load = \"full\"\n[limits]\ntake-max = 99\nstructural-parse-cap = 99\nfind-budget-ms = 1\n").unwrap();
            std::fs::write(root.join("a.rs"), "fn needle() {}\n").unwrap();
        }
        let limits = CliLimits {
            find_budget_ms: Some(0),
            parse_cap: Some(2),
            take_max: Some(3),
            load: Some(LoadLevel::Low),
        };
        let telemetry = Telemetry::init(true);
        let feedback = Feedback::disabled(crate::feedback::reasons::NO_ENDPOINT);
        let initial = Arc::new(
            AppState::build(
                first.path(),
                telemetry.clone(),
                feedback.clone(),
                Some(false),
                false,
                &limits,
            )
            .unwrap(),
        );
        let check = |state: &AppState| {
            assert_eq!(state.config.limits.find_budget_ms, 0);
            assert_eq!(state.fuzzy_budget_ms, 0);
            assert_eq!(state.config.limits.take_max, 3);
            assert_eq!(state.config.limits.structural_parse_cap, 2);
            assert_eq!(state.config.load, LoadLevel::Low);
            assert_eq!(state.pool.capacity(), 1);
        };
        check(&initial);
        let workspace = Workspace::new(initial, telemetry, feedback, Some(false), false, limits);
        check(&workspace.load(second.path(), true, None).unwrap());
        workspace.unload();
        check(&workspace.load(first.path(), true, None).unwrap());
        workspace.unload();
    }
}
