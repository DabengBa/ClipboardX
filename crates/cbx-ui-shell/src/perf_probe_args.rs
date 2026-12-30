//! Reserves benchmark arguments before any production startup dispatch.

use std::ffi::OsStr;

pub(crate) fn is_probe_option(arg: &OsStr) -> bool {
    let arg = arg.to_string_lossy();
    arg.starts_with("--perf") || arg.starts_with("-perf")
}

#[cfg(any(feature = "perf-probe", test))]
pub(crate) mod options {
    use std::ffi::OsString;
    use std::path::{Component, PathBuf};
    use std::time::Duration;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum Stage {
        A,
        BStorage,
        BIndex,
        FWake,
        FFocus,
        FCycle,
        BEmpty,
        B40,
        B51,
        CListener,
        CTray,
        CBoth,
        D,
        DMinimized,
        E,
        F,
        FSearch,
        GGlyph,
        GImageBaseline,
        GImage,
        GPreview,
        HRetain,
        HDestroy,
        HRebuild,
        HCapsuleOff,
        HCapsuleOn,
    }

    impl Stage {
        fn parse(value: &str) -> Option<Self> {
            Some(match value.to_ascii_lowercase().as_str() {
                "a" => Self::A,
                "b-storage" => Self::BStorage,
                "b-index" => Self::BIndex,
                "f-wake" => Self::FWake,
                "f-focus" => Self::FFocus,
                "f-cycle" => Self::FCycle,
                "b-empty" => Self::BEmpty,
                "b-40" => Self::B40,
                "b-51" => Self::B51,
                "c-listener" => Self::CListener,
                "c-tray" => Self::CTray,
                "c-both" => Self::CBoth,
                "d" => Self::D,
                "d-minimized" => Self::DMinimized,
                "e" => Self::E,
                "f" => Self::F,
                "f-search" => Self::FSearch,
                "g-glyph" => Self::GGlyph,
                "g-image-baseline" => Self::GImageBaseline,
                "g-image" => Self::GImage,
                "g-preview" => Self::GPreview,
                "h-retain" => Self::HRetain,
                "h-destroy" => Self::HDestroy,
                "h-rebuild" => Self::HRebuild,
                "h-capsule-off" => Self::HCapsuleOff,
                "h-capsule-on" => Self::HCapsuleOn,
                _ => return None,
            })
        }

        pub(crate) const fn name(self) -> &'static str {
            match self {
                Self::A => "A",
                Self::BStorage => "B-storage",
                Self::BIndex => "B-index",
                Self::FWake => "F-wake",
                Self::FFocus => "F-focus",
                Self::FCycle => "F-cycle",
                Self::BEmpty => "B-empty",
                Self::B40 => "B-40",
                Self::B51 => "B-51",
                Self::CListener => "C-listener",
                Self::CTray => "C-tray",
                Self::CBoth => "C-both",
                Self::D => "D",
                Self::DMinimized => "D-minimized",
                Self::E => "E",
                Self::F => "F",
                Self::FSearch => "F-search",
                Self::GGlyph => "G-glyph",
                Self::GImageBaseline => "G-image-baseline",
                Self::GImage => "G-image",
                Self::GPreview => "G-preview",
                Self::HRetain => "H-retain",
                Self::HDestroy => "H-destroy",
                Self::HRebuild => "H-rebuild",
                Self::HCapsuleOff => "H-capsule-off",
                Self::HCapsuleOn => "H-capsule-on",
            }
        }

