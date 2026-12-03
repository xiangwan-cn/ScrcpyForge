use crate::protocol::stream::Codec;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const SCRCPY_SERVER_VERSION: &str = "5.0.1";
/// MediaCodec's native H264 I-frame interval, in seconds. Keep the bounded
/// Web preview bootstrap compatible with the existing capture stream.
pub(super) const H264_IFRAME_INTERVAL_SECONDS: u32 = 2;
const SERVER_JAR_NAME: &str = "scrcpy-server-v5.0.1.jar";

#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub server_jar: PathBuf,
    pub capture_profile: CaptureProfile,
    /// Requested short-edge ceiling. Resolved against the Android display
    /// once on session startup; None means native or an explicit long edge.
    pub short_edge: Option<u32>,
    pub max_size: u32,
    /// True only when a script requests geometry different from its preset.
    pub script_size_override: bool,
    expected_size: Option<(u32, u32)>,
    pub bit_rate: u32,
    pub max_fps: u32,
    pub codec: Codec,
    pub encoder: Option<String>,
    pub stay_awake: bool,
}

impl Default for SessionOptions {
    fn default() -> Self {
        let (short_edge, max_fps, bit_rate) = CaptureProfile::default().capture_defaults();
        Self {
            server_jar: default_server_jar(),
            capture_profile: CaptureProfile::default(),
            short_edge,
            max_size: 0,
            script_size_override: false,
            expected_size: None,
            bit_rate,
            max_fps,
            codec: Codec::H264,
            encoder: None,
            // Keeping the screen awake for an entire idle session costs
            // device battery. Callers that need kiosk behavior can opt in.
            stay_awake: false,
        }
    }
}

impl SessionOptions {
    /// Capture defaults for automatic sessions and API requests without
    /// explicit capture overrides. Runtime tuning stays outside the source.
    pub fn from_env() -> Result<Self> {
        Ok(Self::with_capture_profile(CaptureProfile::from_env()?))
    }

    pub fn with_capture_profile(profile: CaptureProfile) -> Self {
        let (short_edge, max_fps, bit_rate) = profile.capture_defaults();
        Self {
            capture_profile: profile,
            short_edge,
            max_size: 0,
            max_fps,
            bit_rate,
            ..Self::default()
        }
    }

    /// A script overrides the requested geometry, never the preset's FPS or
    /// bitrate. An identical geometry request can reuse the preset session.
    pub fn for_script(profile: CaptureProfile, size: Option<ScriptCaptureSize>) -> Result<Self> {
        let mut options = Self::with_capture_profile(profile);
        if let Some(size) = size {
            let (short_edge, max_size) = match size.validate()? {
                ScriptCaptureSize::ShortEdge(pixels) => (Some(pixels), 0),
                ScriptCaptureSize::LongEdge(pixels) => (None, pixels),
                ScriptCaptureSize::Native => (None, 0),
            };
            options.script_size_override =
                options.short_edge != short_edge || options.max_size != max_size;
            options.short_edge = short_edge;
            options.max_size = max_size;
        }
        Ok(options)
    }

    pub fn capture_settings(&self) -> CaptureSettings {
        CaptureSettings {
            profile: self.capture_profile,
            short_edge: self.short_edge,
            max_size: self.max_size,
            script_size_override: self.script_size_override,
            max_fps: self.max_fps,
            bit_rate: self.bit_rate,
        }
    }

    /// scrcpy's max_size limits the longer edge. Convert a requested short
    /// edge using the logical display aspect ratio and never upscale.
    pub fn resolve_display_size(&mut self, width: u32, height: u32) -> Result<()> {
        let short = width.min(height);
        let long = width.max(height);
        if short == 0 {
            bail!("invalid Android display dimensions");
        }
        if let Some(limit) = self.short_edge {
            self.max_size = if short <= limit {
                0
            } else {
                ((u64::from(long) * u64::from(limit)) / u64::from(short)) as u32
            };
        }
        let expected_long = if self.max_size == 0 {
            long
        } else {
            long.min(self.max_size)
        };
        let expected_short = (u64::from(short) * u64::from(expected_long) / u64::from(long)) as u32;
        if expected_short == 0 || expected_long > 8192 {
            bail!("requested capture dimensions exceed the decoder's supported range; select a lower capture preset");
        }
        self.expected_size = Some((expected_long, expected_short));
        Ok(())
    }