        pub(crate) const fn listener(self) -> bool {
            matches!(self, Self::CListener | Self::CBoth)
        }
    }

    #[derive(Debug)]
    pub(crate) struct Options {
        pub(crate) stage: Stage,
        pub(crate) path: PathBuf,
        pub(crate) hold: Duration,
        pub(crate) isolated_listener: bool,
    }

    impl Options {
        pub(crate) fn parse(args: &[OsString]) -> Result<Self, &'static str> {
            let mut args = args.iter();
            let mut stage = None;
            let mut path = None;
            let mut hold = None;
            let mut isolated_listener = false;
            while let Some(arg) = args.next() {
                match arg.to_str() {
                    Some("--perf-stage") if stage.is_none() => {
                        stage = Some(
                            args.next()
                                .and_then(|value| value.to_str())
                                .and_then(Stage::parse)
                                .ok_or("invalid or missing --perf-stage value")?,
                        );
                    }
                    Some("--data-dir") if path.is_none() => {
                        let value = PathBuf::from(args.next().ok_or("missing --data-dir value")?);
                        if !value.is_absolute()
                            || value.file_name().is_none()
                            || value
                                .components()
                                .any(|component| component == Component::ParentDir)
                        {
                            return Err("--data-dir must be an absolute new directory");
                        }
                        path = Some(value);
                    }
                    Some("--perf-hold-ms") if hold.is_none() => {
                        let milliseconds = args
                            .next()
                            .and_then(|value| value.to_str())
                            .and_then(|value| value.parse::<u64>().ok())
                            .filter(|value| (250..=310_000).contains(value))
                            .ok_or("invalid --perf-hold-ms value (expected 250..310000)")?;
                        hold = Some(Duration::from_millis(milliseconds));
                    }
                    Some("--perf-isolated-listener") if !isolated_listener => {
                        isolated_listener = true;
                    }
                    _ => return Err("unknown or duplicate option in performance probe"),
                }
            }
            let stage = stage.ok_or("--perf-stage is required")?;
            if isolated_listener != stage.listener() {
                return Err("--perf-isolated-listener is required for C-listener and C-both only");
            }
            Ok(Self {
                stage,
                path: path.ok_or("--data-dir is required")?,
                hold: hold.unwrap_or(Duration::from_secs(1)),
                isolated_listener,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_probe_option, options::Options};
    use std::ffi::{OsStr, OsString};
    use std::time::Duration;

    #[test]
    fn misspelled_probe_option_is_intercepted_before_production_startup() {
        for arg in [
            "--perf-stag",
            "--perf-stage=A",
            "--perf-hold-ms",
            "-perf-stage",
        ] {
            assert!(is_probe_option(OsStr::new(arg)), "{arg}");
        }
        assert!(!is_probe_option(OsStr::new("--minimized")));
    }

    #[test]
    fn partial_mixed_and_unconsented_probe_arguments_fail_closed() {
        let dir = std::env::temp_dir().join("cbx-argument-only");
        let base = |stage: &str| {
            vec![
                OsString::from("--perf-stage"),
                OsString::from(stage),
                OsString::from("--data-dir"),
                dir.clone().into_os_string(),
            ]
        };
        for stage in [
            "B-storage",
            "B-index",
            "D",
            "D-minimized",
            "F-wake",
            "F-focus",
            "F-cycle",
        ] {
            let parsed = Options::parse(&base(stage)).expect("isolated stage");
            assert_eq!(parsed.stage.name(), stage);
            assert!(!parsed.stage.listener());
        }
        assert!(Options::parse(&base("C-listener")).is_err());
        assert!(Options::parse(&base("typo")).is_err());
        assert!(Options::parse(&base("A")[..3]).is_err());
        let mut unsafe_request = base("A");
        unsafe_request.push("--toggle".into());
        assert!(Options::parse(&unsafe_request).is_err());
        unsafe_request.pop();
        unsafe_request[3] = "relative".into();
        assert!(Options::parse(&unsafe_request).is_err());
        let mut isolated = base("C-listener");
        isolated.push("--perf-isolated-listener".into());
        let parsed = Options::parse(&isolated).expect("isolated probe");
        assert_eq!(parsed.stage.name(), "C-listener");
        assert_eq!(parsed.path, dir);
        assert_eq!(parsed.hold, Duration::from_secs(1));
        assert!(parsed.isolated_listener);
    }
}