    pub(crate) fn validate_capture_geometry(&self, width: u32, height: u32) -> Result<()> {
        if let Some((long, short)) = self.expected_size {
            // Encoder-required alignment can round either edge by up to 16.
            // A larger reduction would invalidate pixel-coordinate scripts.
            if width.max(height).abs_diff(long) > 16 || width.min(height).abs_diff(short) > 16 {
                bail!("encoder returned {width}x{height}, expected approximately {long}x{short}; select another capture preset");
            }
        }
        Ok(())
    }

    pub fn matches_capture(&self, capture: CaptureSettings) -> bool {
        self.capture_profile == capture.profile
            && self.short_edge == capture.short_edge
            && (self.short_edge.is_some() || self.max_size == capture.max_size)
            && self.script_size_override == capture.script_size_override
            && self.max_fps == capture.max_fps
            && self.bit_rate == capture.bit_rate
    }

    pub fn validate(&self) -> Result<()> {
        let jar = std::fs::symlink_metadata(&self.server_jar).with_context(|| {
            format!(
                "unable to stat scrcpy-server jar at {}",
                self.server_jar.display()
            )
        })?;
        if !jar.is_file()
            || jar.file_type().is_symlink()
            || jar.len() == 0
            || jar.len() > 64 * 1024 * 1024
        {
            bail!("scrcpy-server jar is not a regular file")
        }
        if self.max_size != 0 && !(240..=8192).contains(&self.max_size) {
            bail!("max_size must be zero (native) or between 240 and 8192")
        }
        if !(1..=120).contains(&self.max_fps) {
            bail!("max_fps must be between 1 and 120")
        }
        if !(100_000..=50_000_000).contains(&self.bit_rate) {
            bail!("bit_rate must be between 100000 and 50000000")
        }
        Ok(())
    }
}

fn default_server_jar() -> PathBuf {
    if let Some(path) = std::env::var_os("SCRCPYFORGE_SERVER_JAR") {
        return path.into();
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("resources").join(SERVER_JAR_NAME));
            candidates.push(dir.join("../share/scrcpyforge").join(SERVER_JAR_NAME));
            if let Some(root) = dir.parent().and_then(|path| path.parent()) {
                candidates.push(root.join("third_party").join(SERVER_JAR_NAME));
                candidates.push(
                    root.join("scrcpyforge-rs/third_party")
                        .join(SERVER_JAR_NAME),
                );
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("scrcpyforge-rs/third_party").join(SERVER_JAR_NAME));
        candidates.push(cwd.join("third_party").join(SERVER_JAR_NAME));
    }
    candidates
        .iter()
        .find(|path| path.is_file())
        .cloned()
        .unwrap_or_else(|| PathBuf::from(SERVER_JAR_NAME))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewMode {
    Off,
    Realtime,
    FiveSeconds,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PreviewProfile {
    #[default]
    Auto,
    Eco,
    Balanced,
    Realtime,
}

/// Capture geometry is a fixed session option, independent of adaptive
/// script/preview scheduling. Never change it in response to host load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureProfile {
    #[default]
    Eco,
    Balanced,
    Realtime,
}

/// Optional script-owned geometry; all requests preserve native aspect ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptCaptureSize {
    ShortEdge(u32),
    LongEdge(u32),
    Native,
}

impl ScriptCaptureSize {
    pub fn validate(self) -> Result<Self> {
        if matches!(self, Self::ShortEdge(v) | Self::LongEdge(v) if !(240..=8192).contains(&v)) {
            bail!("script capture edge must be between 240 and 8192 pixels");
        }
        Ok(self)
    }
}

/// The preset and effective parameters of an existing capture session.
/// Explicit API overrides remain visible instead of being mistaken for a preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct CaptureSettings {
    pub profile: CaptureProfile,
    pub short_edge: Option<u32>,
    pub max_size: u32,
    pub script_size_override: bool,
    pub max_fps: u32,
    pub bit_rate: u32,
}

impl CaptureProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eco => "eco",
            Self::Balanced => "balanced",
            Self::Realtime => "realtime",
        }
    }

    pub fn from_env() -> Result<Self> {
        match std::env::var("SCRCPYFORGE_CAPTURE_PROFILE") {
            Ok(value) => match value.as_str() {
                "eco" => Ok(Self::Eco),
                "balanced" => Ok(Self::Balanced),
                "realtime" => Ok(Self::Realtime),
                _ => bail!("SCRCPYFORGE_CAPTURE_PROFILE must be eco, balanced or realtime"),
            },
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    /// Requested short-edge limit (None = native), FPS and bitrate.
    pub fn capture_defaults(self) -> (Option<u32>, u32, u32) {
        match self {
            Self::Eco => (Some(720), 15, 2_000_000),
            Self::Balanced => (Some(960), 30, 4_000_000),
            Self::Realtime => (None, 60, 8_000_000),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capture_profiles_apply_to_new_sessions() {
        let eco = SessionOptions::with_capture_profile(CaptureProfile::Eco);
        assert_eq!(
            (eco.short_edge, eco.max_fps, eco.bit_rate),
            (Some(720), 15, 2_000_000)
        );
        let balanced = SessionOptions::with_capture_profile(CaptureProfile::Balanced);
        assert_eq!(
            (balanced.short_edge, balanced.max_fps, balanced.bit_rate),
            (Some(960), 30, 4_000_000)
        );
        let default = SessionOptions::default();
        assert_eq!(
            (default.short_edge, default.max_fps, default.bit_rate),
            (Some(720), 15, 2_000_000)
        );
        let realtime = SessionOptions::with_capture_profile(CaptureProfile::Realtime);
        assert_eq!(
            (realtime.short_edge, realtime.max_fps, realtime.bit_rate),
            (None, 60, 8_000_000)
        );
        assert!(!eco.stay_awake);
    }

    #[test]
    fn short_edge_is_resolved_from_each_display_without_upscaling() {
        for (profile, expected) in [
            (CaptureProfile::Eco, 1608),
            (CaptureProfile::Balanced, 2144),
            (CaptureProfile::Realtime, 0),
        ] {
            let mut options = SessionOptions::with_capture_profile(profile);
            options.resolve_display_size(2412, 1080).unwrap();
            assert_eq!(options.max_size, expected);
            options.resolve_display_size(1080, 2412).unwrap();
            assert_eq!(options.max_size, expected);
        }
        let mut small = SessionOptions::with_capture_profile(CaptureProfile::Eco);
        small.resolve_display_size(960, 540).unwrap();
        assert_eq!(small.max_size, 0);
        assert!(small.validate_capture_geometry(960, 540).is_ok());
        assert!(small.validate_capture_geometry(720, 404).is_err());
        assert!(small.resolve_display_size(0, 540).is_err());
        let mut tablet = SessionOptions::with_capture_profile(CaptureProfile::Balanced);
        tablet.resolve_display_size(2048, 1536).unwrap();
        assert_eq!(tablet.max_size, 1280);
        let mut wide = SessionOptions::with_capture_profile(CaptureProfile::Eco);
        wide.resolve_display_size(1920, 1080).unwrap();
        assert_eq!(wide.max_size, 1280);
    }

    #[test]
    fn capture_profiles_are_fixed_and_distinct_from_scheduling() {
        use serde::de::value::{Error, StrDeserializer};
        assert_eq!(CaptureProfile::default(), CaptureProfile::Eco);
        assert!(CaptureProfile::deserialize(StrDeserializer::<Error>::new("auto")).is_err());
        assert_eq!(PreviewProfile::default(), PreviewProfile::Auto);
    }

    #[test]
    fn script_geometry_never_overrides_preset_frame_rate() {
        for profile in [
            CaptureProfile::Eco,
            CaptureProfile::Balanced,
            CaptureProfile::Realtime,
        ] {
            let (_, fps, bitrate) = profile.capture_defaults();
            for size in [
                ScriptCaptureSize::LongEdge(1280),
                ScriptCaptureSize::ShortEdge(600),
                ScriptCaptureSize::Native,
            ] {
                let mut options = SessionOptions::for_script(profile, Some(size)).unwrap();
                options.resolve_display_size(1080, 2340).unwrap();
                assert_eq!((options.max_fps, options.bit_rate), (fps, bitrate));
                assert_eq!(
                    options.max_size,
                    match size {
                        ScriptCaptureSize::LongEdge(_) => 1280,
                        ScriptCaptureSize::ShortEdge(_) => 1300,
                        ScriptCaptureSize::Native => 0,
                    }
                );
            }
        }
        let preset = SessionOptions::with_capture_profile(CaptureProfile::Eco);
        let identical = SessionOptions::for_script(
            CaptureProfile::Eco,
            Some(ScriptCaptureSize::ShortEdge(720)),
        )
        .unwrap();
        assert!(!identical.script_size_override);
        assert!(identical.matches_capture(preset.capture_settings()));
        let other =
            SessionOptions::for_script(CaptureProfile::Eco, Some(ScriptCaptureSize::LongEdge(720)))
                .unwrap();
        assert!(other.script_size_override);
        assert!(!other.matches_capture(preset.capture_settings()));
        assert!(SessionOptions::for_script(
            CaptureProfile::Eco,
            Some(ScriptCaptureSize::LongEdge(0))
        )
        .is_err());
    }
}
